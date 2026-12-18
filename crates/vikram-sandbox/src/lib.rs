//! OS-level process isolation for commands the host agrees to run.
//!
//! Policy decides *whether* a command may run; the sandbox shrinks what a running command can do
//! to the machine around it. Three named profiles, chosen by the caller:
//!
//! - [`SandboxProfile::Off`] — no isolation; policy still applies.
//! - [`SandboxProfile::Build`] — the toolchain, `$CARGO_HOME`, `$RUSTUP_HOME` and the workspace
//!   target directory are writable and outbound network is shared for the registry; the rest of
//!   `$HOME` is replaced with an empty tmpfs so the build cannot read private files. Under
//!   Seatbelt (macOS) there is no tmpfs, so reads of well-known credential subtrees are denied
//!   explicitly instead — general `$HOME` reads still work.
//! - [`SandboxProfile::Strict`] — the workspace is writable, network is unshared, the rest of
//!   `$HOME` is hidden (tmpfs under bubblewrap; the same sensitive-subtree denies under Seatbelt).
//!
//! [`SandboxProfile::Strict`] is the default, so an existing call site keeps the reach it had.
//! A denial is reported as a [`SandboxDenial`] that the caller can turn into a one-command
//! escalation with [`Sandbox::escalate`] instead of switching the sandbox off.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// What a sandboxed command is allowed to reach. Named profiles are the only supported way to
/// pick a policy: `Off`, `Build`, `Strict`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    /// No filesystem or network restriction.
    Off,
    /// Toolchain and cargo caches writable, network shared, the rest of `$HOME` hidden.
    ///
    /// The caller must pass `allow_network = true` (or [`SandboxProfile::wants_network`]) for the
    /// registry to be reachable: the network flag can only narrow a profile, never widen it.
    Build,
    /// Workspace read/write only, no network, the rest of `$HOME` hidden.
    #[default]
    Strict,
}

impl SandboxProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Build => "build",
            Self::Strict => "strict",
        }
    }

    /// Whether the profile is meant to reach the network. `Build` is; `Strict` and `Off` are not.
    pub fn wants_network(self) -> bool {
        matches!(self, Self::Build)
    }
}

/// Execution confinement chosen by the operator. Orthogonal to [`SandboxProfile`]: the mode
/// picks *where* commands run, the profile picks *what they may reach*.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfinementMode {
    /// No OS wrapping: commands inherit full host authority. Only ever an explicit opt-out.
    None,
    /// Host-native OS sandbox (bubblewrap on Linux, Seatbelt on macOS).
    #[default]
    Sandbox,
    /// Per-session container: separate root filesystem plus cgroup limits.
    Docker,
}

impl ConfinementMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Sandbox => "sandbox",
            Self::Docker => "docker",
        }
    }

    /// Parses the operator-facing name. `off` / `host` / `container` are accepted aliases so
    /// scripts written against the earlier vocabulary keep working.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Some(Self::None),
            "sandbox" | "host" => Some(Self::Sandbox),
            "docker" | "container" => Some(Self::Docker),
            _ => None,
        }
    }
}

/// Declares that a spawn site acts in the operator's own desktop session *by design*, so OS
/// confinement does not apply — opening a URL in the browser the operator is looking at is a UI
/// action, not agent code execution.
///
/// This is a declaration, not a bypass. The spawn-gate coverage test requires every spawning
/// function to either wrap through the sandbox or state, in code, why it cannot; a site that does
/// neither fails the build. No effect at runtime.
pub fn host_ui(_reason: &'static str) {}

/// Declares a spawn site that cannot be confined *yet* because [`SandboxRules`] cannot bind the
/// display, DBus or audio sockets it needs.
///
/// Unlike [`host_ui`], this is real debt rather than a design boundary: `doctor` reports every
/// site that carries it, and the list should shrink to zero as socket binding lands. No effect at
/// runtime.
pub fn session_sockets_needed(_reason: &'static str) {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMechanism {
    Bubblewrap,
    Seatbelt,
    Landlock,
    /// Windows Job Objects stub: best-effort child tracking only; no ACL enforced.
    JobObjects,
    PassThrough,
}

/// The access a denial was about. `Unknown` means the sandbox reported a failure but not which
/// operation it refused — say so rather than guessing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Write,
    Execute,
    Unknown,
}

/// Host paths a profile is resolved against. Resolved once from the environment, or built by
/// hand in tests so the profile mapping stays pure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPaths {
    pub workspace_root: PathBuf,
    pub home: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub rustup_home: Option<PathBuf>,
    pub target_dir: PathBuf,
}

impl SandboxPaths {
    pub fn from_env(workspace_root: impl Into<PathBuf>) -> Self {
        let workspace_root = workspace_root.into();
        let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
        let cargo_home = env_path("CARGO_HOME").or_else(|| home.as_ref().map(|h| h.join(".cargo")));
        let rustup_home =
            env_path("RUSTUP_HOME").or_else(|| home.as_ref().map(|h| h.join(".rustup")));
        let target_dir = match env_path("CARGO_TARGET_DIR") {
            Some(path) if path.is_absolute() => path,
            Some(path) => workspace_root.join(path),
            None => workspace_root.join("target"),
        };
        Self {
            workspace_root,
            home,
            cargo_home,
            rustup_home,
            target_dir,
        }
    }
}

/// The concrete rules a profile resolves to. Pure: no filesystem or environment access, so the
/// mapping is testable without spawning anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxRules {
    pub profile: SandboxProfile,
    pub workspace_root: PathBuf,
    /// Paths mounted writable. The workspace is always the first entry unless the profile is Off.
    pub read_write: Vec<PathBuf>,
    /// Extra read-only mounts beyond the read-only `/` the wrapper already provides.
    pub read_only: Vec<PathBuf>,
    /// When set, this directory is replaced with an empty tmpfs (the rest of `$HOME` is hidden).
    pub hidden_home: Option<PathBuf>,
    pub network: bool,
    /// Present only for `Build`: the cargo target directory that must stay writable.
    pub target_dir: Option<PathBuf>,
    /// Variables the caller declares for this one child (an MCP server's configured `env`).
    /// Emitted after the allowlist so an explicit declaration wins over an inherited value.
    pub child_env: Vec<(String, String)>,
}

/// VCS control paths that stay read-only even when their workspace root is writable. A sandboxed
/// build script or `git commit` can otherwise rewrite hooks or config and persist code execution
/// outside the jail. The second field marks a directory: bwrap's read-only bind covers the tree,
/// while the Seatbelt profile needs a `subpath` deny instead of a `literal` one.
const VCS_WRITE_GUARDS: &[(&str, bool)] = &[
    (".git/hooks", true),
    (".git/config", false),
    (".git/config.worktree", false),
    (".hg/hgrc", false),
];

impl SandboxRules {
    pub fn for_profile(profile: SandboxProfile, paths: &SandboxPaths) -> Self {
        let mut read_write: Vec<PathBuf> = Vec::new();
        let mut target_dir = None;
        let mut hidden_home = None;
        let mut network = true;

        match profile {
            SandboxProfile::Off => {}
            SandboxProfile::Build => {
                push_unique(&mut read_write, paths.workspace_root.clone());
                push_unique(&mut read_write, paths.target_dir.clone());
                if let Some(cargo) = &paths.cargo_home {
                    push_unique(&mut read_write, cargo.clone());
                }
                if let Some(rustup) = &paths.rustup_home {
                    push_unique(&mut read_write, rustup.clone());
                }
                target_dir = Some(paths.target_dir.clone());
                hidden_home = hidden_home_for(paths);
            }
            SandboxProfile::Strict => {
                push_unique(&mut read_write, paths.workspace_root.clone());
                network = false;
                hidden_home = hidden_home_for(paths);
            }
        }

        Self {
            profile,
            workspace_root: paths.workspace_root.clone(),
            read_write,
            read_only: Vec::new(),
            hidden_home,
            network,
            target_dir,
            child_env: Vec::new(),
        }
    }

    /// True when the rules grant nothing and deny nothing — only `Off` should be this.
    pub fn is_noop(&self) -> bool {
        self.profile == SandboxProfile::Off
            || (self.read_write.is_empty()
                && self.read_only.is_empty()
                && self.hidden_home.is_none()
                && self.network)
    }

    pub fn allows_write(&self, path: &Path) -> bool {
        if self.profile == SandboxProfile::Off {
            return true;
        }
        if self.is_write_guarded(path) {
            return false;
        }
        self.read_write.iter().any(|root| path.starts_with(root))
    }

    pub fn allows_read(&self, path: &Path) -> bool {
        if self.profile == SandboxProfile::Off {
            return true;
        }
        if self
            .read_write
            .iter()
            .chain(self.read_only.iter())
            .any(|root| path.starts_with(root))
        {
            return true;
        }
        match &self.hidden_home {
            Some(home) => !path.starts_with(home),
            None => true,
        }
    }

    /// The argv bubblewrap needs to realise these rules. Pure apart from reading the environment
    /// variables that must be forwarded to the child.
    pub fn bwrap_args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "--die-with-parent",
            "--new-session",
            // A private pid namespace is what makes `--clearenv` hold: without it `/proc` still
            // lists the host's processes, so a command could read `/proc/<pid>/environ` of the
            // runtime itself — the one process holding the provider key — and signal it.
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--dev-bind-try",
            "/dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        if let Some(home) = &self.hidden_home {
            push_one(&mut args, "--tmpfs", home);
        }
        push_bind(&mut args, "--bind", &self.workspace_root);
        for path in &self.read_write {
            if path != &self.workspace_root {
                push_bind(&mut args, "--bind-try", path);
            }
        }
        for path in &self.read_only {
            push_bind(&mut args, "--ro-bind-try", path);
        }
        // bwrap applies mounts in order, so these read-only binds come after the writable
        // workspace bind and carve the VCS control paths back out of it. `-try` keeps a
        // workspace without a `.git` directory (or a `.git` file in a worktree) working.
        for (path, _) in self.vcs_write_guards() {
            push_bind(&mut args, "--ro-bind-try", &path);
        }
        if !self.network {
            args.push("--unshare-net".into());
        }

        // The child must not inherit provider keys, tokens, or SSH agent sockets — a sandboxed
        // command with `env` or `/proc/self/environ` would exfiltrate them when network is on.
        args.push("--clearenv".into());
        for var in self.env_passthrough() {
            if let Ok(value) = std::env::var(&var) {
                args.push("--setenv".into());
                args.push(var);
                args.push(value);
            }
        }
        // Caller-declared variables come last so they win over an inherited name.
        for (name, value) in &self.child_env {
            args.push("--setenv".into());
            args.push(name.clone());
            args.push(value.clone());
        }
        args
    }

    pub fn env_passthrough(&self) -> Vec<String> {
        let mut vars: Vec<String> = [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "TERM",
            "TMPDIR",
            "USER",
            "SHELL",
            "TZ",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            // Commit identity is not a secret, and without it a sandboxed `git commit` has no
            // author once `$HOME` (and its gitconfig) is hidden behind the profile's tmpfs.
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if self.profile == SandboxProfile::Build {
            vars.extend(
                [
                    "CARGO_HOME",
                    "RUSTUP_HOME",
                    "CARGO_TARGET_DIR",
                    "RUSTUP_TOOLCHAIN",
                ]
                .into_iter()
                .map(str::to_owned),
            );
        }
        if self.network {
            vars.extend(
                [
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "NO_PROXY",
                    "http_proxy",
                    "https_proxy",
                ]
                .into_iter()
                .map(str::to_owned),
            );
        }
        vars
    }

    /// Subpaths inside the workspace that are kept read-only even though an enclosing root is
    /// writable. Empty for `Off`.
    pub fn write_guards(&self) -> Vec<PathBuf> {
        self.vcs_write_guards()
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    fn vcs_write_guards(&self) -> Vec<(PathBuf, bool)> {
        if self.profile == SandboxProfile::Off {
            return Vec::new();
        }
        VCS_WRITE_GUARDS
            .iter()
            .map(|(relative, is_dir)| (self.workspace_root.join(relative), *is_dir))
            .collect()
    }

    fn is_write_guarded(&self, path: &Path) -> bool {
        self.write_guards()
            .iter()
            .any(|guard| path.starts_with(guard))
    }

    /// Env variable names a sandboxed command can receive, with the host's values never read.
    /// The report lists every allow-listed name; `set` says whether the wrapper would forward it.
    pub fn env_report(&self) -> SandboxEnvReport {
        self.env_report_with(|name| std::env::var(name).is_ok())
    }

    /// The controlled-environment form of [`Self::env_report`]: the caller supplies presence,
    /// values are never accepted, so a test can pin the report without touching the process.
    pub fn env_report_with<F>(&self, mut is_set: F) -> SandboxEnvReport
    where
        F: FnMut(&str) -> bool,
    {
        let variables = self
            .env_passthrough()
            .into_iter()
            .map(|name| {
                let set = is_set(&name);
                SandboxEnvEntry {
                    value: set.then(|| REDACTED_VALUE.to_string()),
                    set,
                    name,
                }
            })
            .collect();
        SandboxEnvReport {
            profile: self.profile,
            network_allowed: self.network,
            variables,
        }
    }
}

const REDACTED_VALUE: &str = "<redacted>";

/// One allow-listed variable. The host value is never stored: only its presence and a fixed
/// redaction marker leave the resolver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SandboxEnvEntry {
    pub name: String,
    /// Whether the host has a value to forward.
    pub set: bool,
    /// `Some("<redacted>")` when set, `None` when the wrapper would not pass the name through.
    pub value: Option<String>,
}

