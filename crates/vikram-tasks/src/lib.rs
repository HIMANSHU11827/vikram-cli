//! Unified background task manager for VIKRAM COMPANION.
//!
//! Adapts the Qwen Audio Agent TaskManager state machine into Rust. One task authority for the
//! whole companion: voice announcements, computer use, agent research, reminders all flow through
//! here. Tasks report progress via the shared [`vikram_events::EventBus`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::sleep;
use uuid::Uuid;
use vikram_contracts::SessionId;
use vikram_events::{EventBus, EventContext, EventKind, VikramEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    Delegated,
    Finalizing,
    Completed,
    Failed,
    Cancelled,
    Scheduled,
}

impl TaskState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    pub session_id: Option<SessionId>,
    pub title: String,
    pub kind: String,
    pub state: TaskState,
    pub progress: Option<String>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
}

impl Task {
    pub fn new(title: impl Into<String>, kind: impl Into<String>, session_id: Option<SessionId>) -> Self {
        Self {
            id: Uuid::new_v4(),
            session_id,
            title: title.into(),
            kind: kind.into(),
            state: TaskState::Queued,
            progress: None,
            result: None,
            error: None,
        }
    }
}

#[async_trait]
pub trait TaskStore: Send + Sync {
    async fn save(&self, task: Task);
    async fn load(&self, id: Uuid) -> Option<Task>;
    async fn load_all(&self) -> Vec<Task>;
    async fn delete(&self, id: Uuid);
}

#[derive(Clone, Default)]
pub struct InMemoryTaskStore {
    inner: Arc<RwLock<HashMap<Uuid, Task>>>,
}

impl InMemoryTaskStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl TaskStore for InMemoryTaskStore {
    async fn save(&self, task: Task) {
        self.inner.write().await.insert(task.id, task);
    }

    async fn load(&self, id: Uuid) -> Option<Task> {
        self.inner.read().await.get(&id).cloned()
    }

    async fn load_all(&self) -> Vec<Task> {
        self.inner.read().await.values().cloned().collect()
    }

    async fn delete(&self, id: Uuid) {
        self.inner.write().await.remove(&id);
    }
}

#[derive(Clone)]
pub struct TaskManager {
    tasks: Arc<RwLock<HashMap<Uuid, Task>>>,
    notifications: Arc<RwLock<Vec<Task>>>,
    bus: EventBus,
    store: Option<Arc<dyn TaskStore + Send + Sync>>,
}

impl TaskManager {
    pub fn new(bus: EventBus) -> Self {
        Self {
            tasks: Arc::new(RwLock::new(HashMap::new())),
            notifications: Arc::new(RwLock::new(Vec::new())),
            bus,
            store: None,
        }
    }

    pub fn new_with_store(bus: EventBus, store: Arc<dyn TaskStore + Send + Sync>) -> Self {
        Self {
            tasks: Arc::new(RwLock::new(HashMap::new())),
            notifications: Arc::new(RwLock::new(Vec::new())),
            bus,
            store: Some(store),
        }
    }

    pub async fn create(&self, title: impl Into<String>, kind: impl Into<String>, session_id: Option<SessionId>) -> Task {
        let t = Task::new(title, kind, session_id);
        let id = t.id;
        self.tasks.write().await.insert(id, t.clone());
        if let Some(store) = &self.store {
            store.save(t.clone()).await;
        }
        self.emit("task.created", &t);
        t
    }

    pub async fn restore_from_store(&self) {
        if let Some(store) = &self.store {
            let tasks = store.load_all().await;
            let mut g = self.tasks.write().await;
            for t in tasks {
                g.insert(t.id, t);
            }
        }
    }

    pub async fn get(&self, id: Uuid) -> Option<Task> {
        self.tasks.read().await.get(&id).cloned()
    }

    pub async fn list(&self) -> Vec<Task> {
        self.tasks.read().await.values().cloned().collect()
    }

    pub async fn set_state(&self, id: Uuid, state: TaskState) -> bool {
        let mut g = self.tasks.write().await;
        if let Some(t) = g.get_mut(&id) {
            t.state = state;
            let t = t.clone();
            drop(g);
            self.emit("task.state_changed", &t);
            true
        } else {
            false
        }
    }

    pub async fn set_progress(&self, id: Uuid, progress: impl Into<String>) -> bool {
        let mut g = self.tasks.write().await;
        if let Some(t) = g.get_mut(&id) {
            t.progress = Some(progress.into());
            let t = t.clone();
            drop(g);
            self.emit("task.progress", &t);
            true
        } else {
            false
        }
    }

