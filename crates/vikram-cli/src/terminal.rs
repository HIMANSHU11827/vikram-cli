//! Terminal lifecycle and the interactive event loop.
//!
//! Raw mode, the alternate screen and mouse capture are installed in one place and restored on
//! every exit path, including a panic. The loop never blocks the runtime: terminal input, runtime
//! observations and the UI tick are three independent sources.

use std::io::{self, IsTerminal, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, KeyboardEnhancementFlags, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Color;
use tokio::sync::broadcast::error::RecvError;
use vikram_contracts::{BotId, PermissionMode, SessionId};
use vikram_runtime::config::{CompanionMode, Config};
use vikram_runtime::types::{NoticeLevel, RuntimeEvent, TurnState, now_ms};
use vikram_runtime::{BotControl, Runtime, RuntimeHandle};
use vikram_tui::app::{App, BotAction, Focus, Overlay, UiCommand};
use vikram_tui::commands::{self, Outcome};
use vikram_tui::widgets::{Picker, PickerItem, PickerKind, Verb};
use vikram_tui::{input, ui};
use vikram_voice::{VoiceConfig, VoiceSession};

type Term = Terminal<CrosstermBackend<Stdout>>;

/// The runtime behind the terminal: this process's own, or a live hub's when attached
/// (`--attach`). Both arms serve the full method surface the interface calls; quitting an
/// attached terminal detaches, never shuts the host down. See `crate::hub`.
enum TuiBackend {
    Local(RuntimeHandle),
    Hub(vikram_link::local::Client),
}

/// The terminal's event feed: the runtime bus in process, or the hub bridge attached.
enum TuiEvents {
    Local(tokio::sync::broadcast::Receiver<RuntimeEvent>),
    Hub(tokio::sync::mpsc::Receiver<vikram_link::BridgeEvent>),
}

#[derive(Debug)]
enum EventRecvError {
    Lagged,
    Closed,
}

impl TuiEvents {
    async fn recv(&mut self) -> Result<RuntimeEvent, EventRecvError> {
        match self {
            Self::Local(rx) => rx.recv().await.map_err(|err| match err {
                RecvError::Lagged(_) => EventRecvError::Lagged,
                RecvError::Closed => EventRecvError::Closed,
            }),
            Self::Hub(rx) => match rx.recv().await {
                Some(vikram_link::BridgeEvent::Event(event)) => Ok(*event),
                Some(vikram_link::BridgeEvent::Lagged(_)) => Err(EventRecvError::Lagged),
                None => Err(EventRecvError::Closed),
            },
        }
    }
}

fn hub_err(err: String) -> vikram_runtime::RuntimeError {
    vikram_runtime::RuntimeError::Io(err)
}

/// Whether a hub call failed because the route does not exist there: an older
/// hub binary answers the slim routes with its catch-all 404 ("no route for
/// …"), which the client surfaces as `the hub answered 404: …` — the same
/// spelling `Client::hive_roster_get`/`skill_get` match on.
fn hub_route_not_found(err: &str) -> bool {
    err.contains("404") || err.contains("no route")
}

impl TuiBackend {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    fn local(&self) -> Option<&RuntimeHandle> {
        match self {
            Self::Local(handle) => Some(handle),
            Self::Hub(_) => None,
        }
    }

    pub(crate) fn snapshot(&self) -> vikram_runtime::types::StateSnapshot {
        match self {
            Self::Local(handle) => handle.snapshot(),
            Self::Hub(client) => match client.snapshot() {
                Ok(snapshot) => snapshot,
                Err(err) => vikram_runtime::types::StateSnapshot {
                    status: vikram_runtime::types::RuntimeStatus::Error(err),
                    metrics: Default::default(),
                    sessions: Vec::new(),
                    bots: Vec::new(),
                    rosters: Vec::new(),
                    tasks: Vec::new(),
                    workers: Vec::new(),
                    approvals: Vec::new(),
                    skills: Vec::new(),
                    workspace_root: self.config().workspace_root(),
                    mode: self.mode(),
                },
            },
        }
    }

    fn events(&self) -> TuiEvents {
        match self {
            Self::Local(handle) => TuiEvents::Local(handle.events()),
            Self::Hub(client) => match vikram_link::runtime_bridge(client) {
                Ok(receiver) => TuiEvents::Hub(receiver),
                Err(_) => {
                    let (sender, receiver) = tokio::sync::mpsc::channel(1);
                    drop(sender);
                    TuiEvents::Hub(receiver)
                }
            },
        }
    }

    fn create_session(&self, title: Option<String>) -> vikram_runtime::Result<SessionId> {
        match self {
            Self::Local(handle) => handle.create_session(title),
            Self::Hub(client) => client.create_session(title.as_deref()).map_err(hub_err),
        }
    }

    fn open_session(&self, session: &SessionId) -> vikram_runtime::Result<SessionId> {
        match self {
            Self::Local(handle) => handle.open_session(session),
            Self::Hub(client) => client.open_session(session).map_err(hub_err),
        }
    }

    fn close_session(&self, session: &SessionId) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.close_session(session),
            Self::Hub(client) => client.close_session(session).map_err(hub_err),
        }
    }

    fn rename_session(&self, session: &SessionId, title: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.rename_session(session, title),
            Self::Hub(client) => client.rename_session(session, &title).map_err(hub_err),
        }
    }

    fn history(
        &self,
        session: &SessionId,
    ) -> vikram_runtime::Result<Vec<vikram_contracts::Message>> {
        match self {
            Self::Local(handle) => handle.history(session),
            Self::Hub(_) => self
                .snapshot()
                .sessions
                .into_iter()
                .find(|found| found.id == *session)
                .map(|found| found.messages)
                .ok_or_else(|| vikram_runtime::RuntimeError::SessionNotFound(session.clone())),
        }
    }

    fn export_session(
        &self,
        session: &SessionId,
        format: vikram_store::ExportFormat,
    ) -> vikram_runtime::Result<String> {
        match self {
            Self::Local(handle) => handle.export_session(session, format),
            Self::Hub(client) => {
                let spelling = match format {
                    vikram_store::ExportFormat::Json => "json",
                    vikram_store::ExportFormat::Markdown => "markdown",
                };
                client.export_session(session, spelling).map_err(hub_err)
            }
        }
    }

    fn compact_now(
        &self,
        session: &SessionId,
    ) -> vikram_runtime::Result<vikram_runtime::compaction::CompactionReport> {
        match self {
            Self::Local(handle) => handle.compact_now(session),
            Self::Hub(client) => client.compact_now(session).map_err(hub_err),
        }
    }

    fn submit(&self, session: &SessionId, text: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.submit(session, text),
            Self::Hub(client) => client.submit(session, &text).map_err(hub_err),
        }
    }

    fn queue(&self, session: &SessionId, text: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.queue(session, text),
            Self::Hub(client) => client.submit(session, &text).map_err(hub_err),
        }
    }

    fn steer(&self, session: &SessionId, text: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.steer(session, text),
            Self::Hub(client) => client.steer(session, &text).map_err(hub_err),
        }
    }

    fn cancel(&self, session: &SessionId) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.cancel(session),
            Self::Hub(client) => client.cancel(session).map_err(hub_err),
        }
    }

    fn run_user_command(&self, session: &SessionId, command: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.run_user_command(session, command),
            Self::Hub(client) => client.run_user_command(session, &command).map_err(hub_err),
        }
    }

    fn pending_list(
        &self,
        session: &SessionId,
    ) -> vikram_runtime::Result<Vec<vikram_runtime::runtime::PendingMessage>> {
        match self {
            Self::Local(handle) => handle.pending_list(session),
            Self::Hub(_) => {
                let snapshot = self.snapshot();
                let Some(found) = snapshot.sessions.iter().find(|s| s.id == *session) else {
                    return Err(vikram_runtime::RuntimeError::SessionNotFound(
                        session.clone(),
                    ));
                };
                let mut items = Vec::new();
                if let Some(text) = &found.steer_text {
                    items.push(vikram_runtime::runtime::PendingMessage {
                        target: "steer".into(),
                        steer: true,
                        text: text.clone(),
                    });
                }
                for (index, text) in found.queue.iter().enumerate() {
                    items.push(vikram_runtime::runtime::PendingMessage {
                        target: format!("q{index}"),
                        steer: false,
                        text: text.clone(),
                    });
                }
                Ok(items)
            }
        }
    }

    fn pending_update(
        &self,
        session: &SessionId,
        target: &str,
        text: String,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.pending_update(session, target, text),
            Self::Hub(client) => client
                .pending_update(session, target, &text)
                .map_err(hub_err),
        }
    }

    fn pending_remove(&self, session: &SessionId, target: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.pending_remove(session, target),
            Self::Hub(client) => client.pending_remove(session, target).map_err(hub_err),
        }
    }

    fn pending_move(
        &self,
        session: &SessionId,
        target: &str,
        delta: isize,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.pending_move(session, target, delta),
            Self::Hub(client) => client.pending_move(session, target, delta).map_err(hub_err),
        }
    }

    fn pending_flip(&self, session: &SessionId, target: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.pending_flip(session, target),
            Self::Hub(client) => client.pending_flip(session, target).map_err(hub_err),
        }
    }

    fn answer_approval(
        &self,
        approval: &vikram_contracts::ApprovalId,
        allow: bool,
        persist: bool,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.answer_approval(approval, allow, persist),
            Self::Hub(client) => client
                .answer_approval(approval, allow, persist)
                .map_err(hub_err),
        }
    }

    fn answer_question(&self, request_id: &str, answer: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.answer_question(request_id, answer),
            Self::Hub(client) => client.answer_question(request_id, &answer).map_err(hub_err),
        }
    }

    fn dismiss_question(&self, request_id: &str) {
        match self {
            Self::Local(handle) => handle.dismiss_question(request_id),
            Self::Hub(client) => {
                let _ = client.dismiss_question(request_id);
            }
        }
    }

    fn allow(&self, session: &SessionId, amendment: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.allow(session, amendment),
            Self::Hub(client) => client.allow(session, amendment).map_err(hub_err),
        }
    }

    fn allow_list(&self) -> Vec<vikram_policy::Rule> {
        match self {
            Self::Local(handle) => handle.allow_list(),
            Self::Hub(client) => client.allow_list().unwrap_or_default(),
        }
    }

    fn unallow(&self, index: usize) -> vikram_runtime::Result<vikram_policy::Rule> {
        match self {
            Self::Local(handle) => handle.unallow(index),
            Self::Hub(client) => client.unallow(index).map_err(hub_err),
        }
    }

    fn bot_create(
        &self,
        name: &str,
        role: &str,
        description: &str,
    ) -> vikram_runtime::Result<BotId> {
        match self {
            Self::Local(handle) => handle.bot_create(name, role, description),
            Self::Hub(client) => client.bot_create(name, role, description).map_err(hub_err),
        }
    }

    fn bot_rename(&self, id: &BotId, name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.bot_rename(id, name),
            Self::Hub(client) => client.bot_rename(id, name).map_err(hub_err),
        }
    }

    fn bot_set_role(&self, id: &BotId, role: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.bot_set_role(id, role),
            Self::Hub(client) => client.bot_set_role(id, role).map_err(hub_err),
        }
    }

    fn bot_set_soul(&self, id: &BotId, soul: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.bot_set_soul(id, soul),
            Self::Hub(client) => client.bot_set_soul(id, soul).map_err(hub_err),
        }
    }

    fn bot_delete(&self, id: &BotId) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.bot_delete(id),
            Self::Hub(client) => client.bot_delete(id).map_err(hub_err),
        }
    }

    fn bot_chat(&self, id: &BotId) -> vikram_runtime::Result<SessionId> {
        match self {
            Self::Local(handle) => handle.bot_chat(id),
            Self::Hub(client) => client.bot_chat(id).map_err(hub_err),
        }
    }

    fn bot_new_chat(&self, id: &BotId) -> vikram_runtime::Result<SessionId> {
        match self {
            Self::Local(handle) => handle.bot_new_chat(id),
            Self::Hub(client) => client.bot_new_chat(id).map_err(hub_err),
        }
    }

    fn bot_snapshots(&self) -> Vec<vikram_runtime::types::BotSnapshot> {
        match self {
            Self::Local(handle) => handle.bot_snapshots(),
            Self::Hub(client) => match client.bots() {
                Ok(bots) => bots,
                // An older hub has no slim route; only then is the full
                // snapshot fetched, and only its `bots` kept.
                Err(err) if hub_route_not_found(&err) => self.snapshot().bots,
                Err(_) => Vec::new(),
            },
        }
    }

    fn control_bot(&self, id: &BotId, control: BotControl) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.control_bot(id, control),
            Self::Hub(client) => {
                let spelling = match control {
                    BotControl::Pause => "pause",
                    BotControl::Resume => "resume",
                    BotControl::Stop => "stop",
                };
                client.control_bot(id, spelling).map_err(hub_err)
            }
        }
    }

    fn hive_roster_create(&self, name: impl Into<String>) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.hive_roster_create(name),
            Self::Hub(client) => {
                let name = name.into();
                client.hive_roster_create(&name).map_err(hub_err)
            }
        }
    }

    fn hive_roster_list(&self) -> Vec<vikram_runtime::hive_roster::HiveRoster> {
        match self {
            Self::Local(handle) => handle.hive_roster_list(),
            Self::Hub(client) => client.hive_roster_list().unwrap_or_default(),
        }
    }

    fn hive_roster_get(
        &self,
        name: impl Into<String>,
    ) -> Option<vikram_runtime::hive_roster::HiveRoster> {
        match self {
            Self::Local(handle) => handle.hive_roster_get(name),
            Self::Hub(client) => {
                let name = name.into();
                client.hive_roster_get(&name).ok().flatten()
            }
        }
    }

    fn hive_roster_remove_member(
        &self,
        roster: impl Into<String>,
        bot: BotId,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.hive_roster_remove_member(roster, bot),
            Self::Hub(client) => {
                let roster = roster.into();
                client
                    .hive_roster_remove_member(&roster, &bot)
                    .map_err(hub_err)
            }
        }
    }

    fn hive_roster_delete(&self, name: impl Into<String>) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.hive_roster_delete(name),
            Self::Hub(client) => {
                let name = name.into();
                client.hive_roster_delete(&name).map_err(hub_err)
            }
        }
    }

    fn tasks(&self) -> Vec<vikram_runtime::types::BackgroundTask> {
        match self {
            Self::Local(handle) => handle.tasks(),
            Self::Hub(client) => match client.tasks() {
                Ok(tasks) => tasks,
                Err(err) if hub_route_not_found(&err) => self.snapshot().tasks,
                Err(_) => Vec::new(),
            },
        }
    }

    /// The runtime's meters alone, never cloning a transcript to reach them.
    /// Over the hub the slim metrics route serves them; only an older hub
    /// without the route falls back to the full snapshot's `metrics` field.
    fn metrics(&self) -> vikram_runtime::types::Metrics {
        match self {
            Self::Local(handle) => handle.metrics(),
            Self::Hub(client) => match client.metrics() {
                Ok(metrics) => metrics,
                Err(err) if hub_route_not_found(&err) => self.snapshot().metrics,
                Err(_) => Default::default(),
            },
        }
    }

    /// The runtime's status alone, never cloning a transcript to reach it.
    /// Over the hub the slim status route serves it; only an older hub
    /// without the route falls back to the full snapshot's `status` field.
    fn status(&self) -> vikram_runtime::types::RuntimeStatus {
        match self {
            Self::Local(handle) => handle.status(),
            Self::Hub(client) => match client.status() {
                Ok(status) => status,
                Err(err) if hub_route_not_found(&err) => self.snapshot().status,
                Err(err) => vikram_runtime::types::RuntimeStatus::Error(err),
            },
        }
    }

    /// How many sessions are live. Locally that is the sessions map's
    /// length; over the hub the catalogue's open rows are the live set (its
    /// own fallback already maps snapshot sessions to open rows).
    fn session_count(&self) -> usize {
        match self {
            Self::Local(handle) => handle.session_count(),
            Self::Hub(_) => self
                .session_catalogue()
                .iter()
                .filter(|session| session.open)
                .count(),
        }
    }

    /// The pending approvals alone, never cloning a transcript to reach
    /// them. Over the hub the approvals route serves them; only an older
    /// hub without the route falls back to the full snapshot's field.
    fn approvals(&self) -> Vec<vikram_runtime::types::ApprovalPrompt> {
        match self {
            Self::Local(handle) => handle.approvals(),
            Self::Hub(client) => match client.approvals() {
                Ok(rows) => rows
                    .into_iter()
                    .map(|row| vikram_runtime::types::ApprovalPrompt {
                        approval: row.approval,
                        session: row.session,
                        verb: row.verb,
                        resource: row.resource,
                        reason: row.reason,
                        amendment: row.amendment,
                        preview: row.preview,
                    })
                    .collect(),
                Err(err) if hub_route_not_found(&err) => self.snapshot().approvals,
                Err(_) => Vec::new(),
            },
        }
    }

    /// The workspace root alone, never cloning a transcript to reach it.
    /// Over the hub the slim workspace route serves it; only an older hub
    /// without the route falls back to the full snapshot's field.
    fn workspace_root(&self) -> std::path::PathBuf {
        match self {
            Self::Local(handle) => handle.workspace_root(),
            Self::Hub(client) => match client.workspace_root() {
                Ok(root) => root,
                Err(err) if hub_route_not_found(&err) => self.snapshot().workspace_root,
                Err(_) => self.config().workspace_root(),
            },
        }
    }

    fn complete_task(&self, id: &str, state: vikram_runtime::types::TaskState) {
        match self {
            Self::Local(handle) => handle.complete_task(id, state),
            Self::Hub(client) => {
                let _ = client.complete_task(id, &state);
            }
        }
    }

    fn mode(&self) -> PermissionMode {
        match self {
            Self::Local(handle) => handle.mode(),
            Self::Hub(client) => client
                .mode()
                .ok()
                .and_then(|(mode, _)| PermissionMode::parse(&mode))
                .unwrap_or_default(),
        }
    }

    fn modes(&self) -> Vec<PermissionMode> {
        match self {
            Self::Local(handle) => handle.modes(),
            Self::Hub(client) => client
                .mode()
                .map(|(_, modes)| {
                    modes
                        .iter()
                        .filter_map(|mode| PermissionMode::parse(mode))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn session_catalogue(&self) -> Vec<vikram_runtime::types::SessionSummary> {
        match self {
            Self::Local(handle) => handle.session_catalogue(),
            Self::Hub(client) => match client.session_catalogue() {
                Ok(catalogue) => catalogue,
                // Fall back to the live rows in the snapshot: fewer (no closed tabs), but a
                // picker that still lists what can be talked to.
                Err(_) => self
                    .snapshot()
                    .sessions
                    .iter()
                    .map(|session| vikram_runtime::types::SessionSummary {
                        id: session.id.clone(),
                        title: session.title.clone(),
                        model: session.model.clone(),
                        messages: session.messages.len(),
                        open: true,
                        updated_ms: session.updated_ms,
                    })
                    .collect(),
            },
        }
    }

    fn set_mode(&self, session: &SessionId, mode: PermissionMode) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.set_mode(session, mode),
            Self::Hub(client) => client.set_mode(session, mode.as_str()).map_err(hub_err),
        }
    }

    fn set_model(&self, session: &SessionId, model: String) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.set_model(session, model),
            Self::Hub(client) => client.set_model(session, &model).map_err(hub_err),
        }
    }

    fn set_provider(
        &self,
        base_url: String,
        api_key_env: String,
        provider: String,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.set_provider(base_url, api_key_env, provider),
            Self::Hub(client) => client
                .set_provider(&base_url, &api_key_env, &provider)
                .map_err(hub_err),
        }
    }

    /// `/models` selection: switch endpoint and model together. A hub host has no
    /// combined route, so its two existing calls are made in switch order — endpoint
    /// first, then the model on it.
    fn set_model_with_provider(
        &self,
        session: &SessionId,
        provider: vikram_runtime::config::ConfiguredProvider,
        model: String,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.set_model_with_provider(session, provider, model),
            Self::Hub(client) => {
                client
                    .set_provider(
                        &provider.base_url,
                        &provider.api_key_env,
                        &provider.provider,
                    )
                    .map_err(hub_err)?;
                client.set_model(session, &model).map_err(hub_err)
            }
        }
    }

    /// Add a provider to the configured list without activating it. The hub route set has
    /// no add-provider call, so a remote host's list is edited in the shared config file
    /// (the same file `config()` already reads fresh for a hub) and then reloaded there.
    fn add_provider(
        &self,
        provider: vikram_runtime::config::ConfiguredProvider,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.add_provider(provider),
            Self::Hub(client) => {
                let mut config = Config::load()?;
                config.upsert_provider(provider);
                config.save()?;
                client.reload_config().map_err(hub_err)
            }
        }
    }

    fn remove_provider(&self, name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.remove_provider(name),
            Self::Hub(client) => {
                let mut config = Config::load()?;
                match config.remove_provider(name) {
                    Ok(true) => {
                        config.save()?;
                        client.reload_config().map_err(hub_err)
                    }
                    Ok(false) => Err(vikram_runtime::RuntimeError::InvalidState(format!(
                        "no configured provider `{name}`"
                    ))),
                    Err(error) => Err(vikram_runtime::RuntimeError::InvalidState(error)),
                }
            }
        }
    }

    fn config(&self) -> Config {
        match self {
            Self::Local(handle) => handle.config(),
            // Same config file on this machine; read fresh, as a remote reload would.
            Self::Hub(_) => Config::load().unwrap_or_default(),
        }
    }

    fn reload_config(&self) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.reload_config(),
            Self::Hub(client) => client.reload_config().map_err(hub_err),
        }
    }

    /// The aggregated `/models` read: every configured provider's listing in one answer.
    /// A hub host only knows its active endpoint's list (its route set predates provider
    /// lists), so a hub session keeps the single-endpoint listing — plain model ids the
    /// picker reads as untagged — rather than pretending to aggregate.
    fn refresh_models_all(&self) {
        match self {
            Self::Local(handle) => handle.refresh_models_all(),
            Self::Hub(client) => {
                let _ = client.refresh_models();
            }
        }
    }

    fn memory_save(&self, key: &str, value: &str, scope: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.memory_save(key, value, scope),
            Self::Hub(client) => client.memory_save(key, value, scope).map_err(hub_err),
        }
    }

    fn memory_list_all(&self) -> vikram_runtime::Result<Vec<(String, String, String)>> {
        match self {
            Self::Local(handle) => handle.memory_list_all(),
            Self::Hub(client) => client.memory_list_all().map_err(hub_err),
        }
    }

    fn memory_delete(&self, key: &str, scope: &str) -> vikram_runtime::Result<bool> {
        match self {
            Self::Local(handle) => handle.memory_delete(key, scope),
            Self::Hub(client) => client.memory_delete(key, scope).map_err(hub_err),
        }
    }

    fn skill_list(&self) -> Vec<vikram_runtime::skills::Skill> {
        match self {
            Self::Local(handle) => handle.skill_list(),
            Self::Hub(client) => client.skill_list().unwrap_or_default(),
        }
    }

    fn skill_get(&self, name: &str) -> Option<vikram_runtime::skills::Skill> {
        match self {
            Self::Local(handle) => handle.skill_get(name),
            Self::Hub(client) => client.skill_get(name).ok().flatten(),
        }
    }

    fn skill_create(
        &self,
        name: &str,
        description: &str,
        body: &str,
    ) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_create(name, description, body),
            Self::Hub(client) => client
                .skill_create(name, description, body)
                .map_err(hub_err),
        }
    }

    fn skill_rename(&self, name: &str, new_name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_rename(name, new_name),
            Self::Hub(client) => client.skill_rename(name, new_name).map_err(hub_err),
        }
    }

    fn skill_delete(&self, name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_delete(name),
            Self::Hub(client) => client.skill_delete(name).map_err(hub_err),
        }
    }

    fn skill_import(&self, path: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_import(path),
            Self::Hub(client) => client.skill_import(path).map_err(hub_err),
        }
    }

    fn skill_enable(&self, name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_enable(name),
            Self::Hub(client) => client.skill_enable(name).map_err(hub_err),
        }
    }

    fn skill_disable(&self, name: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.skill_disable(name),
            Self::Hub(client) => client.skill_disable(name).map_err(hub_err),
        }
    }

    fn plugin_install(&self, path: &std::path::Path) -> vikram_runtime::Result<String> {
        match self {
            Self::Local(handle) => handle.plugin_install(path),
            Self::Hub(client) => client.plugin_install(path).map_err(hub_err),
        }
    }

    fn plugin_uninstall(&self, id: &str) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.plugin_uninstall(id),
            Self::Hub(client) => client.plugin_uninstall(id).map_err(hub_err),
        }
    }

    fn plugin_set_enabled(&self, id: &str, enabled: bool) -> vikram_runtime::Result<()> {
        match self {
            Self::Local(handle) => handle.plugin_set_enabled(id, enabled),
            Self::Hub(client) => client.plugin_set_enabled(id, enabled).map_err(hub_err),
        }
    }

    fn plugin_states(&self) -> Vec<(String, String, String)> {
        match self {
            Self::Local(handle) => handle.plugin_states(),
            Self::Hub(client) => client.plugin_states().unwrap_or_default(),
        }
    }

    fn tool_names(&self) -> Vec<String> {
        match self {
            Self::Local(handle) => handle.tools().names(),
            Self::Hub(client) => client
                .tool_specs()
                .map(|rows| rows.into_iter().map(|(spec, _)| spec.name).collect())
                .unwrap_or_default(),
        }
    }

    fn tool_is_enabled(&self, name: &str) -> bool {
        match self {
            Self::Local(handle) => handle.tools().is_enabled(name),
            Self::Hub(client) => client
                .tool_specs()
                .map(|rows| {
                    rows.iter()
                        .any(|(spec, enabled)| spec.name == name && *enabled)
                })
                .unwrap_or(false),
        }
    }

    fn tool_spec(&self, name: &str) -> Option<vikram_runtime::provider::ToolSpec> {
        match self {
            Self::Local(handle) => handle.tools().get(name).map(|tool| tool.spec().clone()),
            Self::Hub(client) => client.tool_specs().ok().and_then(|rows| {
                rows.into_iter()
                    .find(|(spec, _)| spec.name == name)
                    .map(|(spec, _)| spec)
            }),
        }
    }

    fn tool_enable(&self, name: &str) {
        match self {
            Self::Local(handle) => handle.tools().tool_enable(name),
            Self::Hub(client) => {
                let _ = client.tool_enable(name);
            }
        }
    }

    fn tool_disable(&self, name: &str) {
        match self {
            Self::Local(handle) => handle.tools().tool_disable(name),
            Self::Hub(client) => {
                let _ = client.tool_disable(name);
            }
        }
    }

    fn mcp_servers(&self) -> Vec<(String, String, usize)> {
        match self {
            Self::Local(handle) => handle.mcp_servers(),
            Self::Hub(client) => client.mcp_servers().unwrap_or_default(),
        }
    }

    fn toggle_mcp_visibility(&self, server: &str) -> vikram_runtime::Result<String> {
        match self {
            Self::Local(handle) => handle.toggle_mcp_visibility(server),
            Self::Hub(client) => client.toggle_mcp_visibility(server).map_err(hub_err),
        }
    }

    fn custom_commands(&self) -> Vec<vikram_runtime::custom_commands::CustomCommand> {
        match self {
            Self::Local(handle) => handle.custom_commands(),
            Self::Hub(_) => vikram_runtime::custom_commands::discover(
                &self.config().workspace_root(),
                &vikram_runtime::config::vikram_home(),
            ),
        }
    }

    fn expand_custom_command(&self, name: &str, args: &str) -> Option<String> {
        match self {
            Self::Local(handle) => handle.expand_custom_command(name, args),
            Self::Hub(_) => self
                .custom_commands()
                .into_iter()
                .find(|command| command.name == name)
                .map(|command| vikram_runtime::custom_commands::expand(&command, args)),
        }
    }

    fn record_feedback(&self, session: &SessionId, text: &str) -> vikram_runtime::Result<String> {
        match self {
            Self::Local(handle) => handle.record_feedback(session, text),
            Self::Hub(client) => client.record_feedback(session, text).map_err(hub_err),
        }
    }

    fn shutdown(&self) {
        match self {
            Self::Local(handle) => handle.shutdown(),
            // Attached quit detaches. The host runtime is not this process's to stop.
            Self::Hub(_) => {}
        }
    }
}