impl SandboxEnvEntry {
    fn prose(&self) -> String {
        match (&self.value, self.set) {
            (Some(value), _) => format!("  {}={value}", self.name),
            (None, false) => format!("  {} (unset; not forwarded)", self.name),
            (None, true) => format!("  {}=<redacted>", self.name),
        }
    }
}

/// The env names a sandboxed command receives, with every value redacted. Serializable so the
/// same shape backs `vikram sandbox env --json` and the prose form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SandboxEnvReport {
    pub profile: SandboxProfile,
    pub network_allowed: bool,
    pub variables: Vec<SandboxEnvEntry>,
}

impl SandboxEnvReport {
    pub fn to_prose(&self) -> String {
        let mut lines = vec![
            format!(
                "profile={} network={}",
                self.profile.as_str(),
                if self.network_allowed {
                    "allowed"
                } else {
                    "denied"
                }
            ),
            "env passthrough (values redacted):".to_string(),
        ];
        lines.extend(self.variables.iter().map(SandboxEnvEntry::prose));
        lines.join("\n")
    }
}

/// The resolved profile as an operator-facing report. Pure formatting over [`SandboxRules`] plus
/// the mechanism/enforcement state, so `vikram sandbox rules` and its `--json` form cannot drift.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SandboxRulesReport {
    pub profile: SandboxProfile,
    pub mechanism: SandboxMechanism,
    pub enforced: bool,
    pub unenforced_reason: Option<String>,
    pub workspace_root: String,
    pub writable_roots: Vec<String>,
    pub read_only_roots: Vec<String>,
    /// VCS control paths carved back out of a writable workspace.
    pub write_guards: Vec<String>,
    pub network_allowed: bool,
    pub home_hidden: bool,
    pub env_passthrough: Vec<String>,
    /// The first `bwrap --help` flag this build uses and the installed binary lacks, when known.
    pub bwrap_missing_flag: Option<String>,
}

impl SandboxRulesReport {
    fn from_rules(
        rules: &SandboxRules,
        mechanism: SandboxMechanism,
        enforced: bool,
        unenforced_reason: Option<String>,
        bwrap_missing_flag: Option<String>,
    ) -> Self {
        let paths = |paths: Vec<PathBuf>| {
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect()
        };
        Self {
            profile: rules.profile,
            mechanism,
            enforced,
            unenforced_reason,
            workspace_root: rules.workspace_root.display().to_string(),
            writable_roots: paths(rules.read_write.clone()),
            read_only_roots: paths(rules.read_only.clone()),
            write_guards: paths(rules.write_guards()),
            network_allowed: rules.network,
            home_hidden: rules.hidden_home.is_some(),
            env_passthrough: rules.env_passthrough(),
            bwrap_missing_flag,
        }
    }

    pub fn to_prose(&self) -> String {
        let list = |lines: &mut Vec<String>, title: &str, items: &[String]| {
            lines.push(title.to_string());
            if items.is_empty() {
                lines.push("  - none".to_string());
            } else {
                lines.extend(items.iter().map(|item| format!("  - {item}")));
            }
        };
        let mut lines = vec![format!(
            "profile={} mechanism={:?} enforced={}",
            self.profile.as_str(),
            self.mechanism,
            self.enforced
        )];
        lines.push(format!(
            "network={}",
            if self.network_allowed {
                "allowed"
            } else {
                "denied"
            }
        ));
        lines.push(format!("workspace: {}", self.workspace_root));
        list(&mut lines, "writable roots:", &self.writable_roots);
        list(&mut lines, "read-only roots:", &self.read_only_roots);
        list(
            &mut lines,
            "vcs write guards (read-only inside the workspace):",
            &self.write_guards,
        );
        lines.push(format!(
            "home: {}",
            if self.home_hidden {
                "hidden"
            } else {
                "not hidden"
            }
        ));
        lines.push("env passthrough (values redacted):".to_string());
        if self.env_passthrough.is_empty() {
            lines.push("  - none".to_string());
        } else {
            lines.extend(
                self.env_passthrough
                    .iter()
                    .map(|name| format!("  - {name}=<redacted>")),
            );
        }
        if let Some(flag) = &self.bwrap_missing_flag {
            lines.push(format!("bwrap: missing required flag {flag}"));
        }
        if let Some(reason) = &self.unenforced_reason {
            lines.push(format!(
                "unenforced: {reason} — commands run UNSANDBOXED on the host; \
                 permission policy still applies"
            ));
        }
        lines.join("\n")
    }
}

/// One capability the operator can grant to a single command, without disabling the sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxGrant {
    /// Read-only access to a path.
    ReadPath(PathBuf),
    /// Read-write access to a path.
    WritePath(PathBuf),
    /// Outbound network.
    Network,
}

impl SandboxGrant {
    pub fn describe(&self) -> String {
        match self {
            Self::ReadPath(path) => format!("read {}", path.display()),
            Self::WritePath(path) => format!("write {}", path.display()),
            Self::Network => "outbound network".to_string(),
        }
    }

    /// The `escalate` argument spelling [`Self::parse`] accepts, so a denial can name the exact
    /// retry instead of describing a capability the model has to re-encode.
    pub fn arg(&self) -> String {
        match self {
            Self::ReadPath(path) => format!("read:{}", path.display()),
            Self::WritePath(path) => format!("write:{}", path.display()),
            Self::Network => "network".to_string(),
        }
    }

    /// Parse the `escalate` argument a tool call carries: `network`, `read:<path>`, or
    /// `write:<path>`. Relative paths resolve against the caller's workspace later; the grant
    /// itself only records where the access points.
    pub fn parse(arg: &str) -> Option<Self> {
        let arg = arg.trim();
        if arg.eq_ignore_ascii_case("network") {
            return Some(Self::Network);
        }
        if let Some(path) = arg.strip_prefix("read:") {
            let path = path.trim();
            return (!path.is_empty()).then(|| Self::ReadPath(PathBuf::from(path)));
        }
        if let Some(path) = arg.strip_prefix("write:") {
            let path = path.trim();
            return (!path.is_empty()).then(|| Self::WritePath(PathBuf::from(path)));
        }
        None
    }
}

/// What a denial was about. A path is `None` when the sandbox reported a refusal without naming
/// the file — in that case the [`DenialEvidence`] is all the detail that exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeniedCapability {
    Path {
        path: Option<PathBuf>,
        access: Access,
    },
    Network {
        host: Option<String>,
        port: Option<u16>,
    },
    Other {
        capability: String,
    },
}

/// What the sandbox actually told us. Errno is preferred because it is a real observation;
/// `ExitCode` and `Text` are weaker but never invented.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialEvidence {
    Errno {
        errno: i32,
        symbol: String,
        message: String,
    },
    ExitCode {
        code: i32,
    },
    Text {
        message: String,
    },
}

/// A refusal the caller can show the operator and escalate for one command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxDenial {
    pub capability: DeniedCapability,
    /// Always non-empty: what was refused, in words the operator can act on.
    pub reason: String,
    pub evidence: DenialEvidence,
    pub exit_code: Option<i32>,
}

impl SandboxDenial {
    /// Classify a finished command's result. Returns `None` when the failure is not a sandbox
    /// refusal: rules that deny nothing, a write inside an allowed root, or a failure whose text
    /// carries no denial marker. Heuristic on purpose — the markers are the errno strings the
    /// kernel prints, not a parser for every tool's error format.
    pub fn classify(rules: &SandboxRules, exit_code: Option<i32>, stderr: &str) -> Option<Self> {
        if rules.is_noop() || stderr.trim().is_empty() {
            return None;
        }
        let text = stderr.to_ascii_lowercase();
        let errno = errno_for(&text);

        if !rules.network && network_marker(&text) {
            let (host, port) = extract_endpoint(stderr);
            return Some(Self {
                capability: DeniedCapability::Network { host, port },
                reason: format!(
                    "outbound network was refused by the {} sandbox profile{}",
                    rules.profile.as_str(),
                    errno_suffix(errno)
                ),
                evidence: evidence_for(errno, exit_code, stderr),
                exit_code,
            });
        }

        if filesystem_marker(&text) {
            let path = extract_path(stderr);
            if let Some(found) = &path
                && rules.allows_write(found)
            {
                // The path is inside a root the sandbox grants, so this is the command's own
                // failure, not a sandbox refusal.
                return None;
            }
            let access = if text.contains("read-only file system") {
                Access::Write
            } else {
                Access::Unknown
            };
            let reason = match &path {
                Some(found) => format!(
                    "{} access to {} was refused by the {} sandbox profile{}",
                    access_word(access),
                    found.display(),
                    rules.profile.as_str(),
                    errno_suffix(errno)
                ),
                None => format!(
                    "a filesystem {} was refused by the {} sandbox profile; the sandbox did not \
                     report which path{}",
                    access_word(access),
                    rules.profile.as_str(),
                    errno_suffix(errno)
                ),
            };
            return Some(Self {
                capability: DeniedCapability::Path { path, access },
                reason,
                evidence: evidence_for(errno, exit_code, stderr),
                exit_code,
            });
        }

        None
    }

    pub fn path(&self) -> Option<&Path> {
        match &self.capability {
            DeniedCapability::Path { path, .. } => path.as_deref(),
            _ => None,
        }
    }

    /// The single capability that would let this command through, when it can be named. `None`
    /// when the denial did not report enough detail — escalate by re-running outside the sandbox
    /// rather than granting a guess.
    pub fn escalation(&self) -> Option<SandboxGrant> {
        match &self.capability {
            DeniedCapability::Network { .. } => Some(SandboxGrant::Network),
            DeniedCapability::Path {
                path: Some(path),
                access,
            } => match access {
                Access::Read => Some(SandboxGrant::ReadPath(path.clone())),
                Access::Write | Access::Unknown => Some(SandboxGrant::WritePath(path.clone())),
                Access::Execute => None,
            },
            DeniedCapability::Path { path: None, .. } | DeniedCapability::Other { .. } => None,
        }
    }

    pub fn describe(&self) -> String {
        match &self.capability {
            DeniedCapability::Path { path: Some(p), .. } => {
                format!("{} ({})", self.reason, p.display())
            }
            DeniedCapability::Network {
                host: Some(h),
                port: Some(p),
            } => format!("{} ({h}:{p})", self.reason),
            DeniedCapability::Network { host: Some(h), .. } => format!("{} ({h})", self.reason),
            DeniedCapability::Other { capability } => format!("{} ({capability})", self.reason),
            _ => self.reason.clone(),
        }
    }
}

/// The `bwrap` flags [`SandboxRules::bwrap_args`] emits. A probe of the installed binary compares
/// against this list so a missing flag is named instead of surfacing as an opaque spawn failure.
pub const BWRAP_REQUIRED_FLAGS: &[&str] = &[
    "--die-with-parent",
    "--new-session",
    "--unshare-pid",
    "--ro-bind",
    "--dev-bind-try",
    "--proc",
    "--tmpfs",
    "--bind",
    "--bind-try",
    "--ro-bind-try",
    "--unshare-net",
    "--clearenv",
    "--setenv",
];

/// What the installed bubblewrap's help text advertises.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BwrapCapability {
    /// True when at least one flag was recognizable, i.e. `--help` produced real help text.
    pub help_read: bool,
    /// Flags this runtime requires, in [`BWRAP_REQUIRED_FLAGS`] order.
    pub required: Vec<String>,
    /// Required flags the help text did not advertise, first missing first.
    pub missing: Vec<String>,
    /// Why the probe itself failed (binary absent, `--help` failed, or no help text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BwrapCapability {
    pub fn from_help(help: &str) -> Self {
        let advertised = bwrap_flags_in(help);
        let required: Vec<String> = BWRAP_REQUIRED_FLAGS
            .iter()
            .map(|flag| (*flag).to_string())
            .collect();
        let missing = required
            .iter()
            .filter(|flag| !advertised.contains(flag))
            .cloned()
            .collect();
        let help_read = !advertised.is_empty();
        let error = (!help_read).then(|| "bwrap --help printed no recognizable flags".to_string());
        Self {
            help_read,
            required,
            missing,
            error,
        }
    }

    pub fn first_missing(&self) -> Option<&str> {
        self.missing.first().map(String::as_str)
    }

    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.help_read && self.missing.is_empty()
    }

    /// A diagnostic that names the first missing flag, or the reason the probe could not decide.
    pub fn detail(&self) -> Option<String> {
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        self.first_missing().map(|flag| {
            format!(
                "bwrap is missing required flag {flag} ({} of {} required flags absent)",
                self.missing.len(),
                self.required.len()
            )
        })
    }
}