    pub async fn complete(&self, id: Uuid, result: serde_json::Value) -> bool {
        let mut g = self.tasks.write().await;
        if let Some(t) = g.get_mut(&id) {
            t.state = TaskState::Completed;
            t.result = Some(result);
            let t = t.clone();
            drop(g);
            self.notifications.write().await.push(t.clone());
            self.emit("task.completed", &t);
            true
        } else {
            false
        }
    }

    pub async fn fail(&self, id: Uuid, error: impl Into<String>) -> bool {
        let mut g = self.tasks.write().await;
        if let Some(t) = g.get_mut(&id) {
            t.state = TaskState::Failed;
            t.error = Some(error.into());
            let t = t.clone();
            drop(g);
            self.notifications.write().await.push(t.clone());
            self.emit("task.failed", &t);
            true
        } else {
            false
        }
    }

    pub async fn cancel(&self, id: Uuid) -> bool {
        let mut g = self.tasks.write().await;
        if let Some(t) = g.get_mut(&id) {
            if !t.state.is_terminal() {
                t.state = TaskState::Cancelled;
                let t = t.clone();
                drop(g);
                self.notifications.write().await.push(t.clone());
                self.emit("task.cancelled", &t);
                return true;
            }
        }
        false
    }

    pub async fn claim_notifications(&self) -> Vec<Task> {
        let mut g = self.notifications.write().await;
        std::mem::take(&mut *g)
    }

    pub async fn restore(&self, tasks: Vec<Task>) {
        let mut g = self.tasks.write().await;
        for t in tasks {
            g.insert(t.id, t);
        }
    }

    pub async fn recover_delegated(&self) {
        let mut g = self.tasks.write().await;
        for t in g.values_mut() {
            if t.state == TaskState::Delegated {
                t.state = TaskState::Queued;
            }
        }
    }

    pub async fn wait(&self, id: Uuid, timeout_ms: u64) -> Option<Task> {
        let start = std::time::Instant::now();
        let timeout = Duration::from_millis(timeout_ms);
        loop {
            if let Some(t) = self.get(id).await {
                if t.state.is_terminal() {
                    return Some(t);
                }
            } else {
                return None;
            }
            if start.elapsed() >= timeout {
                return self.get(id).await;
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn emit(&self, name: &str, t: &Task) {
        let ev = VikramEvent::new(
            EventKind::Task,
            name,
            EventContext::new(t.session_id.clone(), None, Some(t.id)),
            serde_json::to_value(t).unwrap_or_default(),
        );
        self.bus.publish(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_and_complete() {
        let bus = EventBus::default();
        let tm = TaskManager::new(bus);
        let t = tm.create("research repo", "research", None).await;
        assert_eq!(t.state, TaskState::Queued);
        assert!(tm.set_state(t.id, TaskState::Running).await);
        assert!(tm.complete(t.id, serde_json::json!({"done": true})).await);
        let got = tm.get(t.id).await.unwrap();
        assert_eq!(got.state, TaskState::Completed);
    }

    #[tokio::test]
    async fn cancel_non_terminal() {
        let bus = EventBus::default();
        let tm = TaskManager::new(bus);
        let t = tm.create("x", "x", None).await;
        assert!(tm.cancel(t.id).await);
        let got = tm.get(t.id).await.unwrap();
        assert_eq!(got.state, TaskState::Cancelled);
    }

    #[tokio::test]
    async fn notifications_drained() {
        let bus = EventBus::default();
        let tm = TaskManager::new(bus);
        let t = tm.create("x", "x", None).await;
        tm.complete(t.id, serde_json::json!({})).await;
        let n = tm.claim_notifications().await;
        assert_eq!(n.len(), 1);
        assert!(tm.claim_notifications().await.is_empty());
    }

    #[tokio::test]
    async fn restore_and_recover() {
        let bus = EventBus::default();
        let tm = TaskManager::new(bus);
        let mut t = Task::new("d", "d", None);
        t.state = TaskState::Delegated;
        tm.restore(vec![t.clone()]).await;
        tm.recover_delegated().await;
        let got = tm.get(t.id).await.unwrap();
        assert_eq!(got.state, TaskState::Queued);
    }

    #[tokio::test]
    async fn wait_terminal() {
        let bus = EventBus::default();
        let tm = TaskManager::new(bus);
        let t = tm.create("x", "x", None).await;
        let tm2 = tm.clone();
        let id = t.id;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            tm2.complete(id, serde_json::json!({})).await;
        });
        let res = tm.wait(t.id, 1000).await;
        assert!(res.unwrap().state.is_terminal());
    }
}