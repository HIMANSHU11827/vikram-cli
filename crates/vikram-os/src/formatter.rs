//! OpenCode-compatible formatter subsystem.
//!
//! Mirrors the semantics of OpenCode's `formatter` config (`ConfigFormatter`) and
//! `Formatter.file`: `None` is a no-op, `false` disables formatting, `true` enables the
//! built-in formatters, and an entries map layers per-formatter overrides on top of the
//! built-ins (`disabled: true` removes a formatter by name). Commands are program + args;
//! `$FILE` in any argument is replaced with the file's absolute path, and no filename is
//! appended implicitly. Matching formatters run in order and the first zero exit wins.
//!
//! Differences from OpenCode, deliberately:
//! - OpenCode's project-gated built-ins (package.json prettier/oxfmt dependencies,
//!   `biome.json`, ruff config, `.clang-format`, `.ocamlformat`, `air`/`uv` `--help` probes,
//!   and composer-local `pint`) are simplified to "the binary exists on `PATH`". `pint` is
//!   omitted because its command is a project-local `./vendor/bin/pint` path.
//! - Every spawn is confined with `Sandbox::wrap_command_enforced` and the child
//!   environment is rebuilt from the sandbox allowlist plus the entry's declared
//!   `environment` only. A profile whose confinement is unavailable fails closed (the
//!   formatter is skipped with a warning).
//! - Formatter failures, missing binaries, and timeouts are logged and never change the
//!   tool result: the hook always returns `HookDecision::Continue` and leaves `ToolOutput`
//!   untouched.
//! - `ToolOutput.edited_paths` is not used to discover files; paths come from the tool-call
//!   arguments and are re-validated for workspace containment and protected paths.

use async_trait::async_trait;
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tracing::{debug, warn};
use vikram_loop::{HookDecision, LoopError, LoopHook, ToolCall, ToolOutput};
use vikram_runtime::config::{Config, FormatterConfig, FormatterEntry};
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Default wall-clock budget for one formatter process.
pub const DEFAULT_FORMATTER_TIMEOUT: Duration = Duration::from_secs(10);

/// Placeholder replaced with the absolute file path in every command argument.
pub const FILE_PLACEHOLDER: &str = "$FILE";

const FORMATTER_TOOL_NAMES: &[&str] = &["fs.write", "fs.edit", "fs.patch"];

const WEB_EXTENSIONS: &[&str] = &[
    ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts", ".html", ".htm", ".css", ".scss",
    ".sass", ".less", ".vue", ".svelte", ".json", ".jsonc", ".yaml", ".yml", ".toml", ".xml",
    ".md", ".mdx", ".graphql", ".gql",
];

const JS_EXTENSIONS: &[&str] = &[".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"];

struct BuiltinFormatter {
    name: &'static str,
    binary: &'static str,
    extensions: &'static [&'static str],
    args: &'static [&'static str],
    environment: &'static [(&'static str, &'static str)],
}

