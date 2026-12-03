//! Local prerequisite checks. Nothing here prints a secret: only whether it is present.
//!
//! The checks are returned as data rather than printed, so `/doctor` can draw them in a panel and
//! `vikram doctor` can print them — one set of checks, two surfaces, no drift.
//!
//! Two kinds of check live here. [`checks`] is cheap and synchronous: files on disk, binaries on
//! `PATH`, configuration. [`probe_checks`] opens sockets and spawns MCP servers, so only the
//! command line runs it — a check that blocks for seconds must not freeze the panel.
//!
//! A check that cannot be decided is `Unknown`, never `Fail`: a probe that timed out is not a
//! broken install, and a doctor that cries failure at a firewall teaches its reader to ignore it.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;
use vikram_runtime::config::{McpConfig, database_path, mcp_config_path, plugins_dir};
use vikram_runtime::{Config, McpRegistry, PluginRegistry};

/// How a check went. `Fail` is the only level that makes `vikram doctor` exit unhappily.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
    Info,
    /// The check could not be decided here (no network, no source tree, a probe that timed out).
    Unknown,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Info => "info",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_failure(self) -> bool {
        matches!(self, Self::Fail)
    }
}

/// One checked thing: the level, and the sentence the operator reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub text: String,
}

impl Check {
    fn new(level: Level, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
        }
    }
}

/// Every check, in the order an operator should read them: can we store anything, is there a model,
/// what posture are we in, what credentials exist, what is attached.
pub fn checks(config: &Config) -> Vec<Check> {
    let mut out = Vec::new();

    match vikram_runtime::config::ensure_home() {
        Ok(_) => out.push(Check::new(
            Level::Ok,
            format!(
                "runtime home writable: {}",
                vikram_runtime::config::vikram_home().display()
            ),
        )),
        Err(err) => out.push(Check::new(Level::Fail, format!("runtime home: {err}"))),
    }

    match vikram_store::Store::open(&database_path()) {
        Ok(store) => {
            let sessions = store.list_sessions().map(|s| s.len()).unwrap_or(0);
            let bots = store.list_bots().map(|b| b.len()).unwrap_or(0);
            out.push(Check::new(
                Level::Ok,
                format!(
                    "store {} · {sessions} session(s), {bots} bot(s)",
                    database_path().display()
                ),
            ));
        }
        Err(err) => out.push(Check::new(Level::Fail, format!("store: {err}"))),
    }

    if config.model.trim().is_empty() {
        out.push(Check::new(
            Level::Warn,
            "no model configured (`vikram config set model <id>`)",
        ));
    } else {
        out.push(Check::new(Level::Ok, format!("model: {}", config.model)));
    }

    // The permission method a run would actually start in, and the layer that decided it.
    let availability = vikram_runtime::config::ModeAvailability::resolve(&config.security);
    let start = if availability.permits(config.mode) {
        config.mode
    } else {
        availability.fallback_mode()
    };
    let detail = match availability.refusal(config.mode) {
        Some((rule, layer)) if start != config.mode => {
            format!(" ({} refused by {layer}: {rule})", config.mode.as_str())
        }
        Some((rule, layer)) => format!(" (restricted by {layer}: {rule})"),
        None => String::new(),
    };
    out.push(Check::new(
        Level::Info,
        format!("permission method: {}{detail}", start.label()),
    ));
    if availability.always_allow_refusal().is_some() {
        out.push(Check::new(
            Level::Info,
            "approvals cannot be saved (`security.disable_always_allow`)",
        ));
    }

    let book = vikram_runtime::RuleBook::open();
    out.push(Check::new(
        Level::Info,
        format!(
            "allow-list: {} saved ({})",
            book.rules().len(),
            book.path().display()
        ),
    ));
    if let Some(problem) = book.error() {
        out.push(Check::new(Level::Warn, format!("allow-list: {problem}")));
    }

    match config.api_key_with_source() {
        Some((_, source)) => out.push(Check::new(Level::Ok, format!("api key present ({source})"))),
        None => out.push(Check::new(
            Level::Warn,
            format!(
                "api key missing: export ${} or add it to {}",
                config.api_key_env,
                vikram_runtime::config::vikram_home().join(".env").display()
            ),
        )),
    }

    let mcp = McpConfig::load();
    let mcp_enabled = mcp.servers.iter().filter(|server| server.enabled).count();
    // What this line can honestly say without opening a socket: how many servers exist. Whether
    // any of them connects is [`probe_checks`]'s job, because that spawns processes.
    out.push(Check::new(
        Level::Info,
        format!(
            "mcp: {} configured, {} enabled · connection state is probed below ({})",
            mcp.servers.len(),
            mcp_enabled,
            mcp_config_path().display()
        ),
    ));

    out.push(sandbox_check(config));

    let plugins = PluginRegistry::from_default_dir();
    out.push(Check::new(
        Level::Info,
        format!(
            "plugins: {} installed, {} loaded ({})",
            plugins.installed(),
            plugins.loaded(),
            plugins_dir().display()
        ),
    ));

    // External tooling the runtime shells out to. `node` and `python` are optional (only some
    // features need them); everything else here is required for the corresponding capability.
    check_tool(&mut out, "git", &["git"], true);
    check_tool(&mut out, "cargo", &["cargo"], true);
    check_tool(&mut out, "rustc", &["rustc"], true);
    check_tool(&mut out, "node", &["node"], false);
    check_tool(&mut out, "python", &["python", "python3"], false);

    match vikram_runtime::browser::available() {
        Some(path) => out.push(Check::new(
            Level::Ok,
            format!("chromium/chrome: {}", path.display()),
        )),
        None => out.push(Check::new(
            Level::Fail,
            format!(
                "chromium/chrome: not found (install: {})",
                dep_hint("chromium")
            ),
        )),
    }

    check_tool(&mut out, "tesseract", &["tesseract"], true);
    check_input_tools(&mut out);

    // Android (Termux) is Linux for tool purposes: bwrap simply won't be installed there.
    if cfg!(any(target_os = "linux", target_os = "android")) {
        check_tool(&mut out, "bwrap", &["bwrap"], true);
    } else {
        out.push(Check::new(
            Level::Info,
            "bwrap: not required on this platform".to_owned(),
        ));
    }

    check_tool(&mut out, "sqlite3", &["sqlite3"], true);

    // Config validity: parse the file on disk rather than trusting the already-loaded value, so a
    // corrupt config is reported here instead of aborting before `vikram doctor` can run.
    let config_path = vikram_runtime::config::config_path();
    if !config_path.exists() {
        out.push(Check::new(
            Level::Ok,
            format!(
                "config valid: {} (defaults; no file)",
                config_path.display()
            ),
        ));
    } else {
        match std::fs::read_to_string(&config_path) {
            Ok(raw) => match serde_json::from_str::<Config>(&raw) {
                Ok(_) => out.push(Check::new(
                    Level::Ok,
                    format!("config valid: {}", config_path.display()),
                )),
                Err(err) => out.push(Check::new(
                    Level::Fail,
                    format!("config invalid: {} ({err})", config_path.display()),
                )),
            },
            Err(err) => out.push(Check::new(
                Level::Fail,
                format!("config unreadable: {} ({err})", config_path.display()),
            )),
        }
    }

    out.push(Check::new(
        Level::Info,
        format!("terminal: {}", terminal_size()),
    ));
    out
}

