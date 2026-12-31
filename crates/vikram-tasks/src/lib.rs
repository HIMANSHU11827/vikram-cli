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

    pub fn name(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Delegated => "delegated",
            Self::Finalizing => "finalizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Scheduled => "scheduled",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "delegated" => Some(Self::Delegated),
            "finalizing" => Some(Self::Finalizing),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "scheduled" => Some(Self::Scheduled),
            _ => None,
        }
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
    pub fn new(
        title: impl Into<String>,
        kind: impl Into<String>,
        session_id: Option<SessionId>,
    ) -> Self {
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

    pub async fn create(
        &self,
        title: impl Into<String>,
        kind: impl Into<String>,
        session_id: Option<SessionId>,
    ) -> Task {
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
            if let Some(store) = &self.store {
                store.save(t.clone()).await;
            }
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
            if let Some(store) = &self.store {
                store.save(t.clone()).await;
            }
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
            if let Some(store) = &self.store {
                store.save(t.clone()).await;
            }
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
            if let Some(store) = &self.store {
                store.save(t.clone()).await;
            }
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
                if let Some(store) = &self.store {
                    store.save(t.clone()).await;
                }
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
        let mut changed = Vec::new();
        {
            let mut g = self.tasks.write().await;
            for t in g.values_mut() {
                if t.state == TaskState::Delegated {
                    t.state = TaskState::Queued;
                    changed.push(t.clone());
                }
            }
        }
        if let Some(store) = &self.store {
            for t in changed {
                store.save(t).await;
            }
        }
    }

    /// Reconcile restored tasks after a crash or restart: work that was
    /// queued/running/finalizing when the process died can never resume on
    /// its own, so it fails explicitly instead of sitting "running" forever.
    /// Delegated work has no verifiable handle after a restart, so it fails
    /// explicitly too. Returns the ids whose state changed.
    pub async fn recover_after_restart(&self) -> Vec<Uuid> {
        let mut changed = Vec::new();
        {
            let mut g = self.tasks.write().await;
            for t in g.values_mut() {
                let reason = match t.state {
                    TaskState::Queued | TaskState::Running | TaskState::Finalizing => {
                        "interrupted by restart"
                    }
                    TaskState::Delegated => "delegated work could not be reattached after restart",
                    _ => continue,
                };
                t.state = TaskState::Failed;
                t.error = Some(reason.to_owned());
                changed.push(t.clone());
            }
        }
        if let Some(store) = &self.store {
            for t in &changed {
                store.save(t.clone()).await;
            }
        }
        for t in &changed {
            self.notifications.write().await.push(t.clone());
        }
        changed.into_iter().map(|t| t.id).collect()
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

/// Durable [`TaskStore`] backed by the kernel SQLite WAL store — the one task
/// authority on disk, shared by voice, computer use and the companion.
pub struct KernelTaskStore {
    kernel: vikram_kernel::KernelStore,
    bus: Option<(vikram_kernel::EventBus, String)>,
}

impl KernelTaskStore {
    pub fn new(kernel: vikram_kernel::KernelStore) -> Self {
        Self { kernel, bus: None }
    }

    /// Also publish a `TaskUpdated` kernel event on every save, so voice,
    /// computer use and the companion see work states on the one bus.
    pub fn with_bus(
        kernel: vikram_kernel::KernelStore,
        bus: vikram_kernel::EventBus,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            kernel,
            bus: Some((bus, session_id.into())),
        }
    }

    fn to_record(task: &Task) -> vikram_kernel::TaskRecord {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        vikram_kernel::TaskRecord {
            id: task.id.to_string(),
            session_id: task.session_id.as_ref().map(|s| s.to_string()),
            title: task.title.clone(),
            kind: task.kind.clone(),
            state: task.state.name().to_owned(),
            progress: task.progress.clone(),
            result: task.result.clone(),
            error: task.error.clone(),
            created_ms: now_ms,
            updated_ms: now_ms,
        }
    }

    fn from_record(record: vikram_kernel::TaskRecord) -> Option<Task> {
        let id = uuid::Uuid::parse_str(&record.id).ok()?;
        let state = TaskState::from_name(&record.state)?;
        Some(Task {
            id,
            session_id: record.session_id.map(SessionId::new),
            title: record.title,
            kind: record.kind,
            state,
            progress: record.progress,
            result: record.result,
            error: record.error,
        })
    }
}

#[async_trait]
impl TaskStore for KernelTaskStore {
    async fn save(&self, task: Task) {
        if let Err(err) = self.kernel.put_task(Self::to_record(&task)).await {
            eprintln!("kernel task save failed for {}: {err}", task.id);
        }
        if let Some((bus, session_id)) = &self.bus {
            let msg = vikram_kernel::EventMsg::TaskUpdated {
                task_id: task.id.to_string(),
                title: task.title.clone(),
                state: task.state.name().to_owned(),
                error: task.error.clone(),
            };
            if let Err(err) = bus.publish(session_id.clone(), 0, msg).await {
                eprintln!("kernel task event publish failed for {}: {err}", task.id);
            }
        }
    }

    async fn load(&self, id: Uuid) -> Option<Task> {
        self.kernel
            .get_task(&id.to_string())
            .await
            .ok()
            .flatten()
            .and_then(Self::from_record)
    }

    async fn load_all(&self) -> Vec<Task> {
        self.kernel
            .list_tasks(None, None)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(Self::from_record)
            .collect()
    }

    async fn delete(&self, id: Uuid) {
        let _ = self.kernel.delete_task(&id.to_string()).await;
    }
}
#[cfg(test)]
mod kernel_task_store_tests {
    use super::*;

    #[tokio::test]
    async fn tasks_survive_kernel_reopen_via_task_manager() {
        let dir = std::env::temp_dir().join(format!("vikram-tasks-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tasks.db");
        let kernel = vikram_kernel::KernelStore::open(&db_path).await.unwrap();
        let tm = TaskManager::new_with_store(
            EventBus::new(64),
            Arc::new(KernelTaskStore::new(kernel.clone())),
        );
        let task = tm.create("scan downloads", "computer", None).await;
        tm.set_state(task.id, TaskState::Running).await;
        kernel.shutdown().await.unwrap();

        let reopened = vikram_kernel::KernelStore::open(&db_path).await.unwrap();
        let tm2 = TaskManager::new_with_store(
            EventBus::new(64),
            Arc::new(KernelTaskStore::new(reopened.clone())),
        );
        tm2.restore_from_store().await;
        let restored = tm2.get(task.id).await.expect("task restored after reopen");
        assert_eq!(restored.title, "scan downloads");
        assert_eq!(restored.kind, "computer");
        assert_eq!(restored.state, TaskState::Running);
        reopened.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod restart_recovery_tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_tasks_fail_explicitly_and_persist_across_reopen() {
        let dir = std::env::temp_dir().join(format!("vikram-recovery-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tasks.db");
        let kernel = vikram_kernel::KernelStore::open(&db_path).await.unwrap();
        let tm = TaskManager::new_with_store(
            EventBus::new(64),
            Arc::new(KernelTaskStore::new(kernel.clone())),
        );
        let running = tm.create("edit files", "computer", None).await;
        tm.set_state(running.id, TaskState::Running).await;
        let queued = tm.create("wait in line", "voice", None).await;
        let delegated = tm.create("remote job", "delegated", None).await;
        tm.set_state(delegated.id, TaskState::Delegated).await;
        let done = tm.create("finished", "voice", None).await;
        tm.complete(done.id, serde_json::json!({"ok": true})).await;
        kernel.shutdown().await.unwrap();

        let reopened = vikram_kernel::KernelStore::open(&db_path).await.unwrap();
        let tm2 = TaskManager::new_with_store(
            EventBus::new(64),
            Arc::new(KernelTaskStore::new(reopened.clone())),
        );
        tm2.restore_from_store().await;
        let changed = tm2.recover_after_restart().await;
        assert_eq!(changed.len(), 3, "running, queued and delegated must fail");

        for (id, expected) in [
            (running.id, "interrupted by restart"),
            (queued.id, "interrupted by restart"),
            (
                delegated.id,
                "delegated work could not be reattached after restart",
            ),
        ] {
            let t = tm2.get(id).await.unwrap();
            assert_eq!(t.state, TaskState::Failed);
            assert_eq!(t.error.as_deref(), Some(expected));
        }
        let finished = tm2.get(done.id).await.unwrap();
        assert_eq!(
            finished.state,
            TaskState::Completed,
            "terminal tasks untouched"
        );
        assert!(
            tm2.recover_after_restart().await.is_empty(),
            "recovery is idempotent"
        );
        reopened.shutdown().await.unwrap();

        // The explicit failure is durable, not just in memory.
        let again = vikram_kernel::KernelStore::open(&db_path).await.unwrap();
        let record = again
            .get_task(&running.id.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.state, "failed");
        assert_eq!(record.error.as_deref(), Some("interrupted by restart"));
        again.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod task_event_tests {
    use super::*;

    #[tokio::test]
    async fn kernel_task_store_publishes_task_updated_on_the_bus() {
        let dir = std::env::temp_dir().join(format!("vikram-taskev-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let kernel = vikram_kernel::KernelStore::open(&dir.join("tasks.db"))
            .await
            .unwrap();
        let bus = vikram_kernel::EventBus::new(kernel.clone());
        let mut rx = bus.subscribe();
        let tm = TaskManager::new_with_store(
            EventBus::new(64),
            Arc::new(KernelTaskStore::with_bus(
                kernel.clone(),
                bus.clone(),
                "ses-voice",
            )),
        );
        let task = tm.create("clean downloads", "computer", None).await;
        let created = rx.recv().await.unwrap();
        assert_eq!(created.session_id, "ses-voice");
        match created.msg {
            vikram_kernel::EventMsg::TaskUpdated {
                task_id,
                title,
                state,
                ..
            } => {
                assert_eq!(task_id, task.id.to_string());
                assert_eq!(title, "clean downloads");
                assert_eq!(state, "queued");
            }
            other => panic!("expected TaskUpdated, got {other:?}"),
        }
        tm.fail(task.id, "permission denied").await;
        let failed = rx.recv().await.unwrap();
        match failed.msg {
            vikram_kernel::EventMsg::TaskUpdated { state, error, .. } => {
                assert_eq!(state, "failed");
                assert_eq!(error.as_deref(), Some("permission denied"));
            }
            other => panic!("expected TaskUpdated, got {other:?}"),
        }
        kernel.shutdown().await.unwrap();
    }
}
