//! Read-only runtime health checks surfaced by the TUI `/doctor` command.

use std::future::Future;
use std::pin::Pin;

/// Status of a single doctor check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiDoctorStatus {
    Ok,
    Warn,
    Fail,
}

impl TuiDoctorStatus {
    /// Short marker rendered next to a check name.
    pub fn marker(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

/// One read-only doctor check result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiDoctorCheck {
    pub name: String,
    pub status: TuiDoctorStatus,
    pub detail: String,
}

impl TuiDoctorCheck {
    pub fn new(
        name: impl Into<String>,
        status: TuiDoctorStatus,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            status,
            detail: detail.into(),
        }
    }
}

/// Read-only provider of doctor checks.
///
/// The trait exposes no mutation, so the TUI panel can only display results.
/// Repairs stay an explicit CLI-only operation.
pub trait TuiDoctorProvider: Send + Sync {
    fn doctor_checks(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<TuiDoctorCheck>, String>> + Send + '_>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_carries_name_status_and_detail() {
        let check = TuiDoctorCheck::new("database", TuiDoctorStatus::Fail, "cannot open kernel.db");
        assert_eq!(check.name, "database");
        assert_eq!(check.status, TuiDoctorStatus::Fail);
        assert_eq!(check.detail, "cannot open kernel.db");
    }

    #[test]
    fn status_markers_are_distinct() {
        assert_eq!(TuiDoctorStatus::Ok.marker(), "OK");
        assert_eq!(TuiDoctorStatus::Warn.marker(), "WARN");
        assert_eq!(TuiDoctorStatus::Fail.marker(), "FAIL");
    }
}
