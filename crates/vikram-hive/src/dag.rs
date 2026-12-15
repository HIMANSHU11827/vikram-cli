//! Dependency-aware task DAG with cycle detection and readiness scheduling.

use crate::{HiveError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Lifecycle state of a task in a [`TaskGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Verifying,
    Merged,
    Failed { reason: String },
}

/// A unit of work assigned to a Hive member with explicit dependencies and write scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiveTask {
    pub id: String,
    pub title: String,
    pub member_id: String,
    pub prompt: String,
    pub depends_on: Vec<String>,
    pub writable_paths: Vec<PathBuf>,
    pub status: TaskStatus,
}

impl HiveTask {
    /// Creates a new `Pending` task with no dependencies or writable paths.
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        member_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            member_id: member_id.into(),
            prompt: prompt.into(),
            depends_on: Vec::new(),
            writable_paths: Vec::new(),
            status: TaskStatus::Pending,
        }
    }

    /// Sets upstream task IDs that must reach `Merged` before this task becomes ready.
    pub fn with_depends_on(mut self, depends_on: Vec<String>) -> Self {
        self.depends_on = depends_on;
        self
    }

    /// Sets repository paths this task intends to modify.
    pub fn with_writable_paths(mut self, writable_paths: Vec<PathBuf>) -> Self {
        self.writable_paths = writable_paths;
        self
    }
}

/// Directed acyclic graph of [`HiveTask`] items with deterministic insertion ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGraph {
    order: Vec<String>,
    tasks: HashMap<String, HiveTask>,
}

impl TaskGraph {
    /// Creates an empty [`TaskGraph`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a task to the graph, rejecting empty or duplicate task IDs.
    pub fn add_task(&mut self, task: HiveTask) -> Result<()> {
        if task.id.trim().is_empty() {
            return Err(HiveError::InvalidInput(
                "task id must not be empty".to_owned(),
            ));
        }
        if self.tasks.contains_key(&task.id) {
            return Err(HiveError::InvalidInput(format!(
                "duplicate task id `{}`",
                task.id
            )));
        }
        let id = task.id.clone();
        self.order.push(id.clone());
        self.tasks.insert(id, task);
        Ok(())
    }

    /// Returns a task by ID if present.
    pub fn get(&self, id: &str) -> Option<&HiveTask> {
        self.tasks.get(id)
    }

    /// Returns all tasks in deterministic insertion order.
    pub fn tasks(&self) -> Vec<&HiveTask> {
        self.order
            .iter()
            .filter_map(|id| self.tasks.get(id))
            .collect()
    }

    /// Verifies all `depends_on` references exist and the graph contains no cycles via 3-color DFS.
    pub fn validate_acyclic(&self) -> Result<()> {
        for id in &self.order {
            let task = &self.tasks[id];
            for dep in &task.depends_on {
                if !self.tasks.contains_key(dep) {
                    return Err(HiveError::InvalidInput(format!(
                        "task `{}` depends on unknown task `{dep}`",
                        task.id
                    )));
                }
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Color {
            Visiting,
            Visited,
        }

        fn dfs<'a>(
            node: &'a str,
            tasks: &'a HashMap<String, HiveTask>,
            colors: &mut HashMap<&'a str, Color>,
        ) -> Result<()> {
            match colors.get(node).copied() {
                Some(Color::Visited) => return Ok(()),
                Some(Color::Visiting) => {
                    return Err(HiveError::CycleDetected(format!(
                        "dependency cycle detected at task `{node}`"
                    )));
                }
                None => {}
            }

            colors.insert(node, Color::Visiting);
            if let Some(task) = tasks.get(node) {
                for dep in &task.depends_on {
                    dfs(dep.as_str(), tasks, colors)?;
                }
            }
            colors.insert(node, Color::Visited);
            Ok(())
        }

        let mut colors = HashMap::with_capacity(self.tasks.len());
        for id in &self.order {
            dfs(id.as_str(), &self.tasks, &mut colors)?;
        }
        Ok(())
    }

    /// Returns all `Pending` tasks whose dependencies are all `Merged`, in insertion order.
    pub fn ready_tasks(&self) -> Vec<&HiveTask> {
        self.order
            .iter()
            .filter_map(|id| self.tasks.get(id))
            .filter(|task| {
                task.status == TaskStatus::Pending
                    && task.depends_on.iter().all(|dep| {
                        self.tasks
                            .get(dep)
                            .is_some_and(|d| d.status == TaskStatus::Merged)
                    })
            })
            .collect()
    }

    /// Marks a task as `Running`.
    pub fn mark_running(&mut self, id: &str) -> Result<()> {
        let task = self.task_mut(id)?;
        if task.status != TaskStatus::Pending {
            return Err(HiveError::InvalidInput(format!(
                "task `{id}` cannot transition to Running from {:?}",
                task.status
            )));
        }
        task.status = TaskStatus::Running;
        Ok(())
    }

    /// Marks a task as `Verifying`.
    pub fn mark_verifying(&mut self, id: &str) -> Result<()> {
        let task = self.task_mut(id)?;
        if task.status != TaskStatus::Running {
            return Err(HiveError::InvalidInput(format!(
                "task `{id}` cannot transition to Verifying from {:?}",
                task.status
            )));
        }
        task.status = TaskStatus::Verifying;
        Ok(())
    }

    /// Marks a task as `Merged`.
    pub fn mark_merged(&mut self, id: &str) -> Result<()> {
        let task = self.task_mut(id)?;
        if !matches!(task.status, TaskStatus::Running | TaskStatus::Verifying) {
            return Err(HiveError::InvalidInput(format!(
                "task `{id}` cannot transition to Merged from {:?}",
                task.status
            )));
        }
        task.status = TaskStatus::Merged;
        Ok(())
    }

    /// Marks a task as `Failed` with the given reason.
    pub fn mark_failed(&mut self, id: &str, reason: impl Into<String>) -> Result<()> {
        let task = self.task_mut(id)?;
        task.status = TaskStatus::Failed {
            reason: reason.into(),
        };
        Ok(())
    }

    /// Marks any `Pending` tasks blocked by a `Failed` transitive dependency as `Failed`.
    /// Returns the IDs of tasks transitioned to `Failed`.
    pub fn fail_blocked_tasks(&mut self) -> Vec<String> {
        let mut failed_ids: HashSet<String> = self
            .tasks
            .values()
            .filter(|t| matches!(t.status, TaskStatus::Failed { .. }))
            .map(|t| t.id.clone())
            .collect();

        let mut newly_failed = Vec::new();
        loop {
            let mut progressed = false;
            for id in &self.order {
                let should_fail = self.tasks.get(id).is_some_and(|t| {
                    t.status == TaskStatus::Pending
                        && t.depends_on.iter().any(|dep| failed_ids.contains(dep))
                });
                if should_fail {
                    if let Some(t) = self.tasks.get_mut(id) {
                        t.status = TaskStatus::Failed {
                            reason: "blocked by failed upstream dependency".to_owned(),
                        };
                    }
                    failed_ids.insert(id.clone());
                    newly_failed.push(id.clone());
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        newly_failed
    }

    /// Returns `true` when every task is in a terminal state (`Merged` or `Failed`).
    pub fn is_complete(&self) -> bool {
        self.tasks
            .values()
            .all(|t| matches!(t.status, TaskStatus::Merged | TaskStatus::Failed { .. }))
    }

    /// Returns `true` when every task in the graph is `Merged`.
    pub fn all_merged(&self) -> bool {
        self.tasks.values().all(|t| t.status == TaskStatus::Merged)
    }

    fn task_mut(&mut self, id: &str) -> Result<&mut HiveTask> {
        self.tasks
            .get_mut(id)
            .ok_or_else(|| HiveError::NotFound(format!("task `{id}` not found")))
    }
}
