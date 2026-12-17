//! Stable process exit codes for the `vikram-os` CLI.

use vikram_kernel::TurnOutcome;
use vikram_loop::LoopError;

use crate::runtime::OsError;

/// Published `vikram-os` process exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// The requested operation completed successfully.
    Success,
    /// The command line was invalid.
    InvalidInvocation,
    /// Configuration or provider setup failed.
    ConfigError,
    /// The run failed or was refused.
    RuntimeFailure,
    /// The run exceeded its timeout.
    Timeout,
    /// The run exceeded a configured limit.
    LimitExceeded,
    /// An unexpected internal error occurred.
    InternalError,
    /// The run was cancelled.
    Cancelled,
    /// Stdout was closed before the output was written.
    BrokenPipe,
}

impl ExitCode {
    /// Numeric code exposed to the operating system.
    pub const fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::InvalidInvocation => 2,
            Self::ConfigError => 3,
            Self::RuntimeFailure => 4,
            Self::Timeout => 6,
            Self::LimitExceeded => 7,
            Self::InternalError => 70,
            Self::Cancelled => 130,
            Self::BrokenPipe => 141,
        }
    }
}

/// Maps a final turn outcome (and an explicit outer-run timeout) to an exit code.
pub fn exit_code_for_outcome(outcome: Option<&TurnOutcome>, timed_out: bool) -> ExitCode {
    if timed_out {
        return ExitCode::Timeout;
    }
    match outcome {
        Some(TurnOutcome::Completed) => ExitCode::Success,
        Some(TurnOutcome::Cancelled) => ExitCode::Cancelled,
        Some(TurnOutcome::BudgetExhausted { .. }) => ExitCode::LimitExceeded,
        Some(TurnOutcome::Refused | TurnOutcome::Failed { .. }) => ExitCode::RuntimeFailure,
        None => ExitCode::InternalError,
    }
}

/// Maps a surfaced application error to an exit code.
pub fn exit_code_for_error(error: &OsError) -> ExitCode {
    match error {
        OsError::Config(_) => ExitCode::ConfigError,
        OsError::Loop(LoopError::Provider(_)) => ExitCode::ConfigError,
        OsError::Loop(LoopError::Timeout(_)) => ExitCode::Timeout,
        OsError::Io(err) if err.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::BrokenPipe,
        _ => ExitCode::InternalError,
    }
}