pub async fn run(config: Config) -> Result<(), String> {
    println!("VIKRAM doctor");
    println!("home: {}", vikram_runtime::config::vikram_home().display());
    let mut checks = checks(&config);
    checks.extend(probe_checks(&config).await);
    for check in &checks {
        let icon = match check.level {
            Level::Ok => "✅",
            Level::Fail => "❌",
            Level::Warn => "⚠️",
            Level::Info => "ℹ️",
            Level::Unknown => "❔",
        };
        println!("  {} {}", icon, check.text);
    }
    let problems: Vec<&str> = checks
        .iter()
        .filter(|check| check.level.is_failure())
        .map(|check| check.text.as_str())
        .collect();
    if problems.is_empty() {
        let undecided = checks
            .iter()
            .filter(|check| check.level == Level::Unknown)
            .count();
        if undecided > 0 {
            println!("doctor: no blocking problems ({undecided} check(s) could not be decided)");
        } else {
            println!("doctor: no blocking problems");
        }
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// The checks that need the outside world: an MCP server's process, a provider's socket, the
/// source tree this binary came from. Every one of them is bounded, and every one degrades to
/// `Unknown` rather than `Fail` when the answer is not available here.
pub async fn probe_checks(config: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    out.push(provider_check(&config.base_url));
    out.push(staleness_check());
    out.extend(mcp_connection_checks().await);
    out
}

/// Whether the sandbox the configuration asks for is the sandbox this host can actually arm.
/// A profile the host cannot enforce is reported, not hidden: "bwrap is installed" is not
/// "commands are sandboxed", and the difference is the whole point of the check.
fn sandbox_check(config: &Config) -> Check {
    let settings = &config.security.sandbox;
    if !settings.enabled {
        return Check::new(
            Level::Info,
            "sandbox: disabled (security.sandbox.enabled = false) — commands run on the host; \
             permission policy still applies",
        );
    }
    let sandbox = vikram_runtime::sandbox::Sandbox::detect_with_profile(
        settings.profile,
        settings.allow_network,
        settings.read_only_paths.clone(),
    );
    let mechanism = match sandbox.mechanism() {
        vikram_runtime::sandbox::SandboxMechanism::Bubblewrap => "bubblewrap",
        vikram_runtime::sandbox::SandboxMechanism::Seatbelt => "seatbelt",
        vikram_runtime::sandbox::SandboxMechanism::Landlock => "landlock",
        vikram_runtime::sandbox::SandboxMechanism::JobObjects => "job objects",
        vikram_runtime::sandbox::SandboxMechanism::PassThrough => "none",
    };
    let network = if settings.allow_network {
        "network shared"
    } else {
        "network unshared"
    };
    if sandbox.is_enforced() {
        Check::new(
            Level::Ok,
            format!(
                "sandbox: `{}` profile enforced by {mechanism}, {network}",
                settings.profile.as_str()
            ),
        )
    } else {
        let reason = sandbox.reason().unwrap_or("no armable mechanism");
        Check::new(
            Level::Warn,
            format!(
                "sandbox: `{}` profile is NOT enforceable here ({reason}) — commands \
                 run unsandboxed on the host; permission policy still applies",
                settings.profile.as_str()
            ),
        )
    }
}

/// Can the configured endpoint be reached at all? A TCP connect spends no tokens and needs no key:
/// it answers "is something listening", which is the question a failed first turn turns on.
/// Nothing is sent, so this cannot be mistaken for a provider round-trip.
fn provider_check(base_url: &str) -> Check {
    let Some((host, port)) = endpoint(base_url) else {
        return Check::new(
            Level::Unknown,
            format!("provider: cannot read a host from `{base_url}`"),
        );
    };
    let addresses = match (host.as_str(), port).to_socket_addrs() {
        Ok(addresses) => addresses.collect::<Vec<_>>(),
        Err(err) => {
            return Check::new(
                Level::Warn,
                format!("provider: cannot resolve {host} ({err})"),
            );
        }
    };
    if addresses.is_empty() {
        return Check::new(
            Level::Unknown,
            format!("provider: {host} resolved to no address"),
        );
    }
    let mut last = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
            Ok(_) => {
                return Check::new(
                    Level::Ok,
                    format!(
                        "provider: {host}:{port} accepts a TCP connection (nothing sent, no tokens \
                         spent)"
                    ),
                );
            }
            Err(err) => last = Some(err),
        }
    }
    match last {
        // A timeout is a firewall, a blackhole or a slow link — not a verdict. Saying "unreachable"
        // here would be the same lie in the other direction.
        Some(err) if err.kind() == std::io::ErrorKind::TimedOut => Check::new(
            Level::Unknown,
            format!("provider: {host}:{port} did not answer within 2s ({err})"),
        ),
        Some(err) => Check::new(
            Level::Warn,
            format!("provider: {host}:{port} unreachable ({err})"),
        ),
        None => Check::new(
            Level::Unknown,
            format!("provider: {host}:{port} not probed"),
        ),
    }
}

