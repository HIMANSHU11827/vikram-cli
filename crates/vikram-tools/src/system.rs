//! System environment and toolchain diagnostics tool (`system.info`).

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

const CHECKED_TOOLS: &[&str] = &[
    "git",
    "cargo",
    "rustc",
    "python3",
    "node",
    "grim",
    "hyprctl",
    "wtype",
    "ydotool",
    "scrot",
    "xdotool",
    "google-chrome-stable",
    "chromium",
];

#[derive(Debug, Default)]
struct MemInfo {
    total_kib: Option<u64>,
    available_kib: Option<u64>,
}

fn parse_meminfo_kib(rest: &str) -> Option<u64> {
    rest.split_whitespace().next()?.parse::<u64>().ok()
}

fn read_meminfo() -> MemInfo {
    let Ok(contents) = std::fs::read_to_string("/proc/meminfo") else {
        return MemInfo::default();
    };
    let mut info = MemInfo::default();
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            info.total_kib = parse_meminfo_kib(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            info.available_kib = parse_meminfo_kib(rest);
        }
    }
    info
}

fn format_kib(kib: u64) -> String {
    let mib = kib as f64 / 1024.0;
    if mib >= 1024.0 {
        format!("{:.2} GiB ({:.0} MiB)", mib / 1024.0, mib)
    } else {
        format!("{mib:.0} MiB")
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Reports host OS, architecture, CPU threads, memory, display environment,
/// workspace path, and available CLI tools (`system.info`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemInfoTool;

#[async_trait]
impl Tool for SystemInfoTool {
    fn name(&self) -> &str {
        "system.info"
    }

    fn description(&self) -> &str {
        "Report host OS, architecture, CPU thread count, memory totals from /proc/meminfo (null when unavailable), display variables (WAYLAND_DISPLAY, DISPLAY, HYPRLAND_INSTANCE_SIGNATURE), workspace path, and PATH availability of common CLI tools (git, cargo, rustc, python3, node, desktop/browser tools). Use before invoking desktop, browser, or toolchain commands to confirm a binary exists; skip for inspecting workspace files."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let cpu_threads = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let mem = read_meminfo();

        let mut tools = Map::new();
        for &bin in CHECKED_TOOLS {
            let val = match find_in_path(bin) {
                Some(path) => Value::String(path.display().to_string()),
                None => Value::Null,
            };
            tools.insert(bin.to_owned(), val);
        }

        let out = json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "cpu_threads": cpu_threads,
            "memory": {
                "total": mem.total_kib.map(format_kib),
                "available": mem.available_kib.map(format_kib),
                "total_kib": mem.total_kib,
                "available_kib": mem.available_kib,
            },
            "workspace": ctx.workspace_root.display().to_string(),
            "display": {
                "WAYLAND_DISPLAY": std::env::var("WAYLAND_DISPLAY").ok(),
                "DISPLAY": std::env::var("DISPLAY").ok(),
                "HYPRLAND_INSTANCE_SIGNATURE": std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok(),
            },
            "tools": tools,
        });

        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore, now_ms};
    use vikram_loop::{FileStampTracker, PathLockTable};

    #[tokio::test]
    async fn system_info_returns_structured_os_arch_and_cpu() {
        let dir = TempDir::new().unwrap();
        let store = KernelStore::open(dir.path().join("kernel.db"))
            .await
            .unwrap();
        let now = now_ms();
        let ctx = ToolContext {
            session_id: "ses-sysinfo-test".to_owned(),
            step_seq: 1,
            workspace_root: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease: CapabilityLease::new_root(now, now + 60_000, None, Vec::new(), false, 1),
            pre_approved: false,
        };

        let out = SystemInfoTool.execute(json!({}), ctx).await.unwrap();
        assert!(!out.is_error);
        assert!(!out.text.trim().is_empty());

        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(
            parsed.get("os").and_then(Value::as_str),
            Some(std::env::consts::OS)
        );
        assert_eq!(
            parsed.get("arch").and_then(Value::as_str),
            Some(std::env::consts::ARCH)
        );
        assert!(
            parsed
                .get("cpu_threads")
                .and_then(Value::as_u64)
                .is_some_and(|n| n >= 1)
        );
        assert!(parsed.get("tools").and_then(Value::as_object).is_some());
    }
}