/// Parse a `bwrap --help` document without requiring bubblewrap to be installed.
pub fn probe_bwrap_help(help: &str) -> BwrapCapability {
    BwrapCapability::from_help(help)
}

/// Probe the installed bubblewrap. Returns a structured capability even when it is absent, so a
/// caller can print why isolation is unavailable rather than only "command failed".
pub fn bwrap_capability() -> BwrapCapability {
    let output = match Command::new("bwrap").arg("--help").output() {
        Ok(output) => output,
        Err(err) => {
            let required: Vec<String> = BWRAP_REQUIRED_FLAGS
                .iter()
                .map(|flag| (*flag).to_string())
                .collect();
            return BwrapCapability {
                help_read: false,
                required: required.clone(),
                missing: required,
                error: Some(format!("bwrap --help could not be run: {err}")),
            };
        }
    };
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    let mut capability = BwrapCapability::from_help(&text);
    if !output.status.success() && !capability.help_read {
        capability.error = Some(format!("bwrap --help exited with {}", output.status));
    }
    capability
}

/// The diagnostic for the first capability gap, or `None` when the installed bubblewrap can run
/// every flag this build emits.
pub fn bwrap_capability_error() -> Option<String> {
    bwrap_capability().detail()
}

fn bwrap_flags_in(help: &str) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    for raw in help.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '|' | '.')
        });
        if token.len() > 2
            && token.starts_with("--")
            && token[2..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !flags.iter().any(|seen| seen == token)
        {
            flags.push(token.to_string());
        }
    }
    flags
}

/// What this host can actually enforce. `enforcing_wrapper` is false when the kernel supports
/// Landlock but nothing in this crate applies it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandlockStatus {
    pub lsm_present: bool,
    /// Highest ABI the kernel release is known to provide. Derived from the kernel release, not
    /// queried from the kernel — reported as a floor, never as an exact ABI.
    pub abi_at_least: Option<u32>,
    pub kernel_release: Option<String>,
    pub enforcing_wrapper: bool,
}

/// Why a non-Off profile could not be enforced. Returned instead of running unsandboxed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxUnavailable {
    pub profile: SandboxProfile,
    pub mechanism: SandboxMechanism,
    pub reason: String,
}

impl std::fmt::Display for SandboxUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sandbox profile {} is not enforced ({:?}): {} — refusing to run \
             unsandboxed; install bubblewrap/sandbox-exec or select the off profile",
            self.profile.as_str(),
            self.mechanism,
            self.reason
        )
    }
}

impl std::error::Error for SandboxUnavailable {}

fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PRIVATE",
        "CREDENTIAL",
        "_AUTH",
        "APIKEY",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
}

fn strip_proxy_userinfo(value: &str) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_owned();
    };
    let (scheme, rest) = value.split_at(scheme_end + 3);
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    match authority.rfind('@') {
        Some(at) => format!("{scheme}{}{path}", &authority[at + 1..]),
        None => value.to_owned(),
    }
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    pub profile: SandboxProfile,
    mechanism: SandboxMechanism,
    paths: SandboxPaths,
    network_requested: bool,
    extra_read_only: Vec<PathBuf>,
    grants: Vec<SandboxGrant>,
    /// Variables the caller declares for the child process (an MCP server's configured
    /// `env`, for example). They are passed explicitly and never read from the runtime's
    /// own environment, so a declared secret reaches only that child.
    child_env: Vec<(String, String)>,
    passthrough_reason: Option<String>,
    /// Set when an enforcing mechanism fails at wrap time (e.g. the Seatbelt profile
    /// cannot be written): the command then runs on the host and must say so. Shared
    /// across clones because an escalated copy faces the same wrap path.
    degraded: Arc<std::sync::Mutex<Option<String>>>,
    profile_dir: Option<Arc<SeatbeltProfileDir>>,
}

impl Sandbox {
    /// The entry point for a caller that picks a profile. `allow_network` can only narrow what
    /// the profile grants: `Build` with `false` loses the network, `Strict` with `true` keeps it
    /// unshared. Nothing here widens a profile.
    pub fn detect_with_profile(
        profile: SandboxProfile,
        allow_network: bool,
        extra_read_only: Vec<PathBuf>,
    ) -> Self {
        let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut paths = SandboxPaths::from_env(workspace_root);
        // A tmpfs mount needs an existing directory; an unset or bogus HOME is simply not hidden.
        if paths.home.as_ref().is_some_and(|home| !home.is_dir()) {
            paths.home = None;
        }

        if profile == SandboxProfile::Off {
            return Self {
                profile,
                mechanism: SandboxMechanism::PassThrough,
                paths,
                network_requested: true,
                extra_read_only: Vec::new(),
                grants: Vec::new(),
                child_env: Vec::new(),
                passthrough_reason: Some("sandbox disabled by profile (off)".into()),
                degraded: Arc::new(std::sync::Mutex::new(None)),
                profile_dir: None,
            };
        }

        let (mechanism, passthrough_reason) = detect_mechanism();
        let profile_dir = (mechanism == SandboxMechanism::Seatbelt)
            .then(SeatbeltProfileDir::create)
            .flatten()
            .map(Arc::new);

        Self {
            profile,
            mechanism,
            paths,
            network_requested: allow_network,
            extra_read_only,
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason,
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir,
        }
    }

    pub fn disabled(reason: impl Into<String>) -> Self {
        Self {
            profile: SandboxProfile::Off,
            mechanism: SandboxMechanism::PassThrough,
            paths: SandboxPaths::from_env("."),
            network_requested: true,
            extra_read_only: Vec::new(),
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason: Some(reason.into()),
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir: None,
        }
    }

    pub fn mechanism(&self) -> SandboxMechanism {
        self.mechanism
    }

    /// Declares environment variables the child must receive.
    ///
    /// Meant for a caller that owns the variables — an MCP server's configured `env`, for
    /// example. These are passed explicitly to that one child; under bubblewrap they become
    /// `--setenv` flags after `--clearenv`, so they bypass the allowlist by design. Never pass
    /// the runtime's own environment through here: that is what `apply_scrubbed_env` prevents.
    pub fn with_child_env(mut self, vars: impl IntoIterator<Item = (String, String)>) -> Self {
        self.child_env.extend(vars);
        self
    }
    pub fn profile(&self) -> SandboxProfile {
        self.profile
    }
    pub fn reason(&self) -> Option<&str> {
        self.passthrough_reason.as_deref()
    }
    pub fn escalated(&self) -> &[SandboxGrant] {
        &self.grants
    }

    /// Rules as they apply to the workspace this sandbox was detected in. `wrap_command` rebuilds
    /// them for the root the caller actually passes.
    pub fn rules(&self) -> SandboxRules {
        self.rules_for(&self.paths.workspace_root)
    }