/// Fold a runtime snapshot into the view and carry the command files it discovered. The files are
/// read here, at snapshot boundaries, rather than from the input loop, which sees every key.
fn sync_view(handle: &TuiBackend, app: &mut App) {
    app.sync_snapshot(handle.snapshot());
    app.set_custom_commands(
        handle
            .custom_commands()
            .into_iter()
            .map(|command| (command.name, command.description))
            .collect(),
    );
}

/// The plain entry point: start a runtime and open the usual session.
///
/// The CLI calls [`run_session`] so launch flags ride along; this stays as the flagless form.
#[allow(dead_code)]
pub async fn run(config: Config) -> Result<(), String> {
    run_session(config, None, false, false).await
}

/// What the interface should open when it starts. Empty means the usual rule: the session the
/// runtime snapshot already points at (or presence routing), exactly as a bare `vikram tui`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiLaunch {
    /// An explicit `--session` id.
    pub session: Option<SessionId>,
    /// `--fresh`: start a new conversation instead of continuing one.
    pub fresh: bool,
}

/// Launch the terminal, opening `session` — or a fresh one when `fresh` — on start. The two are
/// mutually exclusive at the CLI, and a named session that cannot be opened is reported in the
/// interface rather than turning the launch into a dead window.
pub async fn run_session(
    config: Config,
    session: Option<SessionId>,
    fresh: bool,
    attach: bool,
) -> Result<(), String> {
    // Attached only on request: a bare second `vikram` in another directory must never
    // silently adopt the first surface's workspace and runtime. With no hub live there is
    // nothing to attach to, and that is an error, not a fallback boot.
    if attach {
        let Some(client) = crate::hub::attach() else {
            return Err(
                "no hub is live on this machine to attach to; start `vikram` (or \
                 `vikram companion`) first, or drop --attach"
                    .to_owned(),
            );
        };
        return run_with_launch(
            config,
            None,
            TuiBackend::Hub(client),
            TuiLaunch { session, fresh },
        )
        .await;
    }
    let runtime = Runtime::start(config.clone())
        .await
        .map_err(|err| format!("could not start runtime: {err}"))?;
    let backend = TuiBackend::Local(runtime.handle());
    run_with_launch(config, Some(runtime), backend, TuiLaunch { session, fresh }).await
}

/// Run the terminal against a runtime that is already booted.
///
/// `vikram companion --with-tui` boots one runtime, feeds the desktop overlay from its event bus
/// and hands this function the same runtime, so a turn started on either surface is one turn on
/// one journal. The caller keeps ownership: this function returns when the terminal exits and
/// drops nothing.
pub async fn run_with(config: Config, runtime: Runtime) -> Result<(), String> {
    let backend = TuiBackend::Local(runtime.handle());
    run_with_launch(config, Some(runtime), backend, TuiLaunch::default()).await
}

async fn run_with_launch(
    config: Config,
    runtime: Option<Runtime>,
    backend: TuiBackend,
    launch: TuiLaunch,
) -> Result<(), String> {
    // Held until this function returns: dropping the runtime (or the hub guard) is the
    // shutdown, after the terminal is restored.
    let _runtime = runtime;
    let ascii = config.ascii_fallback;
    let theme_bg = configured_colour(&config.theme.background, "theme.background");
    let theme_accent = configured_colour(&config.theme.accent, "theme.accent");
    // The terminal is the long-lived surface, so it is the hub host by default: `vikram chat`,
    // the companion and a gateway attaching later reach this same runtime instead of booting
    // their own. An attached terminal hosts nothing; it is a guest of the surface that does.
    let _hub = backend
        .local()
        .map(|handle| crate::hub::host(handle.clone(), tokio::runtime::Handle::current(), "tui"));
    let handle = &backend;

    let mut app = App::new(ascii);
    app.theme_bg = theme_bg;
    app.theme_accent = theme_accent;
    app.theme = Some(vikram_tui::theme::Theme::from_config(&config.theme, ascii));
    app.layout = vikram_tui::layout::LayoutPrefs::from_config(&config.layout);
    app.presence = vikram_daemon::cli::liveness()
        .ok()
        .map(|state| state.as_str().to_owned());
    sync_view(handle, &mut app);
    if !backend.is_local() {
        app.push_notice(
            NoticeLevel::Info,
            "attached to the hub runtime; quitting detaches without stopping it",
        );
    }
    queue_launch(&mut app, &launch);

    let mut terminal = setup_terminal()?;
    let outcome = event_loop(&mut terminal, &mut app, handle).await;
    // The overlay this process started is this process's to end: a sphere left on screen after
    // the interface closes would be a window nothing can turn off again. An attached terminal
    // started none (and must never stop the hosting surface's).
    if backend.is_local() {
        crate::settings::shutdown();
    }
    restore_terminal(&mut terminal);
    outcome
}

/// Turn the launch flags into the instructions the interface already understands, so the TUI has
/// one session-pick path — the same one a tab click and Ctrl+N use — instead of a second one that
/// could drift. A fresh launch is queued after any presence routing, so it wins.
fn queue_launch(app: &mut App, launch: &TuiLaunch) {
    if let Some(session) = launch.session.clone() {
        app.commands.push(UiCommand::SwitchSession { session });
    } else if launch.fresh {
        app.commands.push(UiCommand::NewSession);
    }
}

/// Read a `rrggbb` colour out of the config. A value that is not six hex digits is reported and
/// dropped, so a typo costs the operator the default colour and a sentence saying so, rather than
/// a window drawn in whatever the parser happened to make of it.
fn configured_colour(value: &str, field: &str) -> Option<Color> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        eprintln!("config: {field} = {value:?} is not six hex digits (rrggbb); using the default");
        return None;
    }
    let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap_or_default();
    Some(Color::Rgb(byte(0), byte(2), byte(4)))
}

/// One instruction in the terminal protocol.
///
/// Held as data rather than as a direct `execute!` call so the ordered setup/teardown pair can be
/// unit-tested without a TTY: the list is what matters, and only the thin executor needs a screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalCommand {
    EnterAlternateScreen,
    EnableMouseCapture,
    EnableBracketedPaste,
    PushKeyboardEnhancement,
    PopKeyboardEnhancement,
    DisableBracketedPaste,
    DisableMouseCapture,
    LeaveAlternateScreen,
}

impl TerminalCommand {
    /// The instruction that takes this one back. Every setup command has exactly one.
    fn undo(self) -> Option<Self> {
        Some(match self {
            Self::EnterAlternateScreen => Self::LeaveAlternateScreen,
            Self::EnableMouseCapture => Self::DisableMouseCapture,
            Self::EnableBracketedPaste => Self::DisableBracketedPaste,
            Self::PushKeyboardEnhancement => Self::PopKeyboardEnhancement,
            Self::PopKeyboardEnhancement
            | Self::DisableBracketedPaste
            | Self::DisableMouseCapture
            | Self::LeaveAlternateScreen => return None,
        })
    }

    /// Whether a failure to write this instruction must abort startup. Losing mouse capture, paste
    /// or keyboard enhancement degrades the interface; losing the alternate screen breaks it.
    fn is_required(self) -> bool {
        matches!(self, Self::EnterAlternateScreen)
    }
}

/// The modes the event loop reads, in the order they are enabled.
///
/// `enhance_keyboard` is false on a terminal that did not answer the enhancement query: the push is
/// then left out entirely, so `Shift+Enter`/`Ctrl+Enter` degrade to a bare `Enter` (which still
/// sends) instead of waiting for modifiers the terminal never reports.
pub fn setup_commands(enhance_keyboard: bool) -> Vec<TerminalCommand> {
    let mut commands = vec![
        TerminalCommand::EnterAlternateScreen,
        TerminalCommand::EnableMouseCapture,
        TerminalCommand::EnableBracketedPaste,
    ];
    if enhance_keyboard {
        commands.push(TerminalCommand::PushKeyboardEnhancement);
    }
    commands
}

/// The same modes, disabled innermost first, so a failure halfway still leaves the terminal usable.
/// Derived from [`setup_commands`] by undoing each instruction in reverse: the two halves cannot
/// drift apart, because there is only one order.
pub fn teardown_commands(enhance_keyboard: bool) -> Vec<TerminalCommand> {
    setup_commands(enhance_keyboard)
        .into_iter()
        .rev()
        .filter_map(TerminalCommand::undo)
        .collect()
}

/// Whether the keyboard-enhancement flags were pushed, so teardown pops exactly once and only then.
static KEYBOARD_ENHANCEMENT: AtomicBool = AtomicBool::new(false);

fn run_command(stdout: &mut Stdout, command: TerminalCommand) -> io::Result<()> {
    match command {
        TerminalCommand::EnterAlternateScreen => execute!(stdout, EnterAlternateScreen),
        TerminalCommand::EnableMouseCapture => execute!(stdout, EnableMouseCapture),
        TerminalCommand::EnableBracketedPaste => execute!(stdout, EnableBracketedPaste),
        // Only disambiguation is asked for. Release reporting is not: the loop already ignores
        // `KeyEventKind::Release`, so asking for it would add traffic and change nothing.
        TerminalCommand::PushKeyboardEnhancement => execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        ),
        TerminalCommand::PopKeyboardEnhancement => execute!(stdout, PopKeyboardEnhancementFlags),
        TerminalCommand::DisableBracketedPaste => execute!(stdout, DisableBracketedPaste),
        TerminalCommand::DisableMouseCapture => execute!(stdout, DisableMouseCapture),
        TerminalCommand::LeaveAlternateScreen => execute!(stdout, LeaveAlternateScreen),
    }
}

fn setup_terminal() -> Result<Term, String> {
    install_panic_hook();
    if !io::stdin().is_terminal() {
        return Err("TUI requires a real terminal (not a pipe/redirect)".into());
    }
    enable_raw_mode().map_err(|err| format!("raw mode: {err}"))?;
    // Asked for after raw mode and before the alternate screen, so the terminal's answer is read
    // off the queue rather than painted. A terminal that never answers is not an error: no flags
    // are pushed and plain `Enter` remains the whole send path.
    let enhance_keyboard = supports_keyboard_enhancement().unwrap_or(false);
    let mut stdout = io::stdout();
    // Whether the push actually reached the terminal. A terminal that accepts the flags but
    // refuses the write must not have a pop sent for it later.
    let mut pushed = false;
    for command in setup_commands(enhance_keyboard) {
        match run_command(&mut stdout, command) {
            Ok(()) => pushed |= command == TerminalCommand::PushKeyboardEnhancement,
            Err(err) if command.is_required() => {
                return Err(format!("terminal setup ({command:?}): {err}"));
            }
            // Mouse, paste and enhancement are best effort: the interface works without them.
            Err(_) => {}
        }
    }
    KEYBOARD_ENHANCEMENT.store(pushed, Ordering::Relaxed);
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).map_err(|err| format!("terminal: {err}"))
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_raw();
        original(info);
    }));
}

fn restore_raw() -> io::Result<()> {
    disable_raw_mode()?;
    let mut stdout = io::stdout();
    let enhanced = KEYBOARD_ENHANCEMENT.swap(false, Ordering::Relaxed);
    for command in teardown_commands(enhanced) {
        run_command(&mut stdout, command)?;
    }
    Ok(())
}

fn restore_terminal(terminal: &mut Term) {
    let _ = disable_raw_mode();
    let enhanced = KEYBOARD_ENHANCEMENT.swap(false, Ordering::Relaxed);
    let mut stdout = io::stdout();
    for command in teardown_commands(enhanced) {
        // Restoring must not stop at the first failure: every mode gets its turn.
        let _ = run_command(&mut stdout, command);
    }
    let _ = terminal.show_cursor();
}

async fn event_loop(terminal: &mut Term, app: &mut App, handle: &TuiBackend) -> Result<(), String> {
    let mut runtime_events = handle.events();
    let mut term_events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Dictation runs on its own thread: opening the microphone and waiting for speech would
    // otherwise freeze the interface for the whole utterance.
    let (voice_tx, voice_rx) = std::sync::mpsc::channel::<Dictation>();
    let voice_busy = Arc::new(AtomicBool::new(false));
    // Voice mode's worker outlives a single utterance, so it has its own channels and state.
    let (voice_mode_tx, voice_mode_rx) = std::sync::mpsc::channel::<VoiceEvent>();
    let mut voice_mode = VoiceMode::default();

    // A companion turned on in an earlier session comes back with the interface that asked for
    // it. When it cannot, the notice names the reason and the sphere stays off. Attached, the
    // companion belongs to the hosting surface: nothing to restore here. A restored sphere is a
    // sight-only overlay process, so this terminal's voice worker is the only audio it can have:
    // it comes back claimed, exactly like `Ctrl+J` or `/companion on` claims it, rather than
    // leaving the operator to open the microphone by hand with `/voice`.
    if let Some(local) = handle.local() {
        match crate::settings::restore(local) {
            crate::settings::Restore::Failed(err) => {
                app.push_notice(NoticeLevel::Warn, format!("companion: {err}"));
            }
            crate::settings::Restore::Started => {
                sync_voice_with_companion(app, &voice_mode_tx, &mut voice_mode, true);
            }
            crate::settings::Restore::Nothing => {}
        }
    }

    loop {
        let completed = terminal
            .draw(|frame| ui::draw(frame, app))
            .map_err(|err| format!("draw: {err}"))?;
        app.capture_screen(completed.buffer);

        drain_dictation(app, &voice_rx, &voice_busy);
        drain_voice_mode(app, &voice_mode_rx, &mut voice_mode);

        for command in app.take_commands() {
            // Repainting needs the terminal handle, which the command dispatcher does not hold.
            if matches!(command, UiCommand::Redraw) {
                terminal.clear().map_err(|err| format!("clear: {err}"))?;
                continue;
            }
            // The microphone is a host resource too, and capture blocks for seconds.
            if matches!(command, UiCommand::VoiceDictate) {
                start_dictation(app, &voice_tx, &voice_busy);
                continue;
            }
            if matches!(command, UiCommand::VoiceToggle) {
                toggle_voice_mode(app, &voice_mode_tx, &mut voice_mode);
                continue;
            }
            // A `/companion` action elsewhere in the dispatcher reports its outcome here,
            // where the voice worker lives: the companion turning on brings the whole voice
            // stack up with it, and turning it off releases only a worker it claimed.
            if let UiCommand::CompanionVoiceSync { on } = command {
                sync_voice_with_companion(app, &voice_mode_tx, &mut voice_mode, on);
                continue;
            }
            // The companion is a process, not a value: the key stops whatever sphere is on screen,
            // or draws the next placement when none is. Handled here because starting it needs the
            // runtime handle and the notice belongs on the same turn as the key.
            if matches!(command, UiCommand::ToggleCompanion) {
                match handle.local() {
                    Some(local) => {
                        let target = if crate::settings::on_screen() {
                            vikram_runtime::config::CompanionMode::Off
                        } else {
                            crate::settings::state().next()
                        };
                        let (ok, text) = crate::settings::set_companion(local, target);
                        app.push_notice(
                            if ok {
                                NoticeLevel::Info
                            } else {
                                NoticeLevel::Warn
                            },
                            text,
                        );
                        // The key that brings the sphere up brings the voice stack with it;
                        // a failed start reports `false`, so no worker is claimed for a
                        // sphere that never appeared (see `sync_voice_with_companion`).
                        sync_voice_with_companion(
                            app,
                            &voice_mode_tx,
                            &mut voice_mode,
                            ok && target.is_on(),
                        );
                    }
                    None => app.push_notice(
                        NoticeLevel::Warn,
                        "attached: the companion belongs to the hosting surface",
                    ),
                }
                continue;
            }
            // A new turn is the operator talking over the answer. Stop the speaker first so the
            // microphone is free by the time the next reply is ready to be read.
            if matches!(command, UiCommand::Submit { .. } | UiCommand::Cancel { .. }) {
                // A cancel (Esc/Ctrl+C stopping the turn) flushes the live speech queue
                // the same way a typed submit does: the pending sentences are dropped,
                // not read out behind the operator's stop. A submit the voice worker queued
                // itself is the exception: hushing there cancels the token the live speaker
                // is about to check, so the reply it is waiting to read is silenced instead.
                let voice_submit =
                    matches!(command, UiCommand::Submit { .. }) && voice_mode.voice_submit_pending;
                voice_mode.voice_submit_pending = false;
                if !voice_submit {
                    hush(&mut voice_mode);
                }
            }
            execute(handle, app, command);
        }
        poll_voice_reply(app, &mut voice_mode);
        for (request_id, answer) in app.take_answers() {
            if let Err(err) = handle.answer_question(&request_id, answer) {
                app.answer_rejected(&request_id);
                report(app, err);
            }
        }

        if app.should_quit {
            // `/exit` sets the flag and queues a Quit command; breaking here skipped
            // the command, so in-flight turns and tools were never cancelled and no
            // Shutdown event reached the surfaces. Shut the runtime down first.
            handle.shutdown();
            break;
        }

        tokio::select! {
            maybe_event = term_events.next() => {
                match maybe_event {
                    Some(Ok(event)) => apply_terminal_event(app, event),
                    Some(Err(err)) => return Err(format!("terminal input: {err}")),
                    None => break,
                }
            }
            received = runtime_events.recv() => {
                match received {
                    Ok(event) => {
                        // The bell is a property of a finished turn, so the finish has to be
                        // recognised before the event is folded into the view: afterwards the
                        // start time is gone and only the duration survives. A turn is timed
                        // from its start event (or the snapshot that first reported it working);
                        // a missing start means no bell rather than a credited duration.
                        let session = event_session(&event);
                        let was_working = session
                            .as_ref()
                            .and_then(|id| app.sessions.iter().find(|view| view.id == *id))
                            .is_some_and(|view| view.working());
                        let started = session
                            .as_ref()
                            .and_then(|id| app.sessions.iter().find(|view| view.id == *id))
                            .and_then(|view| view.turn_started_ms);
                        let finished_event =
                            matches!(&event, RuntimeEvent::TurnFinished { .. });
                        speak_stream(&mut voice_mode, &event);
                        app.on_event(event);
                        if started.is_some()
                            && (finished_event || was_working)
                            && app.approvals.is_empty()
                            && app.pending_question.is_none()
                            && let Some(id) = session
                            && let Some(view) = app.sessions.iter().find(|view| view.id == id)
                            && !view.working()
                        {
                            let ran_ms = if view.turn_elapsed_ms > 0 {
                                view.turn_elapsed_ms
                            } else {
                                now_ms().saturating_sub(started.unwrap_or_default())
                            };
                            if turn_deserves_bell(Duration::from_millis(ran_ms)) {
                                ring_bell();
                            }
                        }
                    }
                    Err(EventRecvError::Lagged) => {
                        sync_view(handle, app);
                        app.push_notice(
                            vikram_runtime::types::NoticeLevel::Warn,
                            "view fell behind the runtime; resynchronised",
                        );
                    }
                    Err(EventRecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                app.tick = app.tick.wrapping_add(1);
            }
        }

        // A copy is finished here rather than inside the key handler: the interface only says what
        // the text is, and the host is what knows how to reach the clipboard.
        if let Some(text) = app.take_clipboard() {
            copy_to_clipboard(&text);
        }
    }

    Ok(())
}

/// The session a runtime event belongs to, when the event can finish a turn. A created or updated
/// snapshot carries its own id; a finished turn names the session it ran in.
fn event_session(event: &RuntimeEvent) -> Option<SessionId> {
    match event {
        RuntimeEvent::TurnFinished { session, .. } => Some(session.clone()),
        RuntimeEvent::SessionCreated(snapshot) | RuntimeEvent::SessionUpdated(snapshot) => {
            Some(snapshot.id.clone())
        }
        _ => None,
    }
}

/// A turn earns a bell only after it has run long enough for the operator to have looked away.
/// Fifteen seconds is the line: shorter waits finish while the eye is still on the spinner.
fn turn_deserves_bell(ran: Duration) -> bool {
    ran >= Duration::from_secs(15)
}

/// One audible mark, written straight to stdout because the alternate screen belongs to ratatui.
/// The flush is required: without it the bell can sit in the buffer until the next frame.
fn ring_bell() {
    print!("\x07");
    let _ = io::stdout().flush();
}

/// The arrow a wheel notch stands in for. No modifiers: a wheel is a plain vertical move.
fn wheel_key(up: bool) -> KeyEvent {
    KeyEvent::new(
        if up { KeyCode::Up } else { KeyCode::Down },
        KeyModifiers::NONE,
    )
}

fn apply_terminal_event(app: &mut App, event: Event) {
    match event {
        Event::Key(key) => {
            if key.kind != crossterm::event::KeyEventKind::Release {
                input::handle_key(app, key);
            }
        }
        Event::Paste(text) => {
            input::handle_paste(app, &text);
        }
        Event::Mouse(mouse) => match mouse.kind {
            // The wheel scrolls whatever is under the cursor: an open panel moves the same
            // selection its arrow keys move, the transcript moves only when the pointer is inside
            // it, and a panel with no wheel of its own swallows the event so the transcript behind
            // it cannot drift unseen. Synthesising the arrow key is what keeps the wheel and the
            // keyboard from drifting apart as panels change.
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                let scrolls = matches!(
                    app.overlay.as_ref(),
                    Some(Overlay::Picker(_))
                        | Some(Overlay::Help { .. })
                        | Some(Overlay::Approvals { .. })
                        | Some(Overlay::Inspector { .. })
                        | Some(Overlay::Skills { .. })
                        | Some(Overlay::Info { .. })
                        | Some(Overlay::Confirm { .. })
                        | Some(Overlay::HistorySearch { .. })
                );
                if scrolls {
                    input::handle_key(app, wheel_key(up));
                } else if app.overlay.is_none() {
                    let inside = app.conversation_rect.is_some_and(|(x, y, w, h)| {
                        mouse.column >= x
                            && mouse.column < x.saturating_add(w)
                            && mouse.row >= y
                            && mouse.row < y.saturating_add(h)
                    });
                    if inside {
                        if up {
                            app.scroll_up(3);
                        } else {
                            app.scroll_down(3);
                        }
                    }
                }
            }
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                let x = mouse.column;
                // A chip drawn inside a dialog is a real button. The overlay wrote its rectangle
                // down while drawing, so a press inside that rectangle answers exactly the way the
                // key does — this is checked first because a dialog is modal.
                for (row, start, end, click) in app.overlay_clicks.clone() {
                    if mouse.row == row && x >= start && x < end {
                        vikram_tui::input::run_overlay_click(app, click);
                        return;
                    }
                }
                // A press outside a read-only panel dismisses it, which is what the panel's own
                // contract says. A panel holding a pending answer keeps it, so a stray click can
                // never commit or discard an edit. Without this the press fell through to the
                // selection code below and started a drag that looked like nothing happening.
                if app.dismissable_from_outside()
                    && let Some((left, top, width, height)) = app.overlay_rect
                    && (!(mouse.row >= top && mouse.row < top + height)
                        || !(x >= left && x < left + width))
                {
                    app.overlay = None;
                    return;
                }
                // A chooser's footer buttons are buttons too: a press answers the verb printed on
                // the chip, through the same `commit_verb` the chords use.
                for (row, start, end, verb) in app.picker_verbs.clone() {
                    if mouse.row == row && x >= start && x < end {
                        vikram_tui::input::run_picker_verb(app, verb);
                        return;
                    }
                }
                if let Some((left, right)) = app.picker_x
                    && x >= left
                    && x < right
                    && let Some(position) = app
                        .picker_rows
                        .iter()
                        .find(|(row, _)| *row == mouse.row)
                        .map(|(_, position)| *position)
                {
                    if let Some(Overlay::Picker(picker)) = &mut app.overlay {
                        picker.select_position(position);
                    }
                    return;
                }
                // The tab strip and `+ New` live on one row. Matching on the column alone would
                // swallow every press below them, so the row is part of the hit.
                if app.overlay.is_none() {
                    for (row, start, end, click) in app.bot_hits.clone() {
                        if mouse.row == row && x >= start && x < end {
                            vikram_tui::input::run_bot_click(app, click);
                            return;
                        }
                    }
                    if let Some((row, start, end)) = app.new_session_x
                        && mouse.row == row
                        && x >= start
                        && x < end
                    {
                        app.commands.push(UiCommand::NewSession);
                        return;
                    }
                    // close buttons
                    for hit in app.tab_hits.clone() {
                        if mouse.row == hit.row && x >= hit.close_x_start && x < hit.close_x_end {
                            app.commands.push(UiCommand::CloseSession {
                                session: hit.session,
                            });
                            return;
                        }
                    }
                    // tab bodies
                    for hit in app.tab_hits.clone() {
                        if mouse.row == hit.row
                            && x >= hit.tab_x_start
                            && x < hit.tab_x_end
                            && !(x >= hit.close_x_start && x < hit.close_x_end)
                        {
                            app.commands.push(UiCommand::SwitchSession {
                                session: hit.session,
                            });
                            return;
                        }
                    }
                }
                // A header folds its own thinking block. This is checked before a selection starts
                // so a click on the label does not leave a one-cell drag behind. The fold belongs
                // to the session on screen, which an agent pane can show without making it active.
                if app.overlay.is_none()
                    && let Some((key, tool)) = app.fold_at(x, mouse.row)
                {
                    if let Some(id) = app.display_session().map(|session| session.id.clone())
                        && let Some(index) = app.session_index(&id)
                    {
                        let session = &mut app.sessions[index];
                        if tool {
                            session.toggle_tool(key);
                        } else {
                            session.toggle_thought(key);
                        }
                    }
                    return;
                }
                // A press on a suggestion row accepts it — the popup draws a selected marker, so
                // an unclickable row would be a lie the same way a dead chip is.
                if app.overlay.is_none() {
                    for (row, start, end, index) in app.suggestion_rows.clone() {
                        if mouse.row == row && x >= start && x < end {
                            vikram_tui::input::accept_suggestion_at(app, index);
                            return;
                        }
                    }
                }
                // A press never moves keyboard focus: the panes take the keys only through their
                // chords (Ctrl+E transcript, Alt+B bots), so a click anywhere still leaves typing
                // in the draft. Pane keys that would eat printable characters (the bots pane's
                // chip letters) must not be reachable by accident.
                // Nothing else claimed the press, so it starts a drag — but only inside the
                // transcript. A drag begun on the input box, the tab strip or the status bar
                // would copy chrome the operator never meant to take. A press that never moves
                // selects nothing and copies nothing.
                if app.overlay.is_none()
                    && let Some((cx, cy, cw, ch)) = app.conversation_rect
                    && mouse.row >= cy
                    && mouse.row < cy.saturating_add(ch)
                    && x >= cx
                    && x < cx.saturating_add(cw)
                {
                    app.selection = Some(vikram_tui::app::Selection::new((x, mouse.row)));
                }
            }
            MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                if let Some(selection) = &mut app.selection {
                    selection.cursor = (mouse.column, mouse.row);
                }
            }
            MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                // The highlight stays after the drag so the operator can see what was taken; a
                // plain click clears it.
                if let Some(selection) = app.selection {
                    if selection.is_click() {
                        app.selection = None;
                    } else {
                        app.copy_selection();
                    }
                }
            }
            _ => {}
        },
        Event::Resize(_, _) => {
            // Every cell on screen moves with the new geometry, so a highlight captured under the
            // old width no longer borders the text it was dragged over.
            app.selection = None;
        }
        _ => {}
    }
}

