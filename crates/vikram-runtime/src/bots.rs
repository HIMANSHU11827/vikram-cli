//! Background activity: bots and the tasks they run.
//!
//! Both are owned by the runtime, never by a view. An interface may hide the panel or switch
//! sessions; the `CancellationToken` here is only cancelled by an explicit control action.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use vikram_contracts::CancellationToken;
use vikram_contracts::{BotId, SessionId};
use vikram_store::BotRow;

use crate::types::{
    ActivityEvent, BackgroundTask, BotProfile, BotSnapshot, BotState, TaskState, now_ms,
};

#[derive(Debug)]
pub struct ManagedBot {
    pub profile: BotProfile,
    pub state: Mutex<BotState>,
    pub current_task: Mutex<Option<String>>,
    pub progress: Mutex<Option<f32>>,
    pub session: Mutex<Option<SessionId>>,
    pub cancel: Mutex<CancellationToken>,
    /// Set by Pause and cleared by Resume; checked between steps and while streaming.
    pub paused: Mutex<bool>,
    pub unread: AtomicUsize,
    /// Per-agent activity history (in-memory; independent per agent).
    pub activities: Mutex<Vec<ActivityEvent>>,
}

impl ManagedBot {
    pub fn from_profile(profile: BotProfile) -> Self {
        Self {
            profile,
            state: Mutex::new(BotState::Idle),
            current_task: Mutex::new(None),
            progress: Mutex::new(None),
            session: Mutex::new(None),
            cancel: Mutex::new(CancellationToken::new()),
            paused: Mutex::new(false),
            unread: AtomicUsize::new(0),
            activities: Mutex::new(Vec::new()),
        }
    }

    pub fn set_state(&self, state: BotState) {
        *self.state.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent agent state mutex poisoned; recovering");
            e.into_inner()
        }) = state;
    }

    pub fn state(&self) -> BotState {
        *self.state.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent agent state mutex poisoned; recovering");
            e.into_inner()
        })
    }

    pub fn set_task(&self, task: Option<String>) {
        *self.current_task.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent task lock mutex poisoned; recovering");
            e.into_inner()
        }) = task;
    }

    pub fn set_session(&self, session: Option<SessionId>) {
        *self.session.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent session lock mutex poisoned; recovering");
            e.into_inner()
        }) = session;
    }

    pub fn cancel_handle(&self) -> CancellationToken {
        self.cancel
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent agent cancel mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent pause lock mutex poisoned; recovering");
            e.into_inner()
        })
    }

    pub fn snapshot(&self) -> BotSnapshot {
        BotSnapshot {
            profile: self.profile.clone(),
            state: self.state(),
            current_task: self
                .current_task
                .lock()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: agent task lock mutex poisoned; recovering");
                    e.into_inner()
                })
                .clone(),
            progress: *self.progress.lock().unwrap_or_else(|e| {
                eprintln!("vikram: agent progress lock mutex poisoned; recovering");
                e.into_inner()
            }),
            session: self
                .session
                .lock()
                .unwrap_or_else(|e| {
                    eprintln!("vikram: agent session lock mutex poisoned; recovering");
                    e.into_inner()
                })
                .clone(),
            unread: self.unread.load(Ordering::Relaxed),
        }
    }

    pub fn push_activity(&self, event: ActivityEvent) {
        let mut acts = self.activities.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent activities lock mutex poisoned; recovering");
            e.into_inner()
        });
        acts.push(event);
        const CAP: usize = 500;
        if acts.len() > CAP {
            let drop = acts.len() - CAP;
            acts.drain(0..drop);
        }
    }

    pub fn activities(&self) -> Vec<ActivityEvent> {
        self.activities
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent activities lock mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }
}

#[derive(Debug, Default)]
pub struct BotManager {
    bots: Mutex<Vec<Arc<ManagedBot>>>,
}

impl BotManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn install(&self, bots: Vec<Arc<ManagedBot>>) {
        *self.bots.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent bots lock mutex poisoned; recovering");
            e.into_inner()
        }) = bots;
    }

    pub fn list(&self) -> Vec<Arc<ManagedBot>> {
        self.bots
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent bots lock mutex poisoned; recovering");
                e.into_inner()
            })
            .clone()
    }

    pub fn snapshots(&self) -> Vec<BotSnapshot> {
        self.list().iter().map(|a| a.snapshot()).collect()
    }

    pub fn get(&self, id: &BotId) -> Option<Arc<ManagedBot>> {
        self.list().into_iter().find(|a| a.profile.id == *id)
    }

    pub fn add(&self, agent: Arc<ManagedBot>) {
        self.bots
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent bots lock mutex poisoned; recovering");
                e.into_inner()
            })
            .push(agent);
    }

    pub fn remove(&self, id: &BotId) -> bool {
        let mut bots = self.bots.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent bots lock mutex poisoned; recovering");
            e.into_inner()
        });
        let before = bots.len();
        bots.retain(|a| a.profile.id != *id);
        bots.len() != before
    }

    pub fn active_count(&self) -> usize {
        self.list().iter().filter(|a| a.state().is_active()).count()
    }
}

impl From<BotRow> for BotProfile {
    fn from(row: BotRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            role: row.role,
            description: row.description,
            icon: row.icon,
            created_ms: row.created_ms,
            soul: row.soul,
        }
    }
}

/// A running background unit of work. Tasks are registered when an agent starts and updated when
/// it finishes, so the status bar reports what actually exists.
#[derive(Debug, Default)]
pub struct TaskManager {
    tasks: Mutex<HashMap<String, BackgroundTask>>,
    next_task: AtomicUsize,
}