    /// Rules for an explicit workspace root. Applies the caller's network narrowing, the extra
    /// read-only mounts, and any one-command escalations.
    pub fn rules_for(&self, workspace_root: &Path) -> SandboxRules {
        // Absolute, because a relative root reaches bubblewrap as `--bind . .`: the destination
        // is resolved inside the new root, so that argv rebinds `/` onto the workspace and the
        // toolchain disappears (`bwrap: execvp sh: No such file or directory`).
        let workspace_root =
            std::path::absolute(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let mut paths = self.paths.clone();
        if paths.workspace_root != workspace_root {
            if paths.target_dir == paths.workspace_root.join("target") {
                paths.target_dir = workspace_root.join("target");
            }
            paths.workspace_root = workspace_root;
        }

        let mut rules = SandboxRules::for_profile(self.profile, &paths);
        rules.read_only = self.extra_read_only.clone();
        rules.child_env = self.child_env.clone();
        if self.profile != SandboxProfile::Off {
            rules.network = rules.network && self.network_requested;
        }
        for grant in &self.grants {
            match grant {
                SandboxGrant::ReadPath(path) => push_unique(&mut rules.read_only, path.clone()),
                SandboxGrant::WritePath(path) => push_unique(&mut rules.read_write, path.clone()),
                SandboxGrant::Network => rules.network = true,
            }
        }
        rules
    }

    /// The operator-facing rules view for the sandbox's own workspace root.
    pub fn rules_report(&self) -> SandboxRulesReport {
        self.rules_report_for(&self.paths.workspace_root)
    }

    /// The operator-facing rules view for an explicit workspace root, including a bubblewrap
    /// capability note when this build probes the installed binary.
    pub fn rules_report_for(&self, workspace_root: &Path) -> SandboxRulesReport {
        let rules = self.rules_for(workspace_root);
        let bwrap_missing_flag = if self.mechanism == SandboxMechanism::Bubblewrap {
            let capability = bwrap_capability();
            capability
                .help_read
                .then(|| capability.first_missing().map(str::to_owned))
                .flatten()
        } else {
            None
        };
        SandboxRulesReport::from_rules(
            &rules,
            self.mechanism,
            self.is_enforced(),
            self.degraded_reason()
                .or_else(|| self.passthrough_reason.clone()),
            bwrap_missing_flag,
        )
    }

    /// Grant one capability for this sandbox's lifetime. Returns a copy so the original policy is
    /// untouched — the caller hands the escalated copy to exactly one command.
    pub fn escalate(&self, grant: SandboxGrant) -> Self {
        let mut next = self.clone();
        if !next.grants.contains(&grant) {
            next.grants.push(grant);
        }
        next
    }

    /// Classify a finished command. Only an enforcing mechanism can produce a denial: when the
    /// sandbox is pass-through, a failure belongs to the command.
    pub fn classify_denial(&self, exit_code: Option<i32>, stderr: &str) -> Option<SandboxDenial> {
        if !self.is_enforced() {
            return None;
        }
        SandboxDenial::classify(&self.rules(), exit_code, stderr)
    }

    /// What is actually enforced on this platform, including the parts that are not.
    pub fn describe(&self) -> String {
        let rules = self.rules();
        let roots = |paths: &[PathBuf]| {
            if paths.is_empty() {
                "none".to_string()
            } else {
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        let mut lines = vec![format!(
            "profile={} mechanism={:?} enforced={}",
            self.profile.as_str(),
            self.mechanism,
            self.is_enforced()
        )];
        lines.push(format!(
            "network={}{}",
            if rules.network { "shared" } else { "denied" },
            if rules.network {
                ""
            } else if self.is_enforced() {
                " (unshared netns)"
            } else {
                " (unenforced: pass-through)"
            }
        ));
        lines.push(format!("filesystem rw: {}", roots(&rules.read_write)));
        lines.push(format!("filesystem ro: {}", roots(&rules.read_only)));
        lines.push(format!(
            "home: {}",
            match &rules.hidden_home {
                Some(home) if self.is_enforced() => {
                    format!(
                        "{} hidden (rest of $HOME replaced with an empty tmpfs)",
                        home.display()
                    )
                }
                Some(home) => format!("{} (not hidden: no enforcing mechanism)", home.display()),
                None => "not restricted".to_string(),
            }
        ));
        if !self.grants.is_empty() {
            lines.push(format!(
                "escalated: {}",
                self.grants
                    .iter()
                    .map(SandboxGrant::describe)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines.push(landlock_line());
        if let Some(reason) = self
            .degraded_reason()
            .or_else(|| self.passthrough_reason.clone())
        {
            lines.push(format!(
                "unenforced: {reason} — commands run UNSANDBOXED on the host; \
                 permission policy still applies"
            ));
        }
        lines.join("\n")
    }

    /// Record that an enforcing mechanism failed while wrapping a command, so the
    /// command that is about to run on the host is reported as unsandboxed.
    fn mark_degraded(&self, reason: &str) {
        if let Ok(mut guard) = self.degraded.lock()
            && guard.is_none()
        {
            *guard = Some(reason.to_string());
        }
    }

    fn degraded_reason(&self) -> Option<String> {
        self.degraded.lock().ok().and_then(|guard| guard.clone())
    }

    /// True only when an OS mechanism is actually armed, not a pass-through, the
    /// Windows Job-Objects stub, or a wrap-time degradation. Callers gate degraded
    /// messaging on this.
    pub fn is_enforced(&self) -> bool {
        if self.degraded_reason().is_some() {
            return false;
        }
        matches!(
            self.mechanism,
            SandboxMechanism::Bubblewrap | SandboxMechanism::Seatbelt
        )
    }

    /// Fail-closed gate: `Ok` iff the profile is Off (explicit operator opt-out) or an
    /// OS mechanism is actually armed. Callers must refuse to spawn on `Err`.
    pub fn require_enforced(&self) -> Result<(), SandboxUnavailable> {
        if self.profile == SandboxProfile::Off || self.is_enforced() {
            return Ok(());
        }
        Err(SandboxUnavailable {
            profile: self.profile,
            mechanism: self.mechanism,
            reason: self
                .degraded_reason()
                .or_else(|| self.passthrough_reason.clone())
                .unwrap_or_else(|| "no enforcing mechanism on this platform".to_owned()),
        })
    }

    /// Wrap, then require enforcement. Order matters: a Seatbelt profile-write failure
    /// only marks the sandbox degraded *during* wrap, so checking before wrap would
    /// pass a (Seatbelt, not-yet-degraded) sandbox that then runs on the host.
    /// On `Err` the caller must not spawn the command.
    ///
    /// On success the child environment is cleared and rebuilt from the allowlist so a
    /// caller cannot leak the parent environment by forgetting the scrub step.
    pub fn wrap_command_enforced(
        &self,
        cmd: &mut Command,
        workspace_root: &Path,
    ) -> Result<(), SandboxUnavailable> {
        self.wrap_command(cmd, workspace_root);
        self.require_enforced()?;
        self.apply_scrubbed_env(cmd, workspace_root);
        Ok(())
    }

    /// Clear the child environment and copy only allowlisted, non-secret variables
    /// from the parent. MUST be called after wrapping: under Seatbelt the wrapper
    /// execs in place (its env becomes the child's), and `rewrap` does not preserve
    /// `env_clear` state, so scrubbing before wrap would leak the parent env.
    pub fn apply_scrubbed_env(&self, cmd: &mut Command, workspace_root: &Path) {
        cmd.env_clear();
        let rules = self.rules_for(workspace_root);
        for name in rules.env_passthrough() {
            if is_secret_env_name(&name) {
                continue;
            }
            if let Ok(value) = std::env::var(&name) {
                let value = if name.to_ascii_uppercase().contains("PROXY") {
                    strip_proxy_userinfo(&value)
                } else {
                    value
                };
                cmd.env(&name, value);
            }
        }
        // Declared by the caller for this one child, so it is applied rather than inherited.
        for (name, value) in &rules.child_env {
            cmd.env(name, value);
        }
    }

    /// Test-only constructor with a forced mechanism, so fail-closed refusal is
    /// testable on hosts without bubblewrap. The setter that uses it in dependent
    /// crates is `#[cfg(test)]`; production code cannot forge a sandbox.
    #[cfg(feature = "test-seam")]
    #[doc(hidden)]
    pub fn forced_for_test(
        profile: SandboxProfile,
        mechanism: SandboxMechanism,
        reason: Option<String>,
    ) -> Self {
        Self {
            profile,
            mechanism,
            paths: SandboxPaths::from_env("."),
            network_requested: false,
            extra_read_only: Vec::new(),
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason: reason,
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir: None,
        }
    }

    /// Human-readable degradation notice, or None when enforced / no reason given.
    /// The wording is deliberately blunt: a pass-through sandbox means the command
    /// ran with full host filesystem and network access, and the model reading the
    /// tool result must not mistake that for isolation.
    pub fn enforcement_notice(&self) -> Option<String> {
        if self.is_enforced() {
            return None;
        }
        let reason = self
            .degraded_reason()
            .or_else(|| self.passthrough_reason.clone())?;
        let state = if self.profile == SandboxProfile::Off {
            "disabled"
        } else {
            "unavailable"
        };
        Some(format!(
            "sandbox {state} ({reason}) — command ran UNSANDBOXED on the host; \
             no filesystem or network isolation was applied"
        ))
    }

    /// Name of the platform this binary runs on, for diagnostics.
    pub fn platform() -> &'static str {
        if cfg!(target_os = "android") {
            "android"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "other"
        }
    }

    /// Wrap `cmd` so it runs inside the sandbox.
    ///
    /// **Stdio is not carried over.** Wrapping rebuilds the command (`rewrap`), and
    /// `std::process::Command` has no stdio getter, so `stdin`/`stdout`/`stderr` configured
    /// *before* this call are silently dropped and the child inherits the runtime's own
    /// descriptors. That failure is quiet and dangerous: a caller that spawned a wrapped
    /// helper with `stdout(Stdio::piped())` read zero bytes while the child exited 0, and a
    /// wrapped MCP server talked to the terminal instead of its JSON-RPC pipe. Configure
    /// stdio after wrapping; `crates/vikram-os/tests/spawn_gate_coverage.rs` enforces the
    /// order for the v2 crates.
    pub fn wrap_command(&self, cmd: &mut Command, workspace_root: &Path) {
        let rules = self.rules_for(workspace_root);
        match self.mechanism {
            SandboxMechanism::Bubblewrap => self.wrap_bubblewrap(cmd, &rules),
            SandboxMechanism::Seatbelt => match &self.profile_dir {
                Some(dir) => match self.write_seatbelt_profile(&rules, dir) {
                    Ok(profile) => rewrap(
                        cmd,
                        "/usr/bin/sandbox-exec",
                        vec!["-f".to_string(), profile.display().to_string()],
                    ),
                    // Failing open here would run the command with full host access
                    // while `mechanism` still claims Seatbelt — record the degradation
                    // so `is_enforced`/`enforcement_notice` report it honestly.
                    Err(_) => {
                        self.mark_degraded("seatbelt profile could not be written; running on host")
                    }
                },
                None => self.mark_degraded("no seatbelt profile path; running on host"),
            },
            SandboxMechanism::Landlock => {
                // Landlock is applied from inside a wrapper binary that this crate does not ship.
                // Falling through runs on the host, and `describe`/`enforcement_notice` say so.
            }
            SandboxMechanism::JobObjects => {
                // Stub: Windows cannot enforce an ACL from Command; the child runs on the host.
                // Degradation is surfaced via enforcement_notice().
            }
            SandboxMechanism::PassThrough => {}
        }
    }

    fn wrap_bubblewrap(&self, cmd: &mut Command, rules: &SandboxRules) {
        rewrap(cmd, "bwrap", rules.bwrap_args());
    }

    fn write_seatbelt_profile(
        &self,
        rules: &SandboxRules,
        dir: &SeatbeltProfileDir,
    ) -> std::io::Result<PathBuf> {
        dir.write_profile(&self.seatbelt_profile_text(rules))
    }

    /// The SBPL document for these rules. `file-read*` is allowed globally so
    /// toolchains, system libraries, and `/usr` work; the deny rules generated
    /// from [`SENSITIVE_HOME_DIRS`]/[`SENSITIVE_HOME_FILES`] carve credential
    /// stores back out. In SBPL a `deny` always wins over an `allow` for the
    /// same operation, so order in the file does not matter — they are grouped
    /// together for readability.
    fn seatbelt_profile_text(&self, rules: &SandboxRules) -> String {
        let network = if rules.network {
            "\n(allow network*)"
        } else {
            ""
        };
        let writable = rules
            .read_write
            .iter()
            .map(|p| format!("(subpath \"{}\")", p.display()))
            .chain([
                "(subpath \"/tmp\")".to_string(),
                "(subpath \"/private/tmp\")".to_string(),
            ])
            .collect::<Vec<_>>()
            .join(" ");
        let extras = rules
            .read_only
            .iter()
            .map(|p| format!("(allow file-read* (subpath \"{}\"))", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        let mut denies = String::new();
        for path in seatbelt_sensitive_dirs(self.paths.home.as_deref()) {
            denies.push_str(&format!(
                "(deny file-read* (subpath \"{}\"))\n",
                sbpl_path(&path)
            ));
        }
        for path in seatbelt_sensitive_files(self.paths.home.as_deref()) {
            let quoted = sbpl_path(&path);
            // Files get a write deny too: `.cargo/credentials.toml` sits inside a
            // writable root under Build, so a sandboxed command could otherwise
            // plant or rewrite registry credentials.
            denies.push_str(&format!(
                "(deny file-read* (literal \"{quoted}\"))\n\
                 (deny file-write* (literal \"{quoted}\"))\n"
            ));
        }
        // A deny wins over the `file-write*` allow regardless of order, so these carve the VCS
        // control paths out of a workspace that is otherwise writable. The directory form uses
        // `subpath` so hooks cannot be replaced wholesale.
        for (path, is_dir) in rules.vcs_write_guards() {
            let quoted = sbpl_path(&path);
            let selector = if is_dir { "subpath" } else { "literal" };
            denies.push_str(&format!("(deny file-write* ({selector} \"{quoted}\"))\n"));
        }
        format!(
            "(version 1)\n(deny default)\n(allow process-fork)\n(allow sysctl-read)\n(allow file-read*)\n(allow file-write* {writable})\n(allow signal (target self))\n(allow iokit-open)\n{denies}{network}\n{extras}\n"
        )
    }

    /// Verify that isolation is actually enforced by checking the mechanism is available.
    pub fn verify(&self) -> (bool, String) {
        if let Some(reason) = self.degraded_reason() {
            return (false, format!("sandbox degraded at wrap time: {reason}"));
        }
        match self.mechanism {
            SandboxMechanism::Bubblewrap => match bwrap_status() {
                Ok(()) => (true, "bubblewrap available".into()),
                Err(detail) => (false, detail),
            },
            SandboxMechanism::Seatbelt => {
                (sandbox_exec_available(), "sandbox-exec available".into())
            }
            SandboxMechanism::Landlock => {
                let status = landlock_status();
                (
                    false,
                    format!(
                        "landlock lsm present={} but no enforcing wrapper is shipped",
                        status.lsm_present
                    ),
                )
            }
            SandboxMechanism::JobObjects => (
                false,
                self.passthrough_reason
                    .clone()
                    .unwrap_or_else(|| "windows job objects stub only".into()),
            ),
            SandboxMechanism::PassThrough => (
                false,
                self.passthrough_reason
                    .clone()
                    .unwrap_or_else(|| "no isolation".into()),
            ),
        }
    }
}

fn detect_mechanism() -> (SandboxMechanism, Option<String>) {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        match bwrap_status() {
            Ok(()) => (SandboxMechanism::Bubblewrap, None),
            Err(bwrap_error) => {
                let landlock = landlock_status();
                let detail = if landlock.lsm_present {
                    "landlock lsm is present but no enforcing wrapper is shipped"
                } else {
                    "landlock is not present in this kernel's LSM list"
                };
                let bwrap_note = if bwrap_error.contains("could not be run") {
                    "bubblewrap not installed".to_string()
                } else {
                    format!("bubblewrap unusable ({bwrap_error})")
                };
                (
                    SandboxMechanism::PassThrough,
                    Some(format!("{bwrap_note} and {detail}; OS isolation inactive")),
                )
            }
        }
    } else if cfg!(target_os = "macos") {
        if sandbox_exec_available() {
            (SandboxMechanism::Seatbelt, None)
        } else {
            (
                SandboxMechanism::PassThrough,
                Some("sandbox-exec not available; OS isolation inactive".into()),
            )
        }
    } else if cfg!(target_os = "windows") {
        // Windows has no supported OS isolation here; Job objects only track the child so it does
        // not outlive the host. Degrade gracefully, never fake it.
        (
            SandboxMechanism::JobObjects,
            Some(
                "windows: Job Objects stub only (child tracking, no ACL); degraded to pass-through"
                    .into(),
            ),
        )
    } else {
        (
            SandboxMechanism::PassThrough,
            Some("platform offers no supported isolation mechanism".into()),
        )
    }
}

fn hidden_home_for(paths: &SandboxPaths) -> Option<PathBuf> {
    let home = paths.home.as_ref()?;
    if home == &paths.workspace_root {
        return None;
    }
    Some(home.clone())
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn push_one(args: &mut Vec<String>, flag: &str, value: &Path) {
    args.push(flag.to_string());
    args.push(value.display().to_string());
}

/// A bind mount takes SRC and DEST; both are the same host path here. The path is absolutised
/// so a relative one can never be resolved against the new root and shadow it.
fn push_bind(args: &mut Vec<String>, flag: &str, path: &Path) {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let path = path.display().to_string();
    args.push(flag.to_string());
    args.push(path.clone());
    args.push(path);
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `$HOME`-relative directories a sandboxed command must never read, even though the
/// Seatbelt profile allows `file-read*` generally: SSH/GPG keys, cloud and cluster
/// credentials, browser profiles, and the runtime's own state (`.vikram` holds the
/// `.env` with provider keys). Threat model: a build script or a prompt-injected
/// `shell.run` command could otherwise `cat ~/.ssh/id_rsa` and exfiltrate it — under
/// bubblewrap the whole of `$HOME` is a tmpfs, but Seatbelt has no equivalent hide, so
/// these subtrees are denied explicitly. Keep this list small and well-known; anything
/// broader belongs in the profile, not here.
const SENSITIVE_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".terraform.d",
    ".minikube",
    ".mozilla",
    ".thunderbird",
    ".config/gh",
    ".config/gcloud",
    ".config/hub",
    ".config/gcp",
    // Browser profiles and the macOS keychain live under ~/Library.
    "Library/Keychains",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Google/Chrome Beta",
    "Library/Application Support/Chromium",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Firefox",
    "Library/Application Support/Arc",
    ".vikram",
];

/// `$HOME`-relative credential *files*. These get a `file-write*` deny as well as a
/// read deny because some sit inside a writable root (`$CARGO_HOME` is writable under
/// Build) where the allow-list would otherwise let a sandboxed command rewrite them.
const SENSITIVE_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".dockercfg",
    ".cargo/credentials",
    ".cargo/credentials.toml",
];

/// Directories the Seatbelt profile denies reads on: the sensitive `$HOME` subtrees,
/// every other user's home directory, and the resolved `VIKRAM_HOME` (including named
/// profiles such as `~/.vikram-<name>`, whose `.env` carries provider keys).
fn seatbelt_sensitive_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home {
        dirs.extend(SENSITIVE_HOME_DIRS.iter().map(|rel| home.join(rel)));
    }
    // Other login homes: a sandboxed command has no business reading another user's
    // files. `/Users` is macOS — the only platform Seatbelt runs on — and `/home`
    // keeps the rule list honest if the profile is ever generated elsewhere.
    for root in [Path::new("/Users"), Path::new("/home")] {
        dirs.extend(other_user_homes(root, home));
    }
    // `VIKRAM_HOME` may live outside `$HOME` or be a sibling profile inside it.
    if let Some(custom) = env_path("VIKRAM_HOME")
        && custom.is_absolute()
    {
        dirs.push(custom);
    }
    dirs
}

fn seatbelt_sensitive_files(home: Option<&Path>) -> Vec<PathBuf> {
    home.map(|home| {
        SENSITIVE_HOME_FILES
            .iter()
            .map(|rel| home.join(rel))
            .collect()
    })
    .unwrap_or_default()
}

/// Every home directory under `users_root` except the caller's own and `Shared`.
/// A missing or unreadable root (non-macOS host, restricted `/Users`) yields an
/// empty list rather than failing profile generation.
fn other_user_homes(users_root: &Path, current_home: Option<&Path>) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(users_root) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .filter(|path| Some(path.as_path()) != current_home)
        .filter(|path| path.file_name().is_some_and(|name| name != "Shared"))
        .collect()
}

/// Quote a path for SBPL: backslashes and double quotes are the only escapes the
/// profile language needs inside a string literal.
fn sbpl_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn landlock_line() -> String {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return "landlock: not applicable on this platform".to_string();
    }
    let status = landlock_status();
    if !status.lsm_present {
        return "landlock: lsm absent".to_string();
    }
    let abi = match status.abi_at_least {
        Some(abi) => format!("abi>={abi}"),
        None => "abi unknown".to_string(),
    };
    let kernel = status
        .kernel_release
        .map(|release| format!(" (derived from kernel {release}, not queried)"))
        .unwrap_or_default();
    format!(
        "landlock: lsm present, {abi}{kernel}, no enforcing wrapper shipped -> not used for enforcement"
    )
}

/// What this host's kernel offers for Landlock. The ABI is derived from the kernel release
/// because querying it needs a syscall this crate does not link; it is reported as a floor.
pub fn landlock_status() -> LandlockStatus {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return LandlockStatus::default();
    }
    let lsm_present = std::fs::read_to_string("/sys/kernel/security/lsm")
        .map(|list| list.split(',').any(|name| name.trim() == "landlock"))
        .unwrap_or(false);
    let kernel_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|release| release.trim().to_string())
        .filter(|release| !release.is_empty());
    let abi_at_least = kernel_release.as_deref().and_then(landlock_abi_floor);
    LandlockStatus {
        lsm_present,
        abi_at_least,
        kernel_release,
        enforcing_wrapper: false,
    }
}

/// Landlock ABI introduction points, from the kernel's own documentation. A kernel newer than
/// the last row is reported at the last known ABI.
fn landlock_abi_floor(release: &str) -> Option<u32> {
    const ABI: &[(u32, u32, u32)] = &[
        (5, 13, 1),
        (5, 19, 2),
        (6, 2, 3),
        (6, 7, 4),
        (6, 10, 5),
        (6, 12, 6),
    ];
    let mut parts = release.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let mut floor = None;
    for (maj, min, abi) in ABI {
        if (major, minor) >= (*maj, *min) {
            floor = Some(*abi);
        } else {
            break;
        }
    }
    floor
}

fn errno_for(text: &str) -> Option<(i32, &'static str)> {
    const MARKERS: &[(&str, i32, &str)] = &[
        ("read-only file system", 30, "EROFS"),
        ("operation not permitted", 1, "EPERM"),
        ("permission denied", 13, "EACCES"),
        ("network is unreachable", 101, "ENETUNREACH"),
        ("no route to host", 113, "EHOSTUNREACH"),
        ("connection refused", 111, "ECONNREFUSED"),
    ];
    MARKERS
        .iter()
        .find(|(marker, _, _)| text.contains(marker))
        .map(|(_, errno, symbol)| (*errno, *symbol))
}

fn errno_suffix(errno: Option<(i32, &'static str)>) -> String {
    match errno {
        Some((code, symbol)) => format!(" ({symbol}/{code})"),
        None => String::new(),
    }
}

fn network_marker(text: &str) -> bool {
    [
        "network is unreachable",
        "could not resolve host",
        "temporary failure in name resolution",
        "name or service not known",
        "failed to connect",
        "connection refused",
        "no route to host",
        "enetunreach",
        "eai_again",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn filesystem_marker(text: &str) -> bool {
    [
        "read-only file system",
        "operation not permitted",
        "permission denied",
        "erofs",
        "eperm",
        "eacces",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn evidence_for(
    errno: Option<(i32, &'static str)>,
    exit_code: Option<i32>,
    stderr: &str,
) -> DenialEvidence {
    let message = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string();
    match errno {
        Some((code, symbol)) => DenialEvidence::Errno {
            errno: code,
            symbol: symbol.to_string(),
            message,
        },
        None => match exit_code {
            Some(code) => DenialEvidence::ExitCode { code },
            None => DenialEvidence::Text { message },
        },
    }
}

fn access_word(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::Write => "write",
        Access::Execute => "execute",
        Access::Unknown => "filesystem access",
    }
}

/// Best-effort: the longest absolute-looking token in the message. Returns `None` rather than a
/// guess when the message names no path.
fn extract_path(stderr: &str) -> Option<PathBuf> {
    let mut best: Option<&str> = None;
    for raw in stderr.split(|c: char| {
        c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '(' | ')' | ',' | ';' | '[' | ']')
    }) {
        let token = raw.trim_end_matches(':');
        if token.starts_with('/') && token.len() > 1 {
            let longer = best.is_none_or(|current| token.len() > current.len());
            if longer {
                best = Some(token);
            }
        }
    }
    best.map(PathBuf::from)
}

fn extract_endpoint(stderr: &str) -> (Option<String>, Option<u16>) {
    let lower = stderr.to_ascii_lowercase();
    let mut host = None;
    let mut port = None;

    // curl: "Failed to connect to <host> port <n> ..."
    if let Some(index) = lower.find(" port ") {
        port = stderr[index + 6..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok();
    }

    // curl: "Failed to connect to <host>:<n>", "Could not resolve host: <host>"
    let anchor = ["connect to ", "resolve host: ", "resolve host "]
        .iter()
        .filter_map(|needle| lower.find(needle).map(|index| (index, needle.len())))
        .min_by_key(|(index, _)| *index);
    if let Some((index, len)) = anchor {
        let token = stderr[index + len..]
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .trim_end_matches(['.', ',', ')', ';']);
        match token.rsplit_once(':') {
            Some((name, digits))
                if !name.is_empty()
                    && !name.contains('/')
                    && !digits.is_empty()
                    && digits.chars().all(|c| c.is_ascii_digit()) =>
            {
                host = Some(name.to_string());
                if port.is_none() {
                    port = digits.parse().ok();
                }
            }
            _ if !token.is_empty() && !token.contains('/') => {
                host = Some(token.to_string());
            }
            _ => {}
        }
    }
    (host, port)
}

/// Rebuild `cmd` as `wrapper <preargs...> <program> <args...>`, preserving program, args,
/// environment and cwd.
///
/// Stdio is **not** preserved: `Command` exposes getters for everything else but not for
/// stdio, so a caller must configure `stdin`/`stdout`/`stderr` after wrapping.
fn rewrap<S: Into<String>>(cmd: &mut Command, wrapper: &str, preargs: Vec<S>) {
    let previous = std::mem::replace(cmd, Command::new(wrapper));
    // The program stays an `OsString`: a non-UTF-8 path used to restore the *unsandboxed*
    // command, which ran with full host access while the caller believed it was wrapped.
    let program = previous.get_program().to_os_string();
    let args: Vec<std::ffi::OsString> = previous.get_args().map(|a| a.to_os_string()).collect();
    let dir = previous.get_current_dir().map(|d| d.to_path_buf());
    let envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = previous
        .get_envs()
        .map(|(key, value)| (key.to_os_string(), value.map(std::ffi::OsStr::to_os_string)))
        .collect();

    let new_cmd = cmd;
    for arg in preargs {
        new_cmd.arg(arg.into());
    }
    new_cmd.arg(program);
    for arg in args {
        new_cmd.arg(arg);
    }
    // Environment set before wrapping belongs to the child command, not the wrapper: under
    // Seatbelt the wrapper execs the child in place, so dropping these both lost caller intent
    // (`env_clear` + an allowlist in `git`) and leaked the runtime's full environment — provider
    // keys included — to every sandboxed command. Under bwrap `--clearenv` still filters them,
    // which is the passthrough list's job.
    for (key, value) in envs {
        match value {
            Some(value) => {
                new_cmd.env(key, value);
            }
            None => {
                new_cmd.env_remove(key);
            }
        }
    }
    if let Some(dir) = dir {
        new_cmd.current_dir(dir);
    }
}

fn bwrap_status() -> Result<(), String> {
    match bwrap_capability().detail() {
        None => Ok(()),
        Some(detail) => Err(detail),
    }
}

fn sandbox_exec_available() -> bool {
    Path::new("/usr/bin/sandbox-exec").exists()
}

static SEATBELT_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct SeatbeltProfileDir {
    path: PathBuf,
    next_file: AtomicU64,
}

impl SeatbeltProfileDir {
    fn create() -> Option<Self> {
        Self::create_in(&std::env::temp_dir()).ok()
    }

    fn create_in(base: &Path) -> std::io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SEATBELT_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nonce = unique_nonce();
            let candidate = base.join(format!("vikram-seatbelt-{pid}-{seq}-{nonce:016x}"));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => {
                    return Ok(Self {
                        path: candidate,
                        next_file: AtomicU64::new(0),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique seatbelt profile directory",
        ))
    }

    fn write_profile(&self, content: &str) -> std::io::Result<PathBuf> {
        use std::io::Write;
        for _ in 0..64 {
            let seq = self.next_file.fetch_add(1, Ordering::Relaxed);
            let path = self.path.join(format!("profile-{seq}.sb"));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    file.write_all(content.as_bytes())?;
                    return Ok(path);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique seatbelt profile file",
        ))
    }
}

impl Drop for SeatbeltProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn unique_nonce() -> u64 {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut bytes = [0u8; 8];
        if let Ok(mut file) = std::fs::File::open("/dev/urandom")
            && file.read_exact(&mut bytes).is_ok()
        {
            return u64::from_ne_bytes(bytes);
        }
    }
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(elapsed.as_nanos());
    }
    hasher.write_u32(std::process::id());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> SandboxPaths {
        SandboxPaths {
            workspace_root: PathBuf::from("/work/project"),
            home: Some(PathBuf::from("/home/dev")),
            cargo_home: Some(PathBuf::from("/home/dev/.cargo")),
            rustup_home: Some(PathBuf::from("/home/dev/.rustup")),
            target_dir: PathBuf::from("/work/project/target"),
        }
    }

    #[test]
    fn a_relative_workspace_root_never_rebinds_the_root() {
        // `--bind . .` resolves the destination inside the new root, so bubblewrap would mount
        // the workspace over `/` and every helper would vanish. Both the rules and the argv must
        // carry an absolute path instead.
        let sandbox = Sandbox {
            profile: SandboxProfile::Strict,
            ..Sandbox::detect_with_profile(SandboxProfile::Strict, false, Vec::new())
        };
        let rules = sandbox.rules_for(Path::new("."));
        assert!(
            rules.workspace_root.is_absolute(),
            "rules root must be absolute: {:?}",
            rules.workspace_root
        );

        let args = rules.bwrap_args();
        let bind_flags = [
            "--bind",
            "--bind-try",
            "--ro-bind",
            "--ro-bind-try",
            "--dev-bind",
            "--dev-bind-try",
        ];
        for (index, arg) in args.iter().enumerate() {
            if !bind_flags.contains(&arg.as_str()) {
                continue;
            }
            let Some(dest) = args.get(index + 2) else {
                panic!("bind without a destination: {args:?}");
            };
            assert!(
                Path::new(dest).is_absolute(),
                "bind destination `{dest}` must be absolute"
            );
        }
    }

    #[test]
    fn strict_is_the_default_profile() {
        assert_eq!(SandboxProfile::default(), SandboxProfile::Strict);
    }

    #[test]
    fn confinement_mode_round_trips_and_rejects_unknown() {
        for mode in [
            ConfinementMode::None,
            ConfinementMode::Sandbox,
            ConfinementMode::Docker,
        ] {
            assert_eq!(ConfinementMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(
            ConfinementMode::parse(" host "),
            Some(ConfinementMode::Sandbox)
        );
        assert_eq!(ConfinementMode::parse("vm"), None);
        assert_eq!(ConfinementMode::default(), ConfinementMode::Sandbox);
    }

    #[test]
    fn only_build_wants_the_network() {
        assert!(SandboxProfile::Build.wants_network());
        assert!(!SandboxProfile::Strict.wants_network());
        assert!(!SandboxProfile::Off.wants_network());
    }

    #[test]
    fn off_profile_denies_nothing() {
        let rules = SandboxRules::for_profile(SandboxProfile::Off, &paths());
        assert!(rules.is_noop());
        assert!(rules.network);
        assert!(rules.read_write.is_empty());
        assert!(rules.hidden_home.is_none());
        assert!(rules.allows_write(Path::new("/etc/shadow")));
        assert!(!rules.bwrap_args().contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn build_profile_grants_cargo_home_target_and_network() {
        let rules = SandboxRules::for_profile(SandboxProfile::Build, &paths());
        assert!(rules.network);
        assert_eq!(
            rules.read_write,
            vec![
                PathBuf::from("/work/project"),
                PathBuf::from("/work/project/target"),
                PathBuf::from("/home/dev/.cargo"),
                PathBuf::from("/home/dev/.rustup"),
            ]
        );
        assert_eq!(
            rules.target_dir.as_deref(),
            Some(Path::new("/work/project/target"))
        );
        assert_eq!(rules.hidden_home.as_deref(), Some(Path::new("/home/dev")));
        assert!(rules.allows_write(Path::new("/home/dev/.cargo/registry/cache/x.crate")));
        assert!(rules.allows_write(Path::new("/work/project/target/debug/deps")));
        assert!(!rules.allows_write(Path::new("/home/dev/Documents/notes.md")));
        assert!(!rules.allows_read(Path::new("/home/dev/Documents/notes.md")));
        assert!(rules.allows_read(Path::new("/home/dev/.cargo/config.toml")));
        assert!(rules.allows_read(Path::new("/usr/lib/libc.so")));
    }

    #[test]
    fn every_profile_unshares_the_pid_namespace_and_dies_with_its_parent() {
        for profile in [SandboxProfile::Strict, SandboxProfile::Build] {
            let args = SandboxRules::for_profile(profile, &paths()).bwrap_args();
            let pid = args
                .iter()
                .position(|arg| arg == "--unshare-pid")
                .unwrap_or_else(|| panic!("{profile:?} must unshare the pid namespace: {args:?}"));
            let proc = args
                .iter()
                .position(|arg| arg == "--proc")
                .expect("the profile mounts /proc");
            assert!(
                pid < proc,
                "{profile:?} must unshare pid before /proc is mounted"
            );
            assert!(
                args.iter().any(|arg| arg == "--die-with-parent"),
                "{profile:?} must not outlive the runtime"
            );
            assert!(
                args.iter().any(|arg| arg == "--clearenv"),
                "{profile:?} must not pass the environment through"
            );
        }
    }

    #[test]
    fn strict_profile_grants_only_the_workspace_and_no_network() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        assert_eq!(rules.read_write, vec![PathBuf::from("/work/project")]);
        assert!(!rules.network);
        assert!(rules.target_dir.is_none());
        assert!(!rules.allows_write(Path::new("/home/dev/.cargo")));
        assert!(
            !rules.allows_write(Path::new("/home/dev/target")),
            "a target dir outside the workspace is not granted"
        );
        assert_eq!(rules.hidden_home.as_deref(), Some(Path::new("/home/dev")));
        assert!(rules.bwrap_args().contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn build_profile_binds_cargo_home_after_hiding_home() {
        let rules = SandboxRules::for_profile(SandboxProfile::Build, &paths());
        let args = rules.bwrap_args();
        let tmpfs_home = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == "/home/dev")
            .expect("home hidden with a tmpfs");
        let cargo = args
            .windows(3)
            .position(|w| {
                w[0] == "--bind-try" && w[1] == "/home/dev/.cargo" && w[2] == "/home/dev/.cargo"
            })
            .expect("cargo home bound as SRC and DEST");
        assert!(
            cargo > tmpfs_home,
            "cargo home must be bound over the tmpfs"
        );
        assert!(!args.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn workspace_inside_home_is_still_writable_after_the_home_tmpfs() {
        let mut p = paths();
        p.workspace_root = PathBuf::from("/home/dev/code/app");
        p.target_dir = PathBuf::from("/home/dev/code/app/target");
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &p);
        assert_eq!(rules.hidden_home.as_deref(), Some(Path::new("/home/dev")));
        let args = rules.bwrap_args();
        let home = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == "/home/dev")
            .expect("home hidden");
        let workspace = args
            .windows(3)
            .position(|w| {
                w[0] == "--bind" && w[1] == "/home/dev/code/app" && w[2] == "/home/dev/code/app"
            })
            .expect("workspace bound as SRC and DEST");
        assert!(workspace > home);
    }

    #[test]
    fn caller_can_only_narrow_the_profile() {
        let strict = Sandbox::detect_with_profile(SandboxProfile::Strict, true, vec![]);
        assert!(!strict.rules().network, "strict must not be widened");

        let build_narrowed = Sandbox::detect_with_profile(SandboxProfile::Build, false, vec![]);
        assert!(!build_narrowed.rules().network, "build may be narrowed");

        let build = Sandbox::detect_with_profile(SandboxProfile::Build, true, vec![]);
        assert!(build.rules().network);
    }

    #[test]
    fn extra_read_only_mounts_are_applied() {
        let sandbox = Sandbox::detect_with_profile(
            SandboxProfile::Strict,
            false,
            vec![PathBuf::from("/opt/vendor")],
        );
        assert_eq!(
            sandbox.rules().read_only,
            vec![PathBuf::from("/opt/vendor")]
        );
        assert!(!sandbox.rules().allows_write(Path::new("/opt/vendor/x")));
        assert!(sandbox.rules().allows_read(Path::new("/opt/vendor/x")));
    }

    #[test]
    fn escalation_grants_exactly_one_capability() {
        let strict = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        let networked = strict.escalate(SandboxGrant::Network);
        assert!(networked.rules().network);
        assert!(!strict.rules().network, "the original policy is untouched");
        assert_eq!(networked.escalated(), &[SandboxGrant::Network]);

        let with_cache =
            strict.escalate(SandboxGrant::WritePath(PathBuf::from("/home/dev/.cargo")));
        assert!(
            with_cache
                .rules()
                .allows_write(Path::new("/home/dev/.cargo"))
        );
        assert!(!with_cache.rules().network);
        assert_eq!(with_cache.rules().read_write.len(), 2);
    }

    #[test]
    fn a_grant_arg_parses_and_round_trips_through_arg() {
        assert_eq!(SandboxGrant::parse("network"), Some(SandboxGrant::Network));
        assert_eq!(SandboxGrant::parse("NETWORK"), Some(SandboxGrant::Network));
        assert_eq!(
            SandboxGrant::parse("read:/home/dev/.cargo"),
            Some(SandboxGrant::ReadPath(PathBuf::from("/home/dev/.cargo")))
        );
        assert_eq!(
            SandboxGrant::parse("write:target/out"),
            Some(SandboxGrant::WritePath(PathBuf::from("target/out")))
        );
        for bad in ["", "net", "read:", "write:", "read /x", "exec:rm"] {
            assert_eq!(SandboxGrant::parse(bad), None, "`{bad}` must not parse");
        }
        // `arg` is the spelling `parse` accepts, so a denial's retry hint is copy-pasteable.
        for grant in [
            SandboxGrant::Network,
            SandboxGrant::ReadPath(PathBuf::from("/a b")),
            SandboxGrant::WritePath(PathBuf::from("rel/dir")),
        ] {
            assert_eq!(
                SandboxGrant::parse(&grant.arg()),
                Some(grant.clone()),
                "{}",
                grant.arg()
            );
        }
    }

    #[test]
    fn a_denial_carries_a_reason_and_the_path() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        let denial = SandboxDenial::classify(
            &rules,
            Some(101),
            "error: failed to write /home/dev/.cargo/registry/index: \
             Read-only file system (os error 30)",
        )
        .expect("a denial");
        assert!(matches!(
            denial.capability,
            DeniedCapability::Path {
                access: Access::Write,
                ..
            }
        ));
        assert_eq!(
            denial.path(),
            Some(Path::new("/home/dev/.cargo/registry/index"))
        );
        assert!(denial.reason.contains("strict"));
        assert!(denial.reason.contains("EROFS"));
        assert!(!denial.reason.is_empty());
        assert!(matches!(
            denial.evidence,
            DenialEvidence::Errno { errno: 30, .. }
        ));
        assert_eq!(
            denial.escalation(),
            Some(SandboxGrant::WritePath(PathBuf::from(
                "/home/dev/.cargo/registry/index"
            )))
        );
    }

    #[test]
    fn a_network_denial_names_the_endpoint_and_escalates_to_network() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        let denial = SandboxDenial::classify(
            &rules,
            Some(7),
            "curl: (7) Failed to connect to index.crates.io port 443 after 0 ms: \
             Network is unreachable",
        )
        .expect("a denial");
        match &denial.capability {
            DeniedCapability::Network { host, port } => {
                assert_eq!(host.as_deref(), Some("index.crates.io"));
                assert_eq!(*port, Some(443));
            }
            other => panic!("expected a network denial, got {other:?}"),
        }
        assert_eq!(denial.escalation(), Some(SandboxGrant::Network));
        assert!(!denial.reason.is_empty());
    }

    #[test]
    fn a_denial_without_a_reported_path_says_so() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        let denial = SandboxDenial::classify(&rules, Some(1), "sh: 1: Operation not permitted")
            .expect("a denial");
        assert_eq!(denial.path(), None);
        assert!(denial.reason.contains("did not report which path"));
        assert!(matches!(
            denial.evidence,
            DenialEvidence::Errno {
                errno: 1,
                ref symbol,
                ..
            } if symbol == "EPERM"
        ));
        assert_eq!(denial.escalation(), None, "no path means no honest grant");
    }

    #[test]
    fn failures_inside_an_allowed_root_are_not_sandbox_denials() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        assert!(
            SandboxDenial::classify(
                &rules,
                Some(1),
                "failed to write /work/project/src/main.rs: Read-only file system"
            )
            .is_none()
        );
        assert!(
            SandboxDenial::classify(&rules, Some(1), "error: could not compile `serde`").is_none()
        );
    }

    #[test]
    fn an_unenforced_sandbox_never_reports_a_denial() {
        let sandbox = Sandbox::disabled("off for the test");
        assert!(
            sandbox
                .classify_denial(
                    Some(1),
                    "failed to write /home/dev/.cargo: Read-only file system"
                )
                .is_none()
        );
    }

    #[test]
    fn describe_is_honest_about_enforcement() {
        let sandbox = Sandbox::disabled("test");
        let report = sandbox.describe();
        assert!(report.contains("profile=off"));
        assert!(report.contains("enforced=false"));
        assert!(report.contains("unenforced:"));
        assert!(report.contains("mechanism=PassThrough"));
        assert!(!report.contains("enforced=true"));
    }

    #[test]
    fn describe_names_the_profile_and_network_state() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Build, true, vec![]);
        let report = sandbox.describe();
        assert!(report.contains("profile=build"));
        assert!(report.contains("network=shared"));
        assert!(report.contains("filesystem rw:"));
        assert!(report.contains("enforced="));
        let strict = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        assert!(strict.describe().contains("network=denied"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn describe_reports_landlock_as_available_but_unused() {
        let status = landlock_status();
        let report = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]).describe();
        if status.lsm_present {
            assert!(report.contains("landlock: lsm present"));
            assert!(report.contains("not used for enforcement"));
        } else {
            assert!(report.contains("landlock: lsm absent"));
        }
        if let Some(release) = &status.kernel_release {
            assert!(release.starts_with(|c: char| c.is_ascii_digit()));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_abi_floor_tracks_the_kernel_release() {
        assert_eq!(landlock_abi_floor("5.10.0"), None);
        assert_eq!(landlock_abi_floor("5.13.0"), Some(1));
        assert_eq!(landlock_abi_floor("6.2.1"), Some(3));
        assert_eq!(landlock_abi_floor("7.2.15-1-omarchy"), Some(6));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verify_matches_the_mechanism() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        let (ok, message) = sandbox.verify();
        assert_eq!(ok, sandbox.is_enforced());
        assert!(!message.is_empty());
    }

    #[test]
    fn verify_reports_honestly() {
        let sandbox = Sandbox::disabled("test");
        let (ok, _) = sandbox.verify();
        assert!(!ok);
    }

    #[test]
    fn disabled_is_not_enforced_and_has_notice() {
        let sandbox = Sandbox::disabled("off");
        assert!(!sandbox.is_enforced());
        let notice = sandbox.enforcement_notice().unwrap();
        assert!(notice.contains("sandbox disabled"));
        assert!(notice.contains("UNSANDBOXED"));
        assert!(notice.contains("no filesystem or network isolation"));
    }

    /// A `Sandbox` literal with a fake home so the Seatbelt profile text can be
    /// asserted without depending on the host's real `$HOME`.
    fn seatbelt_sandbox(home: &Path) -> Sandbox {
        Sandbox {
            profile: SandboxProfile::Strict,
            mechanism: SandboxMechanism::Seatbelt,
            paths: SandboxPaths {
                workspace_root: PathBuf::from("/work/project"),
                home: Some(home.to_path_buf()),
                cargo_home: None,
                rustup_home: None,
                target_dir: PathBuf::from("/work/project/target"),
            },
            network_requested: false,
            extra_read_only: Vec::new(),
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason: None,
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir: None,
        }
    }

    #[test]
    fn seatbelt_profile_denies_sensitive_home_subtrees() {
        let sandbox = seatbelt_sandbox(Path::new("/home/dev"));
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &sandbox.paths);
        let text = sandbox.seatbelt_profile_text(&rules);

        // General reads still work — the toolchain depends on them.
        assert!(text.contains("(allow file-read*)"));
        // Credential stores are carved back out; deny wins over allow in SBPL.
        for dir in [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker",
            ".config/gh",
            ".vikram",
            "Library/Keychains",
        ] {
            let rule = format!("(deny file-read* (subpath \"/home/dev/{dir}\"))");
            assert!(text.contains(&rule), "missing deny for {dir}");
        }
        // Credential files deny reads and writes (they can sit inside $CARGO_HOME).
        assert!(text.contains("(deny file-read* (literal \"/home/dev/.netrc\"))"));
        assert!(text.contains("(deny file-write* (literal \"/home/dev/.netrc\"))"));
        assert!(text.contains("(deny file-read* (literal \"/home/dev/.cargo/credentials.toml\"))"));
        assert!(
            text.contains("(deny file-write* (literal \"/home/dev/.cargo/credentials.toml\"))")
        );
    }

    #[test]
    fn seatbelt_sensitive_paths_expand_under_home() {
        let dirs = seatbelt_sensitive_dirs(Some(Path::new("/Users/alice")));
        assert!(dirs.contains(&PathBuf::from("/Users/alice/.ssh")));
        assert!(dirs.contains(&PathBuf::from("/Users/alice/.gnupg")));
        assert!(dirs.contains(&PathBuf::from("/Users/alice/.vikram")));
        let files = seatbelt_sensitive_files(Some(Path::new("/Users/alice")));
        assert!(files.contains(&PathBuf::from("/Users/alice/.netrc")));
        assert!(files.contains(&PathBuf::from("/Users/alice/.cargo/credentials.toml")));
        // No home means no $HOME-relative denies, only other users' homes.
        assert!(seatbelt_sensitive_files(None).is_empty());
    }

    #[test]
    fn seatbelt_sensitive_dirs_include_vikram_home_inside_user_home() {
        let prev = std::env::var_os("VIKRAM_HOME");
        let profile_home = PathBuf::from("/Users/alice/.vikram-work");
        unsafe { std::env::set_var("VIKRAM_HOME", &profile_home) };
        let dirs = seatbelt_sensitive_dirs(Some(Path::new("/Users/alice")));
        match prev {
            Some(value) => unsafe { std::env::set_var("VIKRAM_HOME", value) },
            None => unsafe { std::env::remove_var("VIKRAM_HOME") },
        }
        assert!(dirs.contains(&profile_home), "{dirs:?}");
    }

    #[test]
    fn other_user_homes_excludes_self_and_shared() {
        let root = std::env::temp_dir().join(format!("vikram-users-{}", std::process::id()));
        for name in ["alice", "bob", "Shared"] {
            std::fs::create_dir_all(root.join(name)).expect("create fake user home");
        }
        std::fs::write(root.join("not-a-dir"), b"x").expect("create non-dir entry");

        let homes = other_user_homes(&root, Some(&root.join("alice")));
        assert!(homes.contains(&root.join("bob")));
        assert!(
            !homes.contains(&root.join("alice")),
            "own home stays readable"
        );
        assert!(!homes.contains(&root.join("Shared")));
        assert!(!homes.contains(&root.join("not-a-dir")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wrap_time_failure_is_reported_as_unsandboxed() {
        let sandbox = seatbelt_sandbox(Path::new("/home/dev"));
        sandbox.mark_degraded("seatbelt profile could not be written; running on host");
        assert!(!sandbox.is_enforced());
        let notice = sandbox.enforcement_notice().expect("a degradation notice");
        assert!(notice.contains("sandbox unavailable"));
        assert!(notice.contains("UNSANDBOXED"));
        assert!(notice.contains("could not be written"));
        let (ok, message) = sandbox.verify();
        assert!(!ok);
        assert!(message.contains("degraded"));
        // The degraded flag is shared with clones, like an escalated copy would be.
        let clone = sandbox.clone();
        assert!(!clone.is_enforced());
    }

    #[test]
    fn a_pass_through_profile_says_unavailable_not_disabled() {
        let sandbox = Sandbox {
            profile: SandboxProfile::Strict,
            mechanism: SandboxMechanism::PassThrough,
            paths: SandboxPaths::from_env("."),
            network_requested: false,
            extra_read_only: Vec::new(),
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason: Some("bubblewrap not installed".into()),
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir: None,
        };
        let notice = sandbox.enforcement_notice().expect("a degradation notice");
        assert!(notice.contains("sandbox unavailable"));
        assert!(notice.contains("bubblewrap not installed"));
        assert!(notice.contains("UNSANDBOXED"));
        assert!(!notice.contains("sandbox disabled"));
    }

    #[test]
    fn the_off_profile_is_passthrough() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Off, true, vec![]);
        assert_eq!(sandbox.mechanism(), SandboxMechanism::PassThrough);
        assert_eq!(sandbox.profile(), SandboxProfile::Off);
        assert!(sandbox.reason().is_some());
    }

    #[test]
    fn strict_detects_something_honest() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        assert!(!sandbox.is_enforced() || sandbox.enforcement_notice().is_none());
        let (ok, msg) = sandbox.verify();
        assert_eq!(ok, sandbox.is_enforced());
        assert!(!msg.is_empty());
    }

    #[test]
    fn no_sandbox_mode_reports_platform() {
        assert!(matches!(
            Sandbox::platform(),
            "linux" | "macos" | "windows" | "other"
        ));
    }

    #[test]
    fn endpoint_extraction_handles_the_shapes_tools_actually_print() {
        assert_eq!(
            extract_endpoint("Could not resolve host: crates.io"),
            (Some("crates.io".to_string()), None)
        );
        assert_eq!(
            extract_endpoint(
                "curl: (7) Failed to connect to index.crates.io port 443 after 0 ms: \
                 Network is unreachable"
            ),
            (Some("index.crates.io".to_string()), Some(443))
        );
        assert_eq!(
            extract_endpoint(
                "curl: (7) Failed to connect to index.crates.io:443 after 3 ms: \
                 Could not connect to server"
            ),
            (Some("index.crates.io".to_string()), Some(443))
        );
        assert_eq!(extract_endpoint("no endpoint here"), (None, None));
    }

    #[test]
    fn wrap_command_rewrites_the_argv_for_the_caller_workspace() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        if sandbox.mechanism() != SandboxMechanism::Bubblewrap {
            return;
        }
        let mut cmd = Command::new("true");
        sandbox.wrap_command(&mut cmd, Path::new("/work/project"));
        assert_eq!(cmd.get_program(), "bwrap");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--bind" && w[1] == "/work/project" && w[2] == "/work/project")
        );
    }

    /// Real jail, run by hand: `cargo test -p vikram-sandbox -- --ignored`.
    #[test]
    #[ignore = "spawns a real bubblewrap jail; run with --ignored"]
    fn cargo_home_is_writable_inside_the_jail() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Build, true, vec![]);
        if !sandbox.is_enforced() {
            eprintln!("no enforcing mechanism on this host; nothing to test");
            return;
        }
        let home = std::env::var("HOME").expect("HOME");
        let marker = PathBuf::from(&home).join(".vikram-sandbox-marker");
        std::fs::write(&marker, b"x").expect("write marker on the host");