/// The outcome of one push-to-talk capture, produced off the interface thread.
enum Dictation {
    Heard(String),
    Empty,
    Failed(String),
}

/// What the interface asks the voice worker to do while the mode is on.
enum VoiceJob {
    /// Read this reply aloud, then listen again.
    Speak(String),
    /// The turn this mode was speaking has ended: listen again.
    Done,
    /// Nothing to say — listen again.
    Skip,
    /// Leave the mode; the microphone closes.
    Stop,
}

/// What the voice worker reports while the mode is on.
enum VoiceEvent {
    Heard(String),
    /// The words so far, while the operator is still speaking.
    Partial(String),
    Empty,
    Failed(String),
    /// Worth telling the operator, but the mode keeps running.
    Note(String),
    /// The worker's cancellation handle, so the host can stop a reply that is already playing.
    Ready(vikram_voice::CancelToken),
}

/// The host's half of voice mode: how to reach the worker, and which turn the operator is still
/// waiting to hear.
#[derive(Default)]
struct VoiceMode {
    jobs: Option<Sender<VoiceJob>>,
    /// The session started from a spoken turn, with the transcript length when it started.
    awaiting: Option<(SessionId, usize)>,
    /// Assistant text that has streamed in but is not yet a whole sentence.
    pending: String,
    /// Whether any of this turn's answer has already been spoken, so the end of the turn does not
    /// read the whole reply a second time.
    spoke: bool,
    /// How to stop the reply that is playing now, once the worker has handed its handle over.
    speaking: Option<vikram_voice::CancelToken>,
    /// The next `Submit` command was queued by the voice worker itself (a heard utterance),
    /// not typed. Hushing on it would cancel the very token the live speaker checks before
    /// reading the reply, silencing every voice answer — so the submit path spends this flag
    /// instead of hushing. Typed submits and cancels still hush.
    voice_submit_pending: bool,
    /// Whether the running worker was started by the companion turning on, rather than by an
    /// explicit `/voice`. This provenance is the whole of [`sync_voice_with_companion`]'s
    /// contract: companion-off stops the worker only when this is set, so a voice session the
    /// operator turned on before `/companion` stays exactly as they set it. Every path that
    /// ends the worker (stop, failure) clears it.
    companion_claimed: bool,
}

/// Start hands-free voice mode: the worker thread, the saved `enabled = true`, and the
/// notice belong to the caller, because `/voice` and the companion announce the same start
/// in different words. What does not differ is the start itself — the worker loads the
/// operator's saved `voice.json` (model, devices, gate), so STT/VAD listening and TTS are
/// exactly the session `/voice` has always opened.
///
/// The returned `Err` is only the save of `enabled = true` going wrong, already reported as
/// a warning here; the mode still starts, on the settings it loaded.
fn start_voice_mode(
    app: &mut App,
    events: &Sender<VoiceEvent>,
    mode: &mut VoiceMode,
) -> Result<std::path::PathBuf, String> {
    let (job_tx, job_rx) = std::sync::mpsc::channel::<VoiceJob>();
    let events = events.clone();
    app.voice_mode = true;
    // Turning the mode on is also the operator saying voice should stay on, so write it down:
    // otherwise the next start, and every `vikram voice …` command, still reads enabled=false and
    // the setting looks like it did not change.
    let mut config = match VoiceConfig::load() {
        Ok(config) => config,
        Err(err) => {
            app.push_notice(NoticeLevel::Warn, format!("voice: {err}; ran on defaults"));
            VoiceConfig::default()
        }
    };
    config.enabled = true;
    let saved = config.save().map_err(|err| {
        app.push_notice(
            NoticeLevel::Warn,
            format!("voice: enabled=true not saved: {err}"),
        );
        err.to_string()
    });
    mode.jobs = Some(job_tx);
    std::thread::spawn(move || voice_worker(job_rx, events));
    saved
}

/// Stop the voice worker, if one is running, and unclaim it. The notice is this function's:
/// every way the mode ends in front of the operator — `/voice` again, or the companion that
/// claimed it going away — is the same sentence.
fn stop_voice_mode(app: &mut App, mode: &mut VoiceMode) {
    mode.companion_claimed = false;
    let Some(jobs) = mode.jobs.take() else {
        return;
    };
    // Leaving the mode flushes live speech at once; the queued Stop then ends the
    // worker thread itself.
    hush(mode);
    let _ = jobs.send(VoiceJob::Stop);
    mode.awaiting = None;
    app.voice_mode = false;
    // A partial still on screen is a guess with no final behind it now: roll the
    // draft back to whatever was typed before the utterance.
    app.cancel_voice_partial();
    app.push_notice(NoticeLevel::Info, "voice mode off");
}

/// Turn hands-free voice mode on or off. The worker owns the microphone and the model for the whole
/// mode, so a session is not reopened for every utterance.
///
/// An explicit `/voice` takes manual ownership either way: turning the mode on with it is the
/// operator's own session (never the companion's to stop later), and turning it off unclaims
/// a companion-started session, so companion-off afterwards has nothing left to stop.
fn toggle_voice_mode(app: &mut App, events: &Sender<VoiceEvent>, mode: &mut VoiceMode) {
    if mode.jobs.is_some() {
        stop_voice_mode(app, mode);
        return;
    }
    mode.companion_claimed = false;
    let notice = match start_voice_mode(app, events, mode) {
        Ok(path) => format!(
            "voice mode on — speak; /voice stops it · enabled saved to {}",
            path.display()
        ),
        Err(_) => "voice mode on — speak; /voice again stops it".to_owned(),
    };
    app.push_notice(NoticeLevel::Info, notice);
}

/// What turning the companion on should do to voice mode, decided from the worker's state
/// alone so the decision is testable without a microphone: starting the real worker is
/// the one step no unit test may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompanionOnVoice {
    /// No worker is running: start one and claim it for the companion.
    StartClaimed,
    /// A worker is already running: leave it, and leave its provenance exactly as it is.
    LeaveRunning,
}

fn companion_on_voice(mode: &VoiceMode) -> CompanionOnVoice {
    if mode.jobs.is_some() {
        CompanionOnVoice::LeaveRunning
    } else {
        CompanionOnVoice::StartClaimed
    }
}

/// What turning the companion off (or its failed start, which leaves nothing on screen)
/// should do to voice mode. Only a companion-claimed worker is stopped; a session the
/// operator started with `/voice` is theirs and stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompanionOffVoice {
    /// The companion claimed this worker: stop it.
    StopClaimed,
    /// The running worker, if any, is the operator's own: leave it as they set it.
    LeaveUnclaimed,
}

fn companion_off_voice(mode: &VoiceMode) -> CompanionOffVoice {
    if mode.companion_claimed {
        CompanionOffVoice::StopClaimed
    } else {
        CompanionOffVoice::LeaveUnclaimed
    }
}

/// Bring voice mode in line with the companion after a `/companion` action in this
/// interface (the slash command, Ctrl+J, or the settings row — all three report here).
///
/// `companion_on` is the placement in force after the attempt: the caller passes `false`
/// for a failed start as well as for off, because `set_companion` leaves nothing on screen
/// in both cases. That ordering is the rollback: the worker is claimed only after the
/// companion's own start has succeeded, so a spawn error never leaves the microphone open
/// for a sphere that is not there, and a failed mode change (which stopped the previous
/// sphere first) still releases the worker that sphere claimed.
///
/// Provenance, in full: companion-on claims a worker only when none is running — if
/// `/voice` was already on, nothing is restarted and the session stays the operator's, so
/// companion-off later leaves it running. Companion-off stops the worker only when the
/// companion claimed it. An explicit `/voice` off also stops a claimed worker (that is
/// the operator taking manual control), and the worker dying on its own unclaims itself
/// in [`drain_voice_mode`].
///
/// The speaker half needs no second gate: in a plain terminal the companion overlay is a
/// separate sight-only process, so this worker is the one speaker; where a companion
/// speaker does run in this process (`vikram companion --with-tui`), the existing
/// `SPEAKER_PRESENT` gate already keeps this worker to listening only.
fn sync_voice_with_companion(
    app: &mut App,
    events: &Sender<VoiceEvent>,
    mode: &mut VoiceMode,
    companion_on: bool,
) {
    if companion_on {
        if companion_on_voice(mode) == CompanionOnVoice::StartClaimed {
            let _ = start_voice_mode(app, events, mode);
            mode.companion_claimed = true;
            app.push_notice(
                NoticeLevel::Info,
                "companion voice on: listening + speaking",
            );
        }
        return;
    }
    if companion_off_voice(mode) == CompanionOffVoice::StopClaimed {
        stop_voice_mode(app, mode);
    }
}

