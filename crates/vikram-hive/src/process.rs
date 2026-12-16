//! Bounded, time-limited child process capture shared by hive git/verification commands.

use std::fmt;
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Default per-command wall-clock budget for hive-internal helper commands.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum number of bytes retained per output stream.
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 16 * 1024;

/// Captured output for a completed bounded command.
#[derive(Debug)]
pub struct BoundedCommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Failure mode for [`run_bounded_command`].
#[derive(Debug)]
pub enum BoundedCommandError {
    Timeout(Duration),
    Io(std::io::Error),
}

impl fmt::Display for BoundedCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout(timeout) => write!(f, "timed out after {}ms", timeout.as_millis()),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for BoundedCommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Timeout(_) => None,
            Self::Io(err) => Some(err),
        }
    }
}

impl From<std::io::Error> for BoundedCommandError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Spawns `command`, drains both output streams while retaining at most `max_output_bytes`
/// per stream, and kills the child if it exceeds `timeout`.
pub async fn run_bounded_command(
    mut command: Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<BoundedCommandOutput, BoundedCommandError> {
    command.kill_on_drop(true);
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn()?;

    let cap = max_output_bytes.max(1);
    let stdout_task = tokio::spawn(read_capped(child.stdout.take(), cap));
    let stderr_task = tokio::spawn(read_capped(child.stderr.take(), cap));

    let deadline = tokio::time::Instant::now() + timeout;
    let status = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            let _ = child.start_kill();
            stdout_task.abort();
            stderr_task.abort();
            return Err(err.into());
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(BoundedCommandError::Timeout(timeout));
        }
    };

    let stdout = match tokio::time::timeout_at(deadline, stdout_task).await {
        Ok(Ok(Ok(value))) => value,
        Ok(Ok(Err(err))) => return Err(err.into()),
        Ok(Err(err)) => return Err(std::io::Error::other(err).into()),
        Err(_) => {
            stderr_task.abort();
            return Err(BoundedCommandError::Timeout(timeout));
        }
    };
    let stderr = match tokio::time::timeout_at(deadline, stderr_task).await {
        Ok(Ok(Ok(value))) => value,
        Ok(Ok(Err(err))) => return Err(err.into()),
        Ok(Err(err)) => return Err(std::io::Error::other(err).into()),
        Err(_) => return Err(BoundedCommandError::Timeout(timeout)),
    };

    let (stdout, stdout_truncated) = stdout;
    let (stderr, stderr_truncated) = stderr;
    Ok(BoundedCommandOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

async fn read_capped<R>(reader: Option<R>, cap: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return Ok((Vec::new(), false));
    };
    let mut retained = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(retained.len());
        if room == 0 {
            truncated = true;
            continue;
        }
        let take = room.min(n);
        retained.extend_from_slice(&chunk[..take]);
        if take < n {
            truncated = true;
        }
    }
    Ok((retained, truncated))
}
