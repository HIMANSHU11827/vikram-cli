//! Polyglot workspace verification runner wired into both the agent loop's `StopChain`
//! (`VerifyRunner`) and the hive serial merge integrator (`WorkspaceCheck`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use tokio::process::Command;
use vikram_hive::{
    BoundedCommandError, MAX_COMMAND_OUTPUT_BYTES, WorkspaceCheck, run_bounded_command,
};
use vikram_loop::{GoalCheckRunner, LoopError, VerifyResult, VerifyRunner};
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Default wall-clock budget for one verification invocation.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Deserialize)]
struct CustomVerifyConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
}

/// Polyglot workspace verifier (supports `.vikram/verify.json`, Rust `cargo check`,
/// TypeScript `tsc --noEmit`, Python `py_compile`, and Go `go vet`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CargoCheckRunner {
    sandbox_profile: SandboxProfile,
    pub timeout: Option<Duration>,
}

impl CargoCheckRunner {
    /// Creates a verifier whose commands run under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            sandbox_profile,
            timeout: None,
        }
    }

    fn budget(&self) -> Duration {
        self.timeout.unwrap_or(VERIFY_TIMEOUT)
    }
}

#[async_trait]
impl VerifyRunner for CargoCheckRunner {
    async fn verify(
        &self,
        workspace_root: &Path,
        edited_paths: &[PathBuf],
    ) -> Result<VerifyResult, LoopError> {
        if edited_paths.is_empty() {
            return Ok(VerifyResult {
                passed: true,
                skipped: true,
                summary: "no edited paths to verify".to_owned(),
            });
        }

        if let Some(custom) = load_custom_verify(workspace_root) {
            let arg_refs: Vec<&str> = custom.args.iter().map(String::as_str).collect();
            return Ok(run_verify_cmd(
                workspace_root,
                &custom.command,
                &arg_refs,
                self.sandbox_profile,
                self.budget(),
                &custom.command,
            )
            .await);
        }

        let has_ext = |exts: &[&str]| {
            edited_paths.iter().any(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
            })
        };

        if has_ext(&["rs", "toml"]) && workspace_root.join("Cargo.toml").exists() {
            return Ok(run_cargo_check(workspace_root, self.sandbox_profile, self.budget()).await);
        }

        if has_ext(&["ts", "tsx"])
            && workspace_root.join("tsconfig.json").exists()
            && which_exists("npx")
        {
            return Ok(run_verify_cmd(
                workspace_root,
                "npx",
                &["--no-install", "tsc", "--noEmit"],
                self.sandbox_profile,
                self.budget(),
                "tsc --noEmit",
            )
            .await);
        }

        let py_files: Vec<String> = edited_paths
            .iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("py"))
                    && p.is_file()
            })
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if !py_files.is_empty() && which_exists("python3") {
            let mut args: Vec<&str> = vec!["-m", "py_compile"];
            args.extend(py_files.iter().map(String::as_str));
            return Ok(run_verify_cmd(
                workspace_root,
                "python3",
                &args,
                self.sandbox_profile,
                self.budget(),
                "python3 py_compile",
            )
            .await);
        }

        if has_ext(&["go"]) && workspace_root.join("go.mod").exists() && which_exists("go") {
            return Ok(run_verify_cmd(
                workspace_root,
                "go",
                &["vet", "./..."],
                self.sandbox_profile,
                self.budget(),
                "go vet",
            )
            .await);
        }

        Ok(VerifyResult {
            passed: true,
            skipped: true,
            summary: format!(
                "skipped verification: no matching checker for {} edited path(s)",
                edited_paths.len()
            ),
        })
    }
}

/// Verification runner that executes one operator-supplied shell command
/// (`vikram-os run --verify-command <CMD>`) instead of the built-in checkers.
#[derive(Debug, Clone)]
pub struct CommandVerifyRunner {
    command: String,
    sandbox_profile: SandboxProfile,
    pub timeout: Option<Duration>,
}