/// `https://api.example.com/v1` → (`api.example.com`, 443). No port means the scheme's default,
/// which is the only part of a URL this check needs.
fn endpoint(base_url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = match base_url.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_owned(), base_url),
    };
    let default_port = if scheme == "http" { 80 } else { 443 };
    let authority = rest.split('/').next()?.trim();
    // Credentials in a URL are not a host; strip them rather than fail the whole check.
    let authority = authority.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    // A bracketed literal carries its own colons, so it cannot go through `rsplit_once(':')`.
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => port.parse().ok()?,
            Some(_) => return None,
            None => default_port,
        };
        return (!host.is_empty()).then_some((host.to_owned(), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() => (host.to_owned(), port.parse().ok()?),
        Some(_) => return None,
        None => (authority.to_owned(), default_port),
    };
    // A host is not a sentence: whitespace or a stray scheme character means the URL was never
    // readable, and probing a hostname nothing could resolve would report DNS rather than config.
    let readable = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'));
    readable.then_some((host, port))
}

/// The installed binary against the source tree it came from. A binary a day older than the
/// checkout is why a fixed bug still reproduces, and no other check in this file can see it.
fn staleness_check() -> Check {
    let version = env!("CARGO_PKG_VERSION");
    let built = match std::env::current_exe().and_then(|exe| exe.metadata()) {
        Ok(metadata) => metadata.modified().ok().and_then(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_secs())
        }),
        Err(_) => None,
    };
    let Some(root) = source_root() else {
        return Check::new(
            Level::Unknown,
            format!("binary: vikram {version} · no source tree found from here"),
        );
    };
    let Some((head, committed)) = git_head(&root) else {
        return Check::new(
            Level::Unknown,
            format!(
                "binary: vikram {version} · {} is not a git checkout, so staleness cannot be read",
                root.display()
            ),
        );
    };
    let built_text = match built {
        Some(secs) => utc_stamp(secs),
        None => "unknown time".to_owned(),
    };
    match built {
        Some(secs) if committed > secs => Check::new(
            Level::Warn,
            format!(
                "binary: vikram {version} built {built_text}, but source HEAD {head} is from {} \
                 — this binary predates the tree; rebuild with `cargo build --release -p vikram-cli`",
                utc_stamp(committed)
            ),
        ),
        _ => Check::new(
            Level::Ok,
            format!(
                "binary: vikram {version} built {built_text} · source HEAD {head} ({})",
                utc_stamp(committed)
            ),
        ),
    }
}