/// The worker's whole life: listen, report, wait to be told what to say, speak, listen again. It
/// never listens while it speaks — the reply comes out of the same room, and a microphone left open
/// would transcribe the assistant's own voice as the operator's next turn.
/// Trace one line about the voice worker when `VIKRAM_VOICE_DEBUG` is set. A worker that stops
/// listening leaves no trace on screen, so the only way to see where it stopped is a log.
fn vdebug(message: &str) {
    if std::env::var_os("VIKRAM_VOICE_DEBUG").is_none() {
        return;
    }
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("vikram-voice-debug.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

/// How long the worker waits between capture retries. Brief: a device suspended while
/// idle usually answers a fresh stream within a cycle or two.
const LISTEN_RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// What a failed listen means for the worker's life. Pure so the decision is testable
/// without a microphone: silence or a typed submit must never be the end of the mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListenRecovery {
    /// Start listening again at once, saying nothing (the typed-submit hush).
    RestartSilent,
    /// Start listening again after a note and a backoff (capture is temporarily gone).
    RestartNoted,
    /// The mode cannot run like this: report and end the worker.
    End,
}

fn listen_recovery(err: &vikram_voice::VoiceError) -> ListenRecovery {
    match err {
        vikram_voice::VoiceError::Cancelled => ListenRecovery::RestartSilent,
        vikram_voice::VoiceError::NoDevice(_) | vikram_voice::VoiceError::MissingHelper(_) => {
            ListenRecovery::RestartNoted
        }
        _ => ListenRecovery::End,
    }
}

/// Whether the host has stopped the mode (or gone) while the worker was between takes:
/// a queued Stop, or every sender dropped. Speak/Done jobs are only ever queued while
/// the worker waits after a take, never while it is listening, so consuming one here
/// cannot lose a reply.
fn stopped(jobs: &Receiver<VoiceJob>) -> bool {
    matches!(
        jobs.try_recv(),
        Ok(VoiceJob::Stop) | Err(std::sync::mpsc::TryRecvError::Disconnected)
    )
}

/// Whether the terminal's voice worker should voice a reply itself. When this
/// process's companion speaker is alive it already reads every committed reply
/// aloud, so the worker keeps only its listening half and the same words are not
/// spoken twice over the same output device.
fn tui_should_speak(companion_speaker_present: bool) -> bool {
    !companion_speaker_present
}

fn voice_worker(jobs: Receiver<VoiceJob>, events: Sender<VoiceEvent>) {
    // Shared behind a mutex for the worker's whole life: the live speaker's fragment
    // pull runs on its synthesis thread, and a bare receiver cannot be shared by
    // reference across threads. The lock is held only across one receive at a time.
    let jobs = Arc::new(Mutex::new(jobs));
    // The mode runs on the operator's saved settings — language, devices, gate, voice — not on
    // defaults, or `/voice` would quietly undo everything `voice config set` recorded.
    let config = match VoiceConfig::load() {
        Ok(config) => config,
        Err(err) => {
            let _ = events.send(VoiceEvent::Note(format!(
                "{err}; voice mode ran on defaults"
            )));
            VoiceConfig::default()
        }
    };
    let config = VoiceConfig {
        enabled: true,
        ..config
    };
    let mut session = match VoiceSession::start(config) {
        Ok(session) => session,
        Err(err) => {
            let _ = events.send(VoiceEvent::Failed(err.to_string()));
            return;
        }
    };
    let stop = session.cancel_token();
    if events.send(VoiceEvent::Ready(stop.clone())).is_err() {
        vdebug("worker: host gone before the handle was handed over");
        return;
    }
    let mut last_error: Option<String> = None;
    let mut companion_noted = false;
    loop {
        vdebug("worker: listening");
        // A cancel from the previous turn must not silence the one about to start.
        stop.reset();
        let heard = session.listen_live(|text| {
            let _ = events.send(VoiceEvent::Partial(text.to_owned()));
        });
        match heard {
            Ok(Some(text)) if !text.trim().is_empty() => {
                last_error = None;
                vdebug(&format!("worker: heard {} chars", text.len()));
                if events.send(VoiceEvent::Heard(text)).is_err() {
                    vdebug("worker: host gone while sending Heard");
                    return;
                }
            }
            Ok(_) => {
                last_error = None;
                if events.send(VoiceEvent::Empty).is_err() {
                    vdebug("worker: host gone while sending Empty");
                    return;
                }
            }
            Err(err) => {
                vdebug(&format!("worker: listen failed: {err}"));
                match listen_recovery(&err) {
                    // A hush from a typed submit lands here when it catches the worker
                    // listening rather than speaking: the submit must not kill the mode,
                    // so listening simply starts again on a reset token.
                    ListenRecovery::RestartSilent => continue,
                    ListenRecovery::RestartNoted => {
                        let text = err.to_string();
                        if last_error.as_deref() != Some(text.as_str()) {
                            let _ = events.send(VoiceEvent::Note(format!("{text}; retrying")));
                            last_error = Some(text);
                        }
                        if stopped(&jobs.lock().unwrap_or_else(|err| err.into_inner())) {
                            return;
                        }
                        std::thread::sleep(LISTEN_RETRY_BACKOFF);
                        continue;
                    }
                    ListenRecovery::End => {
                        let _ = events.send(VoiceEvent::Failed(err.to_string()));
                        return;
                    }
                }
            }
        }
        // A turn can speak several sentences as they stream, so feed the live speaker
        // fragment by fragment until the host says the turn is over instead of treating
        // the first sentence as the whole answer. The closure pulls Speak jobs off the
        // channel as synthesis wants them: the first sentence readies playback while later
        // sentences are still arriving, and the bounded WAV queue in the session keeps
        // synthesis of the next sentence overlapped with playback of the current one.
        // Polling the cancel token is what frees a producer blocked waiting for the next
        // fragment when the operator hushes mid-turn.
        stop.reset();
        let turn_ended = AtomicBool::new(false);
        let stop_requested = AtomicBool::new(false);
        let events_tx = events.clone();
        // The fragment pull runs on the session's synthesis thread, and a bare receiver
        // cannot be shared by reference; the mutex lock is held only across one timed
        // receive, and the playback thread never touches the channel during the call.
        let spoken = session.speak_live_streaming(|| {
            loop {
                if stop.is_cancelled() {
                    return None;
                }
                match jobs
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .recv_timeout(Duration::from_millis(50))
                {
                    Ok(VoiceJob::Speak(text)) => {
                        if stop.is_cancelled() {
                            return None;
                        }
                        if !tui_should_speak(crate::companion::speaker_present()) {
                            vdebug("worker: companion speaker owns playback; not speaking");
                            if !companion_noted {
                                companion_noted = true;
                                let _ = events_tx.send(VoiceEvent::Note(
                                    "companion is reading replies aloud; voice mode listens only"
                                        .into(),
                                ));
                            }
                            continue;
                        }
                        vdebug(&format!("worker: speaking {} bytes", text.len()));
                        return Some(text);
                    }
                    Ok(VoiceJob::Done) | Ok(VoiceJob::Skip) => {
                        turn_ended.store(true, Ordering::SeqCst);
                        return None;
                    }
                    Ok(VoiceJob::Stop) => {
                        stop_requested.store(true, Ordering::SeqCst);
                        return None;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        stop_requested.store(true, Ordering::SeqCst);
                        return None;
                    }
                }
            }
        });
        vdebug(&format!("worker: spoke {spoken:?}"));
        if stop_requested.load(Ordering::SeqCst) {
            vdebug("worker: stop");
            return;
        }
        if !turn_ended.load(Ordering::SeqCst) {
            // Interrupted (hushed) or failed before the host ended the turn: the rest of
            // this answer is not read out sentence by sentence — the operator has already
            // moved on. Discard Speak jobs until the host's Done/Skip releases the worker.
            loop {
                match jobs.lock().unwrap_or_else(|err| err.into_inner()).recv() {
                    Ok(VoiceJob::Speak(_)) => continue,
                    Ok(VoiceJob::Done) | Ok(VoiceJob::Skip) => break,
                    Ok(VoiceJob::Stop) | Err(_) => return,
                }
            }
        }
    }
}

/// Stop the reply that is playing, if any. The worker keeps its place: the next sentence it is told
/// to speak resets the flag, so this only silences what the operator has already heard enough of.
fn hush(mode: &mut VoiceMode) {
    if let Some(stop) = mode.speaking.as_ref() {
        stop.cancel();
    }
}

/// A spoken transcript becomes a turn without the operator pressing enter: that is what the mode is
/// for. The turn is started through the ordinary submit path so trust, approvals and the transcript
/// look exactly like a typed one.
/// End the turn the worker is waiting on, so it goes back to listening. Every event that finishes
/// a turn must call this: the worker blocks until one arrives, and a blocked worker is a mode that
/// looks enabled and hears nothing.
fn end_voice_turn(app: &mut App, mode: &mut VoiceMode) {
    let stopped = mode
        .jobs
        .as_ref()
        .is_some_and(|jobs| jobs.send(VoiceJob::Done).is_err());
    if stopped {
        mode.jobs = None;
        mode.awaiting = None;
        mode.companion_claimed = false;
        app.voice_mode = false;
        app.push_notice(NoticeLevel::Warn, "voice: the voice worker stopped");
    }
}

fn drain_voice_mode(app: &mut App, rx: &Receiver<VoiceEvent>, mode: &mut VoiceMode) {
    while let Ok(event) = rx.try_recv() {
        match event {
            VoiceEvent::Heard(text) => {
                let heard = text.trim().to_owned();
                if heard.is_empty() {
                    continue;
                }
                // The final transcript replaces the partial region live in the draft; a
                // draft the operator typed over keeps their text and only the spoken
                // words are submitted. Consumed drafts submit as a whole, prefix included.
                let submission = app.finish_voice_partial(&heard);
                let Some(session) = app.display_session().map(|view| view.id.clone()) else {
                    // Nothing can be submitted, so nothing will be spoken: end the turn here or
                    // the worker waits for an answer that is never coming.
                    end_voice_turn(app, mode);
                    continue;
                };
                app.push_notice(NoticeLevel::Info, format!("voice: {heard}"));
                let before = app
                    .sessions
                    .iter()
                    .find(|view| view.id == session)
                    .map(|view| view.messages.len())
                    .unwrap_or(0);
                mode.awaiting = Some((session.clone(), before));
                mode.pending.clear();
                mode.spoke = false;
                mode.voice_submit_pending = true;
                app.commands.push(UiCommand::Submit {
                    session,
                    text: submission,
                });
            }
            // Silence between utterances is the normal state of a room, not news — but a take the
            // gate rejected must not look like a dead feature, so it says so once per turn.
            VoiceEvent::Empty => {
                app.cancel_voice_partial();
                app.push_notice(
                    NoticeLevel::Info,
                    "voice: nothing heard that turn — check the input level or speak closer",
                );
                // An empty take is still a finished turn. The worker is blocked until told so,
                // and a worker left blocked leaves the mode switched on and deaf.
                end_voice_turn(app, mode);
            }
            VoiceEvent::Partial(text) => {
                // Live partials are draft text now, not notices: each one replaces the
                // previous guess in the input box while the operator is still speaking.
                // Injection stops for the utterance once the operator types over the
                // draft, and a notice is only the fallback for having no session at all.
                let text = text.trim();
                if !text.is_empty()
                    && !app.apply_voice_partial(text)
                    && app.display_session().is_none()
                {
                    app.push_notice(NoticeLevel::Info, format!("voice: {text}"));
                }
            }
            VoiceEvent::Note(text) => {
                app.push_notice(NoticeLevel::Warn, format!("voice: {text}"));
            }
            VoiceEvent::Failed(err) => {
                app.cancel_voice_partial();
                mode.jobs = None;
                mode.awaiting = None;
                mode.speaking = None;
                mode.companion_claimed = false;
                app.voice_mode = false;
                app.push_notice(NoticeLevel::Warn, format!("voice: {err}"));
            }
            VoiceEvent::Ready(stop) => {
                mode.speaking = Some(stop);
            }
        }
    }
}

/// Once the spoken turn settles, read the answer aloud and let the worker listen again. A turn that
/// produced no text is skipped rather than left hanging: the worker is blocked until told something.
fn poll_voice_reply(app: &mut App, mode: &mut VoiceMode) {
    let Some((session, before)) = mode.awaiting.clone() else {
        return;
    };
    let Some(view) = app.sessions.iter().find(|view| view.id == session) else {
        // The session went away mid-turn, so no reply will ever settle: release the worker.
        mode.awaiting = None;
        end_voice_turn(app, mode);
        return;
    };
    if view.is_busy() {
        return;
    }
    let reply = view
        .messages
        .iter()
        .skip(before)
        .rev()
        .find(|message| message.role == vikram_contracts::Role::Assistant)
        .map(|message| message.text_body())
        .unwrap_or_default();
    mode.awaiting = None;
    let spoke = mode.spoke;
    let tail = std::mem::take(&mut mode.pending);
    mode.spoke = false;
    let Some(jobs) = mode.jobs.as_ref() else {
        return;
    };
    // When the answer has already been spoken sentence by sentence, only the unfinished tail is
    // left. Otherwise (a turn that streamed nothing, or a resumed session) the whole reply is read,
    // exactly as before.
    let said = if spoke {
        let tail = tail.trim();
        if tail.is_empty() {
            None
        } else {
            Some(VoiceJob::Speak(tail.to_owned()))
        }
    } else if reply.trim().is_empty() {
        Some(VoiceJob::Skip)
    } else {
        Some(VoiceJob::Speak(crate::voice::speakable(&reply).to_owned()))
    };
    let mut stopped = false;
    if let Some(job) = said {
        stopped = jobs.send(job).is_err();
    }
    if !stopped {
        stopped = jobs.send(VoiceJob::Done).is_err();
    }
    if stopped {
        mode.jobs = None;
        mode.companion_claimed = false;
        app.voice_mode = false;
        app.push_notice(NoticeLevel::Warn, "voice: the voice worker stopped");
    }
}

/// Read the answer aloud while it is still being written: whole sentences only, and never the
/// model's private reasoning — that arrives as a different event and is deliberately not spoken.
fn speak_stream(mode: &mut VoiceMode, event: &vikram_runtime::types::RuntimeEvent) {
    let vikram_runtime::types::RuntimeEvent::StreamDelta { session, text, .. } = event else {
        return;
    };
    let Some((awaiting, _)) = mode.awaiting.clone() else {
        return;
    };
    if &awaiting != session {
        return;
    }
    let Some(jobs) = mode.jobs.as_ref() else {
        return;
    };
    mode.pending.push_str(text);
    for sentence in take_sentences(&mut mode.pending) {
        if jobs.send(VoiceJob::Speak(sentence)).is_ok() {
            mode.spoke = true;
        }
    }
}

/// Whole sentences from the front of `pending`, leaving the unterminated tail behind, so the
/// first complete sentence can be spoken while the rest of the reply is still streaming.
/// A boundary needs what follows to look like a new sentence (an uppercase letter, a digit,
/// or a caseless script's letter — never mind a lowercase continuation), except where the
/// mark itself settles it: a line break, an ellipsis, a danda or a CJK terminator ends a
/// sentence whatever follows. A period guarded by a decimal, an abbreviation, an initial or
/// a list number is not a boundary, and a boundary at the very end of the buffer (nothing yet
/// follows it) waits until the sentence is at least `MIN_END_CHARS` long, so a streamed
/// fragment ending mid-thought is not read aloud as a complete sentence. A run with no
/// boundary at all is cut at a word boundary once it passes `MAX_CHARS`, so a single
/// unpunctuated paragraph still reaches the speaker instead of waiting for the turn to end.
fn take_sentences(pending: &mut String) -> Vec<String> {
    const MIN_END_CHARS: usize = 24;
    const MAX_CHARS: usize = 120;
    let mut out = Vec::new();
    loop {
        let chars: Vec<(usize, char)> = pending.char_indices().collect();
        let boundary = sentence_boundary(&chars, MIN_END_CHARS);
        let cap = (chars.len() > MAX_CHARS).then(|| capped_cut(&chars, MAX_CHARS));
        let cut_chars = match (boundary, cap) {
            (Some(b), Some(c)) => Some(b.min(c)),
            (b, c) => b.or(c),
        };
        let Some(cut_chars) = cut_chars else {
            break;
        };
        let cut = chars
            .get(cut_chars)
            .map(|(byte, _)| *byte)
            .unwrap_or_else(|| pending.len());
        let sentence = pending[..cut].trim().to_owned();
        pending.drain(..cut);
        let trimmed = pending.trim_start().len();
        pending.drain(..pending.len() - trimmed);
        if !sentence.is_empty() {
            out.push(sentence);
        }
    }
    out
}

/// The char position just past the first sentence end in `chars`, if one is already visible.
/// `min_end` is the length a sentence must reach before an end-of-buffer boundary counts.
fn sentence_boundary(chars: &[(usize, char)], min_end: usize) -> Option<usize> {
    // What follows position `at`: the next non-whitespace char, and whether anything follows.
    let follows = |at: usize| -> Option<char> {
        chars[at..]
            .iter()
            .map(|(_, c)| *c)
            .find(|c| !c.is_whitespace())
    };
    let looks_like_start = |after: Option<char>, at: usize| -> bool {
        match after {
            None => at >= min_end,
            Some(c) => {
                c.is_uppercase() || c.is_ascii_digit() || is_caseless_letter(c) || {
                    // A quoted sentence start: the letter after the opening quote decides.
                    matches!(c, '"' | '\'' | '“' | '‘' | '(')
                        && follows(at + 1)
                            .is_some_and(|inner| inner.is_uppercase() || inner.is_ascii_digit())
                }
            }
        }
    };
    for (pos, (_, c)) in chars.iter().enumerate() {
        let end = pos + 1;
        match c {
            '\n' | '।' | '。' | '！' | '？' | '…' => return Some(end),
            '!' | '?' => {
                if looks_like_start(follows(end), end) {
                    return Some(end);
                }
            }
            '.' => {
                // Inside an ellipsis run only its last dot decides, and a run of three or
                // more dots is a boundary whatever follows — it is a pause by shape.
                if chars.get(end).is_some_and(|(_, next)| *next == '.') {
                    continue;
                }
                let dots = chars[..end]
                    .iter()
                    .rev()
                    .take_while(|(_, prev)| *prev == '.')
                    .count();
                if dots >= 3 {
                    return Some(end);
                }
                if is_guarded_period(chars, pos) {
                    continue;
                }
                if looks_like_start(follows(end), end) {
                    return Some(end);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the period at `pos` is a decimal point, an abbreviation, an initial, or a list
/// number — the shapes whose dot is punctuation inside a sentence, not its end.
fn is_guarded_period(chars: &[(usize, char)], pos: usize) -> bool {
    let before = chars.get(pos.wrapping_sub(1)).map(|(_, c)| *c);
    let after = chars.get(pos + 1).map(|(_, c)| *c);
    // A decimal: digit on both sides ("1.5").
    if before.is_some_and(|c| c.is_ascii_digit()) && after.is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    if pos == 0 {
        return false;
    }
    // The letter/dot token immediately before the period, lowercased ("e.g", "dr", "u.s").
    let mut start = pos;
    while start > 0 {
        let c = chars[start - 1].1;
        if c.is_alphanumeric() || c == '.' {
            start -= 1;
        } else {
            break;
        }
    }
    let token: String = chars[start..pos]
        .iter()
        .map(|(_, c)| c.to_ascii_lowercase())
        .collect();
    // "no" is deliberately absent: as a sentence ("No.") it is far commoner than the
    // numero abbreviation, and a split there costs only a fragment of a list marker.
    const ABBREVIATIONS: [&str; 22] = [
        "mr", "mrs", "ms", "dr", "prof", "st", "vs", "etc", "e.g", "i.e", "approx", "dept", "est",
        "fig", "inc", "ltd", "jr", "sr", "u.s", "u.k", "a.m", "p.m",
    ];
    if ABBREVIATIONS.contains(&token.as_str()) {
        return true;
    }
    // An initial: one uppercase letter standing alone ("J. Smith").
    if token.chars().count() == 1
        && chars[start].1.is_uppercase()
        && (start == 0 || chars[start - 1].1.is_whitespace())
    {
        return true;
    }
    // A list number at the start of the pending text ("1. First"): its digits run back to
    // the buffer start, which is where a sentence extraction left the remainder.
    if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) && start == 0 {
        return true;
    }
    false
}

/// A letter from a script with no case, where "uppercase follows" can never fire: CJK
/// ideographs, kana, hangul and jamo.
fn is_caseless_letter(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{11FF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
    )
}

/// Where to cut a run longer than `max` chars with no sentence end inside it: the last
/// whitespace at or before `max` chars (never shallower than 40 chars in, so a leading long
/// word is not stranded), else `max` chars itself — a spaceless script needs no word edge.
fn capped_cut(chars: &[(usize, char)], max: usize) -> usize {
    let limit = max.min(chars.len());
    for pos in (40..limit).rev() {
        if chars[pos].1.is_whitespace() {
            return pos;
        }
    }
    limit
}

/// Start one utterance in the background. A second request while the microphone is open is
/// refused with a note instead of opening two capture sessions at once.
fn start_dictation(app: &mut App, tx: &Sender<Dictation>, busy: &Arc<AtomicBool>) {
    if busy.swap(true, Ordering::SeqCst) {
        app.push_notice(NoticeLevel::Info, "voice: already listening");
        return;
    }
    app.push_notice(NoticeLevel::Info, "voice: listening — speak, then pause");
    let tx = tx.clone();
    let busy = Arc::clone(busy);
    std::thread::spawn(move || {
        // Dictation must run on the operator's saved settings: a fresh `Default::default()` here
        // dropped `asr_language`, `asr_keywords`, devices and the engine gate, which is why
        // `/voice`-style dictation mistranscribed while `vikram voice transcribe` (which loads the
        // file) was correct.
        let config = match VoiceConfig::load() {
            Ok(config) => config,
            Err(err) => {
                vdebug(&format!("dictation: {err}; ran on defaults"));
                VoiceConfig::default()
            }
        };
        let config = VoiceConfig {
            enabled: true,
            ..config
        };
        vdebug(&format!(
            "dictation: engine={:?} language={:?} keywords={:?} rate={}",
            config.asr_engine, config.asr_language, config.asr_keywords, config.rate
        ));
        let outcome = match VoiceSession::start(config) {
            Err(err) => Dictation::Failed(err.to_string()),
            Ok(mut session) => match session.listen_once() {
                Ok(Some(text)) if !text.trim().is_empty() => Dictation::Heard(text),
                Ok(_) => Dictation::Empty,
                Err(err) => Dictation::Failed(err.to_string()),
            },
        };
        busy.store(false, Ordering::SeqCst);
        let _ = tx.send(outcome);
    });
}

/// Type any finished transcript into the prompt. Dictation fills the editor; it never sends, so the
/// operator still reads what was heard before it becomes a turn.
fn drain_dictation(app: &mut App, rx: &Receiver<Dictation>, busy: &Arc<AtomicBool>) {
    while let Ok(outcome) = rx.try_recv() {
        busy.store(false, Ordering::SeqCst);
        match outcome {
            Dictation::Heard(text) => {
                let heard = text.trim().to_owned();
                match app.display_session_mut() {
                    Some(session) => {
                        if !session.editor.text().trim().is_empty() {
                            session.editor.insert_str(" ");
                        }
                        session.editor.insert_str(&heard);
                        app.push_notice(NoticeLevel::Info, "voice: transcribed into the prompt");
                    }
                    None => app.push_notice(NoticeLevel::Warn, format!("voice: {heard}")),
                }
            }
            Dictation::Empty => app.push_notice(NoticeLevel::Info, "voice: no speech detected"),
            Dictation::Failed(err) => {
                app.push_notice(NoticeLevel::Warn, format!("voice: {err}"));
            }
        }
    }
}

fn execute(handle: &TuiBackend, app: &mut App, command: UiCommand) {
    match command {
        UiCommand::Submit { session, text } => {
            if let Err(err) = handle.submit(&session, text) {
                report(app, err);
            } else if let Some(view) = app.session_by_id_mut(&session) {
                // The clock starts when the operator presses enter, not when the first token lands:
                // a turn that is thinking has been running for that whole time.
                view.turn = TurnState::Streaming;
                view.mark_working();
                view.follow = true;
            }
        }
        UiCommand::OpenPicker { kind } => open_panel(handle, app, kind),
        UiCommand::Queue { session, text } => {
            if let Err(err) = handle.queue(&session, text.clone()) {
                report(app, err);
            } else if let Some(view) = app.session_by_id_mut(&session) {
                // Show it now, before the published snapshot lands: the words the operator just
                // sent must not vanish from the screen while they wait (OpenCode renders
                // accepted follow-ups optimistically for the same reason). The snapshot that
                // follows carries the same text and simply overwrites this row.
                view.queue.push(text);
                view.queued = view.queue.len();
            }
        }
        UiCommand::Steer { session, text } => {
            // Accepted means pending, not injected: the ⇢ steering row the session publish
            // draws is the acknowledgement, and "steered" is only said when the turn picks
            // the instruction up at a safe point.
            if let Err(err) = handle.steer(&session, text.clone()) {
                report(app, err);
            } else if let Some(view) = app.session_by_id_mut(&session) {
                match &mut view.steer_text {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&text);
                    }
                    slot => *slot = Some(text),
                }
            }
        }
        UiCommand::EditPending {
            session,
            target,
            text,
        } => {
            let text = text.trim().to_owned();
            if text.is_empty() {
                app.push_notice(NoticeLevel::Warn, "empty edit — nothing changed");
            } else if let Err(err) = handle.pending_update(&session, &target, text) {
                report(app, err);
            }
        }
        UiCommand::CreateBot {
            name,
            role,
            description,
        } => {
            if name.trim().is_empty() {
                app.push_notice(NoticeLevel::Warn, "a bot needs a name");
            } else {
                match handle.bot_create(name.trim(), &role, &description) {
                    Ok(id) => {
                        app.push_notice(NoticeLevel::Info, format!("created bot `{name}` ({id})"))
                    }
                    Err(err) => report(app, err),
                }
            }
        }
        UiCommand::SetBotRole { bot, role } => match handle.bot_set_role(&bot, &role) {
            Ok(()) => {
                if role.trim().is_empty() {
                    app.push_notice(NoticeLevel::Info, "bot tag removed");
                } else {
                    app.push_notice(NoticeLevel::Info, format!("bot tag is now `{role}`"));
                }
            }
            Err(err) => report(app, err),
        },
        UiCommand::SetBotSoul { bot, soul } => match handle.bot_set_soul(&bot, &soul) {
            Ok(()) => {
                if soul.trim().is_empty() {
                    app.push_notice(NoticeLevel::Info, "bot soul cleared");
                } else {
                    app.push_notice(NoticeLevel::Info, "bot soul saved");
                }
            }
            Err(err) => report(app, err),
        },
        UiCommand::RenameBot { bot, name } => {
            if name.trim().is_empty() {
                app.push_notice(NoticeLevel::Warn, "a bot needs a name");
            } else {
                match handle.bot_rename(&bot, name.trim()) {
                    Ok(()) => {
                        app.push_notice(NoticeLevel::Info, format!("renamed bot to `{name}`"))
                    }
                    Err(err) => report(app, err),
                }
            }
        }
        UiCommand::DeleteBot { bot } => match handle.bot_delete(&bot) {
            Ok(()) => {
                app.push_notice(NoticeLevel::Info, "bot deleted");
                sync_view(handle, app);
            }
            Err(err) => report(app, err),
        },
        UiCommand::RenameSkill { skill, new_name } => {
            if new_name.trim().is_empty() {
                app.push_notice(NoticeLevel::Warn, "a skill needs a name");
            } else {
                match handle.skill_rename(&skill, new_name.trim()) {
                    Ok(()) => app.push_notice(
                        NoticeLevel::Info,
                        format!("renamed skill `{skill}` to `{new_name}`"),
                    ),
                    Err(err) => report(app, err),
                }
            }
        }
        UiCommand::InstallPlugin { path } => {
            let path = std::path::PathBuf::from(path.trim());
            if path.as_os_str().is_empty() {
                app.push_notice(NoticeLevel::Warn, "a plugin needs a path");
            } else {
                match handle.plugin_install(&path) {
                    Ok(id) => {
                        app.push_notice(NoticeLevel::Info, format!("installed plugin `{id}`"))
                    }
                    Err(err) => report(app, err),
                }
            }
        }
        UiCommand::UninstallPlugin { id } => match handle.plugin_uninstall(&id) {
            Ok(()) => app.push_notice(NoticeLevel::Info, format!("uninstalled plugin `{id}`")),
            Err(err) => report(app, err),
        },
        UiCommand::SaveMemory { key, value } => {
            if key.trim().is_empty() {
                app.push_notice(NoticeLevel::Warn, "a memory needs a key");
            } else {
                match handle.memory_save(key.trim(), value.trim(), "global") {
                    Ok(()) => app.push_notice(NoticeLevel::Info, format!("remembered `{key}`")),
                    Err(err) => report(app, err),
                }
            }
        }
        UiCommand::Cancel { session } => {
            if let Err(err) = handle.cancel(&session) {
                report(app, err);
            }
        }
        UiCommand::NewSession => {
            // A new tab opened while a bot's chat is in front stays that bot's tab. Ctrl+N used to
            // drop the operator into a plain session without a word, which read as the bot
            // forgetting who it was — the opposite of what a new tab next to a bot should do.
            let bot = app.active_session().and_then(|view| {
                app.bots
                    .iter()
                    .find(|bot| bot.session.as_ref() == Some(&view.id))
                    .map(|bot| bot.profile.id.clone())
            });
            let created = match bot {
                Some(bot) => handle.bot_new_chat(&bot),
                None => handle.create_session(None),
            };
            match created {
                Ok(id) => {
                    sync_view(handle, app);
                    select(app, &id);
                    if !app.pending_input.is_empty() {
                        let text = std::mem::take(&mut app.pending_input);
                        if let Some(view) = app.display_session_mut() {
                            view.editor.insert_str(&text);
                        }
                    }
                }
                Err(err) => report(app, err),
            }
        }
        UiCommand::OpenBotChat { bot } => match handle.bot_chat(&bot) {
            Ok(session) => {
                // The chat may be a row the store held but this view never loaded, so the snapshot
                // is refreshed before selecting — otherwise there is no tab to move to.
                if app.session_index(&session).is_none() {
                    sync_view(handle, app);
                }
                select(app, &session);
            }
            Err(err) => report(app, err),
        },
        UiCommand::NewBotChat { bot } => match handle.bot_new_chat(&bot) {
            Ok(session) => {
                if app.session_index(&session).is_none() {
                    sync_view(handle, app);
                }
                select(app, &session);
            }
            Err(err) => report(app, err),
        },
        UiCommand::SwitchSession { session } => {
            app.selected_bot = None;
            // A closed tab is a view that was closed, not a conversation that ended, so choosing it
            // from the catalogue loads it again instead of failing. Only when the store has no such
            // session is there nothing to select.
            let live = match app.session_index(&session) {
                Some(_) => true,
                None => match handle.open_session(&session) {
                    Ok(_) => {
                        sync_view(handle, app);
                        true
                    }
                    Err(err) => {
                        report(app, err);
                        false
                    }
                },
            };
            if live {
                select(app, &session);
            }
        }
        UiCommand::RenameSession { session, title } => {
            if let Err(err) = handle.rename_session(&session, title) {
                report(app, err);
            }
        }
        UiCommand::CloseSession { session } => {
            // Queued follow-ups and a pending steer live only in memory; closing drops them
            // silently, so the operator confirms once before they are lost.
            match handle.pending_list(&session) {
                Ok(pending) if !pending.is_empty() => {
                    let waiting = pending.len();
                    app.open_confirm(
                        "Close a conversation",
                        vec![
                            format!("{waiting} message(s) are still waiting and will be lost"),
                            "the transcript stays in the store; only the pending input is dropped"
                                .to_owned(),
                        ],
                        UiCommand::CloseSessionConfirmed { session },
                    );
                }
                _ => close_session_tab(handle, app, session),
            }
        }
        UiCommand::CloseSessionConfirmed { session } => close_session_tab(handle, app, session),
        UiCommand::DiscardSession { session } => discard_starter_session(handle, app, session),
        UiCommand::RunShell { session, command } => {
            // The runtime gates it: same evaluator, same floor, same approval prompt and journal as
            // a model-issued tool call, with the operator's provenance instead of the model's.
            if let Err(err) = handle.run_user_command(&session, command) {
                report(app, err);
            }
        }
        UiCommand::SlashCommand {
            session,
            command,
            args,
        } => open_command(handle, app, &session, &command, &args),
        UiCommand::SetEndpoint { base_url } => {
            // A custom endpoint keeps the key variable and dialect already configured: the operator
            // typed where the server lives, not which variable holds its token.
            let config = handle.config();
            match handle.set_provider(base_url, config.api_key_env, config.provider) {
                Ok(()) => {
                    app.models = suggested_listed_models(&handle.config());
                    app.models_error = None;
                    app.models_loading = true;
                    handle.refresh_models_all();
                }
                Err(err) => report(app, err),
            }
        }
        UiCommand::SetApiKey { env, key } => {
            match vikram_runtime::config::write_secret(&env, &key) {
                Ok(path) => match handle.reload_config() {
                    Ok(()) => {
                        // The endpoint can answer now, so the live list replaces the catalogue's
                        // suggestion without waiting for the next `/model`.
                        app.models_error = None;
                        app.models_loading = true;
                        handle.refresh_models_all();
                        app.push_notice(
                            vikram_runtime::types::NoticeLevel::Info,
                            format!("saved ${env} to {} (0600)", path.display()),
                        );
                        // An exported variable wins over the file by design; saying so here is
                        // the difference between "the key I typed is ignored" and a known cause.
                        if std::env::var(&env).is_ok_and(|value| !value.trim().is_empty()) {
                            app.push_notice(
                                vikram_runtime::types::NoticeLevel::Warn,
                                format!(
                                    "this shell also exports ${env}, which still wins; unset it \
                                     (or restart vikram from a shell that does not set it)"
                                ),
                            );
                        }
                    }
                    Err(error) => report(app, error),
                },
                Err(error) => report(app, error),
            }
        }
        UiCommand::Unallow { index } => match handle.unallow(index) {
            Ok(rule) => app.push_notice(NoticeLevel::Info, format!("forgot {}", rule.describe())),
            Err(err) => report(app, err),
        },
        UiCommand::AllowRule { session, rule } => match handle.allow(&session, rule.trim()) {
            Ok(()) => app.push_notice(NoticeLevel::Info, format!("saved: {}", rule.trim())),
            Err(err) => report(app, err),
        },
        UiCommand::DeleteSkill { name } => match handle.skill_delete(&name) {
            Ok(()) => app.push_notice(
                NoticeLevel::Info,
                format!("deleted skill `{name}` (moved to trash)"),
            ),
            Err(err) => report(app, err),
        },
        UiCommand::CreateSkill { session: _, text } => {
            // parse "name: description"
            let (name, desc) = match text.split_once(':') {
                Some((n, d)) => (n.trim(), d.trim()),
                None => (text.trim(), ""),
            };
            if name.is_empty() {
                app.push_notice(NoticeLevel::Warn, "skill name is required");
                return;
            }
            let description = if desc.is_empty() { name } else { desc };
            match handle.skill_create(name, description, "") {
                Ok(()) => app.push_notice(NoticeLevel::Info, format!("created skill `{name}`")),
                Err(err) => report(app, err),
            }
        }
        UiCommand::ImportSkill { session: _, path } => match handle.skill_import(path.trim()) {
            Ok(()) => app.push_notice(
                NoticeLevel::Info,
                format!("imported skill from `{}`", path.trim()),
            ),
            Err(err) => report(app, err),
        },
        UiCommand::CreateHiveRoster { name } => match handle.hive_roster_create(name.trim()) {
            Ok(()) => app.push_notice(NoticeLevel::Info, format!("created hive `{}`", name.trim())),
            Err(err) => report(app, err),
        },
        UiCommand::Act {
            kind,
            verb,
            value,
            session,
        } => apply_act(handle, app, &session, kind, verb, value),
        UiCommand::Clear { session } => {
            if let Some(view) = app.session_by_id_mut(&session) {
                view.clear_transcript();
            }
        }
        UiCommand::ShowHistory { session } => match handle.history(&session) {
            Ok(messages) => app.open_info("Conversation history", history_lines(&messages)),
            Err(err) => report(app, err),
        },
        UiCommand::ForgetMemory { scope, key } => match handle.memory_delete(&key, &scope) {
            Ok(true) => app.push_notice(NoticeLevel::Info, format!("forgot {scope}/{key}")),
            Ok(false) => {
                app.push_notice(NoticeLevel::Warn, format!("{scope}/{key} was already gone"))
            }
            Err(err) => report(app, err),
        },
        UiCommand::StopTask { id } => {
            // Marking the record Cancelled while its turn keeps running was cosmetic: find the
            // task's session and cancel the turn itself, then close the record. An unknown id
            // gets an honest warning instead of a success notice.
            match handle.tasks().into_iter().find(|task| task.id == id) {
                Some(task) => {
                    if let Err(err) = handle.cancel(&task.session) {
                        report(app, err);
                    }
                    handle.complete_task(&id, vikram_runtime::types::TaskState::Cancelled);
                    app.push_notice(NoticeLevel::Info, format!("stopped task {id}"));
                }
                None => app.push_notice(NoticeLevel::Warn, format!("no task `{id}` is running")),
            }
        }
        UiCommand::AnswerApproval {
            approval,
            allow,
            persist,
        } => {
            if let Err(err) = handle.answer_approval(&approval, allow, persist) {
                report(app, err);
            }
        }
        UiCommand::DismissQuestion { request_id } => handle.dismiss_question(&request_id),
        UiCommand::BotControl { bot, action } => {
            let control = match action {
                BotAction::Pause => BotControl::Pause,
                BotAction::Resume => BotControl::Resume,
                BotAction::Stop => BotControl::Stop,
            };
            if let Err(err) = handle.control_bot(&bot, control) {
                report(app, err);
            }
        }
        // Never reaches here: the event loop intercepts it, because showing or stopping the
        // companion is a process the host owns.
        UiCommand::ToggleCompanion => {}
        // Never reaches here: the event loop intercepts it, because the microphone is a host
        // resource and capture blocks for the length of an utterance.
        UiCommand::VoiceDictate => {}
        // Never reaches here: the event loop owns the voice worker, which lives across turns.
        UiCommand::VoiceToggle => {}
        // Never reaches here: the event loop intercepts it for the same reason — bringing
        // voice mode in line with the companion needs the worker's own state.
        UiCommand::CompanionVoiceSync { .. } => {}
        // Never reaches here: the event loop intercepts it, because clearing a screen needs the
        // terminal handle and this dispatcher only holds the runtime.
        UiCommand::Redraw => {}
        UiCommand::Quit => {
            handle.shutdown();
            app.should_quit = true;
        }
    }
}

/// Close the empty starter session a launch is not landing on. The tab was never drawn; this
/// closes its row so the next launch does not restore it beside the presence conversation.
/// Silent on purpose: the operator has not closed anything.
fn discard_starter_session(handle: &TuiBackend, app: &mut App, session: SessionId) {
    let still_disposable = app
        .sessions
        .iter()
        .find(|view| view.id == session)
        .is_none_or(|view| {
            view.messages.is_empty() && vikram_runtime::titling::is_placeholder(&view.title)
        });
    if !still_disposable {
        return;
    }
    match handle.close_session(&session) {
        Ok(()) => sync_view(handle, app),
        Err(err) => report(app, err),
    }
}

fn close_session_tab(handle: &TuiBackend, app: &mut App, session: SessionId) {
    let was_active = app.session_index(&session) == Some(app.active);
    if let Err(err) = handle.close_session(&session) {
        report(app, err);
        return;
    }
    // The tab is gone, and it stays gone: the transcript is kept in the store and the
    // next launch no longer reopens it. No notice is printed for it — closing a tab is an
    // action the operator just took, not news.
    if app.sessions.is_empty() {
        match handle.create_session(Some("Session".into())) {
            Ok(id) => select(app, &id),
            Err(err) => report(app, err),
        }
    } else if was_active && let Some(first) = app.sessions.first().map(|s| s.id.clone()) {
        select(app, &first);
    }
    sync_view(handle, app);
}

fn select(app: &mut App, id: &SessionId) {
    if let Some(index) = app.session_index(id) {
        app.active = index;
        if let Some(session) = app.sessions.get_mut(index) {
            session.unread = 0;
        }
        // A suggestion popup or drag selection belongs to the session it was built from —
        // carrying it across would let `accept_suggestion` rewrite the new session's draft.
        app.suggestions = None;
        app.selection = None;
        app.focus = vikram_tui::app::Focus::Input;
    }
}

fn report(app: &mut App, err: vikram_runtime::RuntimeError) {
    app.push_notice(vikram_runtime::types::NoticeLevel::Error, err.to_string());
}

/// A stored transcript as text a reader can scroll. Folds are skipped: they are the model's
/// working note, and this view exists precisely to show the conversation they replaced.
fn history_lines(messages: &[vikram_contracts::Message]) -> Vec<String> {
    /// One tool result can be megabytes; the history panel is a conversation view, not a log
    /// tail, so a long body is cut and the cut is stated.
    const MESSAGE_CAP: usize = 2_000;
    use vikram_contracts::Role;
    let mut lines = Vec::new();
    for message in messages {
        if vikram_runtime::compaction::is_compaction_summary(message) {
            continue;
        }
        let body = message.text_body();
        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        let body = if body.chars().count() > MESSAGE_CAP {
            format!(
                "{}…\n(truncated at {MESSAGE_CAP} characters)",
                body.chars().take(MESSAGE_CAP).collect::<String>()
            )
        } else {
            body.to_owned()
        };
        let who = match message.role {
            Role::User => "you",
            Role::Assistant => "vikram",
            Role::Tool => "tool",
            Role::System => "note",
        };
        lines.push(format!("{who}:"));
        for line in wrap_text(&body, 74) {
            lines.push(format!("  {line}"));
        }
        lines.push(String::new());
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push("! the journal holds no readable messages for this conversation".to_owned());
    }
    lines
}

/// Break prose at word boundaries so the history panel does not clip a long line. Existing line
/// breaks are preserved; a word longer than the width is left intact rather than cut.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for paragraph in text.lines() {
        if paragraph.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if line.is_empty() {
                line.push_str(word);
            } else if line.chars().count() + 1 + word.chars().count() <= width {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(std::mem::take(&mut line));
                line.push_str(word);
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

/// The words `/companion` accepts, in the order the notice lists them.
const COMPANION_USAGE: &str = "usage: /companion on|off|docked|cursor|status — no word flips it";

/// What `/companion <arg>` asks for, decided without touching the desktop.
///
/// `Ok(None)` is `status`: the answer is a report, not a change. `current` is the placement in force
/// (or `None` when nothing is running), and only the empty argument reads it — a bare `/companion`
/// is the toggle the sphere's corner has always been.
fn companion_target(
    arg: &str,
    current: Option<CompanionMode>,
) -> Result<Option<CompanionMode>, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Ok(Some(if current.is_some_and(CompanionMode::is_on) {
            CompanionMode::Off
        } else {
            CompanionMode::Docked
        }));
    }
    if arg.eq_ignore_ascii_case("status") {
        return Ok(None);
    }
    // `on` is the word an operator reaches for; `docked` is the placement it means at boot.
    if arg.eq_ignore_ascii_case("on") {
        return Ok(Some(CompanionMode::Docked));
    }
    // Every other word goes through the enum's own parser, so a typo is a refusal, never a mode.
    CompanionMode::parse(arg)
        .map(Some)
        .ok_or_else(|| COMPANION_USAGE.to_owned())
}

/// Turn a typed `/word` into what it means.
///
/// A command with a chooser opens the chooser, one with a read-only answer opens the panel, and one
/// that acts acts. Nothing here writes a list of options into the conversation: a list you cannot
/// choose from is not an answer to a command that asks a question.
fn open_command(handle: &TuiBackend, app: &mut App, session: &SessionId, word: &str, args: &str) {
    let Some(command) = commands::find(word) else {
        // A project or user command file: `/<name> args` is a prompt with a name.
        if let Some(prompt) = handle.expand_custom_command(word, args) {
            app.push_notice(
                NoticeLevel::Info,
                format!("/{word} expanded from a command file"),
            );
            if let Err(err) = handle.submit(session, prompt) {
                report(app, err);
            }
            return;
        }
        // A near miss is the commonest reason a command "does nothing". Name the command the
        // operator almost typed instead of only saying the word was wrong.
        let hint = match commands::nearest(word) {
            Some(near) => format!(" — did you mean `/{}`?", near.name),
            None => " — type `/` and Enter to browse what exists".to_owned(),
        };
        app.push_notice(
            NoticeLevel::Warn,
            format!("`/{word}` is not a command{hint}"),
        );
        return;
    };

    // An inline argument is an instruction that needs no panel: `/permissions plan` sets the
    // permission method, `/model gpt-5.2` switches. The panel exists for when the operator has not
    // decided yet.
    if !args.trim().is_empty() {
        // `/rename <name>` is the rename panel with the answer already typed; before this the
        // argument was dropped and the panel opened on the old title instead.
        if command.name == "rename" {
            let mut editor = vikram_tui::editor::Editor::new();
            editor.insert_str(args.trim());
            // The command was typed against `session` — the one on screen — so the panel must
            // carry that id, not whichever tab happens to be active.
            if app.sessions.iter().any(|view| view.id == *session) {
                app.overlay = Some(Overlay::RenameSession {
                    session: session.clone(),
                    editor,
                });
            }
            return;
        }
        match command.outcome {
            Outcome::Picker(PickerKind::Model) => {
                if let Err(err) = handle.set_model(session, args.trim().to_owned()) {
                    report(app, err);
                }
                return;
            }
            Outcome::Picker(PickerKind::Allow) => {
                let rest = args.trim();
                if let Some(rule) = rest.strip_prefix("add ") {
                    match handle.allow(session, rule.trim()) {
                        Ok(()) => {
                            app.push_notice(NoticeLevel::Info, format!("saved: {}", rule.trim()))
                        }
                        Err(err) => report(app, err),
                    }
                } else {
                    app.push_notice(
                        NoticeLevel::Warn,
                        "usage: /allow add <rule>, or /allow to choose one and forget it"
                            .to_owned(),
                    );
                }
                return;
            }
            Outcome::Picker(PickerKind::Mode) => {
                match PermissionMode::parse(args.trim()) {
                    Some(mode) => {
                        if let Err(err) = handle.set_mode(session, mode) {
                            report(app, err);
                        }
                    }
                    None => app.push_notice(
                        NoticeLevel::Warn,
                        format!("`{}` is not a permission method", args.trim()),
                    ),
                }
                return;
            }
            _ => {}
        }
    }

    if command.name == "layout" {
        let args = args.trim();
        let dir = vikram_runtime::config::vikram_home().join("layouts");
        if args.is_empty() {
            app.push_notice(
                NoticeLevel::Info,
                format!(
                    "layouts: {} — /layout <name>, or /layout save <name> to keep the current screen",
                    vikram_tui::layout::LayoutPrefs::PRESETS.join(", ")
                ),
            );
            return;
        }
        if let Some(name) = args.strip_prefix("save ") {
            let name = name.trim();
            if name.is_empty() {
                app.push_notice(NoticeLevel::Warn, "usage: /layout save <name>".to_owned());
                return;
            }
            let path = dir.join(format!("{name}.json"));
            match serde_json::to_string_pretty(&app.layout)
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    std::fs::create_dir_all(&dir)
                        .map_err(|error| error.to_string())
                        .and_then(|_| {
                            std::fs::write(&path, json).map_err(|error| error.to_string())
                        })
                }) {
                Ok(()) => app.push_notice(
                    NoticeLevel::Info,
                    format!("layout saved to {}", path.display()),
                ),
                Err(error) => {
                    app.push_notice(NoticeLevel::Warn, format!("layout not saved: {error}"))
                }
            }
            return;
        }
        let saved = std::fs::read_to_string(dir.join(format!("{args}.json")))
            .ok()
            .and_then(|json| serde_json::from_str::<vikram_tui::layout::LayoutPrefs>(&json).ok());
        let chosen = saved.or_else(|| vikram_tui::layout::LayoutPrefs::for_preset(args));
        let Some(mut prefs) = chosen else {
            app.push_notice(
                NoticeLevel::Warn,
                format!(
                    "unknown layout `{args}`; choose one of: {}",
                    vikram_tui::layout::LayoutPrefs::PRESETS.join(", ")
                ),
            );
            return;
        };
        prefs.preset = args.to_owned();
        app.layout = prefs.clone();
        if let Ok(mut config) = vikram_runtime::config::Config::load() {
            config.layout.preset = prefs.preset.clone();
            config.layout.panels = prefs.panels.clone();
            config.layout.tabs = prefs.tabs;
            config.layout.status = prefs.status;
            config.layout.shortcuts = prefs.shortcuts;
            config.layout.density = prefs.density.clone();
            let _ = config.save();
        }
        app.push_notice(NoticeLevel::Info, format!("layout: {args}"));
        return;
    }

    if command.name == "theme" {
        let wanted = args.trim();
        if wanted.is_empty() {
            app.push_notice(
                NoticeLevel::Info,
                format!(
                    "themes: {} — use /theme <name>, or edit theme.preset and the per-colour keys in config.json",
                    vikram_tui::theme::Theme::PRESETS.join(", ")
                ),
            );
            return;
        }
        match vikram_tui::theme::Theme::from_preset(wanted, app.ascii) {
            Some(theme) => {
                app.theme = Some(theme);
                match vikram_runtime::config::Config::load() {
                    Ok(mut config) => {
                        config.theme.preset = wanted.to_owned();
                        if let Err(error) = config.save() {
                            app.push_notice(NoticeLevel::Warn, format!("theme not saved: {error}"));
                        }
                    }
                    Err(error) => {
                        app.push_notice(NoticeLevel::Warn, format!("theme not saved: {error}"))
                    }
                }
                app.push_notice(NoticeLevel::Info, format!("theme: {wanted}"));
            }
            None => app.push_notice(
                NoticeLevel::Warn,
                format!(
                    "unknown theme `{wanted}`; choose one of: {}",
                    vikram_tui::theme::Theme::PRESETS.join(", ")
                ),
            ),
        }
        return;
    }

    if command.name == "export" {
        match handle.export_session(session, vikram_store::ExportFormat::Markdown) {
            Ok(text) => {
                let dir = vikram_runtime::config::vikram_home().join("exports");
                let path = dir.join(format!("{}.md", session.as_str()));
                let written =
                    std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, text));
                match written {
                    Ok(()) => app.push_notice(
                        NoticeLevel::Info,
                        format!("session exported to {}", path.display()),
                    ),
                    Err(error) => app.push_notice(
                        NoticeLevel::Error,
                        format!("cannot write {}: {error}", path.display()),
                    ),
                }
            }
            Err(error) => {
                app.push_notice(NoticeLevel::Error, error.to_string());
            }
        }
        return;
    }

    if command.name == "commands" {
        let found = handle.custom_commands();
        if found.is_empty() {
            app.push_notice(
                NoticeLevel::Info,
                "no custom commands; add `.vikram/commands/<name>.md`".to_owned(),
            );
        } else {
            let list = found
                .iter()
                .map(|command| format!("/{} — {}", command.name, command.description))
                .collect::<Vec<_>>()
                .join("\n");
            app.push_notice(NoticeLevel::Info, list);
        }
        return;
    }

    if command.name == "retry" {
        let last = handle
            .snapshot()
            .sessions
            .into_iter()
            .find(|snapshot| snapshot.id == *session)
            .and_then(|snapshot| {
                snapshot
                    .messages
                    .into_iter()
                    .rev()
                    .find(|message| message.role == vikram_contracts::Role::User)
            })
            .map(|message| message.text_body());
        match last {
            Some(text) if !text.trim().is_empty() => {
                if let Err(err) = handle.submit(session, text) {
                    report(app, err);
                }
            }
            _ => app.push_notice(
                NoticeLevel::Warn,
                "there is no earlier user message to retry".to_owned(),
            ),
        }
        return;
    }

    if command.name == "companion" {
        // The live placement, not the saved one: a sphere the desktop closed is already `off` here,
        // so `/companion` cannot restart what is on screen or claim what is not.
        let current = crate::settings::state();
        // `vikram companion --with-tui` draws its sphere on a thread of this process and never
        // enters the slot `state()` reads; `settings::restore` already refuses to double it for the
        // same reason, and that answer is the only one that cannot put two spheres on the desktop.
        let beside_this_command = std::env::args().nth(1).as_deref() == Some("companion");
        match companion_target(args, Some(current)) {
            Err(usage) => app.push_notice(NoticeLevel::Warn, usage),
            Ok(None) => app.push_notice(
                NoticeLevel::Info,
                if beside_this_command {
                    "companion: on screen from `vikram companion` — this interface does not own it"
                        .to_owned()
                } else {
                    match current {
                        CompanionMode::Off => "companion: off — no sphere is on screen".to_owned(),
                        on => format!("companion: {} — the sphere is on screen", on.as_str()),
                    }
                },
            ),
            // Asking for the placement already in force: say so rather than close the window the
            // operator is watching and draw an identical one. The voice stack is still brought
            // in line, so re-affirming a sphere that was restored at launch (or whose sphere
            // was closed on the desktop, leaving a claimed worker behind) ends with ears and
            // speaker matching what is on screen.
            Ok(Some(target)) if target == current => {
                app.push_notice(
                    NoticeLevel::Info,
                    format!("companion: already {}", target.as_str()),
                );
                app.commands
                    .push(UiCommand::CompanionVoiceSync { on: target.is_on() });
            }
            Ok(Some(_)) if beside_this_command => app.push_notice(
                NoticeLevel::Warn,
                "companion: `vikram companion` is already drawing one — this interface would be \
                 a second",
            ),
            Ok(Some(target)) => match handle.local() {
                // One notice either way: the mode it landed in, or `off` with the real reason.
                Some(local) => {
                    let (ok, text) = crate::settings::set_companion(local, target);
                    app.push_notice(
                        if ok {
                            NoticeLevel::Info
                        } else {
                            NoticeLevel::Warn
                        },
                        text,
                    );
                    // One action, whole stack: a sphere that is on screen claims the voice
                    // worker (listening, speaking) in the same breath; a failed start
                    // reports `false`, which claims nothing and releases a worker an
                    // earlier sphere claimed — the rollback for a spawn error.
                    app.commands.push(UiCommand::CompanionVoiceSync {
                        on: ok && target.is_on(),
                    });
                }
                None => app.push_notice(
                    NoticeLevel::Warn,
                    "attached: the companion belongs to the hosting surface",
                ),
            },
        }
        return;
    }

    if command.name == "compact" {
        match handle.compact_now(session) {
            Ok(report) => app.push_notice(
                NoticeLevel::Info,
                format!(
                    "folded {} messages into a summary: {} -> {} tokens, {} kept verbatim",
                    report.folded, report.before_tokens, report.after_tokens, report.kept
                ),
            ),
            Err(err) => app.push_notice(NoticeLevel::Warn, err.to_string()),
        }
        return;
    }

    if command.name == "feedback" {
        match handle.record_feedback(session, args) {
            Ok(text) => app.push_notice(NoticeLevel::Info, text),
            Err(err) => app.push_notice(NoticeLevel::Warn, err.to_string()),
        }
        return;
    }

    match command.outcome {
        Outcome::Picker(kind) => {
            open_panel(handle, app, kind);
            // An argument is a filter the chooser can narrow on: `/sessions work` opens the
            // catalogue already showing `work`. A panel that is a report rather than a
            // collection has nothing to narrow, so the argument is refused out loud
            // instead of dropped.
            let arg = args.trim();
            if !arg.is_empty() {
                if picker_takes_filter(kind) {
                    if let Some(Overlay::Picker(picker)) = app.overlay.as_mut() {
                        picker.query = arg.to_owned();
                    }
                } else {
                    app.push_notice(
                        NoticeLevel::Warn,
                        format!("`/{}` takes no argument — `{arg}` ignored", command.name),
                    );
                }
            }
        }
        Outcome::Action => {
            // These commands do one thing; an argument has nowhere to go, so say it was
            // ignored rather than dropping it.
            let arg = args.trim();
            if !arg.is_empty() {
                app.push_notice(
                    NoticeLevel::Warn,
                    format!("`/{}` takes no argument — `{arg}` ignored", command.name),
                );
            }
            run_action(app, session, command.name);
        }
    }
}

