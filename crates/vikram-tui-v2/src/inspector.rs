//! Read-only unified runtime inspector surfaced by the TUI `/inspect` command.

use std::future::Future;
use std::pin::Pin;

/// Runtime surfaces reported by the unified inspector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiRuntimeSurface {
    Skills,
    Hooks,
    McpServers,
    CronJobs,
    BackgroundTasks,
    Memory,
    Goals,
}

impl TuiRuntimeSurface {
    /// Human-readable surface label rendered in the inspector.
    pub fn label(self) -> &'static str {
        match self {
            Self::Skills => "Skills",
            Self::Hooks => "Hooks",
            Self::McpServers => "MCP servers",
            Self::CronJobs => "Cron jobs",
            Self::BackgroundTasks => "Background tasks",
            Self::Memory => "Memory",
            Self::Goals => "Goals",
        }
    }

    /// Every inspected surface, in display order.
    pub fn all() -> &'static [TuiRuntimeSurface] {
        &[
            Self::Skills,
            Self::Hooks,
            Self::McpServers,
            Self::CronJobs,
            Self::BackgroundTasks,
            Self::Goals,
            Self::Memory,
        ]
    }
}

/// Status of one runtime entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiRuntimeInspectorStatus {
    Active,
    Waiting,
    Failed,
    Idle,
}

impl TuiRuntimeInspectorStatus {
    /// Short marker rendered next to an entry name.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Waiting => "WAITING",
            Self::Failed => "FAILED",
            Self::Idle => "IDLE",
        }
    }
}

/// One runtime entry inside an inspected surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiRuntimeInspectorEntry {
    pub surface: TuiRuntimeSurface,
    pub name: String,
    pub status: TuiRuntimeInspectorStatus,
    pub detail: String,
}

impl TuiRuntimeInspectorEntry {
    pub fn new(
        surface: TuiRuntimeSurface,
        name: impl Into<String>,
        status: TuiRuntimeInspectorStatus,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            surface,
            name: name.into(),
            status,
            detail: detail.into(),
        }
    }
}

/// Whole runtime state returned by the inspector provider in a single call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiRuntimeInspectorSnapshot {
    pub entries: Vec<TuiRuntimeInspectorEntry>,
}

impl TuiRuntimeInspectorSnapshot {
    pub fn new(entries: Vec<TuiRuntimeInspectorEntry>) -> Self {
        Self { entries }
    }

    /// Entries belonging to one surface, in snapshot order.
    pub fn entries_for(&self, surface: TuiRuntimeSurface) -> Vec<&TuiRuntimeInspectorEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.surface == surface)
            .collect()
    }
}

/// Read-only provider of the unified runtime inspector snapshot.
///
/// The trait returns every inspected surface in one call and exposes no
/// mutation, so the inspector panel can only display runtime state.
pub trait TuiRuntimeInspectorProvider: Send + Sync {
    fn runtime_inspector_snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TuiRuntimeInspectorSnapshot, String>> + Send + '_>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_carries_surface_name_status_and_detail() {
        let entry = TuiRuntimeInspectorEntry::new(
            TuiRuntimeSurface::BackgroundTasks,
            "build-42",
            TuiRuntimeInspectorStatus::Failed,
            "exit code 1",
        );
        assert_eq!(entry.surface, TuiRuntimeSurface::BackgroundTasks);
        assert_eq!(entry.name, "build-42");
        assert_eq!(entry.status, TuiRuntimeInspectorStatus::Failed);
        assert_eq!(entry.detail, "exit code 1");
    }

    #[test]
    fn status_markers_are_distinct() {
        assert_eq!(TuiRuntimeInspectorStatus::Active.marker(), "ACTIVE");
        assert_eq!(TuiRuntimeInspectorStatus::Waiting.marker(), "WAITING");
        assert_eq!(TuiRuntimeInspectorStatus::Failed.marker(), "FAILED");
        assert_eq!(TuiRuntimeInspectorStatus::Idle.marker(), "IDLE");
    }

    #[test]
    fn snapshot_groups_entries_by_surface() {
        let snapshot = TuiRuntimeInspectorSnapshot::new(vec![
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Skills,
                "pdf",
                TuiRuntimeInspectorStatus::Idle,
                "ready",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Memory,
                "notes",
                TuiRuntimeInspectorStatus::Active,
                "12 entries",
            ),
            TuiRuntimeInspectorEntry::new(
                TuiRuntimeSurface::Skills,
                "sql",
                TuiRuntimeInspectorStatus::Idle,
                "ready",
            ),
        ]);
        assert_eq!(snapshot.entries_for(TuiRuntimeSurface::Skills).len(), 2);
        assert_eq!(snapshot.entries_for(TuiRuntimeSurface::Memory).len(), 1);
        assert!(snapshot.entries_for(TuiRuntimeSurface::Hooks).is_empty());
    }

    #[test]
    fn every_surface_has_a_label() {
        for surface in TuiRuntimeSurface::all() {
            assert!(!surface.label().is_empty());
        }
        assert_eq!(TuiRuntimeSurface::all().len(), 7);
    }
}