impl CommandVerifyRunner {
    /// Creates a verifier that runs `command` through the platform shell under `sandbox_profile`.
    pub fn new(sandbox_profile: SandboxProfile, command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            sandbox_profile,
            timeout: None,
        }
    }

    fn budget(&self) -> Duration {
        self.timeout.unwrap_or(VERIFY_TIMEOUT)
    }
}

#[async_trait]
impl VerifyRunner for CommandVerifyRunner {
    async fn verify(
        &self,
        workspace_root: &Path,
        edited_paths: &[PathBuf],
    ) -> Result<VerifyResult, LoopError> {
        if edited_paths.is_empty() {
            return Ok(VerifyResult {
                passed: true,
                skipped: true,
                summary: "no edited paths to verify".to_owned(),
            });
        }
        Ok(run_verify_command(
            workspace_root,
            &self.command,
            self.sandbox_profile,
            self.budget(),
        )
        .await)
    }
}

/// Harness runner executing a goal's declarative `check` command in the workspace sandbox.
#[derive(Debug, Clone)]
pub struct CommandGoalCheckRunner {
    sandbox_profile: SandboxProfile,
    pub timeout: Option<Duration>,
}

impl CommandGoalCheckRunner {
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self {
            sandbox_profile,
            timeout: None,
        }
    }

    fn budget(&self) -> Duration {
        self.timeout.unwrap_or(VERIFY_TIMEOUT)
    }
}

#[async_trait]
impl GoalCheckRunner for CommandGoalCheckRunner {
    fn checker_identity(&self) -> &str {
        "goal-command-check"
    }

    async fn run_goal_check(
        &self,
        workspace_root: &Path,
        check: &str,
    ) -> Result<VerifyResult, LoopError> {
        Ok(run_verify_command(workspace_root, check, self.sandbox_profile, self.budget()).await)
    }
}

#[async_trait]
impl WorkspaceCheck for CargoCheckRunner {
    async fn verify(&self, repo_root: &Path) -> std::result::Result<(), String> {
        let result = if let Some(custom) = load_custom_verify(repo_root) {
            let arg_refs: Vec<&str> = custom.args.iter().map(String::as_str).collect();
            run_verify_cmd(
                repo_root,
                &custom.command,
                &arg_refs,
                self.sandbox_profile,
                self.budget(),
                &custom.command,
            )
            .await
        } else if repo_root.join("Cargo.toml").exists() {
            run_cargo_check(repo_root, self.sandbox_profile, self.budget()).await
        } else if repo_root.join("tsconfig.json").exists() && which_exists("npx") {
            run_verify_cmd(
                repo_root,
                "npx",
                &["--no-install", "tsc", "--noEmit"],
                self.sandbox_profile,
                self.budget(),
                "tsc --noEmit",
            )
            .await
        } else if repo_root.join("go.mod").exists() && which_exists("go") {
            run_verify_cmd(
                repo_root,
                "go",
                &["vet", "./..."],
                self.sandbox_profile,
                self.budget(),
                "go vet",
            )
            .await
        } else {
            return Ok(());
        };

        if result.passed && !result.skipped {
            Ok(())
        } else if result.passed {
            // A skipped check means no checker produced a verdict. Reporting the merge as
            // verified in that case is exactly the false pass this gate exists to prevent.
            Err(format!("workspace check skipped: {}", result.summary))
        } else {
            Err(result.summary)
        }
    }
}