/// Whether `kind`'s panel is a collection the filter line can narrow. The report panels —
/// status, usage, context, doctor, version, keys, approvals — answer one question each, so
/// an argument has nothing to match and the command says it was ignored instead.
fn picker_takes_filter(kind: PickerKind) -> bool {
    !matches!(
        kind,
        PickerKind::Status
            | PickerKind::Usage
            | PickerKind::Context
            | PickerKind::Doctor
            | PickerKind::Version
            | PickerKind::Keys
            | PickerKind::Approvals
    )
}

/// The models the catalogue suggests for the endpoint currently in force. This is what keeps
/// `/model` useful before a key exists: the live list needs the endpoint to answer, the catalogue
/// does not.
fn suggested_models_from(
    entries: &[crate::provider_registry::ProviderEntry],
    config: &Config,
) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            entry.base_url.trim_end_matches('/') == config.base_url.trim_end_matches('/')
                && entry.kind == config.provider
                && !entry.model.trim().is_empty()
        })
        .map(|entry| entry.model.clone())
        .collect()
}

/// The offline stand-in for the aggregated listing: one suggested model per configured
/// provider (its listed default, else the catalogue's for that endpoint), tagged with its
/// provider exactly as a live listing is. The live read replaces these rows when it lands;
/// until then `/models` already answers "what could I run where?" without a network.
fn suggested_listed_models_from(
    entries: &[crate::provider_registry::ProviderEntry],
    config: &Config,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for provider in config.configured_providers() {
        let mut model = provider.model.clone();
        if model.is_empty() {
            let probe = Config {
                provider: provider.provider.clone(),
                base_url: provider.base_url.clone(),
                ..Config::default()
            };
            model = suggested_models_from(entries, &probe)
                .into_iter()
                .next()
                .unwrap_or_default();
        }
        if !model.is_empty() {
            let encoded = vikram_runtime::providers::encode_listed_model(&provider, &model);
            if !out.contains(&encoded) {
                out.push(encoded);
            }
        }
    }
    out
}

fn suggested_listed_models(config: &Config) -> Vec<String> {
    let entries = crate::provider_registry::effective()
        .unwrap_or_else(|_| crate::provider_registry::builtins());
    suggested_listed_models_from(&entries, config)
}

/// Build the chooser for `kind` from what the runtime actually knows.
///
/// Every row carries the value the runtime acts on, so choosing is an instruction. Where the source
/// is empty the picker says why instead of pretending there is nothing to want.
fn open_panel(handle: &TuiBackend, app: &mut App, kind: PickerKind) {
    match kind {
        PickerKind::Model => {
            // Every configured provider's suggestion is read before the network ones: with
            // no key a live list cannot answer, and an empty panel with an error is a dead
            // end. The aggregated live read replaces this list when it lands.
            let config = handle.config();
            if app.models.is_empty() {
                app.models = suggested_listed_models(&config);
            }
            // The listing is a network read: it is asked for here and lands later as
            // `ModelsListed`, which fills the panel that is already open.
            app.models_loading = true;
            app.models_error = None;
            handle.refresh_models_all();
            let picker = app.model_picker();
            app.open_picker(picker);
        }
        PickerKind::Mode => {
            let active = handle.mode();
            let items: Vec<PickerItem> = handle
                .modes()
                .into_iter()
                .map(|mode| {
                    let item = PickerItem::new(mode.label(), mode.as_str(), mode.as_str());
                    if mode == active {
                        item.as_current()
                    } else {
                        item
                    }
                })
                .collect();
            let picker = Picker::new(kind, "Permission method", items);
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("this build permits no permission method")
            } else {
                picker
            });
        }
        PickerKind::Allow => {
            let rules = handle.allow_list();
            let items: Vec<PickerItem> = rules
                .iter()
                .enumerate()
                .map(|(index, rule)| {
                    PickerItem::new(rule.describe(), "enter forgets it", index.to_string())
                })
                .collect();
            let picker = Picker::new(kind, "Saved allow-list", items);
            // The footer prints every chord; a legend note only draws on an empty list anyway.
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("no rules saved yet — ctrl+a adds one")
            } else {
                picker
            });
        }
        PickerKind::Bot => {
            let mut items: Vec<PickerItem> = Vec::new();
            for agent in handle.bot_snapshots() {
                items.push(PickerItem::new(
                    agent.profile.name.clone(),
                    format!("{} · {}", agent.profile.role, agent.state.label()),
                    agent.profile.id.to_string(),
                ));
            }
            // No note: the footer buttons already print every chord, and a legend above the list
            // that repeats them is the clutter this chooser was rebuilt to lose.
            app.open_picker(Picker::new(kind, "Bots", items));
        }
        PickerKind::Mcp => {
            let servers = handle.mcp_servers();
            let items: Vec<PickerItem> = servers
                .iter()
                .map(|(name, visibility, tools)| {
                    PickerItem::new(
                        name.clone(),
                        format!("{visibility} · {tools} tool(s)"),
                        name.clone(),
                    )
                })
                .collect();
            let picker = Picker::new(kind, "MCP servers", items);
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("no MCP server has been configured for this process")
            } else {
                picker
            });
        }
        PickerKind::Session => {
            // Built from the catalogue, not from the open tabs: a session whose tab was closed is
            // still a conversation, and the list that cannot show it is the list that teaches an
            // operator to stop closing tabs.
            let active_id = app.sessions.get(app.active).map(|view| view.id.clone());
            let items: Vec<PickerItem> = handle
                .session_catalogue()
                .into_iter()
                .map(|entry| {
                    let mut detail = format!(
                        "{} · {} message(s)",
                        entry.model.clone().unwrap_or_else(|| "no model".to_owned()),
                        entry.messages
                    );
                    let unread = app
                        .sessions
                        .iter()
                        .find(|view| view.id == entry.id)
                        .map(|view| view.unread)
                        .unwrap_or(0);
                    if unread > 0 {
                        detail.push_str(&format!(" · {unread} unread"));
                    }
                    if !entry.open {
                        detail.push_str(" · closed");
                    }
                    let item = PickerItem::new(entry.title, detail, entry.id.to_string());
                    if active_id.as_ref() == Some(&entry.id) {
                        item.as_current()
                    } else {
                        item
                    }
                })
                .collect();
            app.open_picker(Picker::new(kind, "Sessions", items));
        }
        PickerKind::Task => {
            let items: Vec<PickerItem> = app
                .tasks
                .iter()
                .map(|task| {
                    PickerItem::new(
                        task.name.clone(),
                        format!("{:?}", task.state).to_lowercase(),
                        task.id.clone(),
                    )
                })
                .collect();
            let picker = Picker::new(kind, "Background tasks", items);
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("nothing is running in the background")
            } else {
                picker
            });
        }
        PickerKind::Pending => {
            // The list and the verbs must name the same session: the pane on screen is the
            // display session (a bot's chat included), which is not always the active tab.
            let Some(view) = app.display_session() else {
                app.push_notice(NoticeLevel::Warn, "no session is active");
                return;
            };
            let session_id = view.id.clone();
            match handle.pending_list(&session_id) {
                Ok(items) => {
                    let picker_items: Vec<PickerItem> = items
                        .iter()
                        .map(|m| {
                            let label: String = m.text.chars().take(60).collect();
                            let detail = if m.steer {
                                "steer — injected at the next safe point"
                            } else {
                                "queued — runs after the turn"
                            };
                            PickerItem::new(
                                if m.steer {
                                    format!("» {label}")
                                } else {
                                    label
                                },
                                detail,
                                m.target.clone(),
                            )
                        })
                        .collect();
                    let picker = Picker::new(kind, "Pending messages", picker_items);
                    app.open_picker(if has_no_rows(&picker) {
                        picker.with_note(
                            "nothing waiting — Enter queues while a turn runs, Ctrl+Enter steers",
                        )
                    } else {
                        picker
                    });
                }
                Err(err) => report(app, err),
            }
        }
        PickerKind::Memory => {
            let entries = match handle.memory_list_all() {
                Ok(entries) => entries,
                Err(err) => {
                    app.push_notice(
                        NoticeLevel::Warn,
                        format!("memory could not be read: {err}"),
                    );
                    Vec::new()
                }
            };
            let items: Vec<PickerItem> = entries
                .iter()
                .map(|(scope, key, value)| {
                    PickerItem::new(
                        key.clone(),
                        format!("{scope} · {}", memory_preview(value)),
                        format!("{scope}{MEMORY_SEPARATOR}{key}"),
                    )
                })
                .collect();
            let picker = Picker::new(kind, "Memory", items);
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("nothing has been remembered yet")
            } else {
                picker
            });
        }
        PickerKind::Setting => {
            // The file, not this process's copy: the panel is about what is saved, and a row that
            // mirrored a value the runtime loaded at boot could disagree with the file it just
            // wrote. A malformed file is stated on the note rather than hidden.
            let (config, config_error) = match Config::load() {
                Ok(config) => (config, None),
                Err(err) => (handle.config(), Some(err.to_string())),
            };
            let (voice, voice_error) = match VoiceConfig::load() {
                Ok(voice) => (voice, None),
                Err(err) => (VoiceConfig::default(), Some(err.to_string())),
            };
            let live = crate::settings::Live {
                ascii: app.ascii,
                show_bots: app.show_bots,
                mode: handle.mode(),
            };
            let rows = crate::settings::rows(&config, &voice, &live);
            let items: Vec<PickerItem> = rows
                .iter()
                .map(|row| PickerItem::new(row.label, row.detail.clone(), row.id))
                .collect();
            // The four groups are named on the note. A header row would be counted by the filter
            // and pressed like a setting, which is the phantom row this panel must not have.
            let mut note = crate::settings::note();
            if let Some(err) = config_error {
                note.push_str(&format!(" · config unreadable: {err}"));
            }
            if let Some(err) = voice_error {
                note.push_str(&format!(" · voice unreadable: {err}"));
            }
            app.open_picker(Picker::new(kind, "Settings", items).with_note(note));
        }
        PickerKind::HiveRoster => {
            let rosters = handle.hive_roster_list();
            let mut items = Vec::new();
            for roster in &rosters {
                items.push(PickerItem::new(
                    roster.name.clone(),
                    format!("{} member(s)", roster.members.len()),
                    roster.name.clone(),
                ));
                for member in &roster.members {
                    items.push(PickerItem::new(
                        format!("  {member}"),
                        String::new(),
                        format!("member_{}", member),
                    ));
                }
            }
            // An empty list says so as a note, not as a row. The placeholder row it used to push
            // counted as a selectable item — the counter read `1 of 1` over nothing, and pressing
            // it would have acted on a hive that does not exist.
            let picker = Picker::new(kind, "Hives", items).with_note("no hives yet");
            app.open_picker(picker);
        }
        PickerKind::Skill => {
            let metrics = handle.metrics();
            let skills = handle.skill_list();
            // The counts and the `read on demand` reassurance are a header, not rows. As rows they
            // were counted and selectable: an empty panel reported two skills it did not have, and
            // Enter acted on the pseudo-id `summary`. The note carries them, and says plainly when
            // no directory held a skill.
            let mut items = Vec::new();
            for skill in &skills {
                let status = if skill.enabled { "on" } else { "off" };
                let detail = if skill.description.is_empty() {
                    format!("{} · {}", skill.scope, status)
                } else {
                    format!("{} · {} · {}", skill.description, skill.scope, status)
                };
                items.push(PickerItem::new(
                    skill.name.clone(),
                    detail,
                    skill.name.clone(),
                ));
            }
            let note = if skills.is_empty() {
                format!(
                    "no skill directories found · {} discovered · {} loaded this turn",
                    metrics.skills_discovered, metrics.skills_loaded
                )
            } else {
                format!(
                    "{} discovered · {} loaded this turn · bodies are read on demand, never scanned",
                    metrics.skills_discovered, metrics.skills_loaded
                )
            };
            app.open_picker(Picker::new(kind, "Skills", items).with_note(note));
        }
        PickerKind::File => input::open_file_picker(app),
        PickerKind::Shell => input::open_shell_picker(app),
        PickerKind::Command => input::open_palette(app),
        PickerKind::Provider => {
            let config = handle.config();
            // `/provider` manages providers; it never chooses a model. Configured rows
            // activate on Enter and leave on ctrl+x. Catalogue rows are the ones this
            // build knows by name but the operator has not added yet: Enter adds the
            // provider (only), and `/models` then reads its models beside the rest.
            // A preset is still just the `base_url`/`api_key_env`/`provider` triple a
            // manual edit would set — now stored as a named entry instead of overwriting
            // the one active endpoint and its model.
            let entries = crate::provider_registry::effective()
                .unwrap_or_else(|_| crate::provider_registry::builtins());
            let configured = config.configured_providers();
            let host_of = |base_url: &str| {
                base_url
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .trim_end_matches('/')
                    .to_owned()
            };
            let key_detail = |api_key_env: &str, base_url: &str, action: &str| {
                if api_key_env.trim().is_empty() {
                    format!("no key · {action} · {}", host_of(base_url))
                } else {
                    let key = if vikram_runtime::config::Config::key_present(api_key_env) {
                        "key set"
                    } else {
                        "no key"
                    };
                    format!("${api_key_env} · {key} · {action} · {}", host_of(base_url))
                }
            };
            let mut items: Vec<PickerItem> = configured
                .iter()
                .map(|entry| {
                    let item = PickerItem::new(
                        entry.name.clone(),
                        key_detail(&entry.api_key_env, &entry.base_url, "configured"),
                        encode_configured_provider(entry),
                    )
                    .with_keywords(entry.name.clone());
                    if config.is_active_provider(entry) {
                        item.as_current()
                    } else {
                        item
                    }
                })
                .collect();
            for entry in &entries {
                let as_configured = entry.to_configured();
                if configured.iter().any(|listed| {
                    listed.same_endpoint(&as_configured)
                        || (listed.base_url == as_configured.base_url
                            && listed.name.eq_ignore_ascii_case(&as_configured.name))
                }) {
                    continue;
                }
                items.push(
                    PickerItem::new(
                        entry.name.clone(),
                        key_detail(&entry.api_key_env, &entry.base_url, "add provider"),
                        encode_catalogue_provider(entry),
                    )
                    .with_keywords(entry.name.clone()),
                );
            }
            items.push(PickerItem::new(
                "custom endpoint…",
                format!("keep ${} and type a base URL", config.api_key_env),
                CUSTOM_PROVIDER.to_owned(),
            ));
            // The active endpoint's key is one keystroke away: activating a provider and
            // typing its key used to be two different programs, so `/provider` could
            // never finish the job.
            if !config.api_key_env.trim().is_empty() {
                let state = if vikram_runtime::config::Config::key_present(&config.api_key_env) {
                    "key set"
                } else {
                    "no key"
                };
                items.push(PickerItem::new(
                    "api key…",
                    format!(
                        "${} · {state} · saved to $VIKRAM_HOME/.env",
                        config.api_key_env
                    ),
                    SET_API_KEY.to_owned(),
                ));
            }
            let mut picker = Picker::new(kind, "Provider", items).with_note(
                "enter activates a configured provider or adds a catalogue one; models are \
                 picked with /models — keys go to $VIKRAM_HOME/.env (0600), never config.json",
            );
            // Open on the provider in force, which is the answer to "where am I pointed?"
            // without reading every row.
            if let Some(active) = configured
                .iter()
                .find(|entry| config.is_active_provider(entry))
            {
                picker.select_value(&encode_configured_provider(active));
            }
            app.open_picker(picker);
        }
        PickerKind::Permissions => {
            let rules = handle.allow_list();
            let mut items = vec![
                PickerItem::new(
                    "permission method",
                    handle.mode().as_str().to_owned(),
                    "permission".to_owned(),
                ),
                PickerItem::new(
                    "policy",
                    "deny-first, with a floor no setting can widen".to_owned(),
                    "policy".to_owned(),
                ),
                PickerItem::new(
                    "saved rules",
                    format!("{}", rules.len()),
                    "rules_count".to_owned(),
                ),
            ];
            for rule in &rules {
                items.push(PickerItem::new(
                    format!("  {}", rule.describe()),
                    String::new(),
                    format!("rule_{}", rule.describe()),
                ));
            }
            if rules.is_empty() {
                items.push(PickerItem::new(
                    "  (none kept yet)".to_owned(),
                    String::new(),
                    "none".to_owned(),
                ));
            }
            items.push(PickerItem::new(
                "! enter changes the permission method · ctrl+a saves a rule".to_owned(),
                String::new(),
                "hint".to_owned(),
            ));
            app.open_picker(Picker::new(kind, "Permissions", items));
        }
        PickerKind::Plugins => {
            let states = handle.plugin_states();
            let mut items: Vec<PickerItem> = states
                .iter()
                .map(|(id, name, state)| {
                    PickerItem::new(name.clone(), format!("{state} · {id}"), id.clone())
                })
                .collect();
            if items.is_empty() {
                items.push(PickerItem::new(
                    "no plugins installed".to_owned(),
                    String::new(),
                    "empty".to_owned(),
                ));
            }
            // The footer prints every chord; a legend note only draws on an empty list anyway.
            let picker = Picker::new(kind, "Plugins", items);
            app.open_picker(if has_no_rows(&picker) {
                picker.with_note("no plugins installed")
            } else {
                picker
            });
        }
        PickerKind::Tools => {
            let names = handle.tool_names();
            // The count is a header, not a row: as a row it was selectable, and both dispatch arms
            // had to special-case the pseudo-id `count` so nothing acted on it.
            let count = names.len();
            let mut items = Vec::new();
            for name in names {
                let enabled = handle.tool_is_enabled(&name);
                let desc = handle
                    .tool_spec(&name)
                    .map(|spec| spec.description)
                    .unwrap_or_default();
                let status = if enabled { "on" } else { "off" };
                let detail = if desc.is_empty() {
                    status.to_owned()
                } else {
                    format!("{} · {}", desc, status)
                };
                items.push(PickerItem::new(name.clone(), detail, name.clone()));
            }
            app.open_picker(
                Picker::new(kind, "Tools", items).with_note(format!("{count} tool(s) registered")),
            );
        }
        PickerKind::Background => {
            // The daemon is a separate process with its own rows in the same database, so this
            // panel reads state instead of asking the runtime: what is scheduled, when it runs
            // next, and how the last attempt ended.
            let mut items = Vec::new();
            let mut note = None;
            match vikram_daemon::cli::store() {
                Ok(store) => {
                    let home = vikram_daemon::cli::home();
                    let daemon = match vikram_daemon::daemon::owner(&home) {
                        Ok(Some(owner)) if owner.alive => {
                            format!("running · pid {}", owner.pid)
                        }
                        Ok(Some(owner)) => format!("stale lock · pid {} is gone", owner.pid),
                        Ok(None) => "not running · cron waits for it".to_owned(),
                        Err(err) => format!("unreadable lock: {err}"),
                    };
                    items.push(PickerItem::new("daemon", daemon, "daemon".to_owned()));
                    let enabled = store.state_bool("heartbeat.enabled", true).unwrap_or(true);
                    let interval = store
                        .state_ms("heartbeat.interval_ms")
                        .ok()
                        .flatten()
                        .map(vikram_daemon::time::humanize_ms)
                        .unwrap_or_else(|| "1m".to_owned());
                    items.push(PickerItem::new(
                        "heartbeat",
                        format!(
                            "{} · every {interval} · enter turns it {}",
                            if enabled { "on" } else { "off" },
                            if enabled { "off" } else { "on" }
                        ),
                        "heartbeat".to_owned(),
                    ));
                    let manager = vikram_daemon::jobs::JobManager::new(store.clone());
                    match manager.list() {
                        Ok(jobs) if jobs.is_empty() => {
                            note = Some(
                                "nothing is scheduled · `vikram cron add` puts work here"
                                    .to_owned(),
                            )
                        }
                        Ok(jobs) => {
                            for job in jobs {
                                let zone = vikram_daemon::time::Zone::parse(&job.timezone)
                                    .unwrap_or(vikram_daemon::time::Zone::Local);
                                let next = job
                                    .next_run_ms
                                    .map(|at| vikram_daemon::time::format_ms(zone, at))
                                    .unwrap_or_else(|| "no next run".to_owned());
                                let mut item = PickerItem::new(
                                    job.name.clone(),
                                    format!(
                                        "{} · next {next} · last {}",
                                        job.schedule, job.last_status
                                    ),
                                    job.id.clone(),
                                );
                                if job.enabled {
                                    item = item.as_current();
                                }
                                items.push(item);
                            }
                        }
                        Err(err) => note = Some(format!("jobs could not be read: {err}")),
                    }
                }
                Err(err) => note = Some(err),
            }
            let picker = Picker::new(kind, "Background", items);
            // The note is the reason the list is short, so it is drawn beside real rows too. It
            // used to be pushed as an item when rows existed, which made an advisory selectable and
            // counted it — the panel read `1 of 3` over two things that could actually be pressed.
            app.open_picker(match note {
                Some(note) => picker.with_note(note),
                None => picker,
            });
        }
        PickerKind::Status => {
            let metrics = handle.metrics();
            let approvals = handle.approvals();
            let mut items = vec![
                PickerItem::new(
                    "runtime",
                    handle.status().label().to_owned(),
                    "runtime".to_owned(),
                ),
                PickerItem::new(
                    "permission method",
                    handle.mode().as_str().to_owned(),
                    "permission".to_owned(),
                ),
                PickerItem::new(
                    "model",
                    metrics
                        .model
                        .clone()
                        .unwrap_or_else(|| "none set".to_owned()),
                    "model".to_owned(),
                ),
                PickerItem::new(
                    "sessions",
                    format!("{}", handle.session_count()),
                    "sessions".to_owned(),
                ),
                PickerItem::new(
                    "bots",
                    format!("{}", handle.bot_snapshots().len()),
                    "bots".to_owned(),
                ),
                PickerItem::new(
                    "background tasks",
                    format!("{}", metrics.background_tasks),
                    "tasks".to_owned(),
                ),
                PickerItem::new(
                    "mcp",
                    format!("{}/{}", metrics.mcp_connected, metrics.mcp_configured),
                    "mcp".to_owned(),
                ),
                PickerItem::new(
                    "plugins",
                    format!("{}/{}", metrics.plugins_loaded, metrics.plugins_installed),
                    "plugins".to_owned(),
                ),
            ];
            if approvals.is_empty() {
                items.push(PickerItem::new(
                    "approvals",
                    "nothing waiting".to_owned(),
                    "approvals".to_owned(),
                ));
            } else {
                items.push(PickerItem::new(
                    "approvals",
                    format!("{} waiting", approvals.len()),
                    "approvals".to_owned(),
                ));
            }
            app.open_picker(Picker::new(kind, "Status", items));
        }
        PickerKind::Usage => {
            let metrics = handle.metrics();
            let mut items = Vec::new();
            if let Some(view) = app.display_session() {
                items.push(PickerItem::new(
                    "input",
                    format!(
                        "{} reported · {} estimated",
                        view.tokens
                            .reported_in
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "—".to_owned()),
                        view.tokens.estimated_in
                    ),
                    "input".to_owned(),
                ));
                items.push(PickerItem::new(
                    "output",
                    format!(
                        "{} reported · {} estimated",
                        view.tokens
                            .reported_out
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "—".to_owned()),
                        view.tokens.estimated_out
                    ),
                    "output".to_owned(),
                ));
                items.push(PickerItem::new(
                    "provider calls",
                    format!("{}", view.tokens.calls),
                    "calls".to_owned(),
                ));
            }
            if let Some(rate) = metrics.tokens_per_sec {
                items.push(PickerItem::new(
                    "rate",
                    format!("{rate:.1} tok/s"),
                    "rate".to_owned(),
                ));
            }
            // Neither sentence is a metric: as rows they were counted and selectable, and Enter
            // acted on the pseudo-ids `error` and `hint`. The note carries the one that applies.
            let note = if app.display_session().is_some() {
                "reported numbers come from the provider; estimates never bill"
            } else {
                "no session is selected"
            };
            app.open_picker(Picker::new(kind, "Usage", items).with_note(note));
        }
        PickerKind::Context => {
            let metrics = handle.metrics();
            let mut note: Option<String> = None;
            let mut items = vec![PickerItem::new(
                "used",
                format!(
                    "{} tokens{}",
                    metrics.context_used,
                    if metrics.context_measured {
                        " (measured; newest tail estimated)"
                    } else {
                        " (estimated, self-calibrated)"
                    }
                ),
                "used".to_owned(),
            )];
            match metrics.context_window {
                Some(window) if window > 0 => {
                    items.push(PickerItem::new(
                        "window",
                        format!(
                            "{window} tokens{}",
                            if metrics.context_limit_assumed {
                                " (assumed: nothing advertised one)"
                            } else {
                                ""
                            }
                        ),
                        "window".to_owned(),
                    ));
                    items.push(PickerItem::new(
                        "usable",
                        format!(
                            "{} tokens (after reply reserve, tool schemas, safety margin)",
                            metrics.context_usable
                        ),
                        "usable".to_owned(),
                    ));
                    items.push(PickerItem::new(
                        "left",
                        format!(
                            "{} tokens",
                            metrics.context_usable.saturating_sub(metrics.context_used)
                        ),
                        "left".to_owned(),
                    ));
                    if let Some(ratio) = metrics.context_ratio() {
                        items.push(PickerItem::new(
                            "usage",
                            format!("{:.1}% of the window", ratio * 100.0),
                            "ratio".to_owned(),
                        ));
                    }
                    items.push(PickerItem::new(
                        "folds",
                        format!(
                            "{} (older turns summarised; originals stay in the journal)",
                            metrics.context_compactions
                        ),
                        "folds".to_owned(),
                    ));
                }
                _ => items.push(PickerItem::new(
                    "window",
                    "not known for this model".to_owned(),
                    "window".to_owned(),
                )),
            }
            // What the last request actually carried, part by part, when one has gone out.
            if let Some((_, meter)) = app
                .context_detail
                .as_ref()
                .filter(|(id, _)| app.active_session().is_some_and(|s| s.id == *id))
            {
                for part in &meter.parts {
                    items.push(PickerItem::new(
                        format!("  {}", part.label),
                        format!("{} tokens", part.tokens),
                        "part".to_owned(),
                    ));
                }
                items.push(PickerItem::new(
                    "reply reserve",
                    format!("{} tokens", meter.output_reserve),
                    "reserve".to_owned(),
                ));
            } else {
                // The sentence is not a measurement: as a row it was counted beside the real
                // numbers and Enter acted on the pseudo-id `hint`. It belongs in the note.
                note = Some(
                    "no request has gone out yet: these are totals, not one prompt".to_owned(),
                );
            }
            app.open_picker(match note {
                Some(note) => Picker::new(kind, "Context", items).with_note(note),
                None => Picker::new(kind, "Context", items),
            });
        }
        PickerKind::Doctor => {
            let checks = crate::doctor::checks(&handle.config());
            let items: Vec<PickerItem> = checks
                .iter()
                .map(|check| {
                    PickerItem::new(
                        check.text.clone(),
                        check.level.label().to_owned(),
                        format!("check_{}", check.text),
                    )
                })
                .collect();
            let problems = checks
                .iter()
                .filter(|check| check.level.is_failure())
                .count();
            // The verdict is a line above the list, not a row in it. As a row it was counted by the
            // counter and took the cursor, so the panel read as if the summary were a check you
            // could select. The checks are the rows; the verdict is the note.
            let summary = if problems == 0 {
                "! no blocking problems".to_owned()
            } else {
                format!("! {problems} blocking problem(s)")
            };
            app.open_picker(Picker::new(kind, "Doctor", items).with_note(summary));
        }
        PickerKind::Version => {
            let items = vec![
                PickerItem::new(
                    format!("vikram {}", env!("CARGO_PKG_VERSION")),
                    String::new(),
                    "version".to_owned(),
                ),
                PickerItem::new(
                    format!("workspace: {}", handle.workspace_root().display()),
                    String::new(),
                    "workspace".to_owned(),
                ),
            ];
            app.open_picker(Picker::new(kind, "Version", items));
        }
        PickerKind::Approvals => {
            let approvals = handle.approvals();
            let mut items = Vec::new();
            for approval in &approvals {
                items.push(PickerItem::new(
                    approval.verb.clone(),
                    approval.resource.clone(),
                    format!("{:?}", approval.approval),
                ));
            }
            // An empty panel says so as a note, not as a row. The placeholder it used to push read
            // `1 of 1` over nothing and answered `open` against an approval that does not exist.
            app.open_picker(Picker::new(kind, "Approvals", items).with_note("nothing waiting"));
        }
        PickerKind::Keys => {
            let items = vec![
                PickerItem::new("Enter", "send the message", "enter".to_owned()),
                PickerItem::new("Shift+Enter", "insert a newline", "shift_enter".to_owned()),
                PickerItem::new("Ctrl+N", "new session", "ctrl_n".to_owned()),
                PickerItem::new("Ctrl+Tab", "next session", "ctrl_tab".to_owned()),
                PickerItem::new("Ctrl+B", "toggle the BOTS panel", "ctrl_b".to_owned()),
                PickerItem::new("Ctrl+G", "dictate into the prompt", "ctrl_g".to_owned()),
                PickerItem::new("Ctrl+O", "approvals", "ctrl_o".to_owned()),
                PickerItem::new(
                    "Ctrl+R",
                    "reverse search input history",
                    "ctrl_r".to_owned(),
                ),
                // `r` only answers while the BOTS pane has focus — anywhere else it types into
                // the draft — so the row names the pane instead of implying a global chord.
                PickerItem::new(
                    "r",
                    "resume the selected bot (BOTS pane focused)",
                    "r".to_owned(),
                ),
                PickerItem::new("F2", "background tasks", "f2".to_owned()),
                PickerItem::new("F3", "MCP servers", "f3".to_owned()),
                PickerItem::new("F4", "plugins", "f4".to_owned()),
                PickerItem::new("F5", "sub-bots", "f5".to_owned()),
                PickerItem::new("F6", "context usage", "f6".to_owned()),
                PickerItem::new("F7", "model and throughput", "f7".to_owned()),
                PickerItem::new("F8", "skills browser", "f8".to_owned()),
                PickerItem::new(
                    "PgUp / PgDn",
                    "scroll the transcript",
                    "pgup_pgdn".to_owned(),
                ),
                PickerItem::new("Esc", "cancel the running turn", "esc".to_owned()),
                PickerItem::new("F1 / ?", "this help", "f1_help".to_owned()),
            ];
            app.open_picker(Picker::new(kind, "Key bindings", items));
        }
    }
}