/// The workspace root this binary was built from, found by walking up from the working directory
/// and then from the binary itself: a binary in `target/release` sits two levels below it, and one
/// installed in `~/.cargo/bin` has no tree at all.
fn source_root() -> Option<PathBuf> {
    let is_root = |dir: &Path| {
        dir.join("crates/vikram-cli/Cargo.toml").is_file() && dir.join("Cargo.toml").is_file()
    };
    let from_here = std::env::current_dir().ok().and_then(|dir| {
        dir.ancestors()
            .find(|dir| is_root(dir))
            .map(Path::to_path_buf)
    });
    if from_here.is_some() {
        return from_here;
    }
    std::env::current_exe().ok().and_then(|exe| {
        exe.parent()
            .and_then(|dir| dir.ancestors().find(|dir| is_root(dir)))
            .map(Path::to_path_buf)
    })
}

/// `(short HEAD, commit time as epoch seconds)` from the tree's own git, or `None` when there is
/// no git, no repository, or no commit yet.
fn git_head(root: &Path) -> Option<(String, u64)> {
    let short = git(root, &["rev-parse", "--short", "HEAD"])?;
    let seconds = git(root, &["log", "-1", "--format=%ct"])?;
    Some((short.trim().to_owned(), seconds.trim().parse().ok()?))
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// `YYYY-MM-DD HH:MM:SS UTC` for an epoch second, so two timestamps can be compared by eye without
/// pulling in a date library for one line of output.
fn utc_stamp(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rest = epoch_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Per-server MCP connection state. This spawns the configured servers, so it is bounded and
/// reports a timeout as `Unknown` — a server that is slow to start has not been proven broken.
async fn mcp_connection_checks() -> Vec<Check> {
    let config = McpConfig::load();
    let specs = config.into_specs();
    if specs.is_empty() {
        return vec![Check::new(
            Level::Info,
            "mcp servers: none enabled, so nothing to connect to",
        )];
    }
    let registry = McpRegistry::load(specs);
    let (registry, failure) = match tokio::time::timeout(
        Duration::from_secs(15),
        vikram_runtime::mcp::connect_all(registry),
    )
    .await
    {
        Ok(connected) => connected,
        Err(_) => {
            return vec![Check::new(
                Level::Unknown,
                "mcp servers: connection probe timed out after 15s — state not determined",
            )];
        }
    };
    let mut out = Vec::new();
    for server in registry.servers() {
        let check = if server.connected {
            Check::new(
                Level::Ok,
                format!(
                    "mcp {}: connected · {} tool(s), {} resource(s), {} prompt(s)",
                    server.name, server.tools, server.resources, server.prompts
                ),
            )
        } else if let Some(error) = &server.error {
            Check::new(Level::Warn, format!("mcp {}: {error}", server.name))
        } else {
            Check::new(
                Level::Unknown,
                format!(
                    "mcp {}: not connected, and no reason was reported",
                    server.name
                ),
            )
        };
        out.push(check);
    }
    // A probe that spawns servers must not leave them running: `doctor` is a read-only command,
    // and a hidden child process would outlive it.
    let unreaped = registry.shutdown_all().await;
    if !unreaped.is_empty() {
        out.push(Check::new(
            Level::Warn,
            format!(
                "mcp servers: {} did not stop after the probe ({})",
                unreaped.len(),
                unreaped.join("; ")
            ),
        ));
    }
    if out.is_empty()
        && let Err(err) = failure
    {
        out.push(Check::new(Level::Unknown, format!("mcp servers: {err}")));
    }
    out
}

/// Look up any of the candidate program names on `PATH` and report a pass/fail check.
fn check_tool(out: &mut Vec<Check>, label: &str, candidates: &[&str], required: bool) {
    if let Some(path) = candidates
        .iter()
        .find_map(|candidate| vikram_runtime::computer::which(candidate))
    {
        out.push(Check::new(
            Level::Ok,
            format!("{label}: {}", path.display()),
        ));
    } else {
        let level = if required { Level::Fail } else { Level::Warn };
        out.push(Check::new(
            level,
            format!("{label}: not found (install: {})", dep_hint(label)),
        ));
    }
}

/// Synthetic input needs a different binary per session type: `ydotool` on Wayland,
/// `xdotool` on X11. Demanding `xdotool` on Wayland reports a working desktop as broken.
fn check_input_tools(out: &mut Vec<Check>) {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if wayland {
        check_tool(out, "ydotool", &["ydotool"], true);
        check_tool(out, "wtype", &["wtype"], true);
        check_tool(out, "grim", &["grim"], true);
        out.push(Check::new(
            Level::Info,
            "xdotool: not needed on a Wayland session".to_owned(),
        ));
    } else {
        check_tool(out, "xdotool", &["xdotool"], true);
    }
}

/// Platform-aware install hint for a dependency name.
fn dep_hint(name: &str) -> &'static str {
    if matches!(
        name,
        "tesseract" | "xdotool" | "ydotool" | "wtype" | "grim" | "scrot" | "wmctrl"
    ) {
        return vikram_runtime::computer::install_hint(name);
    }
    if cfg!(target_os = "macos") {
        match name {
            "git" => "brew install git",
            "cargo" | "rustc" => "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh",
            "node" => "brew install node",
            "python" => "brew install python",
            "chromium" => "brew install --cask chromium",
            "bwrap" => "brew install bubblewrap",
            "sqlite3" => "brew install sqlite",
            _ => "install it and keep it on PATH",
        }
    } else if cfg!(target_os = "android") {
        // Termux installs everything through pkg — the same binary names, different manager.
        match name {
            "git" => "pkg install git",
            "cargo" | "rustc" => "pkg install rust",
            "node" => "pkg install nodejs",
            "python" => "pkg install python",
            "chromium" => "pkg install chromium",
            "bwrap" => "not available on Android; sandbox runs pass-through",
            "sqlite3" => "pkg install sqlite",
            _ => "pkg install <name>",
        }
    } else if cfg!(target_os = "windows") {
        match name {
            "git" => "choco install git",
            "cargo" | "rustc" => "winget install Rustlang.Rustup",
            "node" => "choco install nodejs",
            "python" => "choco install python",
            "chromium" => "choco install chromium",
            "bwrap" => "install manually",
            "sqlite3" => "choco install sqlite",
            _ => "install it and keep it on PATH",
        }
    } else {
        match name {
            "git" => "apt install git",
            "cargo" | "rustc" => "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh",
            "node" => "apt install nodejs",
            "python" => "apt install python3",
            "chromium" => "apt install chromium (or chromium-browser)",
            "bwrap" => "apt install bubblewrap",
            "sqlite3" => "apt install sqlite3",
            _ => "install it and keep it on PATH",
        }
    }
}

fn terminal_size() -> String {
    let cols = std::env::var("COLUMNS").unwrap_or_else(|_| "?".into());
    let term = std::env::var("TERM").unwrap_or_else(|_| "unknown".into());
    format!("{cols} columns, TERM={term}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_undecided_check_is_not_a_failure() {
        assert!(!Level::Unknown.is_failure());
        assert_eq!(Level::Unknown.label(), "unknown");
        assert!(Level::Fail.is_failure());
    }

    #[test]
    fn an_endpoint_is_read_from_a_url_without_sending_anything() {
        assert_eq!(
            endpoint("https://api.openai.com/v1"),
            Some(("api.openai.com".into(), 443))
        );
        assert_eq!(
            endpoint("http://127.0.0.1:8080/v1"),
            Some(("127.0.0.1".into(), 8080))
        );
        assert_eq!(
            endpoint("http://localhost/v1"),
            Some(("localhost".into(), 80)),
            "no port means the scheme's default"
        );
        assert_eq!(
            endpoint("https://user:secret@proxy.example.com/v1"),
            Some(("proxy.example.com".into(), 443)),
            "credentials are not a host, and this check never reports them"
        );
        assert_eq!(
            endpoint("https://[::1]:8443/v1"),
            Some(("::1".into(), 8443)),
            "a bracketed literal keeps its own colons"
        );
        assert_eq!(endpoint("https://[::1]/v1"), Some(("::1".into(), 443)));
        assert_eq!(
            endpoint("api.example.com/v1"),
            Some(("api.example.com".into(), 443)),
            "a bare host is read as https"
        );
        assert_eq!(endpoint(""), None);
        assert_eq!(endpoint("https://"), None);
        assert_eq!(
            endpoint("not a url"),
            None,
            "a hostname is not a sentence; probing it would report DNS instead of config"
        );
        assert_eq!(endpoint("https://host:not-a-port/v1"), None);
    }

    #[test]
    fn a_timestamp_is_readable_without_a_date_library() {
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_stamp(1_700_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(
            utc_stamp(1_700_000_000),
            "2023-11-14 22:13:20 UTC",
            "the conversion is pure, so the same second reads the same twice"
        );
    }

    #[test]
    fn a_leap_day_survives_the_conversion() {
        // 2024-02-29T12:00:00Z
        assert_eq!(utc_stamp(1_709_208_000), "2024-02-29 12:00:00 UTC");
    }

    #[test]
    fn a_disabled_sandbox_is_reported_as_a_choice_not_a_problem() {
        let mut config = Config::default();
        config.security.sandbox.enabled = false;
        let check = sandbox_check(&config);
        assert_eq!(check.level, Level::Info);
        assert!(check.text.contains("disabled"), "{}", check.text);
    }

    #[test]
    fn the_sandbox_check_never_fails_the_doctor() {
        let mut config = Config::default();
        config.security.sandbox.enabled = true;
        let check = sandbox_check(&config);
        assert!(
            !check.level.is_failure(),
            "a host without an armable mechanism is a warning about the environment, not a broken \
             install: {}",
            check.text
        );
        assert!(check.text.contains("profile"), "{}", check.text);
    }

    #[test]
    fn the_sandbox_check_says_whether_it_is_actually_enforced() {
        let mut config = Config::default();
        config.security.sandbox.enabled = true;
        let check = sandbox_check(&config);
        let says_enforced = check.text.contains("enforced by");
        let says_not = check.text.contains("NOT enforceable");
        assert!(
            says_enforced ^ says_not,
            "the row must commit to one answer: {}",
            check.text
        );
        assert_eq!(check.level == Level::Ok, says_enforced);
    }

    #[test]
    fn a_provider_url_that_cannot_be_read_is_undecided_not_broken() {
        let check = provider_check("not a url");
        assert_eq!(check.level, Level::Unknown);
        assert!(!check.level.is_failure());
    }

    #[test]
    fn a_dead_provider_port_is_reported_without_spending_tokens() {
        // Port 1 is the classic "nothing listens here". Refused and timed out are both acceptable
        // answers; pretending the endpoint is fine, or calling the install broken, are not.
        let check = provider_check("http://127.0.0.1:1/v1");
        assert!(
            matches!(check.level, Level::Warn | Level::Unknown),
            "{}",
            check.text
        );
        assert!(!check.level.is_failure());
        assert!(check.text.contains("provider"), "{}", check.text);
        assert!(
            !check.text.contains("token") || check.text.contains("no tokens"),
            "the probe never spends a token and says so: {}",
            check.text
        );
    }

    #[test]
    fn the_staleness_check_answers_without_failing_the_doctor() {
        let check = staleness_check();
        assert!(!check.level.is_failure(), "{}", check.text);
        assert!(
            check.text.contains(env!("CARGO_PKG_VERSION")),
            "{}",
            check.text
        );
    }

    #[test]
    fn the_source_root_holds_the_cli_crate() {
        let root = source_root().expect("this test runs from the checkout");
        assert!(root.join("crates/vikram-cli/Cargo.toml").is_file());
    }
}