        let script = "set -e; \
            mkdir -p \"$HOME/.cargo\"; \
            echo probe > \"$HOME/.cargo/vikram-jail-probe\"; \
            rm -f \"$HOME/.cargo/vikram-jail-probe\"; \
            echo CARGO_HOME_WRITABLE; \
            if [ -e \"$HOME/.vikram-sandbox-marker\" ]; then echo HOME_VISIBLE; else echo HOME_HIDDEN; fi";
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        sandbox.wrap_command(&mut cmd, &std::env::current_dir().expect("cwd"));
        let out = cmd.output().expect("spawn the jailed shell");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        eprintln!(
            "status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status
        );
        let _ = std::fs::remove_file(&marker);

        assert!(out.status.success(), "jail command failed: {stderr}");
        assert!(stdout.contains("CARGO_HOME_WRITABLE"), "stdout: {stdout}");
        assert!(stdout.contains("HOME_HIDDEN"), "stdout: {stdout}");
    }

    /// Real jail, run by hand: `cargo test -p vikram-sandbox -- --ignored`.
    #[test]
    #[ignore = "spawns a real bubblewrap jail; run with --ignored"]
    fn strict_profile_denies_network_inside_the_jail() {
        let sandbox = Sandbox::detect_with_profile(SandboxProfile::Strict, false, vec![]);
        if !sandbox.is_enforced() {
            eprintln!("no enforcing mechanism on this host; nothing to test");
            return;
        }
        let script = "curl -sS --max-time 3 https://index.crates.io/ -o /dev/null \
            && echo NET_OK || echo NET_DENIED";
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        sandbox.wrap_command(&mut cmd, &std::env::current_dir().expect("cwd"));
        let out = cmd.output().expect("spawn the jailed shell");
        let stdout = String::from_utf8_lossy(&out.stdout);
        eprintln!("status={:?}\nstdout:\n{stdout}", out.status);
        assert!(stdout.contains("NET_DENIED"), "stdout: {stdout}");
    }

    #[test]
    fn vcs_control_paths_are_read_only_binds_after_the_workspace() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        assert!(!rules.allows_write(Path::new("/work/project/.git/hooks/pre-commit")));
        assert!(!rules.allows_write(Path::new("/work/project/.git/config")));
        assert!(!rules.allows_write(Path::new("/work/project/.git/config.worktree")));
        assert!(!rules.allows_write(Path::new("/work/project/.hg/hgrc")));
        assert!(
            rules.allows_write(Path::new("/work/project/src/main.rs")),
            "the rest of the workspace stays writable"
        );

        let args = rules.bwrap_args();
        let workspace = args
            .windows(3)
            .position(|w| w[0] == "--bind" && w[1] == "/work/project" && w[2] == "/work/project")
            .expect("workspace bound read-write");
        for guard in [
            "/work/project/.git/hooks",
            "/work/project/.git/config",
            "/work/project/.git/config.worktree",
            "/work/project/.hg/hgrc",
        ] {
            let index = args
                .windows(3)
                .position(|w| w[0] == "--ro-bind-try" && w[1] == guard && w[2] == guard)
                .unwrap_or_else(|| panic!("{guard} must be re-bound read-only: {args:?}"));
            assert!(
                index > workspace,
                "{guard} must be mounted after the writable workspace bind"
            );
        }
    }

    #[test]
    fn seatbelt_profile_text_denies_writes_to_vcs_control_paths() {
        let sandbox = seatbelt_sandbox(Path::new("/home/dev"));
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &sandbox.paths);
        let text = sandbox.seatbelt_profile_text(&rules);
        assert!(
            text.contains("(deny file-write* (subpath \"/work/project/.git/hooks\"))"),
            "{text}"
        );
        for file in [
            "/work/project/.git/config",
            "/work/project/.git/config.worktree",
            "/work/project/.hg/hgrc",
        ] {
            let rule = format!("(deny file-write* (literal \"{file}\"))");
            assert!(
                text.contains(&rule),
                "missing write guard for {file}: {text}"
            );
        }
        // The read guard is not widened: only writes are refused.
        assert!(!text.contains("(deny file-read* (literal \"/work/project/.git/config\"))"));
    }

    #[test]
    fn off_profile_has_no_vcs_write_guards() {
        let rules = SandboxRules::for_profile(SandboxProfile::Off, &paths());
        assert!(rules.write_guards().is_empty());
        assert!(rules.allows_write(Path::new("/work/project/.git/config")));
    }

    #[test]
    fn env_report_uses_a_controlled_environment_and_redacts_values() {
        let rules = SandboxRules::for_profile(SandboxProfile::Build, &paths());
        let report = rules.env_report_with(|name| matches!(name, "PATH" | "CARGO_HOME"));
        let entry = |name: &str| {
            report
                .variables
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("{name} missing from the allowlist report"))
        };

        assert!(entry("PATH").set);
        assert_eq!(entry("PATH").value.as_deref(), Some("<redacted>"));
        assert!(entry("CARGO_HOME").set);
        assert!(!entry("HOME").set);
        assert_eq!(entry("HOME").value, None);
        assert!(
            report
                .variables
                .iter()
                .all(|entry| entry.value.as_deref() != Some("super-secret")),
            "the report never carries a value"
        );

        let prose = report.to_prose();
        assert!(prose.contains("PATH=<redacted>"), "{prose}");
        assert!(prose.contains("HOME (unset; not forwarded)"), "{prose}");
        assert!(!prose.contains("super-secret"));
    }

    #[test]
    fn rules_report_lists_the_resolved_surface_and_redacts_env_values() {
        let sandbox = seatbelt_sandbox(Path::new("/home/dev"));
        let report = sandbox.rules_report_for(Path::new("/work/project"));
        assert_eq!(report.profile, SandboxProfile::Strict);
        assert_eq!(report.mechanism, SandboxMechanism::Seatbelt);
        assert!(report.enforced);
        assert_eq!(report.workspace_root, "/work/project");
        assert_eq!(report.writable_roots, vec!["/work/project"]);
        assert!(report.read_only_roots.is_empty());
        assert!(!report.network_allowed);
        assert!(report.home_hidden);
        assert!(report.env_passthrough.contains(&"PATH".to_string()));
        assert!(
            report
                .write_guards
                .contains(&"/work/project/.git/config".to_string())
        );

        let prose = report.to_prose();
        for expected in [
            "profile=strict",
            "mechanism=Seatbelt",
            "network=denied",
            "workspace: /work/project",
            "writable roots:",
            "read-only roots:",
            "vcs write guards",
            "home: hidden",
            "PATH=<redacted>",
        ] {
            assert!(
                prose.contains(expected),
                "missing `{expected}` in:\n{prose}"
            );
        }
    }

    fn bwrap_help(flags: &[&str]) -> String {
        flags
            .iter()
            .map(|flag| format!("  {flag} ARG"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn bwrap_help_probe_names_the_first_missing_flag() {
        let help = bwrap_help(
            &BWRAP_REQUIRED_FLAGS
                .iter()
                .copied()
                .filter(|flag| *flag != "--bind-try")
                .collect::<Vec<_>>(),
        );
        let capability = probe_bwrap_help(&help);
        assert!(!capability.is_ok());
        assert_eq!(capability.first_missing(), Some("--bind-try"));
        let detail = capability.detail().expect("a diagnostic");
        assert!(detail.contains("--bind-try"), "{detail}");
        assert!(!detail.contains("command failed"), "{detail}");
    }

    #[test]
    fn bwrap_help_probe_matches_whole_flag_tokens() {
        // `--bind-try` must not satisfy the required `--bind`.
        let capability = probe_bwrap_help("--bind-try");
        assert!(
            capability.missing.iter().any(|flag| flag == "--bind"),
            "substring matching would hide a missing --bind: {:?}",
            capability.missing
        );
    }

    #[test]
    fn bwrap_help_probe_accepts_a_complete_fixture() {
        let help = bwrap_help(BWRAP_REQUIRED_FLAGS);
        let capability = probe_bwrap_help(&help);
        assert!(capability.is_ok(), "{:?}", capability.detail());
        assert_eq!(capability.detail(), None);
    }

    #[test]
    fn seatbelt_profile_dir_is_private_unique_and_cleaned_up_on_drop() {
        let dir_a = SeatbeltProfileDir::create().expect("create first seatbelt dir");
        let dir_b = SeatbeltProfileDir::create().expect("create second seatbelt dir");
        assert_ne!(dir_a.path, dir_b.path);
        assert!(dir_a.path.is_dir());
        assert!(dir_b.path.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir_a.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "private dir must be mode 0700");
        }

        let file_0 = dir_a.write_profile("(version 1)\n").expect("write first");
        let file_1 = dir_a
            .write_profile("(version 1)\n(deny default)\n")
            .expect("write second");
        assert_ne!(file_0, file_1);
        assert_eq!(file_0.parent(), Some(dir_a.path.as_path()));
        assert_eq!(file_1.parent(), Some(dir_a.path.as_path()));
        assert_eq!(std::fs::read_to_string(&file_0).unwrap(), "(version 1)\n");
        assert_eq!(
            std::fs::read_to_string(&file_1).unwrap(),
            "(version 1)\n(deny default)\n"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&file_0).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "profile file must be mode 0600");
        }

        let path_a = dir_a.path.clone();
        let path_b = dir_b.path.clone();
        drop(dir_a);
        drop(dir_b);
        assert!(!path_a.exists(), "dir_a must be removed on drop");
        assert!(!path_b.exists(), "dir_b must be removed on drop");
    }

    #[test]
    fn seatbelt_profile_dir_survives_dropping_a_cloned_sandbox() {
        let mut sandbox = seatbelt_sandbox(Path::new("/home/dev"));
        let dir = Arc::new(SeatbeltProfileDir::create().expect("create seatbelt dir"));
        let dir_path = dir.path.clone();
        sandbox.profile_dir = Some(dir);

        let escalated = sandbox.escalate(SandboxGrant::Network);
        let mut cmd_a = Command::new("true");
        let mut cmd_b = Command::new("true");
        sandbox.wrap_command(&mut cmd_a, Path::new("/work/project"));
        escalated.wrap_command(&mut cmd_b, Path::new("/work/project"));

        let args_a: Vec<String> = cmd_a
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let args_b: Vec<String> = cmd_b
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd_a.get_program(), "/usr/bin/sandbox-exec");
        assert_eq!(cmd_b.get_program(), "/usr/bin/sandbox-exec");
        assert_ne!(
            args_a[1], args_b[1],
            "each wrap must write its own unique profile file"
        );
        assert!(Path::new(&args_a[1]).is_file());
        assert!(Path::new(&args_b[1]).is_file());

        drop(escalated);
        assert!(
            dir_path.is_dir(),
            "dropping a clone must not delete the shared profile dir"
        );
        let mut cmd_c = Command::new("true");
        sandbox.wrap_command(&mut cmd_c, Path::new("/work/project"));
        assert!(sandbox.is_enforced(), "original sandbox remains usable");

        drop(sandbox);
        assert!(
            !dir_path.exists(),
            "profile dir must be cleaned up once the last owner drops"
        );
    }

    #[test]
    fn seatbelt_profile_write_skips_preexisting_target_via_create_new() {
        let dir = SeatbeltProfileDir::create().expect("create seatbelt dir");
        let decoy = dir.path.join("profile-0.sb");
        std::fs::write(&decoy, "untouched").unwrap();

        let written = dir.write_profile("(version 1)\n").expect("write profile");
        assert_ne!(written, decoy);
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "untouched");
        assert_eq!(std::fs::read_to_string(&written).unwrap(), "(version 1)\n");
    }

    fn literal_sandbox(
        profile: SandboxProfile,
        mechanism: SandboxMechanism,
        reason: Option<String>,
    ) -> Sandbox {
        Sandbox {
            profile,
            mechanism,
            paths: SandboxPaths::from_env("."),
            network_requested: false,
            extra_read_only: Vec::new(),
            grants: Vec::new(),
            child_env: Vec::new(),
            passthrough_reason: reason,
            degraded: Arc::new(std::sync::Mutex::new(None)),
            profile_dir: None,
        }
    }

    #[test]
    fn strict_passthrough_is_refused_by_require_enforced() {
        let sandbox = literal_sandbox(
            SandboxProfile::Strict,
            SandboxMechanism::PassThrough,
            Some("bubblewrap not installed".to_owned()),
        );
        let err = sandbox
            .require_enforced()
            .expect_err("Strict+PassThrough must refuse");
        let msg = err.to_string();
        assert!(msg.contains("not enforced"), "{msg}");
        assert!(msg.contains("refusing to run unsandboxed"), "{msg}");
        assert!(err.reason.contains("bubblewrap not installed"), "{err}");

        let mut cmd = Command::new("sh");
        let wrap_err = sandbox
            .wrap_command_enforced(&mut cmd, Path::new("/work/project"))
            .expect_err("wrap-enforced must refuse PassThrough Strict");
        assert!(wrap_err.to_string().contains("not enforced"));
        // Command was not rewritten into an unsandboxed host spawn.
        assert_eq!(cmd.get_program(), "sh");
    }

    #[test]
    fn build_passthrough_is_refused_when_not_enforced() {
        let sandbox = literal_sandbox(
            SandboxProfile::Build,
            SandboxMechanism::PassThrough,
            Some("bubblewrap not installed".to_owned()),
        );
        let err = sandbox
            .require_enforced()
            .expect_err("Build+PassThrough must fail closed when unenforced");
        assert!(err.to_string().contains("not enforced"), "{err}");
    }

    #[test]
    fn off_profile_and_enforced_mechanisms_pass_require_enforced() {
        let off = literal_sandbox(
            SandboxProfile::Off,
            SandboxMechanism::PassThrough,
            Some("sandbox disabled by profile (off)".to_owned()),
        );
        assert!(off.require_enforced().is_ok(), "Off is an explicit opt-out");
        let mut off_cmd = Command::new("sh");
        off.wrap_command_enforced(&mut off_cmd, Path::new("/work/project"))
            .expect("Off profile should remain usable");
        assert_eq!(off_cmd.get_program(), "sh");

        let build = literal_sandbox(SandboxProfile::Build, SandboxMechanism::Bubblewrap, None);
        assert!(
            build.require_enforced().is_ok(),
            "armed Bubblewrap must pass"
        );
    }

    #[test]
    fn seatbelt_degraded_during_wrap_is_refused() {
        let sandbox = literal_sandbox(SandboxProfile::Strict, SandboxMechanism::Seatbelt, None);
        let mut cmd = Command::new("sh");
        let result = sandbox.wrap_command_enforced(&mut cmd, Path::new("/work/project"));
        assert!(
            result.is_err(),
            "degraded Seatbelt must refuse, got {result:?}"
        );
    }

    #[test]
    fn scrubbed_env_drops_secret_parent_vars() {
        unsafe { std::env::set_var("VIKRAM_TEST_SECRET_XYZ", "shh") };
        let sandbox = literal_sandbox(SandboxProfile::Off, SandboxMechanism::PassThrough, None);
        let mut cmd = Command::new("sh");
        sandbox.apply_scrubbed_env(&mut cmd, Path::new("/work/project"));
        let leaked = cmd
            .get_envs()
            .any(|(key, _)| key == "VIKRAM_TEST_SECRET_XYZ");
        unsafe { std::env::remove_var("VIKRAM_TEST_SECRET_XYZ") };
        assert!(!leaked, "secret parent vars must never reach the child env");
    }

    #[test]
    fn declared_child_env_is_set_after_clearenv_so_bubblewrap_keeps_it() {
        let rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        let mut rules = rules;
        rules.child_env = vec![("MCP_TOKEN".into(), "s3cret".into())];
        let args = rules.bwrap_args();

        let clear = args
            .iter()
            .position(|arg| arg == "--clearenv")
            .expect("the profile clears the environment");
        let set = args
            .iter()
            .position(|arg| arg == "MCP_TOKEN")
            .expect("the declared variable must be emitted");
        assert!(
            set > clear,
            "a declared variable must follow --clearenv or bubblewrap drops it: {args:?}"
        );
        assert_eq!(args[set - 1], "--setenv");
        assert_eq!(args[set + 1], "s3cret");
    }

    #[test]
    fn declared_child_env_reaches_the_command_when_scrubbing() {
        let mut cmd = Command::new("sh");
        let sandbox = literal_sandbox(SandboxProfile::Strict, SandboxMechanism::Bubblewrap, None)
            .with_child_env(vec![("MCP_TOKEN".to_string(), "s3cret".to_string())]);
        sandbox.apply_scrubbed_env(&mut cmd, Path::new("/work/project"));

        let value = cmd
            .get_envs()
            .find(|(key, _)| *key == "MCP_TOKEN")
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned());
        assert_eq!(
            value.as_deref(),
            Some("s3cret"),
            "a declared variable must survive env_clear"
        );
    }

    #[test]
    fn declared_child_env_shadows_an_inherited_allowlist_name() {
        // PATH is always in the allowlist, so declaring it proves the caller's value is emitted
        // after the inherited one and therefore wins.
        let mut rules = SandboxRules::for_profile(SandboxProfile::Strict, &paths());
        rules.child_env = vec![("PATH".into(), "/declared/bin".into())];
        let args = rules.bwrap_args();

        let index = args
            .windows(3)
            .rposition(|window| window[0] == "--setenv" && window[1] == "PATH")
            .expect("PATH is forwarded to the child");
        assert_eq!(
            args[index + 2],
            "/declared/bin",
            "the declared value must be the final --setenv for that name: {args:?}"
        );
    }

    #[test]
    fn strip_proxy_userinfo_removes_embedded_credentials() {
        assert_eq!(
            strip_proxy_userinfo("http://user:pass@proxy.example:8080/path?q=1"),
            "http://proxy.example:8080/path?q=1"
        );
        assert_eq!(
            strip_proxy_userinfo("http://proxy.example:8080"),
            "http://proxy.example:8080"
        );
        assert_eq!(strip_proxy_userinfo("socks5://a:b@h:1"), "socks5://h:1");
    }
}