/// Separates scope from key inside a memory row's value, so one picker row carries both without
/// hoping neither ever contains a space.
const MEMORY_SEPARATOR: char = '\u{1f}';

/// Separates the three config values a provider row writes, so one row carries the endpoint, the
/// variable that holds its key, and the dialect it speaks.
const PROVIDER_SEPARATOR: char = '\u{1e}';

/// The row that opens a prompt instead of naming a preset.
const CUSTOM_PROVIDER: &str = "custom";

/// The row that opens the key prompt for the endpoint currently in force.
const SET_API_KEY: &str = "api-key";

/// Ask for the secret of `env`. The hint says where it goes, because a key typed into a terminal
/// with no visible destination is a key operators reasonably refuse to type.
fn ask_for_api_key(app: &mut App, env: &str) {
    let state = if vikram_runtime::config::Config::key_present(env) {
        "already set; type a new one to replace it"
    } else {
        "not set"
    };
    app.open_prompt(
        "API key",
        format!("${env} ({state}) — saved to $VIKRAM_HOME/.env, never to config.json"),
        vikram_tui::app::PromptAction::SetApiKey {
            env: env.to_owned(),
        },
    );
}

/// The row value for a configured provider: what kind of row it is (`configured`), then
/// name, kind, base URL and key variable, separated by [`PROVIDER_SEPARATOR`]. No name,
/// URL or variable contains that character, so splitting is exact rather than hopeful.
/// Enter on it activates; ctrl+x removes it by name.
fn encode_configured_provider(entry: &vikram_runtime::config::ConfiguredProvider) -> String {
    [
        "configured",
        entry.name.as_str(),
        entry.provider.as_str(),
        entry.base_url.as_str(),
        entry.api_key_env.as_str(),
    ]
    .join(&PROVIDER_SEPARATOR.to_string())
}

/// The row value for a catalogue provider the operator has not added yet (`add`), then its
/// id, name, kind, base URL, key variable and suggested model. Enter adds it as a
/// configured provider — and nothing more: activating it is the next Enter, and choosing
/// a model is `/models`.
fn encode_catalogue_provider(entry: &crate::provider_registry::ProviderEntry) -> String {
    [
        "add",
        entry.id.as_str(),
        entry.name.as_str(),
        entry.kind.as_str(),
        entry.base_url.as_str(),
        entry.api_key_env.as_str(),
        entry.model.as_str(),
    ]
    .join(&PROVIDER_SEPARATOR.to_string())
}

fn has_no_rows(picker: &Picker) -> bool {
    picker.items.is_empty()
}

/// What a remembered value actually says.
///
/// The store keeps a JSON envelope (`kind`, `key`, `value`, `evidence`, `confidence`, `source`), so
/// a raw prefix of it showed the envelope instead of the memory: the row read
/// `{"kind":"preference","key":"communicatio` and never reached `prefers concise answers`. The
/// remembered text is the point, so the envelope is unwrapped when there is one and the raw string
/// is used when there is not. Whitespace is flattened because a row is one line, and a value that
/// does not fit ends in an ellipsis instead of being cut mid-word with no sign that anything is gone.
fn memory_preview(value: &str) -> String {
    const FIELDS: [&str; 5] = ["value", "content", "text", "summary", "note"];
    let text = serde_json::from_str::<serde_json::Value>(value)
        .ok()
        .and_then(|json| {
            FIELDS.iter().find_map(|field| {
                json.get(field)
                    .and_then(|held| held.as_str())
                    .filter(|held| !held.trim().is_empty())
                    .map(str::to_owned)
            })
        })
        .unwrap_or_else(|| value.to_owned());
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = flat.chars().take(60).collect();
    if flat.chars().count() > 60 {
        preview.push('…');
    }
    preview
}