/// Terminal tasks kept for inspection; older finished entries are evicted on finish.
const MAX_TERMINAL_TASKS: usize = 64;

fn is_terminal(state: &TaskState) -> bool {
    matches!(
        state,
        TaskState::Completed | TaskState::Failed | TaskState::Cancelled
    )
}

impl TaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(&self, name: impl Into<String>, session: SessionId) -> BackgroundTask {
        let seq = self.next_task.fetch_add(1, Ordering::Relaxed);
        let task = BackgroundTask {
            id: format!("task-{}-{seq}", now_ms()),
            name: name.into(),
            session,
            state: TaskState::Running,
            started_ms: now_ms(),
        };
        self.tasks
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent tasks lock mutex poisoned; recovering");
                e.into_inner()
            })
            .insert(task.id.clone(), task.clone());
        task
    }

    pub fn finish(&self, id: &str, state: TaskState) -> Option<BackgroundTask> {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| {
            eprintln!("vikram: agent tasks lock mutex poisoned; recovering");
            e.into_inner()
        });
        let task = tasks.get_mut(id)?;
        task.state = state;
        let finished = task.clone();
        let mut terminal: Vec<(u64, String)> = tasks
            .iter()
            .filter(|(_, t)| is_terminal(&t.state))
            .map(|(id, t)| (t.started_ms, id.clone()))
            .collect();
        if terminal.len() > MAX_TERMINAL_TASKS {
            let excess = terminal.len() - MAX_TERMINAL_TASKS;
            terminal.sort_unstable();
            for (_, old_id) in terminal.into_iter().take(excess) {
                tasks.remove(&old_id);
            }
        }
        Some(finished)
    }

    pub fn list(&self) -> Vec<BackgroundTask> {
        let mut tasks: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|e| {
                eprintln!("vikram: agent tasks lock mutex poisoned; recovering");
                e.into_inner()
            })
            .values()
            .cloned()
            .collect();
        tasks.sort_by_key(|t| t.started_ms);
        tasks
    }

    pub fn running_count(&self) -> usize {
        self.list()
            .iter()
            .filter(|t| t.state == TaskState::Running)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_start_idle_and_report_their_own_state() {
        let agent = ManagedBot::from_profile(BotProfile {
            id: BotId::generate(),
            name: "Bot One".into(),
            role: "tag-one".into(),
            description: String::new(),
            icon: None,
            created_ms: 0,
            soul: String::new(),
        });
        assert_eq!(agent.state(), BotState::Idle);
        agent.set_state(BotState::Running);
        assert_eq!(agent.snapshot().state, BotState::Running);
    }

    #[test]
    fn progress_is_only_present_when_the_runtime_sets_it() {
        let agent = ManagedBot::from_profile(BotProfile {
            id: BotId::generate(),
            name: "Bot Two".into(),
            role: "tag-two".into(),
            description: String::new(),
            icon: None,
            created_ms: 0,
            soul: String::new(),
        });
        assert!(agent.snapshot().progress.is_none());
        *agent.progress.lock().unwrap() = Some(0.42);
        assert_eq!(agent.snapshot().progress, Some(0.42));
    }

    #[test]
    fn tasks_report_running_then_terminal_state() {
        let manager = TaskManager::new();
        let task = manager.start("agent: Rudra", SessionId::generate());
        assert_eq!(manager.running_count(), 1);
        manager.finish(&task.id, TaskState::Completed);
        assert_eq!(manager.running_count(), 0);
        assert_eq!(manager.list()[0].state, TaskState::Completed);
    }

    #[test]
    fn tasks_started_in_the_same_millisecond_get_distinct_ids() {
        let manager = TaskManager::new();
        let a = manager.start("a", SessionId::generate());
        let b = manager.start("b", SessionId::generate());
        assert_ne!(a.id, b.id);
        assert!(manager.finish(&a.id, TaskState::Completed).is_some());
        assert!(manager.finish(&b.id, TaskState::Completed).is_some());
        assert_eq!(manager.list().len(), 2);
    }

    #[test]
    fn finished_tasks_are_evicted_past_the_terminal_cap() {
        let manager = TaskManager::new();
        let session = SessionId::generate();
        let mut ids = Vec::new();
        for i in 0..(MAX_TERMINAL_TASKS + 10) {
            let task = manager.start(format!("t{i}"), session.clone());
            ids.push(task.id.clone());
            manager.finish(&task.id, TaskState::Completed);
        }
        let tasks = manager.list();
        assert_eq!(tasks.len(), MAX_TERMINAL_TASKS);
        assert!(tasks.iter().all(|t| t.state == TaskState::Completed));
        // The oldest finished tasks are the ones evicted.
        assert!(!tasks.iter().any(|t| t.id == ids[0]));
        assert!(tasks.iter().any(|t| t.id == *ids.last().unwrap()));
    }

    #[test]
    fn running_tasks_are_never_evicted() {
        let manager = TaskManager::new();
        let session = SessionId::generate();
        for _ in 0..(MAX_TERMINAL_TASKS + 5) {
            let task = manager.start("bg", session.clone());
            manager.finish(&task.id, TaskState::Failed);
        }
        let live = manager.start("still-running", session);
        let extra = manager.start("extra", SessionId::generate());
        manager.finish(&extra.id, TaskState::Completed);
        assert!(manager.list().iter().any(|t| t.id == live.id));
        assert!(manager.finish(&live.id, TaskState::Completed).is_some());
        assert_eq!(manager.running_count(), 0);
    }
}