/// Why `program` cannot produce a real verdict under `sandbox`, if it cannot.
///
/// Refusing before the spawn matters: a hidden toolchain fails inside bwrap with
/// `execvp: No such file or directory`, which the loop reports as a verification failure and
/// tries to "fix" by editing code that was never the problem.
fn refusal(
    sandbox: &Sandbox,
    profile: SandboxProfile,
    workspace_root: &Path,
    program: &str,
) -> Option<String> {
    if profile == SandboxProfile::Off {
        return None;
    }
    const HINT: &str = "rerun with `--sandbox build` (or `--sandbox off`) to verify builds";
    // Rustup and the Go toolchain keep the compiler, the registry cache and the build cache
    // under `$HOME`; `Strict` replaces `$HOME` with an empty tmpfs and unshares the network.
    if profile == SandboxProfile::Strict && matches!(program, "cargo" | "rustc" | "go") {
        return Some(format!(
            "refused: the `{program}` toolchain and its caches live under $HOME, which the \
             `{}` sandbox hides and cannot reach the network; {HINT}",
            profile.as_str()
        ));
    }
    let resolved = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })?;
    (!sandbox.rules_for(workspace_root).allows_read(&resolved)).then(|| {
        format!(
            "refused: `{program}` resolves to {}, which the `{}` sandbox hides; {HINT}",
            resolved.display(),
            profile.as_str()
        )
    })
}

fn load_custom_verify(workspace_root: &Path) -> Option<CustomVerifyConfig> {
    let raw = std::fs::read_to_string(workspace_root.join(".vikram").join("verify.json")).ok()?;
    let cfg: CustomVerifyConfig = serde_json::from_str(&raw).ok()?;
    (!cfg.command.trim().is_empty()).then_some(cfg)
}

fn which_exists(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
}

async fn run_cargo_check(
    workspace_root: &Path,
    sandbox_profile: SandboxProfile,
    timeout: Duration,
) -> VerifyResult {
    run_verify_cmd(
        workspace_root,
        "cargo",
        &["check", "--quiet"],
        sandbox_profile,
        timeout,
        "cargo check",
    )
    .await
}

/// Runs `command` through the platform shell with the same sandbox wrap, bounded capture,
/// and scrubbed environment as the built-in checkers.
async fn run_verify_command(
    workspace_root: &Path,
    command: &str,
    sandbox_profile: SandboxProfile,
    timeout: Duration,
) -> VerifyResult {
    #[cfg(windows)]
    let (program, args) = ("cmd", ["/C", command]);
    #[cfg(not(windows))]
    let (program, args) = ("sh", ["-c", command]);
    run_verify_cmd(
        workspace_root,
        program,
        &args,
        sandbox_profile,
        timeout,
        "verify command",
    )
    .await
}