/// The action half: what happens once a row is chosen. Every branch reaches the runtime method that
/// owns the decision; none of them patches a label and hopes the runtime agrees later.
fn apply_act(
    handle: &TuiBackend,
    app: &mut App,
    session: &SessionId,
    kind: PickerKind,
    verb: Verb,
    value: String,
) {
    match (kind, verb) {
        (PickerKind::Model, Verb::Prompt) => app.open_prompt(
            "Model",
            "name the model this session should run on, then press Enter",
            vikram_tui::app::PromptAction::SetModel,
        ),
        (PickerKind::Allow, Verb::Prompt) => app.open_prompt(
            "Save a rule",
            "a rule this runtime may act on without asking, then press Enter",
            vikram_tui::app::PromptAction::AddAllowRule,
        ),
        (PickerKind::Session, Verb::Rename) => {
            // Rename acts on the conversation the row names, not on whichever is active: switching
            // first is what makes the panel's row mean what it says.
            let title = app
                .sessions
                .iter()
                .find(|view| view.id.to_string() == value)
                .map(|view| view.title.clone())
                .unwrap_or_default();
            app.commands.push(UiCommand::SwitchSession {
                session: SessionId::new(value.clone()),
            });
            let mut editor = vikram_tui::editor::Editor::new();
            editor.insert_str(&title);
            app.overlay = Some(Overlay::RenameSession {
                session: SessionId::new(value),
                editor,
            });
        }
        (PickerKind::Session, Verb::Close) => {
            let title = app
                .sessions
                .iter()
                .find(|view| view.id.to_string() == value)
                .map(|view| view.title.clone())
                .unwrap_or_else(|| value.clone());
            app.open_confirm(
                "Close a conversation",
                vec![
                    title,
                    "! the transcript stays in the store; only this view is closed".to_owned(),
                ],
                UiCommand::CloseSession {
                    session: SessionId::new(value),
                },
            );
        }
        (PickerKind::Memory, Verb::Prompt) => app.open_prompt(
            "Remember something",
            "key: value — e.g. `editor: I prefer vim`",
            vikram_tui::app::PromptAction::SaveMemory,
        ),
        (PickerKind::Memory, Verb::Remove) => {
            if let Some((scope, key)) = value.split_once(MEMORY_SEPARATOR) {
                app.open_confirm(
                    "Forget a key",
                    vec![
                        format!("{scope}/{key}"),
                        "! what the model remembered under this key is deleted".to_owned(),
                    ],
                    UiCommand::ForgetMemory {
                        scope: scope.to_owned(),
                        key: key.to_owned(),
                    },
                );
            }
        }
        (PickerKind::Model, Verb::Choose) => {
            if value.trim().is_empty() {
                app.push_notice(
                    NoticeLevel::Warn,
                    "that row is a provider whose models could not be read; pick a model, \
                     or type a name with ctrl+t"
                        .to_owned(),
                );
            } else if let Some(listed) = vikram_runtime::providers::decode_listed_model(&value) {
                if listed.error.is_some() {
                    app.push_notice(
                        NoticeLevel::Warn,
                        format!(
                            "{}: its models could not be read — {}",
                            listed.provider_name,
                            listed.error.as_deref().unwrap_or("no listing")
                        ),
                    );
                } else if let Err(err) = handle.set_model_with_provider(
                    session,
                    vikram_runtime::config::ConfiguredProvider {
                        name: listed.provider_name,
                        provider: listed.provider,
                        base_url: listed.base_url,
                        api_key_env: listed.api_key_env,
                        model: listed.model.clone(),
                        context_window: None,
                    },
                    listed.model,
                ) {
                    report(app, err);
                }
            } else if let Err(err) = handle.set_model(session, value) {
                report(app, err);
            }
        }
        (PickerKind::Mode, Verb::Choose) => match PermissionMode::parse(&value) {
            Some(mode) => {
                if let Err(err) = handle.set_mode(session, mode) {
                    report(app, err);
                }
            }
            None => app.push_notice(
                NoticeLevel::Warn,
                format!("`{value}` is not a permission method"),
            ),
        },
        (PickerKind::Allow, Verb::Remove) => {
            let index: usize = match value.trim().parse() {
                Ok(index) => index,
                Err(_) => {
                    app.push_notice(NoticeLevel::Error, "that row is not a rule");
                    return;
                }
            };
            let description = handle
                .allow_list()
                .get(index)
                .map(|rule| rule.describe())
                .unwrap_or_else(|| format!("rule {index}"));
            app.open_confirm(
                "Forget a rule",
                vec![
                    description,
                    "! a permission the operator saved once will have to be asked again".to_owned(),
                ],
                UiCommand::Unallow { index },
            );
        }
        (PickerKind::Bot, Verb::New) => app.overlay = Some(Overlay::AddBot { selected: 0 }),
        (PickerKind::Bot, Verb::Prompt) => app.open_prompt(
            "New bot",
            "name: role: description — e.g. `reviewer: code review: reads diffs and reports`",
            vikram_tui::app::PromptAction::CreateBot,
        ),
        (PickerKind::Bot, Verb::Rename) => app.open_prompt(
            "Rename bot",
            "the new name, then press Enter",
            vikram_tui::app::PromptAction::RenameBot {
                bot: BotId::new(value),
            },
        ),
        (PickerKind::Bot, Verb::Remove) => {
            let name = app
                .bots
                .iter()
                .find(|b| b.profile.id.to_string() == value)
                .map(|b| b.profile.name.clone())
                .unwrap_or_else(|| value.clone());
            app.open_confirm(
                "Delete a bot",
                vec![
                    name,
                    "! the profile is removed from the store and cannot be undone".to_owned(),
                ],
                UiCommand::DeleteBot {
                    bot: BotId::new(value),
                },
            );
        }
        (PickerKind::Bot, Verb::Toggle) => {
            let action = app
                .bots
                .iter()
                .find(|b| b.profile.id.to_string() == value)
                .map(|b| {
                    if matches!(b.state, vikram_runtime::types::BotState::Paused) {
                        BotAction::Resume
                    } else {
                        BotAction::Pause
                    }
                });
            match action {
                Some(action) => app.commands.push(UiCommand::BotControl {
                    bot: BotId::new(value),
                    action,
                }),
                None => app.push_notice(NoticeLevel::Warn, "that bot is not running"),
            }
        }
        (PickerKind::Bot, Verb::Choose) => {
            // Same door the mouse row uses: open (or create) the chat the bot owns. Setting
            // `selected_bot` alone only worked for a bot that had already chatted — for one that
            // had not, the pane silently kept showing the active session while the notice claimed
            // otherwise.
            app.commands.push(UiCommand::OpenBotChat {
                bot: BotId::new(value),
            });
        }
        (PickerKind::Pending, Verb::Prompt) => app.open_prompt(
            "Edit pending message",
            "rewrite the message, then press Enter",
            vikram_tui::app::PromptAction::EditPending {
                session: session.clone(),
                target: value,
            },
        ),
        (PickerKind::Pending, Verb::Remove) => {
            if let Err(err) = handle.pending_remove(session, &value) {
                report(app, err);
            }
        }
        (PickerKind::Pending, Verb::Toggle) => {
            if let Err(err) = handle.pending_flip(session, &value) {
                report(app, err);
            }
        }
        (PickerKind::Pending, Verb::MoveUp) => {
            if let Err(err) = handle.pending_move(session, &value, -1) {
                report(app, err);
            }
        }
        (PickerKind::Pending, Verb::MoveDown) => {
            if let Err(err) = handle.pending_move(session, &value, 1) {
                report(app, err);
            }
        }
        (PickerKind::Mcp, _) => match handle.toggle_mcp_visibility(&value) {
            Ok(state) => app.push_notice(NoticeLevel::Info, format!("{value}: {state}")),
            Err(err) => report(app, err),
        },
        (PickerKind::Session, Verb::Choose) => {
            app.commands.push(UiCommand::SwitchSession {
                session: SessionId::new(value),
            });
        }
        (PickerKind::Session, Verb::New) => {
            app.commands.push(UiCommand::NewSession);
        }
        (PickerKind::Provider, Verb::Prompt) => {
            app.open_prompt(
                "Endpoint",
                "a base URL for an OpenAI-compatible endpoint",
                vikram_tui::app::PromptAction::SetEndpoint,
            );
        }
        (PickerKind::Provider, Verb::Remove) => {
            let mut parts = value.split(PROVIDER_SEPARATOR);
            match (parts.next(), parts.next()) {
                (Some("configured"), Some(name)) => match handle.remove_provider(name) {
                    Ok(()) => {
                        app.push_notice(NoticeLevel::Info, format!("removed provider `{name}`"));
                        open_panel(handle, app, PickerKind::Provider);
                    }
                    Err(err) => report(app, err),
                },
                _ => app.push_notice(
                    NoticeLevel::Warn,
                    "only a configured provider can be removed — catalogue rows are \
                     removed by never adding them"
                        .to_owned(),
                ),
            }
        }
        (PickerKind::Provider, Verb::Choose) => {
            if value == CUSTOM_PROVIDER {
                app.open_prompt(
                    "Endpoint",
                    "a base URL for an OpenAI-compatible endpoint",
                    vikram_tui::app::PromptAction::SetEndpoint,
                );
                return;
            }
            if value == SET_API_KEY {
                let env = handle.config().api_key_env;
                if env.trim().is_empty() {
                    app.push_notice(
                        vikram_runtime::types::NoticeLevel::Warn,
                        "this endpoint names no key variable; choose a provider that needs one"
                            .to_owned(),
                    );
                } else {
                    ask_for_api_key(app, &env);
                }
                return;
            }
            let mut parts = value.split(PROVIDER_SEPARATOR);
            match parts.next() {
                Some("configured") => {
                    let (Some(name), Some(kind), Some(base_url), Some(api_key_env)) =
                        (parts.next(), parts.next(), parts.next(), parts.next())
                    else {
                        return;
                    };
                    // Activate only: the endpoint and its credential context switch, the
                    // model in force does not. `/models` is where a model is chosen, and
                    // the aggregated list on screen stays valid across an activation —
                    // every configured provider's models were already in it.
                    match handle.set_provider(
                        base_url.to_owned(),
                        api_key_env.to_owned(),
                        kind.to_owned(),
                    ) {
                        Ok(()) => {
                            app.push_notice(
                                NoticeLevel::Info,
                                format!(
                                    "provider `{name}` active — its model is picked with /models"
                                ),
                            );
                            // A provider with no key is half-activated: ask for the key
                            // now, and read the aggregated list once it is written.
                            if !api_key_env.trim().is_empty()
                                && !vikram_runtime::config::Config::key_present(api_key_env)
                            {
                                app.models_loading = false;
                                ask_for_api_key(app, api_key_env);
                            } else {
                                app.models_loading = true;
                                handle.refresh_models_all();
                            }
                        }
                        Err(err) => report(app, err),
                    }
                }
                Some("add") => {
                    let (
                        Some(_id),
                        Some(name),
                        Some(kind),
                        Some(base_url),
                        Some(api_key_env),
                        Some(model),
                    ) = (
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                        parts.next(),
                    )
                    else {
                        return;
                    };
                    let provider = vikram_runtime::config::ConfiguredProvider {
                        name: name.to_owned(),
                        provider: kind.to_owned(),
                        base_url: base_url.to_owned(),
                        api_key_env: api_key_env.to_owned(),
                        model: model.to_owned(),
                        context_window: None,
                    };
                    match handle.add_provider(provider) {
                        Ok(()) => {
                            app.push_notice(
                                NoticeLevel::Info,
                                format!(
                                    "added provider `{name}` — /models now reads its models; \
                                     enter on its row activates it"
                                ),
                            );
                            open_panel(handle, app, PickerKind::Provider);
                        }
                        Err(err) => report(app, err),
                    }
                }
                _ => {
                    // A hint row is not a choice.
                }
            }
        }
        (PickerKind::Permissions, Verb::Choose) => match value.as_str() {
            // Only the mode row is a choice; the policy/count/hint rows are labels, and Enter
            // on them must not switch panels.
            "permission" => open_panel(handle, app, PickerKind::Mode),
            "policy" => app.open_info(
                "Permissions policy",
                vec![
                    "deny-first: every tool call is checked against the policy before it runs"
                        .to_owned(),
                    "the mandatory floor cannot be widened by any setting or permission method"
                        .to_owned(),
                    format!("permission method: {}", handle.mode().as_str()),
                ],
            ),
            _ => {}
        },
        (PickerKind::Permissions, Verb::Prompt) => app.open_prompt(
            "Save a rule",
            "a rule this runtime may act on without asking, then press Enter",
            vikram_tui::app::PromptAction::AddAllowRule,
        ),
        (PickerKind::Plugins, Verb::Choose) => {
            if value == "empty" {
                return;
            }
            match handle
                .plugin_states()
                .into_iter()
                .find(|(id, _, _)| id == &value)
            {
                Some((id, name, state)) => {
                    app.open_info(
                        format!("Plugin · {name}"),
                        vec![
                            format!("id: {id}"),
                            format!("state: {state}"),
                            "! a plugin declares what it needs; the policy still decides every call"
                                .to_owned(),
                        ],
                    );
                }
                None => app.push_notice(NoticeLevel::Warn, format!("plugin `{value}` not found")),
            }
        }
        (PickerKind::Plugins, Verb::Toggle) => {
            let state = handle
                .plugin_states()
                .into_iter()
                .find(|(id, _, _)| id == &value)
                .map(|(_, _, s)| s);
            let enabled = !matches!(state.as_deref(), Some("disabled"));
            match handle.plugin_set_enabled(&value, !enabled) {
                Ok(()) => app.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "plugin `{value}` {}",
                        if enabled { "disabled" } else { "enabled" }
                    ),
                ),
                Err(err) => report(app, err),
            }
        }
        (PickerKind::Plugins, Verb::Prompt) => app.open_prompt(
            "Install plugin",
            "path to a plugin directory",
            vikram_tui::app::PromptAction::InstallPlugin,
        ),
        (PickerKind::Plugins, Verb::Remove) => {
            app.open_confirm(
                "Uninstall a plugin",
                vec![
                    value.clone(),
                    "! the plugin is removed from the registry".to_owned(),
                ],
                UiCommand::UninstallPlugin { id: value },
            );
        }
        (PickerKind::Tools, Verb::Choose) => {
            if let Some(spec) = handle.tool_spec(&value) {
                let mut lines = Vec::new();
                if !spec.description.is_empty() {
                    lines.push(spec.description.clone());
                }
                let schema = serde_json::to_string_pretty(&spec.schema).unwrap_or_default();
                if !schema.is_empty() && schema != "null" {
                    lines.push(String::new());
                    lines.push(schema);
                }
                app.open_info(format!("Tool · {}", spec.name), lines);
            } else {
                app.push_notice(NoticeLevel::Warn, format!("tool `{value}` not found"));
            }
        }
        (PickerKind::Tools, Verb::Toggle) => {
            let enabled = handle.tool_is_enabled(&value);
            if enabled {
                handle.tool_disable(&value);
                app.push_notice(NoticeLevel::Info, format!("tool `{value}` disabled"));
            } else {
                handle.tool_enable(&value);
                app.push_notice(NoticeLevel::Info, format!("tool `{value}` enabled"));
            }
        }
        (PickerKind::Background, Verb::Toggle) => {
            // The footnote row an error leaves behind is a label, not a job.
            if value == "note" {
                return;
            }
            // One panel, two kinds of row: the heartbeat row flips the beat, a job row flips that
            // job. Both write to the store the daemon reads, so the change takes effect on its
            // next tick without restarting anything.
            let outcome = (|| -> Result<String, String> {
                let store = vikram_daemon::cli::store()?;
                if value == "heartbeat" {
                    let on = store
                        .state_bool("heartbeat.enabled", true)
                        .map_err(|err| err.to_string())?;
                    return vikram_daemon::cli::heartbeat_set_enabled(!on);
                }
                if value == "daemon" {
                    return Err(
                        "the daemon row only reports; `vikram daemon start` runs it".to_owned()
                    );
                }
                let job = store
                    .get_job(&value)
                    .map_err(|err| err.to_string())?
                    .ok_or_else(|| format!("{value} is no longer scheduled"))?;
                if job.enabled {
                    vikram_daemon::cli::cron_pause(&job.id)
                } else {
                    vikram_daemon::cli::cron_resume(&job.id)
                }
            })();
            match outcome {
                Ok(text) => app.push_notice(NoticeLevel::Info, text),
                Err(err) => app.push_notice(NoticeLevel::Warn, err),
            }
            open_panel(handle, app, PickerKind::Background);
        }
        // These five are panels you read. They declare no verbs, so nothing can land here; the
        // arms are gone on purpose so that if a verb is ever added the catch-all says so loudly
        // instead of the click dying in silence.
        (PickerKind::HiveRoster, Verb::New) => {
            // The prompt and everything behind it already existed; nothing opened it. This is the
            // front door that was missing.
            app.open_prompt(
                "New hive",
                "a name for the group, then Enter",
                vikram_tui::app::PromptAction::CreateHiveRoster,
            );
        }
        (PickerKind::HiveRoster, Verb::Choose) => match handle.hive_roster_get(value.clone()) {
            Some(roster) => {
                let name = roster.name.clone();
                // A roster has no conversation of its own; what it has is its members and the task
                // it was last handed. Showing exactly that is the honest answer to `open` —
                // nothing is invented to fill the panel.
                let mut lines = vec![format!("{} member(s)", roster.members.len())];
                for member in &roster.members {
                    lines.push(format!("  {member}"));
                }
                if let Some(task) = roster
                    .task
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    lines.push(format!("task: {task}"));
                }
                app.open_info(format!("Hive · {name}"), lines);
                app.push_notice(NoticeLevel::Info, format!("hive `{name}`"));
            }
            None => app.push_notice(
                NoticeLevel::Warn,
                "pick a hive row first — the `new hive` band makes one".to_owned(),
            ),
        },
        (PickerKind::HiveRoster, Verb::Remove) => {
            // Member rows carry `member_<bot id>`, so the roster to edit is the one holding that
            // bot. A row that is not a member says so instead of failing quietly.
            let bot = value.strip_prefix("member_").map(str::to_owned);
            let roster = bot.as_deref().and_then(|bot| {
                handle
                    .hive_roster_list()
                    .into_iter()
                    .find(|roster| roster.members.iter().any(|member| member.as_str() == bot))
                    .map(|roster| roster.name)
            });
            match (bot, roster) {
                (Some(bot), Some(roster)) => {
                    match handle.hive_roster_remove_member(roster.clone(), BotId::new(bot.clone()))
                    {
                        Ok(()) => app.push_notice(
                            NoticeLevel::Info,
                            format!("removed `{bot}` from `{roster}`"),
                        ),
                        Err(err) => report(app, err),
                    }
                    open_panel(handle, app, PickerKind::HiveRoster);
                }
                _ => app.push_notice(
                    NoticeLevel::Warn,
                    "select a member row to remove it".to_owned(),
                ),
            }
        }
        (PickerKind::HiveRoster, Verb::Close) => {
            if value.is_empty() || value.starts_with("member_") {
                app.push_notice(
                    NoticeLevel::Warn,
                    "select a hive row to delete it".to_owned(),
                );
            } else {
                match handle.hive_roster_delete(value.clone()) {
                    Ok(()) => {
                        app.push_notice(NoticeLevel::Info, format!("hive `{value}` deleted"));
                        open_panel(handle, app, PickerKind::HiveRoster);
                    }
                    Err(err) => report(app, err),
                }
            }
        }
        (PickerKind::Skill, Verb::Choose) => {
            // The summary, hint and empty rows are labels, not skills: Enter on one used to warn
            // "skill `summary` not found", which reads like a bug in the panel rather than a row
            // that was never meant to be chosen.
            if matches!(value.as_str(), "summary" | "hint" | "empty") {
                return;
            }
            if let Some(skill) = handle.skill_get(&value) {
                let mut lines = Vec::new();
                if !skill.description.is_empty() {
                    lines.push(skill.description.clone());
                }
                lines.push(format!(
                    "scope: {} · enabled: {}",
                    skill.scope,
                    if skill.enabled { "yes" } else { "no" }
                ));
                lines.push(format!("loaded: {}", skill.loaded));
                if !skill.instructions.is_empty() {
                    lines.push(String::new());
                    lines.push(skill.instructions.clone());
                }
                app.open_info(format!("Skill · {}", skill.name), lines);
            } else {
                app.push_notice(NoticeLevel::Warn, format!("skill `{value}` not found"));
            }
        }
        (PickerKind::Skill, Verb::Toggle) => {
            if matches!(value.as_str(), "summary" | "hint" | "empty") {
                return;
            }
            // determine current enabled state
            let enabled = handle
                .skill_list()
                .iter()
                .find(|s| s.name == value)
                .map(|s| s.enabled)
                .unwrap_or(true);
            let res = if enabled {
                handle.skill_disable(&value)
            } else {
                handle.skill_enable(&value)
            };
            match res {
                Ok(()) => app.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "skill `{value}` {}",
                        if enabled { "disabled" } else { "enabled" }
                    ),
                ),
                Err(err) => report(app, err),
            }
        }
        (PickerKind::Skill, Verb::New) => {
            app.open_prompt(
                "New skill",
                "name: description (e.g. my-skill: what it does)",
                vikram_tui::app::PromptAction::CreateSkill,
            );
        }
        (PickerKind::Skill, Verb::Prompt) => {
            app.open_prompt(
                "Import skill",
                "path to a skill directory",
                vikram_tui::app::PromptAction::ImportSkill,
            );
        }
        (PickerKind::Skill, Verb::Rename) => {
            if matches!(value.as_str(), "summary" | "hint" | "empty") {
                return;
            }
            app.open_prompt(
                "Rename skill",
                "the new skill name, then press Enter",
                vikram_tui::app::PromptAction::RenameSkill { skill: value },
            );
        }
        (PickerKind::Skill, Verb::Remove) => {
            if matches!(value.as_str(), "summary" | "hint" | "empty") {
                return;
            }
            let desc = handle
                .skill_get(&value)
                .map(|s| s.description)
                .unwrap_or_default();
            app.open_confirm(
                "Delete a skill",
                vec![
                    value.clone(),
                    if desc.is_empty() {
                        "moves it to trash; recoverable".to_owned()
                    } else {
                        desc
                    },
                ],
                UiCommand::DeleteSkill {
                    name: value.clone(),
                },
            );
        }
        (PickerKind::Keys, _) => run_action(app, session, "keys"),
        (PickerKind::Approvals, _) => app.overlay = Some(Overlay::Approvals { scroll: 0 }),
        (PickerKind::Task, _) => {
            app.open_confirm(
                "Stop a task",
                vec![
                    value.clone(),
                    "! the process is asked to stop; nothing is invented about its output"
                        .to_owned(),
                ],
                UiCommand::StopTask { id: value },
            );
        }
        (PickerKind::Memory, _) => {
            let (scope, key) = match value.split_once(MEMORY_SEPARATOR) {
                Some(parts) => parts,
                None => return,
            };
            let entry = match handle.memory_list_all() {
                Ok(entries) => entries
                    .into_iter()
                    .find(|(entry_scope, entry_key, _)| entry_scope == scope && entry_key == key),
                Err(err) => {
                    app.push_notice(
                        NoticeLevel::Warn,
                        format!("memory could not be read: {err}"),
                    );
                    return;
                }
            };
            match entry {
                Some((scope, key, remembered)) => {
                    let mut lines: Vec<String> = remembered.lines().map(str::to_owned).collect();
                    lines.push(format!("! scope: {scope} · key: {key}"));
                    app.open_info(format!("Memory · {key}"), lines);
                }
                None => app.push_notice(
                    NoticeLevel::Warn,
                    "that key is no longer remembered".to_owned(),
                ),
            }
        }
        (PickerKind::Setting, _) => {
            // The same source the list was drawn from, so the press acts on the value it showed.
            let config = Config::load().unwrap_or_else(|_| handle.config());
            let voice = match VoiceConfig::load() {
                Ok(voice) => voice,
                Err(err) => {
                    app.push_notice(NoticeLevel::Warn, format!("voice: {err}"));
                    VoiceConfig::default()
                }
            };
            let live = crate::settings::Live {
                ascii: app.ascii,
                show_bots: app.show_bots,
                mode: handle.mode(),
            };
            match crate::settings::flip(&value, &config, &voice, &live) {
                Err(err) => app.push_notice(NoticeLevel::Warn, err),
                Ok(crate::settings::Change::Glyphs(on)) => {
                    app.ascii = on;
                    app.push_notice(
                        NoticeLevel::Info,
                        if on {
                            "glyphs: ascii"
                        } else {
                            "glyphs: unicode"
                        },
                    );
                }
                Ok(crate::settings::Change::Bots(on)) => {
                    app.show_bots = on;
                    app.push_notice(
                        NoticeLevel::Info,
                        if on {
                            "bots pane: shown"
                        } else {
                            "bots pane: hidden"
                        },
                    );
                }
                Ok(crate::settings::Change::Voice { label, key, value }) => {
                    // Voice reads its file each time it opens the microphone or the speaker, so a
                    // write here is in force for the next utterance rather than the next launch.
                    match crate::settings::write_voice_setting(
                        key,
                        crate::settings::bool_text(value),
                    ) {
                        Ok(path) => app.push_notice(
                            NoticeLevel::Info,
                            format!(
                                "{label}: {} — saved to {}",
                                if value { "on" } else { "off" },
                                path.display()
                            ),
                        ),
                        Err(err) => {
                            app.push_notice(NoticeLevel::Warn, format!("{label}: {err}"));
                        }
                    }
                }
                Ok(crate::settings::Change::Config { label, key, value }) => {
                    match crate::settings::write_config_setting(key, &value) {
                        // The runtime reads its configuration once, at boot; saying so is the
                        // difference between a setting and a promise. The exception is a
                        // companion form/small flip with an overlay on screen: those settings
                        // are read from the file each time the overlay is activated, so the
                        // running sphere is brought back up at its placement now instead.
                        Ok(path) => {
                            let respawned = handle.local().and_then(|local| {
                                crate::settings::respawn_after_config_change(local, key)
                            });
                            app.push_notice(
                                NoticeLevel::Info,
                                if respawned.is_some() {
                                    format!("{label}: {value} — saved to {}", path.display())
                                } else {
                                    format!(
                                        "{label}: {value} — saved to {}; takes effect at the next vikram launch",
                                        path.display()
                                    )
                                },
                            );
                            if let Some((ok, text)) = respawned {
                                app.push_notice(
                                    if ok {
                                        NoticeLevel::Info
                                    } else {
                                        NoticeLevel::Warn
                                    },
                                    text,
                                );
                                // Same stack as the companion row: a respawn that landed keeps
                                // the claimed worker, a failed one releases only that worker.
                                app.commands.push(UiCommand::CompanionVoiceSync { on: ok });
                            }
                        }
                        Err(err) => {
                            app.push_notice(NoticeLevel::Warn, format!("{label}: {err}"));
                        }
                    }
                }
                Ok(crate::settings::Change::Mode(mode)) => match handle.set_mode(session, mode) {
                    // The runtime's own setter: live in this process and written down.
                    Ok(()) => app.push_notice(
                        NoticeLevel::Info,
                        format!("approval mode: {}", mode.as_str()),
                    ),
                    Err(err) => report(app, err),
                },
                Ok(crate::settings::Change::Companion(next)) => match handle.local() {
                    // One notice, either way: started with where it connects, or off with the
                    // reason. Nothing in between claims a sphere that is not on screen.
                    Some(local) => {
                        let (ok, text) = crate::settings::set_companion(local, next);
                        app.push_notice(
                            if ok {
                                NoticeLevel::Info
                            } else {
                                NoticeLevel::Warn
                            },
                            text,
                        );
                        // Same stack as `/companion`: the settings row turning the sphere
                        // on claims voice, and `false` (off, or a failed start) releases
                        // only a worker the companion itself claimed.
                        app.commands.push(UiCommand::CompanionVoiceSync {
                            on: ok && next.is_on(),
                        });
                    }
                    None => app.push_notice(
                        NoticeLevel::Warn,
                        "attached: the companion belongs to the hosting surface",
                    ),
                },
            }
        }
        (PickerKind::File, _) => {
            // The picker listed the display session's files, so the reference lands in that
            // session's draft — not the active tab's.
            if let Some(view) = app.session_by_id_mut(session) {
                view.editor.insert_str(&format!("@{value} "));
            }
            app.focus = Focus::Input;
        }
        (PickerKind::Shell, _) => {
            app.commands.push(UiCommand::RunShell {
                session: session.clone(),
                command: value,
            });
        }
        (PickerKind::Command, _) => open_command(handle, app, session, &value, ""),
        // These panels declare no verbs: they are read-only, so Enter has nothing to commit. The
        // picker already closed on the keypress; answering with a warning taught the operator that
        // Enter does something here when it does not.
        (
            PickerKind::Status
            | PickerKind::Usage
            | PickerKind::Context
            | PickerKind::Doctor
            | PickerKind::Version,
            _,
        ) => {}
        (other, verb) => app.push_notice(
            NoticeLevel::Warn,
            format!("no `{:?}` action for a `{}` row yet", verb, other.as_str()),
        ),
    }
}

/// Commands that do exactly one thing. Each one goes through the same gate, approval and journal as
/// a model-issued tool call, because an operator typing a build is still a build.
///
/// Typing the command *is* the instruction: nothing here opens a panel asking to confirm what was
/// just asked for. Every one of these leaves a notice behind, so the screen still says what
/// happened after the transcript has scrolled.
fn run_action(app: &mut App, session: &SessionId, name: &str) {
    match name {
        "clear" => {
            app.commands.push(UiCommand::Clear {
                session: session.clone(),
            });
            app.push_notice(
                NoticeLevel::Info,
                "cleared this view; the stored conversation is untouched — /history reads it",
            );
        }
        "history" => app.commands.push(UiCommand::ShowHistory {
            session: session.clone(),
        }),
        "new" => {
            app.commands.push(UiCommand::NewSession);
        }
        "rename" => {
            let title = app
                .session_by_id_mut(session)
                .map(|view| view.title.clone())
                .unwrap_or_default();
            // The existing rename panel, pre-filled with the name it currently has — editing beats
            // retyping, and the panel already knows how to commit the change.
            let mut editor = vikram_tui::editor::Editor::new();
            editor.insert_str(&title);
            app.overlay = Some(Overlay::RenameSession {
                session: session.clone(),
                editor,
            });
        }
        "close" => {
            if app.sessions.len() <= 1 {
                app.push_notice(
                    NoticeLevel::Warn,
                    "this is the only conversation; close it and there is nowhere to type",
                );
                return;
            }
            // No notice here: the command has not run yet, and execute() already says "closed"
            // on success or reports the failure. Announcing it twice — once before it ran and
            // once after — is how a failed close still claimed to have happened.
            app.commands.push(UiCommand::CloseSession {
                session: session.clone(),
            });
        }
        "keys" => app.overlay = Some(Overlay::Help { scroll: 0 }),
        "voice" => app.commands.push(UiCommand::VoiceToggle),
        "copy" => {
            app.copy_last_assistant_message();
        }
        "copy-code" => {
            app.copy_last_code_block();
        }
        "exit" => {
            app.commands.push(UiCommand::Quit);
            app.should_quit = true;
        }
        "diff" => run_shell(app, session, "git diff"),
        "test" => run_shell(app, session, "cargo test"),
        "build" => run_shell(app, session, "cargo build"),
        "presence" => match vikram_daemon::cli::presence_status() {
            Ok(report) => app.push_notice(NoticeLevel::Info, report),
            Err(err) => app.push_notice(NoticeLevel::Warn, err),
        },
        "sleep" | "doze" | "wake" => set_presence(app, name),
        "workers" => {
            let lines = app.worker_lines().join("\n");
            app.push_notice(NoticeLevel::Info, lines);
        }
        other => app.push_notice(NoticeLevel::Warn, format!("`/{other}` has no action")),
    }
}

/// Move the assistant's standing state. The daemon owns presence and audits every move, so the
/// interface asks it rather than keeping a second opinion that could drift from the real one.
fn set_presence(app: &mut App, command: &str) {
    let outcome = match command {
        "sleep" => vikram_daemon::cli::sleep(),
        "doze" => vikram_daemon::cli::doze(),
        _ => vikram_daemon::cli::wake(),
    };
    match outcome {
        Ok(report) => {
            app.presence = vikram_daemon::cli::liveness()
                .ok()
                .map(|state| state.as_str().to_owned());
            app.push_notice(NoticeLevel::Info, report);
        }
        Err(err) => app.push_notice(NoticeLevel::Warn, err),
    }
}

/// Run a workspace command on the operator's word. It is queued as a shell call, so it passes the
/// same approval gate and lands in the same journal as a command the model asked for.
fn run_shell(app: &mut App, session: &SessionId, command: &str) {
    app.commands.push(UiCommand::RunShell {
        session: session.clone(),
        command: command.to_owned(),
    });
    app.push_notice(NoticeLevel::Info, format!("running {command}"));
}