const BUILTINS: &[BuiltinFormatter] = &[
    BuiltinFormatter {
        name: "gofmt",
        binary: "gofmt",
        extensions: &[".go"],
        args: &["-w", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "mix",
        binary: "mix",
        extensions: &[".ex", ".exs", ".eex", ".heex", ".leex", ".neex", ".sface"],
        args: &["format", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "oxfmt",
        binary: "oxfmt",
        extensions: JS_EXTENSIONS,
        args: &["$FILE"],
        environment: &[("BUN_BE_BUN", "1")],
    },
    BuiltinFormatter {
        name: "prettier",
        binary: "prettier",
        extensions: WEB_EXTENSIONS,
        args: &["--write", "$FILE"],
        environment: &[("BUN_BE_BUN", "1")],
    },
    BuiltinFormatter {
        name: "biome",
        binary: "biome",
        extensions: WEB_EXTENSIONS,
        args: &["format", "--write", "$FILE"],
        environment: &[("BUN_BE_BUN", "1")],
    },
    BuiltinFormatter {
        name: "zig",
        binary: "zig",
        extensions: &[".zig", ".zon"],
        args: &["fmt", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "clang-format",
        binary: "clang-format",
        extensions: &[
            ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx", ".h++", ".ino", ".C",
            ".H",
        ],
        args: &["-i", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "ktlint",
        binary: "ktlint",
        extensions: &[".kt", ".kts"],
        args: &["-F", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "ruff",
        binary: "ruff",
        extensions: &[".py", ".pyi"],
        args: &["format", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "air",
        binary: "air",
        extensions: &[".R"],
        args: &["format", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "uv",
        binary: "uv",
        extensions: &[".py", ".pyi"],
        args: &["format", "--", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "rubocop",
        binary: "rubocop",
        extensions: &[".rb", ".rake", ".gemspec", ".ru"],
        args: &["--autocorrect", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "standardrb",
        binary: "standardrb",
        extensions: &[".rb", ".rake", ".gemspec", ".ru"],
        args: &["--fix", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "htmlbeautifier",
        binary: "htmlbeautifier",
        extensions: &[".erb", ".html.erb"],
        args: &["$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "dart",
        binary: "dart",
        extensions: &[".dart"],
        args: &["format", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "ocamlformat",
        binary: "ocamlformat",
        extensions: &[".ml", ".mli"],
        args: &["-i", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "terraform",
        binary: "terraform",
        extensions: &[".tf", ".tfvars"],
        args: &["fmt", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "latexindent",
        binary: "latexindent",
        extensions: &[".tex"],
        args: &["-w", "-s", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "gleam",
        binary: "gleam",
        extensions: &[".gleam"],
        args: &["format", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "shfmt",
        binary: "shfmt",
        extensions: &[".sh", ".bash"],
        args: &["-w", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "nixfmt",
        binary: "nixfmt",
        extensions: &[".nix"],
        args: &["$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "rustfmt",
        binary: "rustfmt",
        extensions: &[".rs"],
        args: &["$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "ormolu",
        binary: "ormolu",
        extensions: &[".hs"],
        args: &["-i", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "cljfmt",
        binary: "cljfmt",
        extensions: &[".clj", ".cljs", ".cljc", ".edn"],
        args: &["fix", "--quiet", "$FILE"],
        environment: &[],
    },
    BuiltinFormatter {
        name: "dfmt",
        binary: "dfmt",
        extensions: &[".d"],
        args: &["-i", "$FILE"],
        environment: &[],
    },
];

fn find_builtin(name: &str) -> Option<&'static BuiltinFormatter> {
    BUILTINS.iter().find(|builtin| builtin.name == name)
}

/// Finds an executable on `PATH` (first regular executable file match).
pub fn binary_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// One formatter after config resolution: command template still contains `$FILE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFormatter {
    pub name: String,
    pub extensions: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub command: Vec<String>,
}

/// Resolved, ordered list of active formatters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatterRegistry {
    formatters: Vec<ResolvedFormatter>,
}

impl FormatterRegistry {
    /// Resolves config against the host `PATH`.
    pub fn from_config(config: Option<&FormatterConfig>) -> Self {
        Self::resolve(config, &binary_on_path)
    }

    /// Resolves config with an injectable binary lookup for deterministic tests.
    pub fn resolve(
        config: Option<&FormatterConfig>,
        lookup: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Self {
        let Some(config) = config else {
            return Self::default();
        };
        match config {
            FormatterConfig::Enabled(false) => Self::default(),
            FormatterConfig::Enabled(true) => Self {
                formatters: BUILTINS
                    .iter()
                    .filter_map(|builtin| resolve_builtin(builtin, lookup, true))
                    .collect(),
            },
            FormatterConfig::Entries(entries) => {
                let mut formatters: Vec<ResolvedFormatter> = BUILTINS
                    .iter()
                    .filter_map(|builtin| resolve_builtin(builtin, lookup, true))
                    .collect();
                for (name, entry) in entries {
                    if entry.disabled == Some(true) {
                        formatters.retain(|formatter| &formatter.name != name);
                        continue;
                    }
                    if let Some(resolved) = resolve_entry(name, entry, lookup) {
                        if let Some(index) = formatters
                            .iter()
                            .position(|formatter| &formatter.name == name)
                        {
                            formatters[index] = resolved;
                        } else {
                            formatters.push(resolved);
                        }
                    }
                }
                Self { formatters }
            }
        }
    }

    pub fn formatters(&self) -> &[ResolvedFormatter] {
        &self.formatters
    }

    pub fn is_empty(&self) -> bool {
        self.formatters.is_empty()
    }

    /// Returns enabled formatters whose extension list matches `path`.
    pub fn matching(&self, path: &Path) -> Vec<&ResolvedFormatter> {
        let Some(extension) = extension_with_dot(path) else {
            return Vec::new();
        };
        self.formatters
            .iter()
            .filter(|formatter| {
                formatter
                    .extensions
                    .iter()
                    .any(|candidate| candidate == &extension)
            })
            .collect()
    }
}

fn resolve_builtin(
    builtin: &BuiltinFormatter,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
    enabled: bool,
) -> Option<ResolvedFormatter> {
    if !enabled {
        return None;
    }
    let binary = lookup(builtin.binary)?;
    Some(ResolvedFormatter {
        name: builtin.name.to_owned(),
        extensions: builtin
            .extensions
            .iter()
            .map(|ext| (*ext).to_owned())
            .collect(),
        environment: builtin
            .environment
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        command: builtin_command(&binary, builtin),
    })
}

fn builtin_command(binary: &Path, builtin: &BuiltinFormatter) -> Vec<String> {
    let mut command = vec![binary.to_string_lossy().into_owned()];
    command.extend(builtin.args.iter().map(|arg| (*arg).to_owned()));
    command
}

fn resolve_entry(
    name: &str,
    entry: &FormatterEntry,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<ResolvedFormatter> {
    let builtin = find_builtin(name);
    let extensions = entry
        .extensions
        .clone()
        .or_else(|| {
            builtin.map(|builtin| {
                builtin
                    .extensions
                    .iter()
                    .map(|ext| (*ext).to_owned())
                    .collect()
            })
        })
        .unwrap_or_default();

    let mut environment: BTreeMap<String, String> = BTreeMap::new();
    if let Some(builtin) = builtin {
        for (key, value) in builtin.environment {
            environment.insert((*key).to_owned(), (*value).to_owned());
        }
    }
    if let Some(declared) = &entry.environment {
        environment.extend(declared.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    let command = if let Some(command) = &entry.command {
        if command.first().is_some_and(|program| !program.is_empty()) {
            command.clone()
        } else {
            return None;
        }
    } else if let Some(builtin) = builtin {
        let binary = lookup(builtin.binary)?;
        builtin_command(&binary, builtin)
    } else {
        return None;
    };

    Some(ResolvedFormatter {
        name: name.to_owned(),
        extensions,
        environment,
        command,
    })
}

fn extension_with_dot(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
}

#[derive(Debug)]
enum RunOutcome {
    Success,
    Exit(i32),
    TimedOut,
    SpawnFailed(String),
    ConfinementUnavailable(String),
    WaitFailed(String),
}

#[derive(Clone)]
enum ConfigSource {
    Workspace,
    Fixed(Config),
}

/// Post-tool-use hook that formats files written or edited by `fs.write`, `fs.edit`, and
/// `fs.patch`.
#[derive(Clone)]
pub struct FormatterHook {
    workspace_root: PathBuf,
    sandbox_profile: SandboxProfile,
    timeout: Duration,
    config_source: ConfigSource,
}

impl FormatterHook {
    /// Production constructor: config is reloaded from the workspace on each tool result.
    pub fn new(workspace_root: PathBuf, sandbox_profile: SandboxProfile) -> Self {
        Self {
            workspace_root,
            sandbox_profile,
            timeout: DEFAULT_FORMATTER_TIMEOUT,
            config_source: ConfigSource::Workspace,
        }
    }

    /// Hermetic constructor for tests or callers with an already-loaded config.
    pub fn with_config(
        workspace_root: PathBuf,
        sandbox_profile: SandboxProfile,
        config: Config,
    ) -> Self {
        Self {
            workspace_root,
            sandbox_profile,
            timeout: DEFAULT_FORMATTER_TIMEOUT,
            config_source: ConfigSource::Fixed(config),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn load_config(&self) -> Option<Config> {
        match &self.config_source {
            ConfigSource::Fixed(config) => Some(config.clone()),
            ConfigSource::Workspace => match Config::load_in_workspace(&self.workspace_root) {
                Ok(config) => Some(config),
                Err(err) => {
                    debug!(error = %err, "formatter: config load failed; skipping formatting");
                    None
                }
            },
        }
    }

    async fn format_path_with(
        &self,
        registry: &FormatterRegistry,
        workspace_canon: &Path,
        path: &Path,
    ) -> bool {
        if !path.is_file() {
            return false;
        }
        for formatter in registry.matching(path) {
            match self.run_formatter(formatter, path, workspace_canon).await {
                RunOutcome::Success => return true,
                RunOutcome::Exit(code) => {
                    warn!(
                        formatter = %formatter.name,
                        file = %path.display(),
                        exit_code = code,
                        "formatter exited unsuccessfully"
                    );
                }
                RunOutcome::TimedOut => {
                    warn!(
                        formatter = %formatter.name,
                        file = %path.display(),
                        timeout_ms = self.timeout.as_millis() as u64,
                        "formatter timed out; skipped"
                    );
                }
                RunOutcome::SpawnFailed(reason) => {
                    debug!(
                        formatter = %formatter.name,
                        file = %path.display(),
                        error = %reason,
                        "formatter could not be started"
                    );
                }
                RunOutcome::ConfinementUnavailable(reason) => {
                    warn!(
                        formatter = %formatter.name,
                        file = %path.display(),
                        error = %reason,
                        "formatter skipped: confinement unavailable"
                    );
                }
                RunOutcome::WaitFailed(reason) => {
                    debug!(
                        formatter = %formatter.name,
                        file = %path.display(),
                        error = %reason,
                        "formatter wait failed"
                    );
                }
            }
        }
        false
    }

    async fn run_formatter(
        &self,
        formatter: &ResolvedFormatter,
        file: &Path,
        workspace_canon: &Path,
    ) -> RunOutcome {
        let Some((program_template, args_template)) = formatter.command.split_first() else {
            return RunOutcome::SpawnFailed("empty formatter command".to_owned());
        };
        let file_arg = file.to_string_lossy();
        let program = program_template.replace(FILE_PLACEHOLDER, &file_arg);
        let args: Vec<String> = args_template
            .iter()
            .map(|arg| arg.replace(FILE_PLACEHOLDER, &file_arg))
            .collect();

        let sandbox = Sandbox::detect_with_profile(
            self.sandbox_profile,
            self.sandbox_profile.wants_network(),
            Vec::new(),
        )
        .with_child_env(
            formatter
                .environment
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );

        let mut std_command = std::process::Command::new(&program);
        std_command.args(&args);
        std_command.current_dir(workspace_canon);
        if let Err(err) = sandbox.wrap_command_enforced(&mut std_command, workspace_canon) {
            return RunOutcome::ConfinementUnavailable(err.to_string());
        }

        let mut command = tokio::process::Command::from(std_command);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return RunOutcome::SpawnFailed(err.to_string()),
        };
        match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(Ok(status)) if status.success() => RunOutcome::Success,
            Ok(Ok(status)) => RunOutcome::Exit(status.code().unwrap_or(-1)),
            Ok(Err(err)) => RunOutcome::WaitFailed(err.to_string()),
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                RunOutcome::TimedOut
            }
        }
    }
}

#[async_trait]
impl LoopHook for FormatterHook {
    async fn on_post_tool_use(
        &self,
        _session_id: &str,
        call: &ToolCall,
        output: &mut ToolOutput,
    ) -> Result<HookDecision, LoopError> {
        if output.is_error {
            return Ok(HookDecision::Continue);
        }
        let raw_paths = modified_paths(call);
        if raw_paths.is_empty() {
            return Ok(HookDecision::Continue);
        }
        let Some(config) = self.load_config() else {
            return Ok(HookDecision::Continue);
        };
        let Some(formatter_config) = config.formatter.as_ref() else {
            return Ok(HookDecision::Continue);
        };
        if matches!(formatter_config, FormatterConfig::Enabled(false)) {
            return Ok(HookDecision::Continue);
        }
        let registry = FormatterRegistry::from_config(Some(formatter_config));
        if registry.is_empty() {
            return Ok(HookDecision::Continue);
        }

        let workspace_canon = canonical_workspace_root(&self.workspace_root);
        let mut seen = HashSet::new();
        for raw_path in raw_paths {
            if !seen.insert(raw_path.clone()) {
                continue;
            }
            let path = match resolve_workspace_path(&raw_path, &self.workspace_root) {
                Ok(path) => path,
                Err(reason) => {
                    debug!(path = %raw_path, reason = %reason, "formatter: skipping path");
                    continue;
                }
            };
            self.format_path_with(&registry, &workspace_canon, &path)
                .await;
        }
        Ok(HookDecision::Continue)
    }
}

fn modified_paths(call: &ToolCall) -> Vec<String> {
    if !FORMATTER_TOOL_NAMES.contains(&call.name.as_str()) {
        return Vec::new();
    }
    match call.name.as_str() {
        "fs.write" | "fs.edit" => call
            .arguments
            .get("path")
            .and_then(|value| value.as_str())
            .map(|path| vec![path.to_owned()])
            .unwrap_or_default(),
        "fs.patch" => call
            .arguments
            .get("edits")
            .and_then(|value| value.as_array())
            .map(|edits| {
                edits
                    .iter()
                    .filter_map(|edit| edit.get("path").and_then(|value| value.as_str()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn canonical_workspace_root(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root))
}

/// Mirrors `vikram_tools::fs::resolve_workspace_path`: resolves `raw_path` against the
/// workspace root, follows symlinks through the deepest existing ancestor, and rejects
/// escapes and protected paths.
fn resolve_workspace_path(raw_path: &str, workspace_root: &Path) -> Result<PathBuf, String> {
    if raw_path.trim().is_empty() || raw_path.contains('\0') {
        return Err("path must be a non-empty string without NUL bytes".to_owned());
    }

    let ws_canon = canonical_workspace_root(workspace_root);
    let candidate = Path::new(raw_path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        ws_canon.join(candidate)
    };

    let mut existing = joined.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }

    let mut resolved =
        std::fs::canonicalize(existing).unwrap_or_else(|_| lexical_normalize(existing));
    for part in tail.into_iter().rev() {
        let part_path = Path::new(&part);
        if matches!(part_path.components().next(), Some(Component::ParentDir)) {
            return Err(format!("path `{raw_path}` escapes workspace root"));
        }
        resolved.push(part);
    }
    let resolved = lexical_normalize(&resolved);

    if !resolved.starts_with(&ws_canon) {
        return Err(format!(
            "path `{raw_path}` resolves outside workspace root `{}`",
            workspace_root.display()
        ));
    }

    let rel = resolved.strip_prefix(&ws_canon).unwrap_or(&resolved);
    if vikram_tools::is_protected_path(rel) {
        return Err(format!(
            "access to protected path `{raw_path}` is forbidden"
        ));
    }

    Ok(resolved)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entries(pairs: Vec<(&str, FormatterEntry)>) -> FormatterConfig {
        FormatterConfig::Entries(
            pairs
                .into_iter()
                .map(|(name, entry)| (name.to_owned(), entry))
                .collect(),
        )
    }

    fn config_with_formatter(formatter: FormatterConfig) -> Config {
        let mut config = Config::default();
        config.formatter = Some(formatter);
        config
    }

    fn tool_call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn command_entry(script: &Path, extensions: &[&str]) -> FormatterEntry {
        FormatterEntry {
            command: Some(vec![
                script.to_string_lossy().into_owned(),
                "$FILE".to_owned(),
            ]),
            extensions: Some(extensions.iter().map(|ext| (*ext).to_owned()).collect()),
            ..FormatterEntry::default()
        }
    }

    #[test]
    fn resolve_none_and_disabled_are_empty() {
        let lookup = |name: &str| (name == "gofmt").then(|| PathBuf::from("/tools/gofmt"));
        assert!(FormatterRegistry::resolve(None, &lookup).is_empty());
        assert!(
            FormatterRegistry::resolve(Some(&FormatterConfig::Enabled(false)), &lookup).is_empty()
        );
    }

    #[test]
    fn resolve_true_uses_builtin_table_and_binary_lookup() {
        let lookup = |name: &str| (name == "gofmt").then(|| PathBuf::from("/tools/gofmt"));
        let registry = FormatterRegistry::resolve(Some(&FormatterConfig::Enabled(true)), &lookup);
        assert_eq!(registry.formatters().len(), 1);
        let gofmt = &registry.formatters()[0];
        assert_eq!(gofmt.name, "gofmt");
        assert_eq!(gofmt.extensions, vec![".go".to_owned()]);
        assert_eq!(
            gofmt.command,
            vec![
                "/tools/gofmt".to_owned(),
                "-w".to_owned(),
                "$FILE".to_owned()
            ]
        );
    }

    #[test]
    fn entries_layer_over_builtins_disable_and_override() {
        let lookup = |name: &str| match name {
            "gofmt" => Some(PathBuf::from("/tools/gofmt")),
            "prettier" => Some(PathBuf::from("/tools/prettier")),
            "rustfmt" => Some(PathBuf::from("/tools/rustfmt")),
            _ => None,
        };
        let registry = FormatterRegistry::resolve(
            Some(&entries(vec![
                (
                    "gofmt",
                    FormatterEntry {
                        disabled: Some(true),
                        ..FormatterEntry::default()
                    },
                ),
                (
                    "prettier",
                    FormatterEntry {
                        environment: Some(BTreeMap::from([("EXTRA".to_owned(), "1".to_owned())])),
                        extensions: Some(vec![".custom".to_owned()]),
                        ..FormatterEntry::default()
                    },
                ),
                (
                    "rustfmt",
                    FormatterEntry {
                        command: Some(vec!["/custom/rustfmt".to_owned(), "$FILE".to_owned()]),
                        ..FormatterEntry::default()
                    },
                ),
                (
                    "custom",
                    FormatterEntry {
                        command: Some(vec!["/bin/custom".to_owned(), "$FILE".to_owned()]),
                        extensions: Some(vec![".foo".to_owned()]),
                        ..FormatterEntry::default()
                    },
                ),
                ("missing", FormatterEntry::default()),
            ])),
            &lookup,
        );

        let names: Vec<&str> = registry
            .formatters()
            .iter()
            .map(|formatter| formatter.name.as_str())
            .collect();
        assert!(!names.contains(&"gofmt"), "{names:?}");
        assert!(names.contains(&"prettier"), "{names:?}");
        assert!(names.contains(&"rustfmt"), "{names:?}");
        assert!(names.contains(&"custom"), "{names:?}");
        assert!(!names.contains(&"missing"), "{names:?}");

        let prettier = registry
            .formatters()
            .iter()
            .find(|formatter| formatter.name == "prettier")
            .unwrap();
        assert_eq!(prettier.extensions, vec![".custom".to_owned()]);
        assert_eq!(
            prettier.environment.get("BUN_BE_BUN").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            prettier.environment.get("EXTRA").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            prettier.command,
            vec![
                "/tools/prettier".to_owned(),
                "--write".to_owned(),
                "$FILE".to_owned()
            ]
        );

        let rustfmt = registry
            .formatters()
            .iter()
            .find(|formatter| formatter.name == "rustfmt")
            .unwrap();
        assert_eq!(rustfmt.extensions, vec![".rs".to_owned()]);
        assert_eq!(
            rustfmt.command,
            vec!["/custom/rustfmt".to_owned(), "$FILE".to_owned()]
        );

        let custom = registry
            .formatters()
            .iter()
            .find(|formatter| formatter.name == "custom")
            .unwrap();
        assert_eq!(custom.extensions, vec![".foo".to_owned()]);
    }

    #[test]
    fn matching_uses_extension_with_leading_dot() {
        let lookup = |name: &str| (name == "gofmt").then(|| PathBuf::from("/tools/gofmt"));
        let registry = FormatterRegistry::resolve(Some(&FormatterConfig::Enabled(true)), &lookup);
        assert_eq!(registry.matching(Path::new("src/main.go")).len(), 1);
        assert!(registry.matching(Path::new("src/main.rs")).is_empty());
        assert!(registry.matching(Path::new("Makefile")).is_empty());
    }

    #[test]
    fn missing_config_and_false_are_noops() {
        let ws = tempfile::TempDir::new().unwrap();
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();
        let call = tool_call("fs.write", json!({"path": "a.js", "content": "orig"}));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut output = ToolOutput::ok("wrote");
            let hook = FormatterHook::with_config(
                ws.path().to_path_buf(),
                SandboxProfile::Off,
                Config::default(),
            );
            let decision = hook
                .on_post_tool_use("s", &call, &mut output)
                .await
                .unwrap();
            assert_eq!(decision, HookDecision::Continue);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");

            let mut output = ToolOutput::ok("wrote");
            let hook = FormatterHook::with_config(
                ws.path().to_path_buf(),
                SandboxProfile::Off,
                config_with_formatter(FormatterConfig::Enabled(false)),
            );
            let decision = hook
                .on_post_tool_use("s", &call, &mut output)
                .await
                .unwrap();
            assert_eq!(decision, HookDecision::Continue);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_formatter_runs_for_matching_extension_and_substitutes_file() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(
            bin.path(),
            "fake-formatter.sh",
            "printf 'formatted:%s\\n' \"$1\" > \"$1\"",
        );
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();

        let config =
            config_with_formatter(entries(vec![("fake", command_entry(&script, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let call = tool_call("fs.write", json!({"path": "a.js", "content": "orig"}));
        let mut output = ToolOutput::ok("wrote 4 bytes to a.js");

        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert!(!output.is_error);
        assert_eq!(output.text, "wrote 4 bytes to a.js");
        let canonical = std::fs::canonicalize(&file).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("formatted:{}\n", canonical.display())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disabled_entry_does_not_run() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(bin.path(), "fake.sh", "printf 'formatted' > \"$1\"");
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();

        let entry = FormatterEntry {
            disabled: Some(true),
            ..command_entry(&script, &[".js"])
        };
        let config = config_with_formatter(entries(vec![("fake", entry)]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let call = tool_call(
            "fs.edit",
            json!({"path": "a.js", "target": "a", "replacement": "b"}),
        );
        let mut output = ToolOutput::ok("edited a.js");

        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_matching_extension_is_not_formatted() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(bin.path(), "fake.sh", "printf 'formatted' > \"$1\"");
        let file = ws.path().join("a.txt");
        std::fs::write(&file, "orig").unwrap();

        let config =
            config_with_formatter(entries(vec![("fake", command_entry(&script, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let call = tool_call("fs.write", json!({"path": "a.txt", "content": "orig"}));
        let mut output = ToolOutput::ok("wrote a.txt");

        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn formatter_failures_and_failed_tools_leave_output_intact() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let failing = write_script(bin.path(), "failing.sh", "exit 1");
        let working = write_script(bin.path(), "working.sh", "printf 'formatted' > \"$1\"");
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();
        let call = tool_call("fs.write", json!({"path": "a.js", "content": "orig"}));

        for entry in [
            command_entry(&failing, &[".js"]),
            FormatterEntry {
                command: Some(vec![
                    "/nonexistent/vikram-fake-formatter-xyz".to_owned(),
                    "$FILE".to_owned(),
                ]),
                extensions: Some(vec![".js".to_owned()]),
                ..FormatterEntry::default()
            },
        ] {
            let config = config_with_formatter(entries(vec![("fake", entry)]));
            let hook =
                FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
            let mut output = ToolOutput::ok("wrote 4 bytes to a.js");
            let decision = hook
                .on_post_tool_use("s", &call, &mut output)
                .await
                .unwrap();
            assert_eq!(decision, HookDecision::Continue);
            assert!(!output.is_error);
            assert_eq!(output.text, "wrote 4 bytes to a.js");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
        }

        // A failed edit result is never formatted even when the formatter would succeed.
        let config =
            config_with_formatter(entries(vec![("fake", command_entry(&working, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let mut output = ToolOutput::error("stale write rejected");
        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert!(output.is_error);
        assert_eq!(output.text, "stale write rejected");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "orig");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn formatter_timeout_does_not_block_or_fail() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let slow = write_script(bin.path(), "slow.sh", "exec sleep 5");
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();

        let config = config_with_formatter(entries(vec![("slow", command_entry(&slow, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config)
            .with_timeout(Duration::from_millis(150));
        let call = tool_call("fs.write", json!({"path": "a.js", "content": "orig"}));
        let mut output = ToolOutput::ok("wrote 4 bytes to a.js");

        let started = std::time::Instant::now();
        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(decision, HookDecision::Continue);
        assert!(!output.is_error);
        assert_eq!(output.text, "wrote 4 bytes to a.js");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn declared_environment_applied_and_ambient_secrets_scrubbed() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct EnvGuard {
            key: &'static str,
            old: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.old {
                        Some(value) => std::env::set_var(self.key, value),
                        None => std::env::remove_var(self.key),
                    }
                }
            }
        }
        let _lock = ENV_LOCK.lock().unwrap();
        let ambient_key = "VIKRAM_FORMATTER_TEST_AMBIENT_SECRET";
        let guard = EnvGuard {
            key: ambient_key,
            old: std::env::var_os(ambient_key),
        };
        unsafe { std::env::set_var(ambient_key, "top-secret") };

        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(
            bin.path(),
            "env.sh",
            "printf '%s|%s\\n' \"${VIKRAM_FORMATTER_TEST_DECLARED:-unset}\" \"${VIKRAM_FORMATTER_TEST_AMBIENT_SECRET:-unset}\" > \"$1\"",
        );
        let file = ws.path().join("a.js");
        std::fs::write(&file, "orig").unwrap();

        let entry = FormatterEntry {
            environment: Some(BTreeMap::from([(
                "VIKRAM_FORMATTER_TEST_DECLARED".to_owned(),
                "declared-value".to_owned(),
            )])),
            ..command_entry(&script, &[".js"])
        };
        let config = config_with_formatter(entries(vec![("envtest", entry)]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let call = tool_call("fs.write", json!({"path": "a.js", "content": "orig"}));
        let mut output = ToolOutput::ok("wrote a.js");

        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "declared-value|unset\n"
        );
        drop(guard);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn path_traversal_and_protected_paths_are_rejected() {
        let root = tempfile::TempDir::new().unwrap();
        let ws = root.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let outside = root.path().join("outside.js");
        std::fs::write(&outside, "outside").unwrap();
        let env_file = ws.join(".env");
        std::fs::write(&env_file, "SECRET=1").unwrap();
        let inside = ws.join("a.js");
        std::fs::write(&inside, "orig").unwrap();

        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(bin.path(), "fake.sh", "printf 'formatted' > \"$1\"");
        let config =
            config_with_formatter(entries(vec![("fake", command_entry(&script, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.clone(), SandboxProfile::Off, config);

        for raw in [
            "../outside.js".to_owned(),
            outside.to_string_lossy().into_owned(),
            ".env".to_owned(),
        ] {
            let call = tool_call("fs.write", json!({"path": raw, "content": "x"}));
            let mut output = ToolOutput::ok("wrote");
            let decision = hook
                .on_post_tool_use("s", &call, &mut output)
                .await
                .unwrap();
            assert_eq!(decision, HookDecision::Continue);
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside");
        assert_eq!(std::fs::read_to_string(&env_file).unwrap(), "SECRET=1");
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "orig");
        assert_eq!(
            resolve_workspace_path("a.js", &ws).unwrap(),
            std::fs::canonicalize(&inside).unwrap()
        );
        assert!(resolve_workspace_path("../outside.js", &ws).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn patch_formats_each_updated_file_once() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let script = write_script(bin.path(), "append.sh", "printf 'x' >> \"$1\"");
        let a = ws.path().join("a.js");
        let b = ws.path().join("b.js");
        let c = ws.path().join("c.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        std::fs::write(&c, "c").unwrap();

        let config =
            config_with_formatter(entries(vec![("fake", command_entry(&script, &[".js"]))]));
        let hook = FormatterHook::with_config(ws.path().to_path_buf(), SandboxProfile::Off, config);
        let call = tool_call(
            "fs.patch",
            json!({"edits": [
                {"path": "a.js", "target": "a", "replacement": "a"},
                {"path": "a.js", "target": "a", "replacement": "a"},
                {"path": "b.js", "target": "b", "replacement": "b"},
                {"path": "c.txt", "target": "c", "replacement": "c"}
            ]}),
        );
        let mut output = ToolOutput::ok("applied edits");
        let decision = hook
            .on_post_tool_use("s", &call, &mut output)
            .await
            .unwrap();
        assert_eq!(decision, HookDecision::Continue);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "ax");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "bx");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "c");
    }
}