async fn run_verify_cmd(
    workspace_root: &Path,
    program: &str,
    args: &[&str],
    sandbox_profile: SandboxProfile,
    timeout: Duration,
    label: &str,
) -> VerifyResult {
    let sandbox =
        Sandbox::detect_with_profile(sandbox_profile, sandbox_profile.wants_network(), Vec::new());
    if let Some(reason) = refusal(&sandbox, sandbox_profile, workspace_root, program) {
        return VerifyResult {
            passed: true,
            skipped: true,
            summary: format!("{label} {reason}"),
        };
    }
    let mut std_command = std::process::Command::new(program);
    std_command.args(args).current_dir(workspace_root);
    if let Err(err) = sandbox.wrap_command_enforced(&mut std_command, workspace_root) {
        return VerifyResult {
            passed: false,
            skipped: false,
            summary: format!("{label} refused: confinement unavailable ({err})"),
        };
    }
    sandbox.apply_scrubbed_env(&mut std_command, workspace_root);
    let outcome = run_bounded_command(
        Command::from(std_command),
        timeout,
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await;

    match outcome {
        Err(BoundedCommandError::Timeout(_)) => VerifyResult {
            passed: false,
            skipped: false,
            summary: format!("{label} timed out after {}s", timeout.as_secs()),
        },
        Err(BoundedCommandError::Io(err)) => VerifyResult {
            passed: false,
            skipped: false,
            summary: format!("failed to spawn {label}: {err}"),
        },
        Ok(output) => {
            if output.status.success() {
                VerifyResult {
                    passed: true,
                    skipped: false,
                    summary: format!("{label} passed"),
                }
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                let combined = if stderr.trim().is_empty() {
                    stdout
                } else {
                    stderr
                };
                let suffix = if output.stderr_truncated || output.stdout_truncated {
                    " [output truncated]"
                } else {
                    ""
                };
                VerifyResult {
                    passed: false,
                    skipped: false,
                    summary: format!(
                        "{label} failed ({}): {}{suffix}",
                        output.status,
                        tail(&combined, 4_000)
                    ),
                }
            }
        }
    }
}

fn tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim().to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", text[start..].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_never_splits_utf8_boundaries() {
        let text = format!("{}é", "a".repeat(100));
        let out = tail(&text, 10);
        assert!(out.starts_with('…'));
        assert!(out.ends_with('é'));
    }

    #[tokio::test]
    async fn empty_edits_pass_without_spawning_cargo() {
        let runner = CargoCheckRunner::new(SandboxProfile::Off);
        let result = VerifyRunner::verify(&runner, Path::new("/nonexistent-workspace"), &[])
            .await
            .unwrap();
        assert!(result.passed);
        assert!(result.skipped);
        assert!(result.summary.contains("no edited paths"));
    }

    #[tokio::test]
    async fn non_rust_edits_skip_cargo() {
        let runner = CargoCheckRunner::new(SandboxProfile::Off);
        let dir = tempfile::TempDir::new().unwrap();
        let result = VerifyRunner::verify(&runner, dir.path(), &[dir.path().join("README.md")])
            .await
            .unwrap();
        assert!(result.passed);
        assert!(result.skipped);
        assert!(result.summary.contains("skipped verification"));
    }

    #[tokio::test]
    async fn python_edits_verify_syntax_pass_and_fail() {
        let runner = CargoCheckRunner::new(SandboxProfile::Off);
        let dir = tempfile::TempDir::new().unwrap();
        let py_file = dir.path().join("ok.py");
        std::fs::write(&py_file, "def add(a, b):\n    return a + b\n").unwrap();

        let pass = VerifyRunner::verify(&runner, dir.path(), std::slice::from_ref(&py_file))
            .await
            .unwrap();
        assert!(
            pass.passed,
            "expected py_compile pass, got: {}",
            pass.summary
        );
        assert!(!pass.skipped, "executed checker pass must not be skipped");

        std::fs::write(&py_file, "def broken(:\n    pass\n").unwrap();
        let fail = VerifyRunner::verify(&runner, dir.path(), &[py_file])
            .await
            .unwrap();
        assert!(!fail.passed, "expected py_compile fail");
    }

    #[tokio::test]
    async fn custom_verify_json_runs_configured_command() {
        let runner = CargoCheckRunner::new(SandboxProfile::Off);
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".vikram")).unwrap();
        std::fs::write(
            dir.path().join(".vikram").join("verify.json"),
            r#"{"command":"sh","args":["-c","exit 0"]}"#,
        )
        .unwrap();

        let res = VerifyRunner::verify(&runner, dir.path(), &[dir.path().join("app.txt")])
            .await
            .unwrap();
        assert!(res.passed, "unexpected failure: {}", res.summary);
        assert!(res.summary.contains("passed"));
    }

    #[tokio::test]
    async fn custom_verify_times_out_and_bounds_large_output() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".vikram")).unwrap();

        let mut runner = CargoCheckRunner::new(SandboxProfile::Off);
        runner.timeout = Some(Duration::from_millis(150));
        std::fs::write(
            dir.path().join(".vikram").join("verify.json"),
            r#"{"command":"sh","args":["-c","sleep 5"]}"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let res = VerifyRunner::verify(&runner, dir.path(), &[dir.path().join("app.txt")])
            .await
            .unwrap();
        assert!(!res.passed);
        assert!(res.summary.contains("timed out"), "got: {}", res.summary);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "verifier must time out promptly"
        );

        let mut noisy = CargoCheckRunner::new(SandboxProfile::Off);
        noisy.timeout = Some(Duration::from_secs(10));
        std::fs::write(
            dir.path().join(".vikram").join("verify.json"),
            r#"{"command":"sh","args":["-c","head -c 65536 /dev/zero | tr '\\0' x >&2; exit 1"]}"#,
        )
        .unwrap();
        let res = VerifyRunner::verify(&noisy, dir.path(), &[dir.path().join("app.txt")])
            .await
            .unwrap();
        assert!(!res.passed);
        assert!(
            res.summary.len() < 8 * 1024,
            "verify summary must stay bounded, got {} bytes",
            res.summary.len()
        );
        assert!(
            res.summary.contains("[output truncated]"),
            "large output should be reported as truncated: {}",
            res.summary
        );
    }

    #[tokio::test]
    async fn command_verify_runner_runs_the_supplied_shell_command() {
        let runner = CommandVerifyRunner::new(SandboxProfile::Off, "exit 0");
        let dir = tempfile::TempDir::new().unwrap();
        let res = VerifyRunner::verify(&runner, dir.path(), &[dir.path().join("app.txt")])
            .await
            .unwrap();
        assert!(res.passed, "unexpected failure: {}", res.summary);
        assert!(!res.skipped, "executed checker pass must not be skipped");
        assert!(res.summary.contains("passed"), "got: {}", res.summary);

        let failing = CommandVerifyRunner::new(SandboxProfile::Off, "echo boom >&2; exit 3");
        let res = VerifyRunner::verify(&failing, dir.path(), &[dir.path().join("app.txt")])
            .await
            .unwrap();
        assert!(!res.passed, "a non-zero exit must fail verification");
        assert!(res.summary.contains("boom"), "got: {}", res.summary);
    }

    #[tokio::test]
    async fn command_verify_runner_skips_without_edited_paths() {
        let runner = CommandVerifyRunner::new(SandboxProfile::Off, "exit 0");
        let res = VerifyRunner::verify(&runner, Path::new("/nonexistent-workspace"), &[])
            .await
            .unwrap();
        assert!(res.passed);
        assert!(res.skipped);
    }

    #[test]
    fn strict_refuses_the_rust_toolchain_and_names_the_way_out() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Strict, false, Vec::new());
        let reason = refusal(&sandbox, SandboxProfile::Strict, Path::new("/ws"), "cargo")
            .expect("strict must refuse");
        assert!(reason.contains("--sandbox build"), "got: {reason}");
    }

    #[test]
    fn build_and_off_profiles_allow_the_rust_toolchain() {
        for profile in [SandboxProfile::Build, SandboxProfile::Off] {
            let sandbox =
                Sandbox::detect_with_profile(profile, profile.wants_network(), Vec::new());
            let reason = refusal(&sandbox, profile, Path::new("/ws"), "cargo");
            assert!(
                reason.is_none(),
                "{profile:?} must allow cargo verification: {reason:?}"
            );
        }
    }

    #[tokio::test]
    async fn strict_rust_verification_skips_instead_of_failing_the_edit() {
        let runner = CargoCheckRunner::new(SandboxProfile::Strict);
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn ok() {}\n").unwrap();

        let result = VerifyRunner::verify(&runner, dir.path(), std::slice::from_ref(&file))
            .await
            .unwrap();
        assert!(result.skipped, "a refused check must not claim to have run");
        assert!(
            result.summary.contains("--sandbox build"),
            "got: {}",
            result.summary
        );
    }

    #[tokio::test]
    async fn merge_check_fails_closed_when_the_profile_cannot_verify() {
        let check = CargoCheckRunner::new(SandboxProfile::Strict);
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        let err = WorkspaceCheck::verify(&check, dir.path())
            .await
            .expect_err("a merge must never pass on a check that did not run");
        assert!(err.contains("skipped"), "got: {err}");
        assert!(err.contains("--sandbox build"), "got: {err}");
    }
}