/// Hand text to the system clipboard. Wayland first, then X11, then the terminal's own OSC 52 —
/// the last one works over SSH, where no display exists at all. A copy that fails everywhere says
/// so in the transcript instead of pretending it happened.
fn copy_to_clipboard(text: &str) {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let piped = ["wl-copy", "xclip"].iter().find_map(|program| {
        let mut command = Command::new(program);
        if *program == "xclip" {
            command.args(["-selection", "clipboard"]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        stdin.write_all(text.as_bytes()).ok()?;
        drop(stdin);
        let status = child.wait().ok()?;
        status.success().then_some(())
    });
    if piped.is_some() {
        return;
    }

    let encoded = base64(text.as_bytes());
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();
}

/// Standard base64, because a clipboard escape takes it and the workspace has no encoder.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::backend::TestBackend;
    use vikram_contracts::{Block, Message, Role, Trust};
    use vikram_runtime::types::SessionSnapshot;
    use vikram_runtime::types::TurnState;
    use vikram_tui::app::SessionView;

    fn app_with_one_thought() -> App {
        let mut app = App::new(false);
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: SessionId::generate(),
                title: "Session 1".to_owned(),
                cwd: "/work".into(),
                model: None,
                messages: vec![Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Reasoning {
                            text: "The user said hello.".to_owned(),
                            trust: Trust::Model,
                            signature: None,
                        },
                        Block::Text {
                            text: "Hello!".to_owned(),
                            trust: Trust::Model,
                        },
                    ],
                }],
                turn: TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".to_owned(),
                title_source: "generic".to_owned(),
                title_status: "pending".to_owned(),
                turn_times: Vec::new(),
            }));
        app
    }

    fn draw(app: &mut App) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        terminal
            .draw(|frame| ui::draw(frame, app))
            .expect("the frame draws");
        terminal
    }

    #[test]
    fn an_interrupted_reply_stops_the_token_that_is_speaking() {
        let mut mode = VoiceMode::default();
        hush(&mut mode);
        let stop = vikram_voice::CancelToken::new();
        mode.speaking = Some(stop.clone());
        assert!(!stop.is_cancelled());
        hush(&mut mode);
        assert!(stop.is_cancelled());
    }

    #[test]
    fn a_typed_submit_catching_the_worker_listening_restarts_listening_silently() {
        // The hush from a typed submit cancels whatever the shared token is doing. When
        // it catches a listen (the operator typed instead of speaking), the worker must
        // start listening again — not report a failure and end the mode.
        assert_eq!(
            listen_recovery(&vikram_voice::VoiceError::Cancelled),
            ListenRecovery::RestartSilent
        );
    }

    #[test]
    fn a_capture_failure_after_idle_retries_with_a_fresh_listen() {
        // A device suspended over an idle gap surfaces as NoDevice (open failure, dead
        // or all-zero take): the mode survives it by listening again, noting it once.
        for err in [
            vikram_voice::VoiceError::NoDevice("no default input device".into()),
            vikram_voice::VoiceError::NoDevice("the input device delivered no samples".into()),
            vikram_voice::VoiceError::MissingHelper("parecord is not on PATH".into()),
        ] {
            assert_eq!(listen_recovery(&err), ListenRecovery::RestartNoted, "{err}");
        }
    }

    #[test]
    fn a_listen_failure_retrying_never_ends_the_mode_on_its_own() {
        // Only errors no fresh stream can fix end the worker.
        for err in [
            vikram_voice::VoiceError::ModelMissing("whisper-base.en".into()),
            vikram_voice::VoiceError::EngineUnavailable("cactus".into()),
            vikram_voice::VoiceError::SttDisabled,
            vikram_voice::VoiceError::Disabled,
            vikram_voice::VoiceError::Config("bad rate".into()),
        ] {
            assert_eq!(listen_recovery(&err), ListenRecovery::End, "{err}");
        }
    }

    #[test]
    fn the_companion_speaker_suppresses_tui_speech_only_while_present() {
        // Both surfaces reading the same reply aloud is the double-speech bug: while
        // the companion speaker owns playback the TUI worker must not voice it too.
        assert!(
            !tui_should_speak(true),
            "companion present: TUI stays silent"
        );
        // No companion speaker in this process (plain `vikram` TUI): the worker is the
        // only speaker and must voice replies, typed turns included.
        assert!(
            tui_should_speak(false),
            "no companion: TUI speaks as before"
        );
    }

    #[test]
    fn a_queued_stop_is_seen_between_listen_takes() {
        let (jobs, rx) = std::sync::mpsc::channel();
        assert!(!stopped(&rx), "nothing queued is not stopped");
        jobs.send(VoiceJob::Stop).expect("send");
        assert!(stopped(&rx), "the operator's stop ends the retry loop");
        drop(jobs);
        assert!(stopped(&rx), "a dropped sender is a gone host");
    }

    #[test]
    fn a_finished_sentence_is_read_aloud_while_the_answer_is_still_writing() {
        let mut pending = String::from("The build finished in four minutes. Ready when you are");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["The build finished in four minutes."]
        );
        assert_eq!(pending, "Ready when you are");
        assert!(take_sentences(&mut pending).is_empty());
    }

    #[test]
    fn a_decimal_and_an_abbreviation_are_not_sentence_ends() {
        let mut pending = String::from("It took 1.5 seconds, e.g. on a cold cache. Ready.");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["It took 1.5 seconds, e.g. on a cold cache."]
        );
        assert_eq!(pending, "Ready.");
    }

    #[test]
    fn a_line_break_ends_a_sentence_even_before_a_lowercase_word() {
        let mut pending = String::from("First line of the answer\nsecond line follows");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["First line of the answer"]
        );
        assert_eq!(pending, "second line follows");
    }

    #[test]
    fn titles_and_initials_are_not_sentence_ends() {
        let mut pending = String::from("Dr. Smith met J. Watson. They talked for hours");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["Dr. Smith met J. Watson."]
        );
        assert_eq!(pending, "They talked for hours");
    }

    #[test]
    fn a_long_decimal_is_not_a_sentence_end() {
        let mut pending = String::from("Pi is roughly 3.14159. It never ends");
        assert_eq!(take_sentences(&mut pending), vec!["Pi is roughly 3.14159."]);
        assert_eq!(pending, "It never ends");
    }

    #[test]
    fn an_ellipsis_ends_a_sentence_even_before_a_lowercase_word() {
        let mut pending = String::from("Wait... what happened? Everything stopped");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["Wait...", "what happened?"]
        );
        assert_eq!(pending, "Everything stopped");
    }

    #[test]
    fn a_short_complete_sentence_is_spoken_before_the_next_one_arrives() {
        let mut pending = String::from("No. Yes we can do that");
        assert_eq!(take_sentences(&mut pending), vec!["No."]);
        assert_eq!(pending, "Yes we can do that");
    }

    #[test]
    fn a_danda_ends_a_sentence_without_any_capital_letter() {
        let mut pending = String::from("यह पहला वाक्य है। यह दूसरा वाक्य है।");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["यह पहला वाक्य है।", "यह दूसरा वाक्य है।"]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn a_cjk_terminator_ends_a_sentence_without_spaces_or_case() {
        let mut pending = String::from("今日は晴れです。明日も晴れるでしょう。");
        assert_eq!(
            take_sentences(&mut pending),
            vec!["今日は晴れです。", "明日も晴れるでしょう。"]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn a_run_with_no_sentence_end_is_cut_at_a_word_boundary_past_the_cap() {
        // 150 chars of plain words, no terminator anywhere: the first piece is spoken at
        // the cap instead of waiting for a period that may never come.
        let pending_text = "word ".repeat(30);
        let mut pending = pending_text.trim().to_owned();
        let pieces = take_sentences(&mut pending);
        assert_eq!(pieces.len(), 1, "{pieces:?}");
        assert!(
            pieces[0].chars().count() <= 120,
            "the piece is capped: {} chars",
            pieces[0].chars().count()
        );
        assert!(
            !pieces[0].ends_with(' ') && pending.starts_with("word"),
            "the cut is at a word edge: {:?}… / {pending:?}",
            pieces[0]
        );
        let joined = format!("{} {}", pieces[0], pending);
        assert_eq!(joined, pending_text.trim(), "no words are lost at the cut");
    }

    #[test]
    fn a_spaceless_run_is_hard_cut_at_the_cap() {
        let mut pending = "あ".repeat(150);
        let pieces = take_sentences(&mut pending);
        assert_eq!(pieces, vec!["あ".repeat(120)]);
        assert_eq!(pending, "あ".repeat(30));
    }

    #[test]
    fn configured_colour_reads_six_hex_digits_and_rejects_everything_else() {
        assert_eq!(
            configured_colour("ff8a00", "theme.accent"),
            Some(Color::Rgb(255, 138, 0))
        );
        assert_eq!(
            configured_colour(" #4da3ff ", "theme.accent"),
            Some(Color::Rgb(77, 163, 255))
        );
        assert_eq!(
            configured_colour("232528", "theme.background"),
            Some(Color::Rgb(35, 37, 40))
        );
        assert_eq!(configured_colour("ff8a0", "theme.accent"), None);
        assert_eq!(configured_colour("zzzzzz", "theme.accent"), None);
        assert_eq!(configured_colour("", "theme.background"), None);
    }

    #[test]
    fn a_click_on_a_drawn_thought_header_folds_that_block() {
        let mut app = app_with_one_thought();
        let _terminal = draw(&mut app);
        let hit = *app
            .thought_hits
            .first()
            .expect("the drawn frame records where the header landed");

        apply_terminal_event(
            &mut app,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: hit.x_start + 1,
                row: hit.row,
                modifiers: KeyModifiers::empty(),
            }),
        );

        let session = app.active_session().expect("a session is shown");
        assert!(
            !session.turn_folded(hit.key),
            "clicking the header opens exactly that block"
        );
        assert!(app.selection.is_none(), "a header click is not a drag");
    }

    /// A session holding one tool row. `live` gives the call a payload, which is how a row that is
    /// still running draws itself; otherwise the row comes from the result the turn already stored.
    fn app_with_one_tool_row(live: bool) -> App {
        use vikram_contracts::ToolCall;
        use vikram_tui::app::{Activity, ActivityKind, Payload};

        let call = ToolCall::new(
            "web.search",
            serde_json::json!({ "query": "today's top news headlines", "limit": 10 }),
        );
        let stored = if live {
            Vec::new()
        } else {
            vec![Message::tool_result(
                call.id.clone(),
                "1. a headline\n2. another headline",
                true,
            )]
        };
        let mut session = SessionView::from_snapshot(SessionSnapshot {
            id: SessionId::generate(),
            title: "Session 1".to_owned(),
            cwd: "/work".into(),
            model: None,
            messages: stored,
            turn: TurnState::Idle,
            outcome: None,
            tokens: Default::default(),
            created_ms: 0,
            updated_ms: 0,
            bot: None,
            queued: 0,
            queue: Vec::new(),
            steer_text: None,
            queue_text: None,
            project_id: None,
            status: "active".to_owned(),
            title_source: "generic".to_owned(),
            title_status: "pending".to_owned(),
            turn_times: Vec::new(),
        });
        if live {
            session.payloads.insert(
                call.id.clone(),
                Payload {
                    name: "web.search".to_owned(),
                    resource: "web".to_owned(),
                    arguments: "{\"query\":\"today's top news headlines\"}".to_owned(),
                    content: "1. a headline\n2. another headline".to_owned(),
                    cwd: "/work".to_owned(),
                    duration_ms: 1400,
                },
            );
        }
        session.activity.push(Activity {
            kind: ActivityKind::Tool,
            text: "web.search query=today's top news headlines".to_owned(),
            call: Some(call.id.clone()),
            ok: Some(true),
            expanded: false,
        });
        let mut app = App::new(false);
        app.sessions.push(session);
        app
    }

    /// The last written column of a drawn row: a row that ends by saying `· click` puts the
    /// invitation there, so that is the column a click has to be understood at.
    fn end_of_row(terminal: &Terminal<TestBackend>, row: u16) -> u16 {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .rev()
            .find(|x| !buffer[(*x, row)].symbol().trim().is_empty())
            .expect("the row has content")
    }

    fn click(app: &mut App, column: u16, row: u16) {
        apply_terminal_event(
            app,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::empty(),
            }),
        );
    }

    fn tool_row_hit(app: &App) -> vikram_tui::app::ThoughtHit {
        *app.thought_hits
            .iter()
            .find(|hit| hit.tool)
            .expect("the drawn frame records where the tool row landed")
    }

    #[test]
    fn a_click_at_the_end_of_a_running_tool_row_expands_it() {
        let mut app = app_with_one_tool_row(true);
        let terminal = draw(&mut app);
        let hit = tool_row_hit(&app);
        assert!(
            !app.sessions[0].tool_expanded(hit.key),
            "a row starts folded"
        );

        click(&mut app, end_of_row(&terminal, hit.row), hit.row);

        let session = app.active_session().expect("a session is shown");
        assert!(
            session.tool_expanded(hit.key),
            "the row says `· click` at its right-hand end, so a click there has to open it"
        );
        assert!(app.selection.is_none(), "a row click is not a drag");
    }

    #[test]
    fn a_click_at_the_end_of_a_stored_tool_row_expands_it() {
        let mut app = app_with_one_tool_row(false);
        let terminal = draw(&mut app);
        let hit = tool_row_hit(&app);
        assert!(
            !app.sessions[0].tool_expanded(hit.key),
            "a row starts folded"
        );

        click(&mut app, end_of_row(&terminal, hit.row), hit.row);

        let session = app.active_session().expect("a session is shown");
        assert!(
            session.tool_expanded(hit.key),
            "a stored row folds from anywhere the operator can see, not only from its label"
        );
        assert!(app.selection.is_none(), "a row click is not a drag");
    }

    #[test]
    fn a_click_on_the_tab_row_still_switches_sessions_and_does_not_fold() {
        let mut app = app_with_one_thought();
        let _terminal = draw(&mut app);
        let hit = app.tab_hits.first().cloned().expect("the tabs were drawn");
        let thought_rows: Vec<u16> = app.thought_hits.iter().map(|thought| thought.row).collect();
        assert!(
            !thought_rows.contains(&hit.row),
            "the tabs and the transcript must not claim the same row"
        );

        apply_terminal_event(
            &mut app,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: hit.tab_x_start + 1,
                row: hit.row,
                modifiers: KeyModifiers::empty(),
            }),
        );

        assert!(matches!(
            app.commands.as_slice(),
            [UiCommand::SwitchSession { .. }]
        ));
        let session = app.active_session().expect("a session is shown");
        assert!(
            !session.thought_expanded((0, 0)),
            "a tab click is not a fold"
        );
    }

    #[test]
    fn a_click_inside_a_pane_never_takes_the_keyboard() {
        use vikram_contracts::BotId;
        use vikram_runtime::types::{BotProfile, BotSnapshot, BotState};

        let mut app = app_with_one_thought();
        app.bots.push(BotSnapshot {
            profile: BotProfile {
                id: BotId::generate(),
                name: "bot-one".into(),
                role: "tag-one".into(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state: BotState::Idle,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        });
        app.show_bots = true;
        // Panels are hidden in the default single-column layout; this test is about clicking inside
        // one, so ask for the right-hand column explicitly.
        app.layout.panels = "right".into();
        // The bots pane only lays out at 88+ columns, so this frame is wider than the others.
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("test terminal");
        terminal
            .draw(|frame| ui::draw(frame, &mut app))
            .expect("the frame draws");

        let (cx, cy, cw, ch) = app.conversation_rect.expect("the transcript was drawn");
        click(&mut app, cx + cw / 2, cy + ch / 2);
        assert_eq!(
            app.focus,
            vikram_tui::app::Focus::Input,
            "a click in the transcript must leave typing in the draft"
        );

        let (bx, by, bw, bh) = app.bots_rect.expect("the bots pane was drawn");
        click(&mut app, bx + bw / 2, by + bh / 2);
        assert_eq!(
            app.focus,
            vikram_tui::app::Focus::Input,
            "a click in the bots pane must leave typing in the draft"
        );
    }

    fn voice_mode_with_jobs() -> (VoiceMode, std::sync::mpsc::Receiver<VoiceJob>) {
        let (jobs, rx) = std::sync::mpsc::channel();
        let mode = VoiceMode {
            jobs: Some(jobs),
            ..VoiceMode::default()
        };
        (mode, rx)
    }

    #[test]
    fn an_empty_take_ends_the_turn_so_the_worker_listens_again() {
        // The regression the mode shipped with: a silent take left the worker waiting for a
        // reply that never came, and the microphone stayed shut with the mode still switched on.
        let mut app = App::new(false);
        let (mut mode, jobs) = voice_mode_with_jobs();
        let (events, rx) = std::sync::mpsc::channel();
        events.send(VoiceEvent::Empty).expect("send");

        drain_voice_mode(&mut app, &rx, &mut mode);

        assert!(
            matches!(jobs.try_recv(), Ok(VoiceJob::Done)),
            "a silent take is still a finished turn"
        );
    }

    #[test]
    fn a_heard_turn_with_no_session_ends_the_turn() {
        let mut app = App::new(false);
        let (mut mode, jobs) = voice_mode_with_jobs();
        let (events, rx) = std::sync::mpsc::channel();
        events
            .send(VoiceEvent::Heard("hello".to_owned()))
            .expect("send");

        drain_voice_mode(&mut app, &rx, &mut mode);

        assert!(mode.awaiting.is_none(), "nothing was submitted");
        assert!(matches!(jobs.try_recv(), Ok(VoiceJob::Done)));
    }

    #[test]
    fn a_vanished_session_releases_the_worker() {
        let mut app = App::new(false);
        let (mut mode, jobs) = voice_mode_with_jobs();
        mode.awaiting = Some((SessionId::generate(), 0));

        poll_voice_reply(&mut app, &mut mode);

        assert!(mode.awaiting.is_none());
        assert!(
            matches!(jobs.try_recv(), Ok(VoiceJob::Done)),
            "a turn with no session can never speak, so it must not hold the worker"
        );
    }

    #[test]
    fn companion_on_claims_a_worker_only_when_none_is_running() {
        // No worker: companion-on starts one (the spawn itself needs a microphone and a
        // model, so what is asserted here is the decision, not the thread).
        assert_eq!(
            companion_on_voice(&VoiceMode::default()),
            CompanionOnVoice::StartClaimed
        );
        // A worker already running is left alone — no double-start.
        let (mode, _jobs) = voice_mode_with_jobs();
        assert_eq!(companion_on_voice(&mode), CompanionOnVoice::LeaveRunning);
    }

    #[test]
    fn companion_on_leaves_a_running_workers_provenance_untouched() {
        // `/voice` was already on before `/companion`: the session stays the operator's,
        // so companion-off later must not stop it (proven below), and no second
        // "voice on" line is announced for a worker that was already running.
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, jobs) = voice_mode_with_jobs();
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        sync_voice_with_companion(&mut app, &events, &mut mode, true);

        assert!(
            !mode.companion_claimed,
            "a user-started worker is not claimed by the companion coming up beside it"
        );
        assert!(mode.jobs.is_some(), "the running worker was not replaced");
        assert!(
            jobs.try_recv().is_err(),
            "no Stop (or anything else) was queued for the running worker"
        );
        assert!(app.voice_mode);
        assert!(app.notices.is_empty(), "nothing new to announce");

        // And the mirror: a worker the companion claimed earlier stays claimed when the
        // companion is re-affirmed (`/companion on` at the placement already in force).
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, jobs) = voice_mode_with_jobs();
        mode.companion_claimed = true;
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        sync_voice_with_companion(&mut app, &events, &mut mode, true);

        assert!(
            mode.companion_claimed,
            "re-affirming the companion does not hand its worker to the operator"
        );
        assert!(
            jobs.try_recv().is_err(),
            "still no restart, still one worker"
        );
        assert!(app.notices.is_empty());
    }

    #[test]
    fn companion_off_leaves_a_user_voice_session_running() {
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, jobs) = voice_mode_with_jobs();
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        assert_eq!(
            companion_off_voice(&mode),
            CompanionOffVoice::LeaveUnclaimed
        );
        sync_voice_with_companion(&mut app, &events, &mut mode, false);

        assert!(mode.jobs.is_some(), "the operator's worker keeps running");
        assert!(
            jobs.try_recv().is_err(),
            "companion-off queued no Stop for a worker it never claimed"
        );
        assert!(app.voice_mode, "voice mode stays as the operator set it");
        assert!(app.notices.is_empty());
    }

    #[test]
    fn a_companion_that_is_gone_releases_the_worker_it_claimed() {
        // Companion-off, and equally a failed start after a mode change stopped the
        // previous sphere: both report `false` with nothing on screen, and both must
        // release the claimed worker rather than leave it listening for a gone sphere.
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, jobs) = voice_mode_with_jobs();
        mode.companion_claimed = true;
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        assert_eq!(companion_off_voice(&mode), CompanionOffVoice::StopClaimed);
        sync_voice_with_companion(&mut app, &events, &mut mode, false);

        assert!(matches!(jobs.try_recv(), Ok(VoiceJob::Stop)));
        assert!(mode.jobs.is_none());
        assert!(!mode.companion_claimed, "the claim dies with the worker");
        assert!(!app.voice_mode);
    }

    #[test]
    fn a_failed_start_with_no_worker_claims_nothing_to_roll_back() {
        // The spawn-error path when voice was off: sync runs with `false`, there is no
        // worker and no claim, and the mode must not be left half-enabled.
        let mut app = App::new(false);
        let mut mode = VoiceMode::default();
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        sync_voice_with_companion(&mut app, &events, &mut mode, false);

        assert!(mode.jobs.is_none());
        assert!(!mode.companion_claimed);
        assert!(!app.voice_mode, "voice was never switched on");
        assert!(app.notices.is_empty());
    }

    #[test]
    fn an_explicit_voice_off_unclaims_the_companion() {
        // The operator pressing `/voice` while a companion-claimed worker runs takes
        // manual control: the worker stops and the claim clears, so a later
        // companion-off finds nothing of its own to stop.
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, jobs) = voice_mode_with_jobs();
        mode.companion_claimed = true;
        let (events, _rx) = std::sync::mpsc::channel::<VoiceEvent>();

        toggle_voice_mode(&mut app, &events, &mut mode);

        assert!(matches!(jobs.try_recv(), Ok(VoiceJob::Stop)));
        assert!(mode.jobs.is_none());
        assert!(!mode.companion_claimed);
        assert!(!app.voice_mode);
    }

    #[test]
    fn a_dead_worker_unclaims_itself() {
        // A claimed worker that fails on its own (no model, no device) must not stay
        // claimed: companion-off afterwards should not stop "its" worker — there is
        // none — nor announce a voice-off for a mode that already ended.
        let mut app = App::new(false);
        app.voice_mode = true;
        let (mut mode, _jobs) = voice_mode_with_jobs();
        mode.companion_claimed = true;
        let (events, rx) = std::sync::mpsc::channel::<VoiceEvent>();
        events
            .send(VoiceEvent::Failed("no microphone".to_owned()))
            .expect("send");

        drain_voice_mode(&mut app, &rx, &mut mode);

        assert!(mode.jobs.is_none());
        assert!(!mode.companion_claimed);
        assert!(!app.voice_mode);
        assert_eq!(
            companion_off_voice(&mode),
            CompanionOffVoice::LeaveUnclaimed,
            "nothing is claimed once the worker is gone"
        );
    }

    #[test]
    fn a_bare_companion_word_turns_a_sphere_off_and_starts_one_when_there_is_none() {
        assert_eq!(
            companion_target("", Some(CompanionMode::Docked)),
            Ok(Some(CompanionMode::Off)),
            "a sphere on screen is what the toggle turns off"
        );
        assert_eq!(
            companion_target("  ", Some(CompanionMode::Off)),
            Ok(Some(CompanionMode::Docked)),
            "nothing on screen means the toggle brings the docked one back"
        );
        assert_eq!(
            companion_target("", None),
            Ok(Some(CompanionMode::Docked)),
            "no live placement is the same as off"
        );
    }

    #[test]
    fn each_companion_word_is_the_placement_it_names_and_nothing_else() {
        assert_eq!(
            companion_target("on", Some(CompanionMode::Off)),
            Ok(Some(CompanionMode::Docked))
        );
        assert_eq!(
            companion_target("off", Some(CompanionMode::Docked)),
            Ok(Some(CompanionMode::Off))
        );
        assert_eq!(
            companion_target("docked", Some(CompanionMode::Cursor)),
            Ok(Some(CompanionMode::Docked))
        );
        assert_eq!(
            companion_target("cursor", Some(CompanionMode::Off)),
            Ok(Some(CompanionMode::Cursor))
        );
        assert_eq!(
            companion_target(" DOCKED ", Some(CompanionMode::Off)),
            Ok(Some(CompanionMode::Docked)),
            "case and padding are not a different mode"
        );
    }

    #[test]
    fn an_unknown_companion_word_names_the_ones_that_work() {
        let usage = companion_target("floating", Some(CompanionMode::Off));
        assert_eq!(usage, Err(COMPANION_USAGE.to_owned()));
        for word in ["on", "off", "docked", "cursor", "status"] {
            assert!(
                COMPANION_USAGE.contains(word),
                "the refusal has to name `{word}`"
            );
        }
    }

    #[test]
    fn the_status_word_reports_and_asks_for_no_change() {
        assert_eq!(
            companion_target("status", Some(CompanionMode::Cursor)),
            Ok(None)
        );
        assert_eq!(companion_target(" Status ", None), Ok(None));
    }

    #[test]
    fn a_paste_event_reaches_the_draft_as_one_piece_of_text() {
        let mut app = app_with_one_thought();
        apply_terminal_event(&mut app, Event::Paste("a\nb".to_owned()));
        assert_eq!(
            app.display_session().map(|session| session.editor.text()),
            Some("a\nb".to_owned()),
            "the event the paste mode unlocks has to land in the composer, newline intact"
        );
    }

    #[test]
    fn launch_flags_become_the_session_pick_the_interface_already_knows() {
        let session = SessionId::generate();

        let mut app = App::new(false);
        queue_launch(
            &mut app,
            &TuiLaunch {
                session: Some(session.clone()),
                fresh: false,
            },
        );
        assert!(
            matches!(
                app.commands.as_slice(),
                [UiCommand::SwitchSession { session: id }] if *id == session
            ),
            "`--session` must use the same switch a tab click uses, not a second path"
        );

        let mut app = App::new(false);
        queue_launch(
            &mut app,
            &TuiLaunch {
                session: None,
                fresh: true,
            },
        );
        assert!(matches!(app.commands.as_slice(), [UiCommand::NewSession]));

        let mut app = App::new(false);
        queue_launch(&mut app, &TuiLaunch::default());
        assert!(
            app.commands.is_empty(),
            "a bare launch keeps the snapshot's own session"
        );
    }

    #[test]
    fn a_resize_drops_a_selection_built_for_the_old_geometry() {
        let mut app = app_with_one_thought();
        app.selection = Some(vikram_tui::app::Selection {
            anchor: (1, 2),
            cursor: (5, 2),
        });
        apply_terminal_event(&mut app, Event::Resize(100, 30));
        assert!(
            app.selection.is_none(),
            "the cells moved with the window, so the old highlight names new text"
        );
    }

    #[test]
    fn setup_asks_for_the_modes_the_event_loop_reads() {
        let commands = setup_commands(true);
        assert!(
            commands.contains(&TerminalCommand::EnableBracketedPaste),
            "without this the paste handler is dead code: the terminal sends keypresses instead"
        );
        assert!(
            commands.contains(&TerminalCommand::PushKeyboardEnhancement),
            "without this a modified Enter arrives as a bare Enter and submits"
        );
    }

    #[test]
    fn teardown_undoes_setup_in_reverse_order() {
        let setup = setup_commands(true);
        let teardown = teardown_commands(true);
        assert_eq!(
            teardown,
            vec![
                TerminalCommand::PopKeyboardEnhancement,
                TerminalCommand::DisableBracketedPaste,
                TerminalCommand::DisableMouseCapture,
                TerminalCommand::LeaveAlternateScreen,
            ],
            "a mode enabled in setup must be disabled in teardown, innermost first"
        );
        assert_eq!(teardown.len(), setup.len());
        for (index, command) in setup.iter().enumerate() {
            assert_eq!(
                teardown[teardown.len() - 1 - index],
                command.undo().expect("every setup command has an undo"),
                "{command:?} must be undone at its mirrored slot"
            );
        }
    }

    #[test]
    fn a_terminal_without_keyboard_enhancement_gets_no_enhancement_pair() {
        let setup = setup_commands(false);
        let teardown = teardown_commands(false);
        assert!(
            !setup.contains(&TerminalCommand::PushKeyboardEnhancement),
            "an unsupported query must leave plain Enter in place, not push a sequence into the void"
        );
        assert!(
            !teardown.contains(&TerminalCommand::PopKeyboardEnhancement),
            "nothing was pushed, so nothing is popped"
        );
        assert!(
            setup.contains(&TerminalCommand::EnableBracketedPaste),
            "paste does not depend on keyboard enhancement"
        );
        assert_eq!(teardown.len(), setup.len());
    }

    #[test]
    fn a_long_turn_earns_a_bell_and_a_short_one_does_not() {
        assert!(turn_deserves_bell(Duration::from_secs(15)));
        assert!(turn_deserves_bell(Duration::from_secs(16)));
        assert!(!turn_deserves_bell(Duration::from_millis(14_900)));
    }

    fn wheel(app: &mut App, up: bool) {
        apply_terminal_event(
            app,
            Event::Mouse(MouseEvent {
                kind: if up {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                },
                column: 0,
                row: 0,
                modifiers: KeyModifiers::empty(),
            }),
        );
    }

    fn overlay_scroll(app: &App) -> usize {
        app.overlay
            .as_ref()
            .and_then(Overlay::scroll_offset)
            .expect("the panel scrolls")
    }

    #[test]
    fn the_wheel_moves_a_scrolling_panel_exactly_like_its_arrow_keys() {
        let mut wheeled = app_with_one_thought();
        wheeled.overlay = Some(Overlay::Help { scroll: 0 });
        let mut keyed = app_with_one_thought();
        keyed.overlay = Some(Overlay::Help { scroll: 0 });
        for _ in 0..3 {
            wheel(&mut wheeled, false);
            input::handle_key(&mut keyed, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(overlay_scroll(&wheeled), 3);
        assert_eq!(
            overlay_scroll(&wheeled),
            overlay_scroll(&keyed),
            "a wheel notch is the arrow key it stands for"
        );
    }
    #[test]
    fn the_catalogue_suggests_the_model_for_the_endpoint_in_force() {
        let entries = crate::provider_registry::builtins();
        let opencode = Config {
            provider: "openai".into(),
            base_url: "https://opencode.ai/inference/openai/v1".into(),
            ..Config::default()
        };
        assert_eq!(
            suggested_models_from(&entries, &opencode),
            vec!["kimi-k3".to_owned()]
        );
        let unknown = Config {
            provider: "openai".into(),
            base_url: "https://not-a-provider.example/v1".into(),
            ..Config::default()
        };
        assert!(suggested_models_from(&entries, &unknown).is_empty());
    }

    #[test]
    fn suggestions_cover_every_configured_provider_tagged_with_its_source() {
        let mut config = Config {
            provider: "openai".into(),
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key_env: "OPENCODE_API_KEY".into(),
            model: "glm-5.3-flash".into(),
            ..Config::default()
        };
        config.upsert_provider(vikram_runtime::config::ConfiguredProvider {
            name: "NVIDIA NIM".to_owned(),
            provider: "openai".to_owned(),
            base_url: "https://integrate.api.nvidia.com/v1".to_owned(),
            api_key_env: "NVIDIA_API_KEY".to_owned(),
            model: String::new(),
            context_window: None,
        });
        let entries = crate::provider_registry::builtins();
        let suggested = suggested_listed_models_from(&entries, &config);
        let decoded: Vec<_> = suggested
            .iter()
            .map(|row| vikram_runtime::providers::decode_listed_model(row).expect("tagged"))
            .collect();
        assert_eq!(
            decoded.len(),
            2,
            "one suggestion per configured provider: {decoded:?}"
        );
        assert_eq!(decoded[0].provider_name, "OpenCode Go");
        assert_eq!(decoded[0].model, "glm-5.3-flash");
        assert_eq!(decoded[1].provider_name, "NVIDIA NIM");
        assert_eq!(
            decoded[1].model, "z-ai/glm-5.3-flash",
            "a provider with no listed default falls back to the catalogue's for its endpoint"
        );
        assert_eq!(decoded[1].base_url, "https://integrate.api.nvidia.com/v1");
    }

    #[test]
    fn only_a_missing_route_counts_as_a_hub_route_not_found() {
        assert!(hub_route_not_found(
            "the hub answered 404: no route for GET /link/metrics"
        ));
        assert!(!hub_route_not_found("the hub answered 401: unknown token"));
        assert!(!hub_route_not_found("cannot connect to the hub: refused"));
    }
}
