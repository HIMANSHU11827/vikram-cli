//! The `vikram` command.
//!
//! `vikram` with no subcommand is the terminal interface. Everything else is an operator command
//! that works on the same durable store, so there is no second source of truth.

mod acp;
mod approvals;
mod archive;
mod bench;
mod chat;
mod companion;
mod connection;
mod dist;
mod doctor;
mod evolution;
mod gateway;
mod gateway_config;
mod graph;
mod hub;
mod kanban;
mod link;
mod memory_cmd;
mod module_sdk;
mod modules;
mod password;
mod plugins;
mod presence;
mod presets;
mod provider_registry;
mod registry;
mod settings;
mod setup;
mod skills;
mod terminal;
mod tools;
mod transforms;
mod usage;
mod voice;
mod web;
mod workers;

use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vikram_runtime::config::{Config, database_path, vikram_home};
use vikram_store::Store;

#[derive(Debug, Parser)]
#[command(
    name = "vikram",
    version,
    about = "VIKRAM — terminal AI runtime",
    long_about = "VIKRAM is a terminal AI runtime. Run it with no arguments for the terminal \
                  interface, or use a subcommand for headless and operator workflows."
)]
struct Cli {
    /// Force the ASCII glyph set for terminals without Unicode support.
    #[arg(long, global = true)]
    ascii: bool,

    /// Override the model for this process.
    #[arg(long, global = true)]
    model: Option<String>,

    /// Override the OpenAI-compatible base URL for this process.
    #[arg(long, global = true)]
    base_url: Option<String>,

    /// Override the workspace writes are confined to.
    #[arg(long, global = true, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Permission method for this process: ask, accept edit, plan, auto, auto safe, unattended,
    /// bypass, allow list. A method refused by a layer above this runtime is an error, never a fallback.
    ///
    /// `--mode` stays as a hidden alias so existing invocations keep working; it is no longer
    /// shown, because the permission methods are the only "modes" this product had.
    #[arg(
        long = "permission",
        alias = "mode",
        global = true,
        value_name = "METHOD"
    )]
    mode: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the terminal interface (default).
    Tui {
        /// Open this session on start instead of the usual pick.
        #[arg(long, value_name = "ID", conflicts_with = "fresh")]
        session: Option<String>,
        /// Start a fresh session on launch instead of continuing one.
        #[arg(long, conflicts_with = "session")]
        fresh: bool,
        /// Attach to the live hub runtime instead of booting a second one. Fails when no
        /// hub is live.
        #[arg(long)]
        attach: bool,
    },
    /// Show or choose who the browser is for: owner, team, or users.
    Mode {
        /// owner (only owners), team (owners and users), users (only users). Omit to show.
        value: Option<String>,
    },
    /// Serve the terminal interface to a browser (same TUI, streamed over WebSocket).
    Web {
        /// Port to listen on. 0 asks the kernel for a free one. Default: config web.port.
        #[arg(long)]
        port: Option<u16>,
        /// Address to bind. Default: config web.listen.
        #[arg(long)]
        listen: Option<String>,
        /// Starting posture for `user` accounts. Default: config web.user_permission.
        #[arg(long)]
        user_permission: Option<String>,
        /// Do not open the page in this machine's browser.
        #[arg(long)]
        no_open: bool,
        /// Allow binding a non-loopback address. Requires TLS or --trust-proxy.
        #[arg(long)]
        public: bool,
        /// TLS is terminated by a reverse proxy in front of this process.
        #[arg(long)]
        trust_proxy: bool,
        /// PEM certificate chain for direct TLS (leaf first).
        #[arg(long, value_name = "PATH", requires = "tls_key")]
        tls_cert: Option<PathBuf>,
        /// PEM private key for direct TLS.
        #[arg(long, value_name = "PATH", requires = "tls_cert")]
        tls_key: Option<PathBuf>,
        /// Extra host allowed in Host/Origin (a proxy domain or a LAN address).
        #[arg(long, value_name = "HOST")]
        allow_host: Vec<String>,
        /// Run this command in the PTY instead of the terminal interface.
        #[arg(long, value_name = "CMD")]
        command: Option<String>,
    },
    /// Removed: use the terminal interface, `vikram web`, or `vikram companion`.
    #[command(hide = true)]
    Desktop {
        /// Start a fresh session on launch instead of continuing one.
        #[arg(long, conflicts_with = "session")]
        fresh: bool,
        /// Open this session on start instead of the usual pick.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
    },
    /// Send one message and print the streamed response.
    Chat {
        /// Message text. If omitted, reads stdin.
        message: Vec<String>,
        /// Do not create or continue a session; always start a fresh one.
        #[arg(long, conflicts_with = "session")]
        fresh: bool,
        /// Continue this session instead of the usual pick: the presence session for an
        /// interactive start with `presence.enabled`, the most recent one otherwise. An
        /// explicit id always wins over presence routing.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Stay in the prompt: each line is one turn on the same session. `/help` lists the
        /// commands the prompt understands (`/new`, `/session <id>`, `/permissions <name>`, `/exit`).
        #[arg(long, short = 'i')]
        interactive: bool,
        /// Attach an image from a local file. Repeat the flag for more than one.
        #[arg(long, value_name = "PATH")]
        image: Vec<PathBuf>,
        /// Emit one JSON object per line on stdout instead of prose: `started`, `delta`, `tool`,
        /// `notice`, `plan`, `approval`, `error` and a final `result`. Exit code 0 success,
        /// 1 failure, 130 cancelled.
        #[arg(long)]
        json: bool,
        /// Shell check the session's turns must pass before a `Completed` answer is delivered:
        /// a turn that tries to finish runs it first, and a failure is handed back to the model
        /// with the output. Declared on the session this turn opens or continues, so it applies
        /// to every later turn of that session. An empty value clears a declaration.
        #[arg(long, value_name = "CMD")]
        verify_command: Option<String>,
    },
    /// Steer a running session with a new instruction.
    Steer { id: String, message: Vec<String> },
    /// Manage sessions.
    Sessions {
        #[command(subcommand)]
        action: SessionsAction,
    },
    /// Show token usage from the durable ledger.
    Usage {
        /// Only this session: its totals plus recent ledger rows.
        #[arg(long)]
        session: Option<String>,
        /// Ledger rows to show with --session.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit the rows as a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Manage project directories sessions can work in.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Inspect a session's workspace, file changes and checkpoints.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// List and restore whole-workspace shadow checkpoints taken before agent edits.
    Checkpoints {
        #[command(subcommand)]
        action: CheckpointsAction,
    },
    /// Browse files a session produced.
    Files {
        #[command(subcommand)]
        action: FilesAction,
    },
    /// List, create, and remove saved bot profiles.
    Bots {
        #[command(subcommand)]
        action: Option<BotsAction>,
    },
    /// Show or change configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Manage presets: named bundles of config-relevant settings.
    Presets {
        #[command(subcommand)]
        action: presets::PresetsAction,
    },
    /// Check the runtime's local prerequisites, and optionally repair what is safely repairable.
    Doctor {
        /// Apply safe, reversible repairs (private permissions, missing dirs, stale lock, broken
        /// config/store), then re-check.
        #[arg(long)]
        fix: bool,
        /// With --fix: print what would change without writing anything.
        #[arg(long, requires = "fix")]
        dry_run: bool,
    },
    /// First-run provider setup: endpoint, model and the environment variable that holds the key.
    Setup {
        /// OpenAI-compatible base URL (implies saving without prompting).
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        /// Model identifier.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Environment variable holding the bearer token.
        #[arg(long = "api-key-env", value_name = "VAR")]
        api_key_env: Option<String>,
        /// Print the guidance without prompting (also implied when stdin is not a terminal).
        #[arg(long)]
        non_interactive: bool,
        /// Provider preset: openai, anthropic, openrouter, ollama, lmstudio or custom.
        #[arg(long = "provider-preset", value_name = "NAME")]
        provider_preset: Option<String>,
        /// Connection mode: local, remote, ssh or peer (cloud is not offered).
        #[arg(long = "connect-mode", value_name = "MODE")]
        connect_mode: Option<String>,
        /// Remote/peer link URL, e.g. http://127.0.0.1:7717.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// Environment variable holding the link token (never the token itself).
        #[arg(long = "token-env", value_name = "VAR")]
        token_env: Option<String>,
        /// SSH target, user@host[:port].
        #[arg(long = "ssh-host", value_name = "HOST")]
        ssh_host: Option<String>,
        /// SSH identity file.
        #[arg(long = "ssh-identity", value_name = "PATH")]
        ssh_identity: Option<String>,
    },
    /// Show or probe how this instance reaches its runtime.
    Connection {
        /// Probe the configured mode (local config, remote /health+/sessions, or SSH).
        #[arg(long)]
        test: bool,
        /// Print the remote instance's sessions (remote/peer mode).
        #[arg(long)]
        sessions: bool,
        /// Submit one turn to this remote session id.
        #[arg(long, value_name = "ID")]
        submit: Option<String>,
        /// Text for --submit.
        #[arg(long, value_name = "TEXT")]
        text: Option<String>,
    },
    /// Inspect the sandbox profile and the environment a sandboxed command receives.
    Sandbox {
        #[command(subcommand)]
        action: SandboxAction,
    },
    /// Check local voice helpers or run one push-to-talk utterance.
    Voice {
        #[command(subcommand)]
        action: voice::VoiceAction,
    },
    /// Scaffold a new project (AGENTS.md, .vikram/config.json, README.md). The config is a
    /// starting point Vikram reads only when VIKRAM_HOME points at `.vikram` — the operator's
    /// own `~/.vikram/config.json` is untouched.
    Init {
        /// Directory to initialize (defaults to the current directory).
        path: Option<PathBuf>,
    },
    /// Show and edit the durable allow-list: approvals a human chose to keep.
    Allow {
        #[command(subcommand)]
        action: AllowAction,
    },
    /// Mine approval history for rules worth keeping, and dry-run the policy evaluator.
    Approvals {
        #[command(subcommand)]
        action: approvals::ApprovalsAction,
    },
    /// List built-in tools.
    Tools {
        #[command(subcommand)]
        action: Option<tools::ToolsAction>,
    },
    /// MCP client, server, and runtime management.
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Agent Client Protocol: serve an IDE host (Zed, or a VS Code ACP client) on stdio.
    Acp {
        #[command(subcommand)]
        action: Option<AcpAction>,
    },
    /// Discover, author, and install skills.
    Skills {
        #[command(subcommand)]
        action: Option<skills::SkillsAction>,
    },
    /// Install, inspect, and toggle plugins.
    Plugins {
        #[command(subcommand)]
        action: Option<plugins::PluginsAction>,
    },
    /// Apply, inspect, and roll back plugin-declared file transforms.
    Transforms {
        #[command(subcommand)]
        action: Option<transforms::TransformsAction>,
    },
    /// Browse and install the bundled hook-module catalog.
    Modules {
        #[command(subcommand)]
        action: Option<modules::ModulesAction>,
    },
    /// Browse registry indexes and install modules from them.
    Registry {
        #[command(subcommand)]
        action: Option<registry::RegistryAction>,
    },
    /// Scaffold, validate, and pack module/plugin projects (the authoring SDK).
    Module {
        #[command(subcommand)]
        action: module_sdk::ModuleAction,
    },
    /// Manage users.
    Users {
        #[command(subcommand)]
        action: UsersAction,
    },
    /// Sign in to the CLI as a Vikram user (the same accounts as `vikram web`).
    Login {
        /// Account name. Asked for when stdin is a terminal.
        #[arg(long, value_name = "NAME")]
        user: Option<String>,
        /// Read the password from stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Show the account this CLI is acting as.
    Whoami,
    /// Forget the local CLI sign-in. The account and its data stay.
    Logout,
    /// Manage user profiles.
    Profiles {
        #[command(subcommand)]
        action: ProfilesAction,
    },
    /// Manage AI entities (main agents, agents, bots).
    Entities {
        #[command(subcommand)]
        action: EntitiesAction,
    },
    /// Manage Hive group chats.
    Hive {
        #[command(subcommand)]
        action: HiveAction,
    },
    /// Manage unified tickets (Hive, bots, sub-agents).
    Tickets {
        #[command(subcommand)]
        action: TicketsAction,
    },
    /// Manage learning proposals and policies.
    Learning {
        #[command(subcommand)]
        action: LearningAction,
    },
    /// Inspect and operate the self-evolution engine's store.
    Evolution {
        #[command(subcommand)]
        action: Option<evolution::EvolutionAction>,
    },
    /// List, search, and forget long-term memory entries.
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Inspect the delegated workers, including the ones a crash left behind.
    Workers {
        #[command(subcommand)]
        action: WorkersAction,
    },
    /// Show the delegation graph: a read-only projection over workers, session
    /// lineage, tickets, assignments and hive participants.
    Graph {
        #[command(subcommand)]
        action: Option<GraphAction>,
    },
    /// Manage the durable kanban board sessions and bots claim work from.
    Kanban {
        #[command(subcommand)]
        action: KanbanAction,
    },
    /// Run and supervise the background daemon.
    Daemon {
        #[command(subcommand)]
        action: Option<DaemonAction>,
    },
    /// Inspect and control the health heartbeat.
    Heartbeat {
        #[command(subcommand)]
        action: Option<HeartbeatAction>,
    },
    /// Manage scheduled jobs.
    Cron {
        #[command(subcommand)]
        action: Option<CronAction>,
    },
    /// Inspect and cancel background work.
    Jobs {
        #[command(subcommand)]
        action: Option<JobsAction>,
    },
    /// Run configured chat platforms against this runtime (env-configured credentials).
    Gateway {
        #[command(subcommand)]
        action: Option<gateway_config::GatewayAction>,
    },
    /// Serve the link API for remote devices, and mint the tokens that reach it.
    Link {
        #[command(subcommand)]
        action: link::LinkAction,
    },
    /// Show the companion as a desktop presence, wired to this runtime's live feed.
    ///
    /// The overlay is a wlr-layer-shell surface, so this needs a compositor that offers
    /// zwlr_layer_shell_v1 (Hyprland and every other wlroots compositor do). With no `--connect`,
    /// the overlay is fed from this process's own event bus through a channel: no loopback port, no
    /// token and no URL, and no `vikram link serve` in another terminal. `--with-tui` runs the
    /// terminal beside the sphere on one runtime, so both surfaces show the same turn.
    Companion(companion::CompanionArgs),
    /// Run benchmark suites (deterministic, offline).
    Bench {
        #[command(subcommand)]
        action: bench::BenchAction,
    },
    /// Export and import bundles of user-modifiable state.
    Dist {
        #[command(subcommand)]
        action: dist::DistAction,
    },
    /// Print a shell completion script: bash, zsh, fish, powershell or elvish.
    Completions {
        /// The shell to generate for.
        #[arg(value_name = "SHELL")]
        shell: String,
    },
    /// List custom slash commands from `.vikram/commands` and `$VIKRAM_HOME/commands`.
    Commands {
        /// Print one JSON array (name, description, path) instead of prose.
        #[arg(long)]
        json: bool,
    },
    /// Read or clear the local notification inbox written by scheduled jobs.
    Inbox {
        /// Show the newest N notifications.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Delete the inbox instead of reading it.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SandboxAction {
    /// Show the resolved profile, mechanism, mounts, network and env passthrough names.
    Rules {
        /// Emit one JSON object instead of prose.
        #[arg(long)]
        json: bool,
    },
    /// List env variable names a sandboxed command receives; values are redacted.
    Env {
        /// Emit one JSON object instead of prose.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BotsAction {
    /// List bots (default).
    List,
    /// Create a bot profile.
    New {
        name: String,
        #[arg(default_value = "")]
        role: String,
        #[arg(default_value = "")]
        description: String,
    },
    /// Delete an agent profile.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum UsersAction {
    /// List users, their role, and whether they can sign in.
    List,
    /// Create a user. Prompts for a web password unless told otherwise.
    New {
        name: String,
        /// `owner` (the server's posture) or `user` (the --user-permission posture).
        #[arg(long, default_value = "user")]
        role: String,
        /// Read the password from stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
        /// Create the user without a web password.
        #[arg(long)]
        no_password: bool,
    },
    /// Set or reset a user's web password (prompts twice).
    Passwd {
        /// User id or exact name.
        user: String,
        /// Also set the role: owner or user.
        #[arg(long)]
        role: Option<String>,
        /// Read the password from stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Change a user's role without touching the password.
    Role { user: String, role: String },
    /// Rename a user.
    Rename { id: String, name: String },
    /// Delete a user and their data.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum ProfilesAction {
    /// List profiles (optionally for one user).
    List { user: Option<String> },
    /// Create a profile for a user.
    New { user: String, name: String },
    /// Rename a profile.
    Rename { id: String, name: String },
    /// Delete a profile.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum EntitiesAction {
    /// List entities (optionally by kind, or as one profile sees them).
    List {
        kind: Option<String>,
        /// Include the entities this profile owns plus the machine-wide ones.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Create an entity.
    New {
        kind: String,
        name: String,
        slug: String,
        #[arg(default_value = "")]
        title: String,
        #[arg(default_value = "")]
        role: String,
        #[arg(default_value = "")]
        specialization: String,
        #[arg(default_value = "")]
        description: String,
        /// Scope the entity to one profile instead of the machine.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Install an agent-pack directory (or its `.tar.gz`) as an entity.
    InstallPack { path: PathBuf },
    /// Delete an entity.
    Rm { id: String },
    /// Enable an entity (status becomes active).
    Enable { id: String },
    /// Disable an entity (status becomes inactive; it is kept, not deleted).
    Disable { id: String },
}

#[derive(Debug, Subcommand)]
enum HiveAction {
    /// List Hive sessions.
    List,
    /// Create a Hive session.
    New {
        name: String,
        #[arg(default_value = "")]
        objective: String,
        #[arg(default_value = "cooperative")]
        policy: String,
    },
    /// Show a Hive session's participants and messages.
    Show { id: String },
    /// Add a participant entity to a Hive.
    AddParticipant { hive: String, entity: String },
    /// Remove a participant entity from a Hive.
    RemoveParticipant { hive: String, entity: String },
    /// Send a message to a Hive.
    Send {
        hive: String,
        sender: String,
        content: String,
    },
    /// Run a Hive conversation with an initial prompt.
    Run {
        hive: String,
        message: String,
        #[arg(long)]
        parallel: bool,
    },
    /// Delete a Hive session.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum LearningAction {
    /// Show learning policies and counts.
    Status,
    /// List pending proposals.
    Pending,
    /// Show a proposal by id.
    Show { id: String },
    /// Approve a proposal (apply it).
    Approve { id: String },
    /// Reject a proposal.
    Reject { id: String },
    /// Reverse an auto-applied memory write by proposal id.
    Undo { id: String },
    /// Show audit history.
    History,
    /// Set a policy: memory|skill <auto|approval|suggest|disabled>.
    SetPolicy { kind: String, policy: String },
    /// Forget one learned evolution memory by id (see `vikram evolution memory`).
    Forget {
        /// Memory id.
        id: String,
        /// Show what would be deleted without deleting it.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// List memory entries, optionally in one scope.
    List {
        /// Only entries in this scope.
        #[arg(long)]
        scope: Option<String>,
    },
    /// Search keys and values, case-insensitively.
    Search {
        /// Text to match against keys and values.
        query: String,
        /// Only entries in this scope.
        #[arg(long)]
        scope: Option<String>,
    },
    /// Delete one entry by key.
    Forget {
        /// Key to delete.
        key: String,
        /// Scope the key lives in, required when the key is ambiguous.
        #[arg(long)]
        scope: Option<String>,
        /// Show what would be deleted without deleting it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Total entries and a per-scope breakdown.
    Count,
    /// The MEMORY.md and USER.md block exactly as it is injected into every prompt.
    Snapshot,
}

#[derive(Debug, Subcommand)]
enum WorkersAction {
    /// Every delegated worker on record, oldest first.
    List {
        /// Only workers in this state (`running`, `partial`, `done`, `degraded`).
        #[arg(long)]
        status: Option<String>,
        /// Emit the workers as a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// One worker: its brief, its artifact, and any note waiting for it.
    Show {
        /// Worker id, as `vikram workers list` prints it.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum GraphAction {
    /// Print every projected edge, grouped by kind.
    Show,
}

#[derive(Debug, Subcommand)]
enum KanbanAction {
    /// Every card on the board, highest priority first.
    List {
        /// Only cards in this state (`todo`, `ready`, `running`, `review`, `done`, `failed`).
        #[arg(long)]
        status: Option<String>,
        /// Only cards assigned to or claimed by this name.
        #[arg(long)]
        assignee: Option<String>,
    },
    /// Put a card on the board as `ready` work.
    New {
        title: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Higher claims the card sooner; 0 is normal.
        #[arg(long, default_value_t = 0)]
        priority: i64,
        /// The bot or worker meant to take it; only that identity can claim it.
        #[arg(long)]
        assignee: Option<String>,
    },
    /// One card in full: status, assignee, notes and last error.
    Show {
        /// Card id, as `vikram kanban list` prints it.
        id: String,
    },
    /// Claim a `ready` card — the same atomic claim `kanban.claim` runs in a session.
    Claim {
        /// Card id.
        id: String,
        /// The identity the card is claimed as.
        #[arg(long = "as", default_value = "cli")]
        name: String,
    },
    /// Mark a `running` or `review` card done.
    Done {
        /// Card id.
        id: String,
        /// A note appended to the card's worker notes.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Mark a `running` or `review` card failed.
    Fail {
        /// Card id.
        id: String,
        /// Why it failed; stored as the card's last error.
        #[arg(long)]
        error: Option<String>,
    },
    /// Return `running` cards whose worker went quiet to `ready` — the same reclaim the
    /// daemon's sweep runs each tick, on demand.
    Reclaim {
        /// Minutes a card may sit `running` without an update before it is reclaimed.
        #[arg(long, default_value_t = 15)]
        stale_minutes: u64,
        /// Claims allowed before a stale card is failed instead of requeued.
        #[arg(long, default_value_t = 3)]
        max_attempts: u32,
    },
    /// What the daemon's dispatcher sees: cards by status, stale `running` work, and the
    /// `ready` cards it would claim.
    DispatchStatus,
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start the daemon in the background (or in this terminal with --foreground).
    Start {
        /// Stay in this terminal instead of detaching.
        #[arg(long)]
        foreground: bool,
    },
    /// Stop a running daemon.
    Stop,
    /// Stop and start it again.
    Restart,
    /// Where it runs, what it owns, and what it is holding.
    Status,
    /// One line: is the daemon alive.
    Health,
    /// Write the service unit for this machine.
    Install,
    /// Remove the service unit.
    Uninstall,
    /// Let the service manager start it at login.
    Enable,
    /// Stop the service manager starting it.
    Disable,
    /// Say which config changes take effect on the next tick.
    Reload,
    /// Show or set the quiet-hours silence policy.
    Quiet {
        /// Window start, local time: 22 or 22:30.
        start: Option<String>,
        /// Window end, local time.
        end: Option<String>,
        /// Turn quiet hours off.
        #[arg(long)]
        off: bool,
    },
    /// Show whether the assistant is awake, dozing or asleep.
    Presence,
    /// Stop starting work and only deliver urgent reports.
    Sleep,
    /// Start working and speaking again.
    Wake,
    /// Keep working but hold back non-urgent reports.
    Doze,
}

#[derive(Debug, Subcommand)]
enum HeartbeatAction {
    /// Whether the heartbeat is on, and when it last ran.
    Status,
    /// Turn the heartbeat on.
    Enable,
    /// Turn the heartbeat off.
    Disable,
    /// Stop it waking until resumed.
    Pause,
    /// Let it wake again.
    Resume,
    /// Set how often the heartbeat ticks, in milliseconds.
    Interval {
        /// Milliseconds between beats, 1000–86400000.
        ms: u64,
    },
    /// Run every beat once, now.
    Run,
}

#[derive(Debug, Subcommand)]
enum CronAction {
    /// List scheduled jobs.
    List,
    /// Create a scheduled job.
    Add(JobArgs),
    /// Show one job and its next run.
    Show {
        id: String,
        /// Also print the next N run slots (max 50).
        #[arg(long, value_name = "N")]
        upcoming: Option<usize>,
    },
    /// Change one job; only the flags given are touched.
    Edit {
        id: String,
        #[command(flatten)]
        job: JobChanges,
    },
    /// Stop the schedule without deleting the job.
    Pause { id: String },
    /// Let the schedule run again.
    Resume { id: String },
    /// Run the job on the next tick, without waiting for its slot.
    Run { id: String },
    /// Delete the job and its history.
    Remove { id: String },
    /// Show what the job has done.
    History {
        id: String,
        /// How many runs to show.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Raise an internal event that jobs can subscribe to with `on <trigger>`.
    Signal {
        /// The event: postbox, file.changed, job.settled, notify or webhook.
        event: String,
        /// What the event is about (usually a job id).
        #[arg(long)]
        subject: Option<String>,
        /// Extra detail recorded with the event.
        #[arg(long)]
        detail: Option<String>,
    },
}

/// Everything a job can be created with.
#[derive(Debug, clap::Args)]
struct JobArgs {
    /// A short name people will type instead of an id.
    name: String,
    /// When it runs: "every 10m", "0 9 * * *", "at 2026-11-05 09:00", "in 30m", "on postbox".
    schedule: String,
    /// The instruction to an agent, or the command to a script.
    payload: String,
    /// For a script job: repeatable environment entries, KEY=VALUE. Only these and a
    /// small base allowlist reach the child process.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// For a script job: also stream full stdout/stderr to this file (inside the job cwd,
    /// daemon cwd, or $VIKRAM_HOME).
    #[arg(long = "output-file", value_name = "PATH")]
    output_file: Option<String>,
    /// How it runs: agent, script, workflow, delegate, or maintenance. Named `--job-mode` because `--mode`
    /// already means this process's approval posture.
    #[arg(long = "job-mode")]
    job_mode: Option<String>,
    /// Where the result goes: local, none, session:<id>, webhook:<url>.
    #[arg(long)]
    target: Option<String>,
    /// The zone the schedule is written in: local, UTC, or +05:30.
    #[arg(long)]
    timezone: Option<String>,
    /// A longer description than the name allows.
    #[arg(long)]
    description: Option<String>,
    /// For a script, the working directory. For a job, the agent that owns it.
    #[arg(long)]
    agent: Option<String>,
    /// The bot that receives the work.
    #[arg(long)]
    bot: Option<String>,
    /// How many times a failure comes back on its own.
    #[arg(long)]
    retries: Option<u32>,
    /// How long one run may take: 10m, 2h.
    #[arg(long)]
    timeout: Option<String>,
    /// Higher runs first when several are due together.
    #[arg(long)]
    priority: Option<i64>,
    /// How a team job runs its members: parallel (default) or sequential.
    #[arg(long)]
    order: Option<String>,
    /// Create it switched off.
    #[arg(long)]
    disabled: bool,
    /// Let a trigger fire this job's agent turn without an approval step.
    #[arg(long)]
    auto_approve: bool,
    /// For an agent job: shell check the session's turns must pass before a `Completed` answer
    /// is delivered. A failure is handed back to the model with the output, then the answer is
    /// delivered anyway. An empty value clears the declaration.
    #[arg(long = "verify-command", value_name = "CMD")]
    verify_command: Option<String>,
}

/// The same fields, all optional, for editing an existing job.
#[derive(Debug, clap::Args)]
struct JobChanges {
    /// When it runs.
    #[arg(long)]
    schedule: Option<String>,
    /// The instruction or command.
    #[arg(long)]
    payload: Option<String>,
    /// agent, script, workflow, delegate, or maintenance. Named `--job-mode` because `--mode` already means
    /// this process's approval posture.
    #[arg(long = "job-mode")]
    job_mode: Option<String>,
    /// local, none, session:<id>, webhook:<url>.
    #[arg(long)]
    target: Option<String>,
    /// local, UTC, or +05:30.
    #[arg(long)]
    timezone: Option<String>,
    /// A longer description.
    #[arg(long)]
    description: Option<String>,
    /// Working directory, or the owning agent.
    #[arg(long)]
    agent: Option<String>,
    /// The bot that receives the work.
    #[arg(long)]
    bot: Option<String>,
    /// Retries on failure.
    #[arg(long)]
    retries: Option<u32>,
    /// How long one run may take.
    #[arg(long)]
    timeout: Option<String>,
    /// Priority among jobs due together.
    #[arg(long)]
    priority: Option<i64>,
    /// How a team job runs its members: parallel or sequential.
    #[arg(long)]
    order: Option<String>,
    /// Switch it on.
    #[arg(long)]
    enable: bool,
    /// Switch it off.
    #[arg(long)]
    disable: bool,
    /// Let a trigger fire this job's agent turn without an approval step.
    #[arg(long)]
    auto_approve: bool,
    /// Require the approval step again.
    #[arg(long = "no-auto-approve")]
    no_auto_approve: bool,
    /// For an agent job: shell check the session's turns must pass before a `Completed` answer
    /// is delivered. Only agent jobs take it; an empty value clears the declaration.
    #[arg(long = "verify-command", value_name = "CMD")]
    verify_command: Option<String>,
}

impl JobArgs {
    fn changes(&self) -> JobChanges {
        JobChanges {
            schedule: Some(self.schedule.clone()),
            payload: Some(self.payload.clone()),
            job_mode: self.job_mode.clone(),
            target: self.target.clone(),
            timezone: self.timezone.clone(),
            description: self.description.clone(),
            agent: self.agent.clone(),
            bot: self.bot.clone(),
            retries: self.retries,
            timeout: self.timeout.clone(),
            priority: self.priority,
            order: self.order.clone(),
            enable: false,
            disable: self.disabled,
            auto_approve: self.auto_approve,
            no_auto_approve: false,
            verify_command: self.verify_command.clone(),
        }
    }
}

#[derive(Debug, Subcommand)]
enum JobsAction {
    /// Recent work across every job.
    List {
        /// How many runs to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit the jobs as a JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// One run in full: what it printed and what it returned.
    Inspect { id: String },
    /// Ask the daemon to stop a run, or one member of a team run.
    Cancel {
        id: String,
        /// Stop only this member; the rest of the team keeps working.
        #[arg(long)]
        agent: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum TicketsAction {
    /// List tickets.
    List {
        kind: Option<String>,
        status: Option<String>,
    },
    /// Show one ticket.
    Show { id: String },
    /// Create a ticket.
    New {
        kind: String,
        title: String,
        #[arg(default_value = "")]
        request: String,
        #[arg(default_value = "owner")]
        owner: String,
    },
    /// Add a participant.
    AddParticipant {
        ticket: String,
        participant: String,
        kind: String,
    },
    /// Send a message.
    Send {
        ticket: String,
        author: String,
        kind: String,
        content: String,
        #[arg(default_value = "shared")]
        visibility: String,
    },
    /// Create an assignment.
    Assign {
        ticket: String,
        assignee: String,
        kind: String,
        title: String,
    },
    /// Complete an assignment.
    Complete { assignment: String, result: String },
    /// Close a ticket.
    Close { id: String },
    /// Reopen a ticket.
    Reopen { id: String },
    /// Delete a ticket.
    Rm { id: String },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum SessionSort {
    /// Most recently updated first.
    Updated,
    /// Oldest first, the default listing order.
    Created,
    /// Title, case-insensitively.
    Title,
}

#[derive(Debug, Subcommand)]
enum SessionsAction {
    /// List sessions.
    List {
        /// Print one JSON array (id, title, cwd, model, status, timestamps) instead of a table.
        #[arg(long)]
        json: bool,
        /// Order the loaded rows: updated, created or title.
        #[arg(long, value_enum)]
        sort: Option<SessionSort>,
        /// Only sessions associated with this project directory.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Create a new session.
    New {
        #[arg(default_value = "Session")]
        title: String,
    },
    /// Show one session's metadata, workspace and project.
    Show {
        id: String,
        /// Print one JSON object instead of the text block.
        #[arg(long)]
        json: bool,
    },
    /// Rename a session.
    Rename { id: String, title: String },
    /// Pin a session to a model (new sessions inherit config.model instead).
    Model { id: String, model: String },
    /// Archive a session (kept, hidden from default listings).
    Archive { id: String },
    /// Duplicate a session's metadata and conversation.
    Duplicate { id: String },
    /// Fork a session: a new session that continues from the source's transcript, with the
    /// journal copied and the source recorded as its parent.
    Fork { id: String },
    /// Export a session as JSON or Markdown. Prints to stdout, or to `--output` when given.
    Export {
        id: String,
        /// `json` or `markdown`.
        #[arg(long, default_value = "json")]
        format: String,
        /// Write to this path instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Recover a session whose journal ends in the middle of a tool call. Appends a synthetic
    /// result for every pending call so the transcript is complete again.
    Recover { id: String },
    /// List sessions whose journal ends mid-work. Add `--recover` to complete them all.
    Interrupted {
        /// Recover every interrupted session instead of only listing them.
        #[arg(long)]
        recover: bool,
    },
    /// Delete a session, its journal and its metadata. Project files are never touched.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum ProjectAction {
    /// List managed projects.
    List,
    /// Associate an existing directory (internal or external) with a session.
    Select { session: String, path: PathBuf },
    /// Show the project a session is associated with.
    Show { session: String },
    /// Disconnect a session from its project (falls back to its session workspace).
    Disconnect { session: String },
}

#[derive(Debug, Subcommand)]
enum WorkspaceAction {
    /// Show a session's workspace path and mode.
    Show { session: String },
    /// List a session's file changes and checkpoints.
    Changes { session: String },
    /// Restore a file from its most recent checkpoint.
    Restore { session: String, path: PathBuf },
}

#[derive(Debug, Subcommand)]
enum CheckpointsAction {
    /// List recorded workspace snapshots, newest first.
    List,
    /// Snapshot the workspace right now, outside any turn.
    Snapshot,
    /// Restore the whole workspace to a checkpoint. Overwrites worktree files and removes
    /// files the checkpoint does not know (except git-ignored paths).
    Restore {
        /// Checkpoint id from `checkpoints list` (full hash or unique prefix).
        id: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum FilesAction {
    /// List artifacts for one session, or across all sessions when omitted.
    List { session: Option<String> },
    /// Remove an artifact record (never deletes the file).
    Rm { id: String },
}

/// The durable allow-list, read and written in `~/.vikram/rules.json`.
#[derive(Debug, Subcommand)]
enum AllowAction {
    /// List the saved entries, with the number `rm` takes.
    List,
    /// Keep an approval across sessions. Pass the exact line a prompt proposed, for example
    /// `vikram allow add "allow execute shell.run resource=cargo test *"`.
    Add { amendment: String },
    /// Drop entry N from `list`.
    Rm { index: usize },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Print the effective configuration and its path.
    Show,
    /// Write a default configuration file if none exists.
    Init,
    /// Set one settings key — the same table `vikram presets create --set` documents:
    /// model, base_url, api_key_env, provider, providers, fallback_model, fallback_endpoints,
    /// memory_provider, mode, thinking, title_model, workspace_root, context_window,
    /// max_steps, max_output_tokens, ascii_fallback, stream_silence_secs,
    /// learning_review_every, memory_nudge_interval, context.*, search.*, companion.
    Set { key: String, value: String },
    /// Print the configuration file path.
    Path,
    /// Validate the configuration loaded from the default path, or from a candidate file.
    Validate {
        /// A candidate config file to parse without writing anything.
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
    },
    /// Set a per-tool permission override: allow, deny, or ask.
    SetToolPermission { tool: String, permission: String },
}

#[derive(Debug, clap::Subcommand)]
enum AcpAction {
    /// Serve the Agent Client Protocol on stdio. The host (an editor) speaks JSON-RPC 2.0 over
    /// this process's stdin/stdout; diagnostics go to stderr.
    Serve,
    /// Spawn an ACP agent process and drive it from this terminal: each stdin line is a prompt,
    /// streamed agent text goes to stdout, `/cancel` interrupts, `/quit` exits.
    Connect {
        /// The agent command and its arguments, e.g. `vikram acp connect -- other-agent --flag`.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Debug, clap::Subcommand)]
enum McpAction {
    /// List configured MCP client servers.
    List,
    /// Show MCP server status.
    Status,
    /// Start the MCP server (expose approved tools).
    Serve,
    /// Add a client server to ~/.vikram/mcp.json.
    Add {
        /// Unique server name clients will reference.
        name: String,
        /// The command used to spawn the server.
        command: String,
        /// Extra argument for the command; repeat for more than one.
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment for the server as KEY=VALUE; repeat for more than one.
        #[arg(long = "env", allow_hyphen_values = true)]
        env: Vec<String>,
    },
    /// Rename a configured server.
    Rename {
        /// Current name.
        name: String,
        /// New name.
        new_name: String,
    },
    /// Remove a configured server from mcp.json.
    #[command(name = "remove", visible_alias = "delete", visible_alias = "rm")]
    Remove {
        /// Server name.
        name: String,
    },
    /// Enable a configured server (it is spawned again on the next connect).
    Enable {
        /// Server name.
        name: String,
    },
    /// Disable a configured server without removing it.
    Disable {
        /// Server name.
        name: String,
    },
}

fn main() -> std::process::ExitCode {
    // The desktop overlay shares this binary: `/companion` spawns it as `vikram companion-overlay`.
    // Handled before clap so the hidden route never appears in `--help`.
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("companion-overlay") {
        return vikram_companion_overlay::run(std::env::args().skip(2));
    }
    // The scheduler's tools live in the daemon crate, which the runtime cannot depend on, so the
    // host installs the family once before any runtime is built — the TUI, `chat`, and a daemon
    // worker all get it from here.
    vikram_daemon::tools::install();
    let cli = Cli::parse();
    let is_doctor = matches!(cli.command, Some(Command::Doctor { .. }));
    // `--mode` on the companion is the sphere's placement, not the approval posture: the
    // subcommand declares the flag itself and checks it in `companion::placement`.
    let is_companion = matches!(cli.command, Some(Command::Companion(_)));
    let mut config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            if is_doctor {
                // Let `vikram doctor` report the invalid configuration instead of aborting early.
                Config::default()
            } else {
                eprintln!("vikram: {err}");
                return std::process::ExitCode::FAILURE;
            }
        }
    };
    if cli.ascii {
        config.ascii_fallback = true;
    }
    if let Some(model) = cli.model {
        config.model = model;
    }
    if let Some(base_url) = cli.base_url {
        config.base_url = base_url;
    }
    if let Some(workspace) = cli.workspace {
        config.workspace_root = Some(workspace);
    }
    // The posture is not read for the companion: its `--mode` is the sphere's placement.
    let posture = if is_companion { None } else { cli.mode };
    if let Some(name) = posture {
        let requested = match vikram_contracts::PermissionMode::parse(&name) {
            Some(mode) => mode,
            None => {
                eprintln!(
                    "vikram: unknown permission method `{name}`; choose from {}",
                    vikram_runtime::config::ModeAvailability::resolve(&config.security)
                        .available()
                        .iter()
                        .map(|mode| format!("`{}`", mode.as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return std::process::ExitCode::FAILURE;
            }
        };
        // Checked against the layers above this runtime, so `--mode bypass` on a locked machine
        // fails loudly here instead of quietly starting as something else.
        if let Some((rule, layer)) =
            vikram_runtime::config::ModeAvailability::resolve(&config.security).refusal(requested)
        {
            eprintln!(
                "vikram: mode `{}` is refused by {layer}: {rule}",
                requested.as_str()
            );
            return std::process::ExitCode::FAILURE;
        }
        config.mode = requested;
    }

    let command = cli.command.unwrap_or(Command::Tui {
        session: None,
        fresh: false,
        attach: false,
    });
    match command {
        Command::Tui {
            session,
            fresh,
            attach,
        } => run_tui(config, session, fresh, attach),
        Command::Mode { value } => exit(mode_cmd(value)),
        Command::Web {
            port,
            listen,
            user_permission,
            no_open,
            public,
            trust_proxy,
            tls_cert,
            tls_key,
            allow_host,
            command,
        } => {
            let usage_mode = config.usage_mode;
            let web = config.web;
            let tls_cert = tls_cert.or(web.tls_cert);
            let tls_key = tls_key.or(web.tls_key);
            let mut hosts = web.allow_host;
            hosts.extend(allow_host);
            run_async(web::run(web::Options {
                listen: listen.unwrap_or(web.listen),
                port: port.unwrap_or(web.port),
                public: public || web.public,
                trust_proxy: trust_proxy || web.trust_proxy,
                tls_cert,
                tls_key,
                allow_host: hosts,
                command,
                user_permission: user_permission.unwrap_or(web.user_permission),
                open_browser: !no_open && web.open_browser,
                usage_mode,
                settings_path: None,
                password_iterations: password::ITERATIONS,
                accounts_root: None,
            }))
        }
        Command::Desktop { fresh, session } => run_desktop(session, fresh),
        Command::Chat {
            message,
            fresh,
            session,
            interactive,
            image,
            json,
            verify_command,
        } => {
            if interactive {
                // The prompt reads one line per turn, and a line cannot carry an attachment: the
                // images would be dropped without a word, so the combination is refused instead.
                if !image.is_empty() {
                    eprintln!("vikram: --image cannot be combined with --interactive");
                    return std::process::ExitCode::FAILURE;
                }
                // The prompt is interactive by definition: it prints a marker and reads answers,
                // so a line-oriented JSON stream and the prompt cannot share stdout.
                if json {
                    eprintln!("vikram: --json cannot be combined with --interactive");
                    return std::process::ExitCode::FAILURE;
                }
                let first = if message.is_empty() {
                    None
                } else {
                    Some(message.join(" "))
                };
                let session = session.map(vikram_contracts::SessionId::new);
                return run_async(chat::run_interactive(
                    config,
                    first,
                    fresh,
                    session,
                    verify_command,
                ));
            }
            let text = if message.is_empty() {
                use std::io::{IsTerminal, Read};
                // On a terminal, read_to_string blocks until Ctrl+D with no prompt — the
                // operator sees a hang, not a choice. Refuse up front and name the ways out.
                if std::io::stdin().is_terminal() {
                    eprintln!(
                        "vikram: no message given — pass --interactive for a session, or pipe the message on stdin"
                    );
                    return std::process::ExitCode::FAILURE;
                }
                let mut buffer = String::new();
                if std::io::stdin().read_to_string(&mut buffer).is_err() || buffer.trim().is_empty()
                {
                    eprintln!("vikram: no message given");
                    return std::process::ExitCode::FAILURE;
                }
                buffer
            } else {
                message.join(" ")
            };
            let session = session.map(vikram_contracts::SessionId::new);
            if json {
                return std::process::ExitCode::from(
                    runtime()
                        .block_on(chat::run_json(
                            config,
                            text,
                            fresh,
                            image,
                            session,
                            verify_command,
                        ))
                        .exit_code(),
                );
            }
            let turn = async move {
                if image.is_empty() {
                    chat::run(config, text, fresh, session, verify_command).await
                } else {
                    chat::run_with_images(config, text, fresh, image, session, verify_command).await
                }
            };
            exit_turn(runtime().block_on(turn))
        }
        Command::Steer { id, message } => {
            let text = message.join(" ");
            run_async(steer_cmd(config, id, text))
        }
        Command::Sessions { action } => sessions(action),
        Command::Usage {
            session,
            limit,
            json,
        } => exit(usage::run(session, limit, json)),
        Command::Project { action } => projects(action),
        Command::Workspace { action } => workspace_cmd(action),
        Command::Checkpoints { action } => checkpoints_cmd(action, &config),
        Command::Files { action } => files(action),
        Command::Bots { action } => bots(action.unwrap_or(BotsAction::List)),
        Command::Config { action } => config_command(action, config),
        Command::Presets { action } => exit(presets::run(action)),
        Command::Doctor { fix, dry_run } => run_async(doctor::run(config, fix, dry_run)),
        Command::Setup {
            base_url,
            model,
            api_key_env,
            non_interactive,
            provider_preset,
            connect_mode,
            url,
            token_env,
            ssh_host,
            ssh_identity,
        } => {
            if let Some(name) = provider_preset {
                exit(setup::configure_provider(&name, url, model, api_key_env))
            } else if let Some(mode) = connect_mode {
                exit(connection::configure(
                    &mode,
                    url,
                    token_env,
                    ssh_host,
                    ssh_identity,
                ))
            } else {
                exit(setup::run(non_interactive, base_url, model, api_key_env))
            }
        }
        Command::Connection {
            test,
            sessions,
            submit,
            text,
        } => exit(if sessions {
            connection::remote_sessions()
        } else if let Some(session) = submit {
            match text {
                Some(text) => connection::remote_submit(&session, &text),
                None => Err("--submit needs --text".to_string()),
            }
        } else if test {
            connection::test()
        } else {
            connection::status()
        }),
        Command::Sandbox { action } => sandbox_command(action, &config),
        Command::Voice { action } => match action {
            voice::VoiceAction::Chat { .. } => run_async(voice::chat(config, action)),
            other => exit(voice::run(other)),
        },
        Command::Init { path } => init(path),
        Command::Allow { action } => allow_command(action, &config),
        Command::Approvals { action } => exit(approvals::run(action, &config)),
        Command::Tools { action } => {
            let action =
                action.unwrap_or_else(|| tools::ToolsAction::List(tools::ListArgs::default()));
            exit(tools::run(action, &config))
        }
        Command::Mcp { action } => {
            let action = action.unwrap_or(McpAction::List);
            run_async(mcp(action))
        }
        Command::Acp { action } => match action.unwrap_or(AcpAction::Serve) {
            AcpAction::Serve => exit(acp::serve(config)),
            AcpAction::Connect { command } => exit(acp::connect(&command)),
        },
        Command::Skills { action } => {
            let action = action.unwrap_or_else(|| skills::SkillsAction::List(Default::default()));
            exit(skills::run(action, &config))
        }
        Command::Plugins { action } => {
            let action = action.unwrap_or(plugins::PluginsAction::List);
            exit(plugins::run(action))
        }
        Command::Transforms { action } => {
            let action = action.unwrap_or(transforms::TransformsAction::List);
            exit(transforms::run(action))
        }
        Command::Modules { action } => {
            let action = action.unwrap_or(modules::ModulesAction::List { from: None });
            exit(modules::run(action))
        }
        Command::Registry { action } => {
            let action = action.unwrap_or(registry::RegistryAction::List);
            exit(registry::run(action))
        }
        Command::Module { action } => exit(module_sdk::run(action)),
        Command::Users { action } => users(action),
        Command::Login {
            user,
            password_stdin,
        } => exit(sign_in(user, password_stdin)),
        Command::Whoami => exit(whoami()),
        Command::Logout => exit(sign_out()),
        Command::Profiles { action } => profiles(action),
        Command::Entities { action } => entities(action),
        Command::Hive { action } => run_async(hive(action)),
        Command::Learning { action } => learning(action),
        Command::Evolution { action } => exit(evolution::run(action)),
        Command::Memory { action } => exit(memory_cmd::run(action, &database_path())),
        Command::Workers { action } => match action {
            WorkersAction::List { status, json } if json => {
                exit(workers_list_json(status.as_deref()))
            }
            other => exit(workers::run(other, &database_path())),
        },
        Command::Graph { action } => exit(graph::run(
            action.unwrap_or(GraphAction::Show),
            &database_path(),
        )),
        Command::Kanban { action } => exit(kanban::run(action, &database_path())),
        Command::Tickets { action } => tickets(action),
        Command::Daemon { action } => daemon(action.unwrap_or(DaemonAction::Status)),
        Command::Heartbeat { action } => heartbeat(action.unwrap_or(HeartbeatAction::Status)),
        Command::Cron { action } => cron(action.unwrap_or(CronAction::List)),
        Command::Jobs { action } => jobs(action.unwrap_or(JobsAction::List {
            limit: 20,
            json: false,
        })),
        Command::Gateway { action } => match action {
            Some(action) => exit(gateway_config::run(action)),
            None => run_async(gateway::run(config)),
        },
        Command::Link { action } => exit(link::run(config, action)),
        Command::Companion(args) => exit(companion::run(config, args)),
        Command::Bench { action } => exit(bench::run(action)),
        Command::Dist { action } => exit(dist::run(action)),
        Command::Completions { shell } => exit(completions(&shell)),
        Command::Commands { json } => exit(list_custom_commands(json)),
        Command::Inbox { limit, clear } => exit(inbox(limit, clear)),
    }
}

/// The sandbox the runtime would resolve for this configuration, without arming it.
fn sandbox_for_config(config: &Config) -> vikram_runtime::sandbox::Sandbox {
    let settings = &config.security.sandbox;
    if settings.enabled {
        vikram_runtime::sandbox::Sandbox::detect_with_profile(
            settings.profile,
            settings.allow_network,
            settings.read_only_paths.clone(),
        )
    } else {
        vikram_runtime::sandbox::Sandbox::disabled("disabled in config")
    }
}

fn sandbox_command(action: SandboxAction, config: &Config) -> std::process::ExitCode {
    let sandbox = sandbox_for_config(config);
    let workspace = config
        .workspace_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    match action {
        SandboxAction::Rules { json } => {
            let report = sandbox.rules_report_for(&workspace);
            if json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => return exit(Err(format!("cannot render sandbox rules: {err}"))),
                }
            } else {
                println!("{}", report.to_prose());
            }
            exit(Ok(()))
        }
        SandboxAction::Env { json } => {
            let report = sandbox.rules_for(&workspace).env_report();
            if json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(err) => return exit(Err(format!("cannot render sandbox env: {err}"))),
                }
            } else {
                println!("{}", report.to_prose());
            }
            exit(Ok(()))
        }
    }
}

async fn steer_cmd(config: Config, id: String, text: String) -> Result<(), String> {
    let sid = vikram_contracts::SessionId::new(id);
    // Steering is aimed at a turn that is running somewhere: when a hub is live that turn
    // lives in the hosting runtime, and a fresh boot here would steer an idle session of
    // its own instead — the exact cross-surface case the hub exists for.
    if let Some(client) = crate::hub::attach() {
        let target = sid.clone();
        tokio::task::spawn_blocking(move || client.steer(&target, &text))
            .await
            .map_err(|e| e.to_string())??;
        println!("steered {sid}");
        return Ok(());
    }
    let rt = vikram_runtime::Runtime::start(config)
        .await
        .map_err(|e| e.to_string())?;
    let handle = rt.handle();
    handle.steer(&sid, text).map_err(|e| e.to_string())?;
    println!("steered {sid}");
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn run_async<F>(future: F) -> std::process::ExitCode
where
    F: std::future::Future<Output = Result<(), String>>,
{
    match runtime().block_on(future) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("vikram: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run_desktop(session: Option<String>, fresh: bool) -> std::process::ExitCode {
    let _ = (session, fresh);
    eprintln!(
        "vikram desktop: the native window was removed. Use `vikram` (terminal), \
         `vikram web` (browser), or `vikram companion` (desktop overlay)."
    );
    std::process::ExitCode::FAILURE
}

fn run_tui(
    config: Config,
    session: Option<String>,
    fresh: bool,
    attach: bool,
) -> std::process::ExitCode {
    let session = session.map(vikram_contracts::SessionId::new);
    match runtime().block_on(terminal::run_session(config, session, fresh, attach)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("vikram: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn open_store() -> Result<Store, String> {
    Store::open(&database_path()).map_err(|err| err.to_string())
}

/// `vikram workers list --json`: the same records `workers list` reads, without the prose.
fn workers_list_json(status: Option<&str>) -> Result<(), String> {
    let db = database_path();
    if !db.exists() {
        return Err(format!(
            "no database at {} — the runtime has not recorded anything yet",
            db.display()
        ));
    }
    let store = Store::open(&db).map_err(|err| err.to_string())?;
    let rows = store.list_workers().map_err(|err| err.to_string())?;
    let filter = status.map(|state| state.trim().to_lowercase());
    let values: Vec<serde_json::Value> = rows
        .iter()
        .filter(|row| {
            filter
                .as_ref()
                .is_none_or(|state| row.status.to_lowercase() == *state)
        })
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "session": row.session,
                "parent": row.parent,
                "status": row.status,
                "attempts": row.attempts,
                "created_ms": row.created_ms,
                "updated_ms": row.updated_ms,
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&values).map_err(|err| err.to_string())?
    );
    Ok(())
}

/// Remove a deleted session's managed `sessions/<id>` directory — unless a surviving session's
/// workspace binding still resolves inside it. A fork inherits the source's `workspace_path`
/// verbatim, so the directory can outlive its creator while the fork still needs the files.
fn remove_session_dir(store: &Store, session: &vikram_contracts::SessionId) {
    let dir = vikram_runtime::config::vikram_home()
        .join("sessions")
        .join(session.as_str());
    if !dir.is_dir() {
        return;
    }
    let referenced = store
        .session_workspace_paths()
        .map(|rows| rows.iter().any(|(_, path)| path.starts_with(&dir)))
        .unwrap_or(false);
    if !referenced {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The sessions a user or profile deletion cascades away, so their managed directories can be
/// reclaimed once the rows are gone. Must run before the delete: afterwards the ownership rows
/// the answer was computed from no longer exist.
fn doomed_session_ids(
    store: &Store,
    user: Option<&vikram_contracts::UserId>,
    profile: Option<&vikram_contracts::ProfileId>,
) -> Vec<vikram_contracts::SessionId> {
    let profile_ids: Vec<vikram_contracts::ProfileId> = match user {
        Some(user) => store
            .list_profiles_by_user(user)
            .map(|rows| rows.into_iter().map(|row| row.id).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    store
        .list_all_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            store
                .session_ownership(&row.id)
                .map(|(owner, owner_profile)| {
                    user.is_some_and(|u| owner.as_ref() == Some(u))
                        || profile.is_some_and(|p| owner_profile.as_ref() == Some(p))
                        || owner_profile
                            .as_ref()
                            .is_some_and(|p| profile_ids.contains(p))
                })
                .unwrap_or(false)
        })
        .map(|row| row.id)
        .collect()
}

/// The durable allow-list: permissions a human approved once and chose to keep.
fn allow_command(action: AllowAction, config: &Config) -> std::process::ExitCode {
    let availability = vikram_runtime::config::ModeAvailability::resolve(&config.security);
    let result = (|| -> Result<(), String> {
        let mut book = vikram_runtime::RuleBook::open();
        // The same containment the runtime enforces, or `vikram allow add` would be a way to write
        // an out-of-workspace grant the approval path refuses.
        book.set_workspace_root(Some(config.workspace_root()));
        if let Some(problem) = book.error() {
            eprintln!("vikram: warning: {problem}");
        }
        match action {
            AllowAction::List => {
                if book.rules().is_empty() {
                    println!(
                        "the allow-list is empty; `vikram allow add \"<line>\"` keeps an approval ({})",
                        book.path().display()
                    );
                }
                for (index, rule) in book.rules().iter().enumerate() {
                    println!("{index}  {}", rule.describe());
                }
            }
            AllowAction::Add { amendment } => {
                // Only saving is gated: a machine that forbids keeping permissions must still let
                // an operator remove what is already there.
                if let Some((rule, layer)) = availability.always_allow_refusal() {
                    return Err(format!("approvals cannot be saved: {layer} sets {rule}"));
                }
                let saved = book.add_amendment(&amendment).map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    if saved {
                        "saved to the allow-list".to_owned()
                    } else {
                        "already on the allow-list".to_owned()
                    }
                );
            }
            AllowAction::Rm { index } => {
                let rule = book.remove(index).map_err(|e| e.to_string())?;
                println!("removed {}", rule.describe());
            }
        }
        Ok(())
    })();
    exit(result)
}

fn open_workspace(store: &Store) -> vikram_runtime::WorkspaceManager {
    vikram_runtime::WorkspaceManager::new(store.clone(), vikram_home())
}

fn session_json(row: &vikram_store::SessionRow) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "title": row.title,
        "cwd": row.cwd,
        "model": row.model,
        "bot": row.bot,
        "status": row.status,
        "project_id": row.project_id,
        "created_ms": row.created_ms,
        "updated_ms": row.updated_ms,
    })
}

fn sort_sessions(rows: &mut [vikram_store::SessionRow], sort: Option<SessionSort>) {
    match sort {
        None => {}
        Some(SessionSort::Updated) => rows.sort_by_key(|a| std::cmp::Reverse(a.updated_ms)),
        Some(SessionSort::Created) => rows.sort_by_key(|a| a.created_ms),
        Some(SessionSort::Title) => rows.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.created_ms.cmp(&b.created_ms))
        }),
    }
}

fn filter_sessions_by_project(
    rows: Vec<vikram_store::SessionRow>,
    projects: &[vikram_store::ProjectRow],
    wanted: &Path,
) -> Vec<vikram_store::SessionRow> {
    rows.into_iter()
        .filter(|row| {
            row.project_id.as_ref().is_some_and(|id| {
                projects
                    .iter()
                    .any(|project| &project.id == id && project.path.as_path() == wanted)
            })
        })
        .collect()
}

fn resolve_project_path(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canon) => canon,
        Err(_) => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            match std::fs::canonicalize(parent) {
                Ok(base) => base.join(path.file_name().unwrap_or_default()),
                Err(_) => path.to_path_buf(),
            }
        }
    }
}

fn sessions(action: SessionsAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        let workspace = open_workspace(&store);
        let now = vikram_runtime::types::now_ms();
        match action {
            SessionsAction::List {
                json,
                sort,
                project,
            } => {
                let mut rows = store.list_sessions().map_err(|e| e.to_string())?;
                if let Some(project) = project {
                    let wanted = resolve_project_path(&project);
                    let projects = store.list_projects().map_err(|e| e.to_string())?;
                    rows = filter_sessions_by_project(rows, &projects, &wanted);
                }
                sort_sessions(&mut rows, sort);
                if json {
                    let values: Vec<serde_json::Value> = rows.iter().map(session_json).collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&values).map_err(|e| e.to_string())?
                    );
                    return Ok(());
                }
                if rows.is_empty() {
                    println!("no sessions");
                }
                for row in rows {
                    let project = row
                        .project_id
                        .as_ref()
                        .and_then(|p| store.get_project(p).ok().flatten())
                        .map(|p| p.path.display().to_string())
                        .unwrap_or_else(|| "-".to_owned());
                    println!(
                        "{}  {}  project={}  {}  updated {}",
                        row.id,
                        row.title,
                        project,
                        row.cwd.display(),
                        format_age(now, row.updated_ms)
                    );
                }
            }
            SessionsAction::New { title } => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let row = store
                    .create_session(&title, &cwd, None, now)
                    .map_err(|e| e.to_string())?;
                println!("{}", row.id);
            }
            SessionsAction::Show { id, json } => {
                let id = vikram_contracts::SessionId::new(id);
                let row = store
                    .get_session(&id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session {id} not found"))?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&session_json(&row))
                            .map_err(|e| e.to_string())?
                    );
                    return Ok(());
                }
                let ws = workspace.session_workspace(&id);
                let project = row
                    .project_id
                    .as_ref()
                    .and_then(|p| store.get_project(p).ok().flatten());
                println!("id:        {}", row.id);
                println!("title:     {}", row.title);
                println!("status:    {}", row.status);
                println!("cwd:       {}", row.cwd.display());
                println!(
                    "project:   {}",
                    project
                        .as_ref()
                        .map(|p| p.path.display().to_string())
                        .unwrap_or_else(|| "(none)".to_owned())
                );
                println!(
                    "workspace: {}",
                    ws.map(|w| w.display().to_string())
                        .unwrap_or_else(|| "(not created yet)".to_owned())
                );
                println!("created:   {}", row.created_ms);
                println!("updated:   {}", row.updated_ms);
            }
            SessionsAction::Rename { id, title } => {
                let id = vikram_contracts::SessionId::new(id);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                store
                    .rename_session(&id, &title, now)
                    .map_err(|e| e.to_string())?;
                println!("renamed {id} to {title}");
            }
            SessionsAction::Model { id, model } => {
                let id = vikram_contracts::SessionId::new(id);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                let model = model.trim().to_owned();
                if model.is_empty() {
                    return Err("a model name cannot be empty".to_owned());
                }
                store
                    .set_session_model(&id, Some(&model), now)
                    .map_err(|e| e.to_string())?;
                println!("{id} now runs on {model}");
            }
            SessionsAction::Archive { id } => {
                let id = vikram_contracts::SessionId::new(id);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                store
                    .set_session_status(&id, "archived", now)
                    .map_err(|e| e.to_string())?;
                println!("archived {id}");
            }
            SessionsAction::Duplicate { id } => {
                let id = vikram_contracts::SessionId::new(id);
                let copy = store
                    .duplicate_session(&id, now)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session {id} not found"))?;
                println!("{}", copy.id);
            }
            SessionsAction::Fork { id } => {
                let id = vikram_contracts::SessionId::new(id);
                let fork = store
                    .fork_session(&id, now)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session {id} not found"))?;
                println!("{}", fork.id);
            }
            SessionsAction::Export { id, format, output } => {
                let id = vikram_contracts::SessionId::new(id);
                let parsed = vikram_store::ExportFormat::parse(&format).ok_or_else(|| {
                    format!("unknown export format `{format}`; use json or markdown")
                })?;
                let text = store
                    .export_session_text(&id, parsed, now)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session {id} not found"))?;
                match output {
                    Some(path) => {
                        std::fs::write(&path, &text)
                            .map_err(|e| format!("write {}: {e}", path.display()))?;
                        println!("exported {id} ({}) to {}", parsed.as_str(), path.display());
                    }
                    None => println!("{text}"),
                }
            }
            SessionsAction::Recover { id } => {
                let id = vikram_contracts::SessionId::new(id);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                let answered = store
                    .recover_interrupted_session(&id, now)
                    .map_err(|e| e.to_string())?;
                for call in &answered {
                    println!("answered pending call {call}");
                }
                if answered.is_empty() {
                    println!("session {id} was not interrupted; nothing to recover");
                }
            }
            SessionsAction::Interrupted { recover } => {
                let interrupted = store
                    .list_interrupted_sessions()
                    .map_err(|e| e.to_string())?;
                if interrupted.is_empty() {
                    println!("no interrupted sessions");
                }
                for session in &interrupted {
                    let tool = session.tool_preview.as_deref().unwrap_or("unfinished work");
                    println!(
                        "{}  {} pending call(s) · last seq {} · {}",
                        session.id,
                        session.pending_calls.len(),
                        session.last_seq,
                        tool
                    );
                    if recover {
                        for call in store
                            .recover_interrupted_session(&session.id, now)
                            .map_err(|e| e.to_string())?
                        {
                            println!("  recovered {call}");
                        }
                    }
                }
            }
            SessionsAction::Rm { id } => {
                let id = vikram_contracts::SessionId::new(id);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                store.delete_session(&id).map_err(|e| e.to_string())?;
                // Remove VIKRAM's own managed folder for the session — unless a surviving
                // session (a fork inherits the source's workspace_path) still uses it.
                // Project files are never touched: they live outside the sessions root.
                remove_session_dir(&store, &id);
                println!("removed {id}");
            }
        }
        Ok(())
    })();

    exit(result)
}

fn projects(action: ProjectAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        let workspace = open_workspace(&store);
        match action {
            ProjectAction::List => {
                let changed = workspace
                    .refresh_project_status()
                    .map_err(|e| e.to_string())?;
                let rows = workspace.list_projects().map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    println!("no projects");
                }
                for row in rows {
                    println!(
                        "{}  {}  {}  {}",
                        row.id,
                        row.name,
                        row.path.display(),
                        row.status
                    );
                }
                if changed > 0 {
                    println!("({changed} project status(es) refreshed)");
                }
            }
            ProjectAction::Select { session, path } => {
                let id = vikram_contracts::SessionId::new(session);
                let project = workspace
                    .select_project(&id, &path)
                    .map_err(|e| e.to_string())?;
                println!(
                    "session {id} now uses project {} at {}",
                    project.id,
                    project.path.display()
                );
            }
            ProjectAction::Show { session } => {
                let id = vikram_contracts::SessionId::new(session);
                match workspace.active_project(&id).map_err(|e| e.to_string())? {
                    Some(p) => println!("{}  {}", p.id, p.path.display()),
                    None => println!("(no project; session workspace is active)"),
                }
            }
            ProjectAction::Disconnect { session } => {
                let id = vikram_contracts::SessionId::new(session);
                // set_session_project returns Ok on zero rows, so without this check a typo'd id
                // prints "disconnected" for a session that never existed.
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                workspace
                    .disconnect_project(&id)
                    .map_err(|e| e.to_string())?;
                println!("session {id} disconnected from its project");
            }
        }
        Ok(())
    })();

    exit(result)
}

fn workspace_cmd(action: WorkspaceAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        let workspace = open_workspace(&store);
        match action {
            WorkspaceAction::Show { session } => {
                let id = vikram_contracts::SessionId::new(session);
                let row = workspace
                    .store()
                    .get_session(&id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("session {id} not found"))?;
                let ws = workspace.session_workspace(&id);
                let mode = workspace
                    .store()
                    .get_session_workspace(&id)
                    .map_err(|e| e.to_string())?
                    .map(|w| w.mode)
                    .unwrap_or_else(|| "session".to_owned());
                println!("session:  {}", id);
                println!("mode:     {mode}");
                println!(
                    "workspace: {}",
                    ws.map(|w| w.display().to_string())
                        .unwrap_or_else(|| "(not created yet)".to_owned())
                );
                println!("cwd:      {}", row.cwd.display());
            }
            WorkspaceAction::Changes { session } => {
                let id = vikram_contracts::SessionId::new(session);
                if store.get_session(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("session {id} not found"));
                }
                let changes = workspace.file_changes(&id).map_err(|e| e.to_string())?;
                if changes.is_empty() {
                    println!("no tracked file changes");
                }
                for c in changes {
                    println!(
                        "{}  {}  {}  checkpoint={}",
                        c.path.display(),
                        c.operation,
                        c.ts_ms,
                        c.checkpoint_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "-".to_owned())
                    );
                }
            }
            WorkspaceAction::Restore { session, path } => {
                let id = vikram_contracts::SessionId::new(session);
                workspace
                    .restore_file(&id, &path)
                    .map_err(|e| e.to_string())?;
                println!("restored {}", path.display());
            }
        }
        Ok(())
    })();

    exit(result)
}

fn checkpoints_cmd(action: CheckpointsAction, config: &Config) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let workspace = config.workspace_root();
        let workspace = std::fs::canonicalize(&workspace).unwrap_or(workspace);
        let home = vikram_home();
        match action {
            CheckpointsAction::List => {
                let rows = vikram_runtime::checkpoint::list_checkpoints(&workspace, &home)
                    .map_err(|e| e.to_string())?;
                println!("workspace: {}", workspace.display());
                if rows.is_empty() {
                    println!(
                        "no checkpoints yet — one is taken before the first workspace edit of a turn"
                    );
                }
                let now = vikram_runtime::types::now_ms();
                for row in rows {
                    println!(
                        "{}  {}  {}",
                        &row.id[..row.id.len().min(12)],
                        format_age(now, row.created_ms),
                        row.summary
                    );
                }
            }
            CheckpointsAction::Snapshot => {
                let id = vikram_runtime::checkpoint::checkpoint_now(&workspace, &home)
                    .map_err(|e| e.to_string())?;
                println!("checkpoint {}", &id[..id.len().min(12)]);
            }
            CheckpointsAction::Restore { id, yes } => {
                // Preview first so the confirmation names what the restore would touch.
                let preview = vikram_runtime::checkpoint::preview_restore(&workspace, &home, &id)
                    .map_err(|e| e.to_string())?;
                if !yes {
                    crate::dist::confirm(&format!(
                        "restore {} to checkpoint {}? This overwrites worktree files and \
                         removes files the checkpoint does not know ({} path{} affected). [y/N] ",
                        workspace.display(),
                        &preview.checkpoint[..preview.checkpoint.len().min(12)],
                        preview.affected.len(),
                        if preview.affected.len() == 1 { "" } else { "s" },
                    ))?;
                }
                let report = vikram_runtime::checkpoint::restore_checkpoint(&workspace, &home, &id)
                    .map_err(|e| e.to_string())?;
                println!(
                    "restored {} to checkpoint {} ({} path{} changed)",
                    workspace.display(),
                    &report.checkpoint[..report.checkpoint.len().min(12)],
                    report.affected.len(),
                    if report.affected.len() == 1 { "" } else { "s" },
                );
                for path in report.affected.iter().take(50) {
                    println!("  {path}");
                }
                if report.affected.len() > 50 {
                    println!("  … and {} more", report.affected.len() - 50);
                }
            }
        }
        Ok(())
    })();

    exit(result)
}

fn files(action: FilesAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        let workspace = open_workspace(&store);
        match action {
            FilesAction::List { session } => {
                let filter = session
                    .as_ref()
                    .map(|s| vikram_contracts::SessionId::new(s.clone()));
                let rows = workspace
                    .list_artifacts(filter.as_ref())
                    .map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    println!("no artifacts");
                }
                for a in rows {
                    println!(
                        "{}  {}  {}  {}  {}",
                        a.id,
                        a.kind,
                        a.size,
                        a.path.display(),
                        a.session.as_str()
                    );
                }
            }
            FilesAction::Rm { id } => {
                let removed = workspace.remove_artifact(&id).map_err(|e| e.to_string())?;
                if removed {
                    println!("removed artifact record {id} (file untouched)");
                } else {
                    return Err(format!("no artifact {id}"));
                }
            }
        }
        Ok(())
    })();

    exit(result)
}

pub(crate) fn format_age(now_ms: u64, then_ms: u64) -> String {
    let age_s = now_ms.saturating_sub(then_ms) / 1_000;
    if age_s < 60 {
        return "just now".to_owned();
    }
    let minutes = age_s / 60;
    if minutes < 60 {
        return format!("{minutes}m ago");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days}d ago");
    }
    format_date(then_ms)
}

fn format_date(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn bots(action: BotsAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        match action {
            BotsAction::List => {
                let rows = store.list_bots().map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    println!("no bots yet — `vikram bots new <name>` creates one");
                }
                for row in rows {
                    println!("{:<24} {:<14} {}", row.name, row.role, row.description);
                }
            }
            BotsAction::New {
                name,
                role,
                description,
            } => {
                if name.trim().is_empty() {
                    return Err("bot name must not be empty".to_owned());
                }
                let now = vikram_runtime::types::now_ms();
                let row = vikram_store::BotRow {
                    id: vikram_contracts::BotId::generate(),
                    name,
                    role,
                    description,
                    icon: None,
                    created_ms: now,
                    soul: String::new(),
                };
                store.save_bot(&row).map_err(|e| e.to_string())?;
                println!("{}", row.id);
            }
            BotsAction::Rm { id } => {
                let id = vikram_contracts::BotId::new(id);
                if !store
                    .list_bots()
                    .map_err(|e| e.to_string())?
                    .iter()
                    .any(|b| b.id == id)
                {
                    return Err(format!("bot {id} not found"));
                }
                store.delete_bot(&id).map_err(|e| e.to_string())?;
                println!("removed {id}");
            }
        }
        Ok(())
    })();
    exit(result)
}

/// `vikram mode` — one switch for who the browser is for. It is stored in config.json, so the
/// next `vikram web` (or a running one, for sign-in policy) obeys it.
fn mode_cmd(requested: Option<String>) -> Result<(), String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    match requested {
        None => {
            println!(
                "usage mode: {} — {}",
                config.usage_mode.as_str(),
                config.usage_mode.description()
            );
            println!();
            for mode in vikram_runtime::config::UsageMode::ALL {
                println!("  {:<6} {}", mode.as_str(), mode.description());
            }
            println!();
            println!(
                "web: {}:{} public={} trust_proxy={} user_permission={} open_browser={}",
                config.web.listen,
                config.web.port,
                config.web.public,
                config.web.trust_proxy,
                config.web.user_permission,
                config.web.open_browser
            );
            println!("change it with `vikram mode owner|team|users`");
            Ok(())
        }
        Some(value) => {
            let mode = vikram_runtime::config::UsageMode::parse(&value)
                .ok_or_else(|| format!("unknown mode `{value}`; use owner, team or users"))?;
            config.usage_mode = mode;
            config.save().map_err(|error| error.to_string())?;
            println!("usage mode: {} — {}", mode.as_str(), mode.description());
            match mode {
                vikram_runtime::config::UsageMode::Owner => println!(
                    "next: create or keep an owner account (`vikram users new <name> --role owner`)"
                ),
                vikram_runtime::config::UsageMode::Team => println!(
                    "next: owners and users can sign in; users start at `{}`",
                    config.web.user_permission
                ),
                vikram_runtime::config::UsageMode::Users => {
                    println!("next: only `user` accounts can sign in; owners administer locally")
                }
            }
            println!("run `vikram web` to apply it");
            Ok(())
        }
    }
}

/// The same account and password the browser uses, applied to the local CLI: the active identity
/// is what stamps new sessions, entities and memory to a user.
fn sign_in(user: Option<String>, password_stdin: bool) -> Result<(), String> {
    use std::io::Write;

    let store = open_store()?;
    let name = match user {
        Some(name) => name,
        None if std::io::stdin().is_terminal() => {
            print!("Username: ");
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("cannot read the username: {e}"))?;
            line.trim().to_owned()
        }
        None => return Err("pass --user <name> when stdin is not a terminal".to_owned()),
    };
    if name.trim().is_empty() {
        return Err("username is empty".to_owned());
    }
    let credential = store
        .find_user_credential(name.trim())
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "no account `{}` can sign in; create one with `vikram users new {} --role owner`",
                name.trim(),
                name.trim()
            )
        })?;
    let entered = if password_stdin {
        password::read_stdin_line()?
    } else {
        password::prompt("Password: ")?
    };
    if !password::verify(
        &entered,
        &credential.password_salt,
        &credential.password_hash,
        credential.password_iters,
    ) {
        return Err("username or password is not correct".to_owned());
    }

    let profile = match store
        .list_profiles_by_user(&credential.user.id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .next()
    {
        Some(profile) => profile.id,
        None => {
            store
                .create_profile(
                    &credential.user.id,
                    "default",
                    vikram_runtime::types::now_ms(),
                )
                .map_err(|e| e.to_string())?
                .id
        }
    };
    let previous = store.get_active_identity().unwrap_or_default();
    store
        .set_active_identity(&vikram_store::ActiveIdentity {
            user: Some(credential.user.id.clone()),
            profile: Some(profile),
            main_agent: previous.main_agent,
        })
        .map_err(|e| e.to_string())?;
    println!(
        "signed in as {} ({})",
        credential.user.name, credential.user.role
    );
    Ok(())
}

fn whoami() -> Result<(), String> {
    let store = open_store()?;
    let identity = store.get_active_identity().map_err(|e| e.to_string())?;
    let Some(user) = identity.user else {
        println!("not signed in (run `vikram login`)");
        return Ok(());
    };
    match store.get_user(&user).map_err(|e| e.to_string())? {
        Some(row) => println!("{} ({})", row.name, row.role),
        None => println!("signed in as a user that no longer exists"),
    }
    Ok(())
}

fn sign_out() -> Result<(), String> {
    let store = open_store()?;
    store
        .set_active_identity(&vikram_store::ActiveIdentity::default())
        .map_err(|e| e.to_string())?;
    println!("signed out");
    Ok(())
}

fn parse_role(role: &str) -> Result<&'static str, String> {
    match role {
        "owner" => Ok("owner"),
        "user" => Ok("user"),
        other => Err(format!("unknown role `{other}`; use owner or user")),
    }
}

fn resolve_user(store: &Store, needle: &str) -> Result<vikram_store::UserRow, String> {
    let id = vikram_contracts::UserId::new(needle);
    if let Some(row) = store.get_user(&id).map_err(|e| e.to_string())? {
        return Ok(row);
    }
    store
        .find_user_by_name(needle)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("user `{needle}` not found; pass the id or the exact name"))
}

/// A password chosen at the terminal, from stdin, or deliberately skipped. Never echoes.
fn chosen_password(from_stdin: bool, skip: bool) -> Result<Option<String>, String> {
    if skip {
        return Ok(None);
    }
    if from_stdin {
        let password = password::read_stdin_line()?;
        if password.is_empty() {
            return Err("stdin was empty".to_owned());
        }
        return Ok(Some(password));
    }
    if !std::io::stdin().is_terminal() {
        println!("no password set: stdin is not a terminal (use --password-stdin)");
        return Ok(None);
    }
    let first = password::prompt("Password: ")?;
    let second = password::prompt("Repeat password: ")?;
    if first != second {
        return Err("passwords do not match".to_owned());
    }
    Ok(Some(first))
}

fn store_password(
    store: &Store,
    user: &vikram_store::UserRow,
    password: &str,
    role: Option<&str>,
) -> Result<(), String> {
    if store
        .name_taken_by_another_account(&user.name, &user.id)
        .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "another account already signs in as `{}`; rename one of them first",
            user.name
        ));
    }
    let verifier = password::hash_password(password)?;
    store
        .set_user_password(
            &user.id,
            &verifier.salt,
            &verifier.hash,
            verifier.iterations,
            role,
            vikram_runtime::types::now_ms(),
        )
        .map_err(|e| e.to_string())
}

fn users(action: UsersAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        match action {
            UsersAction::List => {
                let rows = store.list_users().map_err(|e| e.to_string())?;
                if rows.is_empty() {
                    println!("no users");
                }
                for row in rows {
                    println!(
                        "{:<24} {:<6} {:<9} {}",
                        row.id,
                        row.role,
                        if row.has_password { "password" } else { "-" },
                        row.name
                    );
                }
            }
            UsersAction::New {
                name,
                role,
                password_stdin,
                no_password,
            } => {
                let role = parse_role(&role)?;
                let now = vikram_runtime::types::now_ms();
                let row = store
                    .create_user_with_role(&name, role, now)
                    .map_err(|e| e.to_string())?;
                println!("{}", row.id);
                match chosen_password(password_stdin, no_password)? {
                    Some(password) => {
                        store_password(&store, &row, &password, None)?;
                        println!("{} ({role}) can sign in as `{}`", row.id, row.name);
                    }
                    None => println!(
                        "no web password set; run `vikram users passwd {}` before using `vikram web`",
                        row.id
                    ),
                }
            }
            UsersAction::Passwd {
                user,
                role,
                password_stdin,
            } => {
                let row = resolve_user(&store, &user)?;
                let role = role.as_deref().map(parse_role).transpose()?;
                let password = chosen_password(password_stdin, false)?
                    .ok_or_else(|| "a password is required".to_owned())?;
                store_password(&store, &row, &password, role)?;
                println!("password updated for {} ({})", row.id, row.name);
            }
            UsersAction::Role { user, role } => {
                let row = resolve_user(&store, &user)?;
                let role = parse_role(&role)?;
                let now = vikram_runtime::types::now_ms();
                store
                    .set_user_role(&row.id, role, now)
                    .map_err(|e| e.to_string())?;
                println!("{} is now {role}", row.name);
            }
            UsersAction::Rename { id, name } => {
                let id = vikram_contracts::UserId::new(id);
                if store.get_user(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("user {id} not found"));
                }
                let now = vikram_runtime::types::now_ms();
                store
                    .update_user(&id, &name, now)
                    .map_err(|e| e.to_string())?;
                println!("renamed {id} to {name}");
            }
            UsersAction::Rm { id } => {
                let id = vikram_contracts::UserId::new(id);
                if store.get_user(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("user {id} not found"));
                }
                let doomed = doomed_session_ids(&store, Some(&id), None);
                let identity = store.get_active_identity().unwrap_or_default();
                store.delete_user(&id).map_err(|e| e.to_string())?;
                if identity.user.as_ref() == Some(&id) {
                    let _ = store.set_active_identity(&vikram_store::ActiveIdentity::default());
                }
                // The cascade dropped the session rows; reclaim each managed directory the same
                // way `sessions rm` does, forks' shared workspaces included.
                for session in doomed {
                    remove_session_dir(&store, &session);
                }
                println!("removed {id}");
            }
        }
        Ok(())
    })();
    exit(result)
}

fn profiles(action: ProfilesAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        match action {
            ProfilesAction::List { user } => {
                let rows = match user {
                    Some(u) => {
                        let uid = vikram_contracts::UserId::new(u);
                        store
                            .list_profiles_by_user(&uid)
                            .map_err(|e| e.to_string())?
                    }
                    None => store.list_profiles().map_err(|e| e.to_string())?,
                };
                if rows.is_empty() {
                    println!("no profiles");
                }
                for row in rows {
                    println!("{:<24} {:<24} {}", row.id, row.user, row.name);
                }
            }
            ProfilesAction::New { user, name } => {
                let uid = vikram_contracts::UserId::new(user);
                // A profile for a user that does not exist is an orphan row the store cannot
                // cascade back to anything.
                if store.get_user(&uid).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("user {uid} not found"));
                }
                let now = vikram_runtime::types::now_ms();
                let row = store
                    .create_profile(&uid, &name, now)
                    .map_err(|e| e.to_string())?;
                println!("{}", row.id);
            }
            ProfilesAction::Rename { id, name } => {
                let id = vikram_contracts::ProfileId::new(id);
                if store.get_profile(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("profile {id} not found"));
                }
                let now = vikram_runtime::types::now_ms();
                store
                    .update_profile(&id, &name, now)
                    .map_err(|e| e.to_string())?;
                println!("renamed {id} to {name}");
            }
            ProfilesAction::Rm { id } => {
                let id = vikram_contracts::ProfileId::new(id);
                if store.get_profile(&id).map_err(|e| e.to_string())?.is_none() {
                    return Err(format!("profile {id} not found"));
                }
                let doomed = doomed_session_ids(&store, None, Some(&id));
                store.delete_profile(&id).map_err(|e| e.to_string())?;
                for session in doomed {
                    remove_session_dir(&store, &session);
                }
                println!("removed {id}");
            }
        }
        Ok(())
    })();
    exit(result)
}

fn entities(action: EntitiesAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = open_store()?;
        match action {
            EntitiesAction::List { kind, profile } => {
                let kind = kind
                    .as_deref()
                    .map(vikram_store::EntityKind::parse)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                let rows = match profile {
                    Some(id) => {
                        let pid = vikram_contracts::ProfileId::new(id);
                        if store
                            .get_profile(&pid)
                            .map_err(|e| e.to_string())?
                            .is_none()
                        {
                            return Err(format!("profile {pid} not found"));
                        }
                        let rows = store
                            .list_entities_for_profile(&pid)
                            .map_err(|e| e.to_string())?;
                        match kind {
                            Some(ek) => rows.into_iter().filter(|row| row.kind == ek).collect(),
                            None => rows,
                        }
                    }
                    None => match kind {
                        Some(ek) => store.list_entities_by_kind(ek).map_err(|e| e.to_string())?,
                        None => store.list_entities().map_err(|e| e.to_string())?,
                    },
                };
                if rows.is_empty() {
                    println!("no entities");
                }
                for row in rows {
                    println!(
                        "{:<24} {:<12} {:<10} {:<24} {}",
                        row.id, row.kind, row.status, row.slug, row.name
                    );
                }
            }
            EntitiesAction::New {
                kind,
                name,
                slug,
                title,
                role,
                specialization,
                description,
                profile,
            } => {
                use vikram_store::EntityKind;
                let ek = EntityKind::parse(&kind).map_err(|e| e.to_string())?;
                let profile_id = match profile {
                    Some(id) => {
                        let pid = vikram_contracts::ProfileId::new(id);
                        if store
                            .get_profile(&pid)
                            .map_err(|e| e.to_string())?
                            .is_none()
                        {
                            return Err(format!("profile {pid} not found"));
                        }
                        Some(pid)
                    }
                    None => None,
                };
                // The scaffold directory is `$VIKRAM_HOME/<kind-folder>/<slug>` for every scope,
                // so a same kind+slug anywhere — another profile, another owner, global — would
                // overwrite this entity's context files. Refuse the collision up front.
                let conflict = store
                    .list_entities()
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|row| row.kind == ek && row.slug == slug);
                if let Some(row) = conflict {
                    let scope = match &row.profile_id {
                        Some(p) => format!("profile {p}"),
                        None => "global scope".to_owned(),
                    };
                    return Err(format!(
                        "entity `{slug}` ({}) already exists in {scope}",
                        ek.as_str()
                    ));
                }
                let now = vikram_runtime::types::now_ms();
                let row = vikram_store::EntityRow {
                    id: vikram_contracts::EntityId::generate(),
                    owner_user: None,
                    kind: ek,
                    name: name.clone(),
                    slug: slug.clone(),
                    title: title.clone(),
                    role: if role.is_empty() {
                        ek.as_str().to_owned()
                    } else {
                        role
                    },
                    specialization: specialization.clone(),
                    description: if description.is_empty() {
                        if title.is_empty() {
                            format!("{name} ({})", ek.as_str())
                        } else {
                            format!("{name} — {title}")
                        }
                    } else {
                        description.clone()
                    },
                    icon: None,
                    model: None,
                    profile_id,
                    status: "active".to_owned(),
                    created_ms: now,
                    updated_ms: now,
                };
                // Scaffold first, then save: a row that exists without its context files is a
                // worse failure than a directory that outlives a failed insert.
                let base = vikram_runtime::config::vikram_home();
                let dir = base.join(ek.folder()).join(&slug);
                let loader = vikram_runtime::ContextLoader::new(
                    base.clone(),
                    std::env::current_dir().unwrap_or_default(),
                );
                loader.scaffold_entity(&dir, &row.name, ek.as_str(), &row.title)?;
                store.save_entity(&row).map_err(|e| e.to_string())?;
                println!("{}", row.id);
            }
            EntitiesAction::InstallPack { path } => install_entity_pack(&store, &path)?,
            EntitiesAction::Rm { id } => {
                let id = vikram_contracts::EntityId::new(id);
                let Some(row) = store.get_entity(&id).map_err(|e| e.to_string())? else {
                    return Err(format!("entity {id} not found"));
                };
                store.delete_entity(&id).map_err(|e| e.to_string())?;
                // The scaffold directory is the entity's workspace; leaving it behind orphans
                // files nothing references. Best-effort: the row is already gone either way.
                let dir = vikram_runtime::config::vikram_home()
                    .join(row.kind.folder())
                    .join(&row.slug);
                let _ = std::fs::remove_dir_all(&dir);
                println!("removed {id}");
            }
            EntitiesAction::Enable { id } => entity_set_status(&store, &id, true)?,
            EntitiesAction::Disable { id } => entity_set_status(&store, &id, false)?,
        }
        Ok(())
    })();
    exit(result)
}

/// `vikram entities install-pack`: register an agent-pack's entity in the store and place
/// its four context files where `ContextLoader` reads them (`$VIKRAM_HOME/<kind>/<slug>/`).
/// Accepts the pack directory or the `.tar.gz` `vikram module pack` produced.
fn install_entity_pack(store: &Store, path: &Path) -> Result<(), String> {
    use vikram_runtime::context::ContextFile;
    let _extracted = if crate::archive::looks_like_archive(path) {
        Some(crate::archive::extract_module_dir(path)?)
    } else {
        None
    };
    let dir = _extracted
        .as_ref()
        .map(|extracted| extracted.path().to_path_buf())
        .unwrap_or_else(|| path.to_path_buf());
    let spec = module_sdk::agent_pack(&dir)?;
    let ek = spec.kind;
    let already = store
        .list_entities()
        .map_err(|e| e.to_string())?
        .iter()
        .any(|row| row.kind == ek && row.slug == spec.slug);
    if already {
        return Err(format!(
            "entity `{}` ({}) is already installed",
            spec.slug,
            ek.as_str()
        ));
    }
    let now = vikram_runtime::types::now_ms();
    // Same defaults `entities new` applies: an empty role becomes the kind, an empty
    // description is derived from name and title.
    let row = vikram_store::EntityRow {
        id: vikram_contracts::EntityId::generate(),
        owner_user: None,
        kind: ek,
        name: spec.name.clone(),
        slug: spec.slug.clone(),
        title: spec.title.clone(),
        role: if spec.role.is_empty() {
            ek.as_str().to_owned()
        } else {
            spec.role.clone()
        },
        specialization: spec.specialization.clone(),
        description: if spec.description.is_empty() {
            if spec.title.is_empty() {
                format!("{} ({})", spec.name, ek.as_str())
            } else {
                format!("{} — {}", spec.name, spec.title)
            }
        } else {
            spec.description.clone()
        },
        icon: None,
        model: None,
        profile_id: None,
        status: "active".to_owned(),
        created_ms: now,
        updated_ms: now,
    };
    // Files first, then the row — same ordering `entities new` uses: a row without its
    // context files is a worse failure than files without a row.
    let entity_dir = vikram_runtime::config::vikram_home()
        .join(ek.folder())
        .join(&spec.slug);
    std::fs::create_dir_all(&entity_dir)
        .map_err(|e| format!("cannot create {}: {e}", entity_dir.display()))?;
    for file in [
        ContextFile::Soul,
        ContextFile::Instructions,
        ContextFile::Memory,
        ContextFile::Tools,
    ] {
        std::fs::copy(dir.join(file.filename()), entity_dir.join(file.filename()))
            .map_err(|e| format!("cannot install {}: {e}", file.filename()))?;
    }
    store.save_entity(&row).map_err(|e| e.to_string())?;
    println!(
        "installed entity {} ({}) at {}",
        row.id,
        ek.as_str(),
        entity_dir.display()
    );
    Ok(())
}

fn entity_set_status(store: &Store, id: &str, enabled: bool) -> Result<(), String> {
    let id = vikram_contracts::EntityId::new(id);
    let mut row = store
        .get_entity(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("entity {id} not found"))?;
    row.status = if enabled {
        "active".to_owned()
    } else {
        "inactive".to_owned()
    };
    row.updated_ms = vikram_runtime::types::now_ms();
    store.save_entity(&row).map_err(|e| e.to_string())?;
    println!(
        "{} {id} (status: {})",
        if enabled { "enabled" } else { "disabled" },
        row.status
    );
    Ok(())
}

/// `vikram hive run` on the hosting runtime: start the run there and follow it on the hub's
/// event stream until it settles, then print the rows it added — the same transcript lines a
/// direct run prints, read back from the run's record once the stream says it landed. The
/// stream's notices carry no transcript text (they reach every tier that can open the
/// stream), so they are the progress signal and `hive_run_get` is the output; the periodic
/// re-read also covers a lagged or closed stream, which must not leave a finished run
/// looking endless. Blocking throughout — the caller runs this off the async runtime.
fn hive_run_via_hub(
    client: &vikram_link::local::Client,
    hive: &vikram_contracts::HiveId,
    message: &str,
    parallel: bool,
) -> Result<(), String> {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};
    use vikram_link::local::{HiveRunNotice, hive_run_notice};
    use vikram_link::wire::EventKind;

    // Subscribe before starting the run, so its notices cannot land before we are listening.
    let events = client.events()?;
    let started = client.hive_run(hive, message, parallel)?;
    eprintln!(
        "[vikram] hive run {} started for hive {}",
        started.run, hive
    );
    let mut stream_dead = false;
    let mut last_poll: Option<Instant> = None;
    // Rows already printed: hive_run appends to the store transcript as it goes, so each
    // status read carries the rows so far and the unprinted tail prints as it lands —
    // a long run shows progress instead of one long silence (the direct path prints
    // only at the end; attached can do better because the rows are readable mid-run).
    let mut printed = 0usize;
    loop {
        let mut check_now = stream_dead;
        match events.recv_timeout(Duration::from_millis(250)) {
            Ok(wire) => match &wire.event {
                EventKind::Notice { text, .. } => match hive_run_notice(text, &started.run) {
                    Some(HiveRunNotice::Finished) => check_now = true,
                    Some(HiveRunNotice::Failed) => {
                        return Err(client
                            .hive_run_get(&started.run)
                            .ok()
                            .and_then(|status| status.error)
                            .unwrap_or_else(|| "hive run failed on the hub".to_owned()));
                    }
                    Some(HiveRunNotice::Started) | None => {}
                },
                EventKind::Lagged { .. } => check_now = true,
                _ => {}
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => stream_dead = true,
        }
        let due = last_poll.is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if check_now || due {
            last_poll = Some(Instant::now());
            match client.hive_run_get(&started.run) {
                Ok(status) if status.status == "finished" => {
                    for m in &status.messages[printed.min(status.messages.len())..] {
                        println!("[{}] {}: {}", m.ts_ms, m.sender, m.content);
                    }
                    return Ok(());
                }
                Ok(status) if status.status == "running" => {
                    for m in &status.messages[printed.min(status.messages.len())..] {
                        println!("[{}] {}: {}", m.ts_ms, m.sender, m.content);
                    }
                    printed = status.messages.len();
                }
                Ok(status) if status.status == "failed" => {
                    return Err(status
                        .error
                        .unwrap_or_else(|| "hive run failed on the hub".to_owned()));
                }
                Ok(_) => {}
                Err(err) if stream_dead => {
                    return Err(format!(
                        "the hub event stream ended and the hive run's outcome cannot be read: {err}"
                    ));
                }
                Err(_) => {}
            }
        }
    }
}

async fn hive(action: HiveAction) -> Result<(), String> {
    let store = open_store()?;
    match action {
        HiveAction::List => {
            let rows = store.list_hives().map_err(|e| e.to_string())?;
            if rows.is_empty() {
                println!("no hive sessions");
            }
            for row in rows {
                println!(
                    "{:<24} {:<24} {}  [{}]",
                    row.id, row.name, row.objective, row.state
                );
            }
        }
        HiveAction::New {
            name,
            objective,
            policy,
        } => {
            let now = vikram_runtime::types::now_ms();
            // Default owner: first user, or create an anonymous one. A failed create must fail
            // the command — a hive owned by a UserId that was never written is a ghost owner no
            // query can resolve.
            let owner = match store
                .list_users()
                .map_err(|e| e.to_string())?
                .into_iter()
                .next()
            {
                Some(u) => u.id,
                None => store
                    .create_user("default", now)
                    .map(|u| u.id)
                    .map_err(|e| format!("could not create default user: {e}"))?,
            };
            let row = vikram_store::HiveRow {
                id: vikram_contracts::HiveId::generate(),
                owner_user: owner,
                profile_id: None,
                name,
                objective,
                session_id: None,
                state: "active".to_owned(),
                policy,
                created_ms: now,
                updated_ms: now,
            };
            let saved = store.create_hive(&row).map_err(|e| e.to_string())?;
            println!("{}", saved.id);
        }
        HiveAction::Show { id } => {
            let hid = vikram_contracts::HiveId::new(id);
            let hive = store
                .get_hive(&hid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "hive not found".to_owned())?;
            println!("Hive: {} ({})", hive.name, hive.id);
            println!("Objective: {}", hive.objective);
            println!("State: {}", hive.state);
            println!("Participants:");
            for p in store
                .list_hive_participants(&hid)
                .map_err(|e| e.to_string())?
            {
                println!("  - {} ({})", p.entity, p.kind);
            }
            println!("Messages:");
            for m in store.list_hive_messages(&hid).map_err(|e| e.to_string())? {
                println!("  [{}] {}: {}", m.ts_ms, m.sender, m.content);
            }
        }
        HiveAction::AddParticipant { hive, entity } => {
            let hid = vikram_contracts::HiveId::new(hive);
            let eid = vikram_contracts::EntityId::new(entity);
            if store.get_hive(&hid).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("hive {hid} not found"));
            }
            let ent = store
                .get_entity(&eid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "entity not found".to_owned())?;
            let now = vikram_runtime::types::now_ms();
            let p = vikram_store::HiveParticipantRow {
                hive: hid,
                entity: eid,
                kind: ent.kind,
                role: "member".to_owned(),
                joined_ms: now,
            };
            store.add_hive_participant(&p).map_err(|e| e.to_string())?;
            println!("added");
        }
        HiveAction::RemoveParticipant { hive, entity } => {
            let hid = vikram_contracts::HiveId::new(hive);
            let eid = vikram_contracts::EntityId::new(entity);
            if store.get_hive(&hid).map_err(|e| e.to_string())?.is_none() {
                return Err("hive not found".to_owned());
            }
            let participant = store
                .list_hive_participants(&hid)
                .map_err(|e| e.to_string())?
                .into_iter()
                .any(|p| p.entity == eid);
            if !participant {
                return Err(format!("entity {eid} is not a participant of hive {hid}"));
            }
            store
                .remove_hive_participant(&hid, &eid)
                .map_err(|e| e.to_string())?;
            println!("removed");
        }
        HiveAction::Send {
            hive,
            sender,
            content,
        } => {
            let hid = vikram_contracts::HiveId::new(hive);
            // Route through the manager so `check_sender` applies: only a registered
            // participant (or `vikram`) may speak in a hive, same as `hive_run` enforces.
            let manager = vikram_runtime::HiveManager::new(std::sync::Arc::new(store.clone()));
            let now = vikram_runtime::types::now_ms();
            manager
                .append_message(&hid, &sender, "user", &content, None, now)
                .map_err(|e| e.to_string())?;
            println!("sent");
        }
        HiveAction::Run {
            hive,
            message,
            parallel,
        } => {
            let hid = vikram_contracts::HiveId::new(hive);
            // A live hub owns this machine's runtime: run there instead of booting a second
            // one here, whose provider would drift from the host's. With no hub live (or
            // `VIKRAM_HUB=0`) this stays the direct boot it always was.
            if let Some(client) = crate::hub::attach() {
                tokio::task::spawn_blocking(move || {
                    hive_run_via_hub(&client, &hid, &message, parallel)
                })
                .await
                .map_err(|e| e.to_string())??;
            } else {
                // Run requires a live runtime/provider; use the runtime handle.
                let rt = vikram_runtime::Runtime::start(
                    vikram_runtime::Config::load().map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
                let handle = rt.handle();
                let transcript = handle
                    .hive_run(&hid, &message, parallel)
                    .await
                    .map_err(|e| e.to_string())?;
                for m in transcript {
                    println!("[{}] {}: {}", m.ts_ms, m.sender, m.content);
                }
            }
        }
        HiveAction::Rm { id } => {
            let hid = vikram_contracts::HiveId::new(id);
            if store.get_hive(&hid).map_err(|e| e.to_string())?.is_none() {
                return Err("hive not found".to_owned());
            }
            store.delete_hive(&hid).map_err(|e| e.to_string())?;
            println!("removed {hid}");
        }
    }
    Ok(())
}

fn tickets(action: TicketsAction) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let store = std::sync::Arc::new(open_store()?);
        // Mutations go through TicketManager so participant authz and the event journal
        // apply to the CLI exactly as they do in-process; reads stay on the store.
        let mgr = vikram_runtime::TicketManager::new(std::sync::Arc::clone(&store));
        let now = vikram_runtime::types::now_ms();
        match action {
            TicketsAction::List { kind, status } => {
                let mut rows = store.list_tickets().map_err(|e| e.to_string())?;
                if let Some(k) = kind {
                    rows.retain(|t| t.kind == k);
                }
                if let Some(s) = status {
                    rows.retain(|t| t.status == s);
                }
                if rows.is_empty() {
                    println!("no tickets");
                }
                for t in rows {
                    println!("{:<24} {:<10} {:<12} {}", t.id, t.kind, t.status, t.title);
                }
            }
            TicketsAction::Show { id } => {
                let tid = vikram_contracts::TicketId::new(id);
                let t = store
                    .get_ticket(&tid)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("ticket {tid} not found"))?;
                println!("id:          {}", t.id);
                println!("kind:        {}", t.kind);
                println!("status:      {}", t.status);
                println!("owner:       {}", t.owner_key);
                println!("title:       {}", t.title);
                println!("request:     {}", t.request);
                if let Some(r) = &t.result {
                    println!("result:      {}", r);
                }
                if let Some(e) = &t.failure_reason {
                    println!("failure:     {}", e);
                }
                println!("participants:");
                for p in store
                    .list_ticket_participants(&tid)
                    .map_err(|e| e.to_string())?
                {
                    println!(
                        "  - {} ({}) read={} write={} admin={}",
                        p.participant_key, p.participant_kind, p.can_read, p.can_write, p.can_admin
                    );
                }
                println!("messages:");
                for m in store
                    .list_ticket_messages(&tid)
                    .map_err(|e| e.to_string())?
                {
                    println!(
                        "  [{}] {} ({}): {}",
                        m.ts_ms, m.author_key, m.visibility, m.content
                    );
                }
                println!("assignments:");
                for a in store.list_assignments(&tid).map_err(|e| e.to_string())? {
                    println!(
                        "  - {} [{}] {} -> {}",
                        a.id, a.status, a.title, a.assignee_key
                    );
                }
            }
            TicketsAction::New {
                kind,
                title,
                request,
                owner,
            } => {
                let saved = mgr.create(
                    &owner, "user", &kind, &title, &request, "", None, None, None, None, now,
                )?;
                mgr.add_participant(&vikram_store::TicketParticipantRow {
                    ticket: saved.id.clone(),
                    participant_key: owner,
                    participant_kind: "user".into(),
                    entity_id: None,
                    user_id: None,
                    role: "owner".into(),
                    can_read: true,
                    can_write: true,
                    can_admin: true,
                    joined_ms: now,
                })?;
                println!("{}", saved.id);
            }
            TicketsAction::AddParticipant {
                ticket,
                participant,
                kind,
            } => {
                let tid = vikram_contracts::TicketId::new(ticket);
                mgr.add_participant(&vikram_store::TicketParticipantRow {
                    ticket: tid,
                    participant_key: participant,
                    participant_kind: kind,
                    entity_id: None,
                    user_id: None,
                    role: "member".into(),
                    can_read: true,
                    can_write: true,
                    can_admin: false,
                    joined_ms: now,
                })?;
                println!("added");
            }
            TicketsAction::Send {
                ticket,
                author,
                kind,
                content,
                visibility,
            } => {
                let tid = vikram_contracts::TicketId::new(ticket);
                mgr.post_message(&tid, &author, &kind, &content, &visibility, None, now)?;
                println!("sent");
            }
            TicketsAction::Assign {
                ticket,
                assignee,
                kind,
                title,
            } => {
                let tid = vikram_contracts::TicketId::new(ticket);
                let saved = mgr
                    .create_assignment(&tid, &assignee, &kind, None, &title, "", None, None, now)?;
                println!("{}", saved.id);
            }
            TicketsAction::Complete { assignment, result } => {
                let aid = vikram_contracts::AssignmentId::new(assignment);
                let row = mgr
                    .get_assignment(&aid)?
                    .ok_or_else(|| format!("assignment {aid} not found"))?;
                mgr.complete_assignment(&aid, &result, &row.assignee_key, now)?;
                println!("completed");
            }
            TicketsAction::Close { id } => {
                let tid = vikram_contracts::TicketId::new(id);
                let owner = mgr
                    .get(&tid)?
                    .ok_or_else(|| format!("ticket {tid} not found"))?
                    .owner_key;
                mgr.close(&tid, &owner, now)?;
                println!("closed");
            }
            TicketsAction::Reopen { id } => {
                let tid = vikram_contracts::TicketId::new(id);
                let owner = mgr
                    .get(&tid)?
                    .ok_or_else(|| format!("ticket {tid} not found"))?
                    .owner_key;
                mgr.reopen(&tid, &owner, now)?;
                println!("reopened");
            }
            TicketsAction::Rm { id } => {
                let tid = vikram_contracts::TicketId::new(id);
                if mgr.get(&tid)?.is_none() {
                    return Err(format!("ticket {tid} not found"));
                }
                mgr.delete(&tid)?;
                println!("removed");
            }
        }
        Ok(())
    })();
    exit(result)
}

fn sync_evolution_proposal_status(
    home: &std::path::Path,
    evolution_id: &str,
    status: vikram_evolution::ProposalStatus,
) -> Result<(), String> {
    let db = home.join("evolution.db");
    if !db.exists() {
        return Ok(());
    }
    let store = vikram_evolution::EvolutionStore::open(&db).map_err(|e| e.to_string())?;
    if let Some(mut prop) = store
        .get_proposal(evolution_id)
        .map_err(|e| e.to_string())?
    {
        prop.status = status;
        store.save_proposal(&prop).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn find_evolution_proposal(
    home: &std::path::Path,
    id: &str,
) -> Result<Option<vikram_evolution::LearningProposal>, String> {
    let db = home.join("evolution.db");
    if !db.exists() {
        return Ok(None);
    }
    let store = vikram_evolution::EvolutionStore::open(&db).map_err(|e| e.to_string())?;
    store.get_proposal(id).map_err(|e| e.to_string())
}

fn learning(action: LearningAction) -> std::process::ExitCode {
    let home = vikram_runtime::config::vikram_home();
    let result = learning_at(action, &home).map(|lines| {
        for line in lines {
            println!("{line}");
        }
    });
    exit(result)
}

fn learning_at(action: LearningAction, home: &std::path::Path) -> Result<Vec<String>, String> {
    let path = home.join("learning.json");
    let mgr = vikram_runtime::LearningManager::open(Some(path));
    let mut out = Vec::new();
    match action {
        LearningAction::Status => {
            out.push(format!("memory policy: {}", mgr.policy_memory().as_str()));
            out.push(format!("skill policy: {}", mgr.policy_skill().as_str()));
            out.push(format!(
                "pending proposals: {}",
                mgr.pending_proposals().len()
            ));
            out.push(format!("audit entries: {}", mgr.audit_log().len()));
        }
        LearningAction::Pending => {
            let props = mgr.pending_proposals();
            if props.is_empty() {
                out.push("no pending proposals".to_owned());
            }
            for p in props {
                out.push(format!("{}  {}  {}  {}", p.id, p.kind, p.target, p.action));
                if let Some(evo_id) = p.evolution_id() {
                    out.push(format!("  store_id: {evo_id}"));
                }
                out.push(format!("  reason: {}", p.reason));
                out.push(format!("  content: {}", p.content));
            }
        }
        LearningAction::Show { id } => {
            if let Some(p) = mgr.find_proposal(&id) {
                out.push(serde_json::to_string_pretty(&p).unwrap_or_default());
            } else if let Some(ep) = find_evolution_proposal(home, &id)? {
                out.push(serde_json::to_string_pretty(&ep).unwrap_or_default());
            } else {
                return Err(format!("proposal `{id}` not found"));
            }
        }
        LearningAction::Approve { id } => {
            let (p, from_surface, evolution_id) = if let Some(p) = mgr.find_proposal(&id) {
                if p.status != "pending" {
                    return Err(format!(
                        "proposal `{id}` is {} — only pending proposals can be approved",
                        p.status
                    ));
                }
                let evo_id = p.evolution_id().map(str::to_owned);
                (p, true, evo_id)
            } else if let Some(ep) = find_evolution_proposal(home, &id)? {
                if ep.status != vikram_evolution::ProposalStatus::Pending {
                    return Err(format!(
                        "proposal `{id}` is {} — only pending proposals can be approved",
                        ep.status.as_str()
                    ));
                }
                let session = vikram_contracts::SessionId::new("cli");
                let mapped = vikram_runtime::learning::proposal_from_evolution(&ep, &session)
                    .ok_or_else(|| {
                        format!(
                            "proposal `{id}` (kind `{}`) cannot be applied via `vikram learning approve`",
                            ep.kind.as_str()
                        )
                    })?;
                (mapped, false, Some(ep.id))
            } else {
                return Err(format!("proposal `{id}` not found"));
            };

            if p.kind == "memory" {
                let db_path = home.join("vikram.db");
                let mem = vikram_runtime::MemoryStore::open(db_path).map_err(|e| e.to_string())?;
                // Where the runtime would have written it: the session's shared
                // `user:`/`project:` shelves when it was bound to them, else the session
                // scope. An approval must not land somewhere a later session cannot read.
                let (user, project) = mem
                    .session_scopes(p.session.as_str())
                    .map_err(|e| e.to_string())?;
                let scope = match p.target.as_str() {
                    "user" => user,
                    "project" => project,
                    _ => None,
                }
                .unwrap_or_else(|| vikram_runtime::learning::scope_of(&p.target, &p.session));
                mem.save(&p.key, &p.content, &scope)
                    .map_err(|e| e.to_string())?;
            } else if p.kind == "skill" {
                // Same gate the auto-apply path runs: `skill_proposal_gate` in
                // config.json, on by default and on when the config cannot be read.
                let gate = vikram_runtime::Config::load()
                    .map(|config| config.skill_proposal_gate)
                    .unwrap_or(true);
                if let Err(err) = vikram_runtime::learning::apply_skill_proposal_gated(&p, gate) {
                    if from_surface {
                        // A refused skill must not stay "pending" looking approvable:
                        // the same proposal would fail the same gate on every retry.
                        mgr.set_proposal_status(&p.id, "failed");
                        mgr.audit(vikram_runtime::LearningAuditEntry {
                            ts_ms: vikram_runtime::types::now_ms(),
                            session: p.session.clone(),
                            kind: p.kind.clone(),
                            action: p.action.clone(),
                            target: p.target.clone(),
                            outcome: "failed".to_owned(),
                            detail: format!("skill proposal refused: {err}"),
                        });
                        mgr.save();
                    }
                    if let Some(evo_id) = evolution_id.as_deref() {
                        sync_evolution_proposal_status(
                            home,
                            evo_id,
                            vikram_evolution::ProposalStatus::Rejected,
                        )?;
                    }
                    return Err(format!("proposal `{id}` failed: {err}"));
                }
            }
            if from_surface {
                mgr.set_proposal_status(&p.id, "applied");
                mgr.audit(vikram_runtime::LearningAuditEntry {
                    ts_ms: vikram_runtime::types::now_ms(),
                    session: p.session.clone(),
                    kind: p.kind.clone(),
                    action: p.action.clone(),
                    target: p.target.clone(),
                    outcome: "applied".to_owned(),
                    detail: "approved via cli".to_owned(),
                });
                mgr.save();
            }
            if let Some(evo_id) = evolution_id.as_deref() {
                sync_evolution_proposal_status(
                    home,
                    evo_id,
                    vikram_evolution::ProposalStatus::Applied,
                )?;
            }
            out.push(format!("approved and applied {id}"));
        }
        LearningAction::Reject { id } => {
            // `set_proposal_status` silently no-ops on an unknown id; saying "rejected" for a
            // proposal that never existed is a lie the audit log would repeat.
            if let Some(p) = mgr.find_proposal(&id) {
                if p.status != "pending" {
                    return Err(format!(
                        "proposal `{id}` is {} — only pending proposals can be rejected",
                        p.status
                    ));
                }
                mgr.set_proposal_status(&p.id, "rejected");
                mgr.save();
                if let Some(evo_id) = p.evolution_id() {
                    sync_evolution_proposal_status(
                        home,
                        evo_id,
                        vikram_evolution::ProposalStatus::Rejected,
                    )?;
                }
                out.push(format!("rejected {id}"));
            } else if let Some(mut ep) = find_evolution_proposal(home, &id)? {
                if ep.status != vikram_evolution::ProposalStatus::Pending {
                    return Err(format!(
                        "proposal `{id}` is {} — only pending proposals can be rejected",
                        ep.status.as_str()
                    ));
                }
                ep.status = vikram_evolution::ProposalStatus::Rejected;
                let store = vikram_evolution::EvolutionStore::open(home.join("evolution.db"))
                    .map_err(|e| e.to_string())?;
                store.save_proposal(&ep).map_err(|e| e.to_string())?;
                out.push(format!("rejected {id}"));
            } else {
                return Err(format!("proposal `{id}` not found"));
            }
        }
        LearningAction::Undo { id } => {
            let mem = vikram_runtime::MemoryStore::open(home.join("vikram.db"))
                .map_err(|e| e.to_string())?;
            out.push(vikram_runtime::learning::undo_applied(&mgr, &mem, &id)?);
        }
        LearningAction::History => {
            let entries = mgr.audit_log();
            if entries.is_empty() {
                out.push("no learning events yet".to_owned());
            }
            for e in entries {
                out.push(format!(
                    "{}  {}  {}  {}  {}",
                    e.ts_ms, e.kind, e.action, e.target, e.outcome
                ));
            }
        }
        LearningAction::SetPolicy { kind, policy } => {
            let pol = vikram_runtime::LearningPolicy::parse(&policy);
            match kind.as_str() {
                "memory" => mgr.set_policy_memory(pol),
                "skill" => mgr.set_policy_skill(pol),
                _ => return Err(format!("unknown kind {kind}")),
            }
            mgr.save();
            out.push(format!("set {kind} policy to {}", pol.as_str()));
        }
        LearningAction::Forget { id, dry_run } => {
            out.extend(evolution::forget(&id, dry_run)?);
        }
    }
    Ok(out)
}

async fn mcp(action: McpAction) -> Result<(), String> {
    match action {
        McpAction::List => {}
        McpAction::Status => return mcp_status(),
        McpAction::Serve => {
            return mcp_serve().await;
        }
        McpAction::Add {
            name,
            command,
            args,
            env,
        } => return mcp_add(&name, &command, &args, &env),
        McpAction::Rename { name, new_name } => return mcp_rename(&name, &new_name),
        McpAction::Remove { name } => return mcp_remove(&name),
        McpAction::Enable { name } => return mcp_set_enabled(&name, true),
        McpAction::Disable { name } => return mcp_set_enabled(&name, false),
    }
    let config = vikram_runtime::config::McpConfig::load();
    if config.servers.is_empty() {
        println!(
            "no MCP servers configured\nconfig: {}",
            vikram_runtime::config::mcp_config_path().display()
        );
        return Ok(());
    }
    println!("{:<20} {:<9} COMMAND", "NAME", "STATE");
    for server in config.servers {
        let args = if server.args.is_empty() {
            String::new()
        } else {
            format!(" {}", server.args.join(" "))
        };
        println!(
            "{:<20} {:<9} {}{}",
            server.name,
            if server.enabled {
                "enabled"
            } else {
                "disabled"
            },
            server.command,
            args
        );
    }
    Ok(())
}

/// Read-modify-write on mcp.json. `load_result` (not `load`) so a corrupt file is an error the
/// operator sees instead of silently overwritten with defaults plus their new entry.
fn mcp_edit(
    edit: impl FnOnce(&mut vikram_runtime::config::McpConfig) -> Result<String, String>,
) -> Result<(), String> {
    let mut config = vikram_runtime::config::McpConfig::load_result().map_err(|err| {
        format!(
            "could not read {}: {err}",
            vikram_runtime::config::mcp_config_path().display()
        )
    })?;
    let message = edit(&mut config)?;
    config.save().map_err(|err| {
        format!(
            "could not write {}: {err}",
            vikram_runtime::config::mcp_config_path().display()
        )
    })?;
    println!(
        "{message} ({})",
        vikram_runtime::config::mcp_config_path().display()
    );
    Ok(())
}

fn mcp_add(name: &str, command: &str, args: &[String], env: &[String]) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("server name must not be empty".to_owned());
    }
    if command.trim().is_empty() {
        return Err("command must not be empty".to_owned());
    }
    let mut env_map = std::collections::BTreeMap::new();
    for pair in env {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("--env expects KEY=VALUE, got `{pair}`"));
        };
        if key.trim().is_empty() {
            return Err(format!("--env has an empty key in `{pair}`"));
        }
        env_map.insert(key.to_owned(), value.to_owned());
    }
    mcp_edit(|config| {
        if config.servers.iter().any(|server| server.name == name) {
            return Err(format!("an MCP server named `{name}` already exists"));
        }
        config
            .servers
            .push(vikram_runtime::config::McpServerConfig {
                name: name.to_owned(),
                command: command.to_owned(),
                args: args.to_vec(),
                env: env_map,
                enabled: true,
                // Unset keeps the client's 120 s default; `mcp add` has no flag for this yet.
                timeout_secs: None,
            });
        Ok(format!("added MCP server `{name}`"))
    })
}

fn mcp_rename(name: &str, new_name: &str) -> Result<(), String> {
    if new_name.trim().is_empty() {
        return Err("new name must not be empty".to_owned());
    }
    mcp_edit(|config| {
        if config.servers.iter().any(|server| server.name == new_name) {
            return Err(format!("an MCP server named `{new_name}` already exists"));
        }
        let server = config
            .servers
            .iter_mut()
            .find(|server| server.name == name)
            .ok_or_else(|| format!("no MCP server named `{name}` (see `vikram mcp list`)"))?;
        server.name = new_name.to_owned();
        Ok(format!("renamed MCP server `{name}` to `{new_name}`"))
    })
}

fn mcp_remove(name: &str) -> Result<(), String> {
    mcp_edit(|config| {
        let before = config.servers.len();
        config.servers.retain(|server| server.name != name);
        if config.servers.len() == before {
            return Err(format!(
                "no MCP server named `{name}` (see `vikram mcp list`)"
            ));
        }
        Ok(format!("removed MCP server `{name}`"))
    })
}

fn mcp_set_enabled(name: &str, enabled: bool) -> Result<(), String> {
    mcp_edit(|config| {
        let server = config
            .servers
            .iter_mut()
            .find(|server| server.name == name)
            .ok_or_else(|| format!("no MCP server named `{name}` (see `vikram mcp list`)"))?;
        if server.enabled == enabled {
            return Ok(format!(
                "MCP server `{name}` is already {}",
                if enabled { "enabled" } else { "disabled" }
            ));
        }
        server.enabled = enabled;
        Ok(format!(
            "{} MCP server `{name}`",
            if enabled { "enabled" } else { "disabled" }
        ))
    })
}

struct ServeExecutor {
    registry: Arc<vikram_runtime::tools::ToolRegistry>,
    workspace_root: PathBuf,
    sandbox: vikram_runtime::config::SandboxSettings,
    policy: vikram_policy::Policy,
}

/// The same evaluator a runtime turn consults: [`vikram_runtime::runtime::builtin_policy`] builds
/// it from this config and workspace, so `mcp serve` shares the runtime's table instead of
/// keeping a second copy that drifts. `mcp serve` has no session and no one to ask, so
/// [`PermissionMode::Bypass`] resolves the posture below — `approved_tools` is the operator's grant
/// for this surface, while `Deny` rules and the mandatory floor still apply.
fn serve_policy(config: &Config, workspace_root: &std::path::Path) -> vikram_policy::Policy {
    let mut rules = vikram_runtime::rules::RuleBook::open();
    rules.set_workspace_root(Some(workspace_root.to_path_buf()));
    vikram_runtime::runtime::builtin_policy(
        config,
        workspace_root,
        vikram_contracts::PermissionMode::Bypass,
        rules.snapshot(),
    )
}

impl vikram_mcp::server::ToolExecutor for ServeExecutor {
    fn execute(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let tool = self
            .registry
            .get(name)
            .ok_or_else(|| format!("tool not found: {name}"))?;
        // `run` does not re-check permission, so the request the tool describes has to be judged
        // here: a saved deny, a config override or a mandatory-floor veto refuses the call instead
        // of being computed and thrown away.
        let request = tool.permission(&arguments).map_err(|e| e.to_string())?;
        let decision = vikram_contracts::PermissionMode::Bypass.resolve(
            self.policy.evaluate_at_depth(&request, 0),
            &request,
            vikram_contracts::Posture::default(),
        );
        if !decision.is_allowed() {
            let reason = match decision {
                vikram_contracts::Decision::Deny { reason }
                | vikram_contracts::Decision::RequireApproval { reason, .. } => reason,
                vikram_contracts::Decision::Allow => unreachable!("checked above"),
            };
            return Err(format!("permission denied: {reason}"));
        }
        let ctx =
            vikram_runtime::tools::ToolContext::new(self.workspace_root.clone(), &self.sandbox);
        let output = tool.run(&arguments, &ctx).map_err(|e| e.to_string())?;
        let mut result = serde_json::json!({ "text": output.content });
        if !output.ok {
            result["isError"] = serde_json::json!(true);
        }
        Ok(result)
    }
}

async fn mcp_serve() -> Result<(), String> {
    let serve_config = vikram_runtime::config::McpConfig::load();
    if serve_config.approved_tools.is_empty() {
        return Err(format!(
            "no approved tools configured; refusing to expose anything.\nadd `approved_tools` to {}",
            vikram_runtime::config::mcp_config_path().display()
        ));
    }

    let server_cfg = vikram_mcp::ServerConfig {
        approved_tools: serve_config.approved_tools.clone(),
        auth_required: serve_config.auth_required,
        auth_token: serve_config.auth_token.clone(),
        ..vikram_mcp::ServerConfig::default()
    };
    // Fail fast on auth misconfiguration instead of starting a server that
    // rejects every request.
    server_cfg.validate().map_err(|err| err.to_string())?;

    // A corrupt config must not silently downgrade the served tools to default workspace,
    // sandbox, and policy — fail like the sibling subcommands do.
    let app_config = Config::load().map_err(|err| format!("cannot load config: {err}"))?;
    let workspace_root = app_config
        .workspace_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let workspace_root = std::fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
    let sandbox_settings = app_config.security.sandbox.clone();
    let policy = serve_policy(&app_config, &workspace_root);

    let registry = Arc::new(vikram_runtime::tools::ToolRegistry::with_builtins());
    for name in &serve_config.approved_tools {
        if registry.get(name).is_none() {
            return Err(format!("approved tool `{name}` is not a known tool"));
        }
    }

    let mut server = vikram_mcp::McpServer::try_new(server_cfg)
        .map_err(|err| format!("invalid MCP server configuration: {err}"))?;
    for name in &serve_config.approved_tools {
        let spec = registry
            .get(name)
            .map(|t| t.spec())
            .expect("approved tools verified above");
        server.register_tool(vikram_mcp::server::ExposedTool {
            name: spec.name,
            description: spec.description,
            input_schema: spec.schema,
        });
    }

    server.set_tool_executor(Arc::new(ServeExecutor {
        registry,
        workspace_root,
        sandbox: sandbox_settings,
        policy,
    }));

    eprintln!(
        "vikram: mcp serve running on stdio with approved tools: {}",
        serve_config.approved_tools.join(", ")
    );
    // Registered for `vikram mcp status`: the file is removed when stdio closes, and a stale one
    // is reported as stale rather than counted as a live server.
    let _pidfile = ServePidfile::register()?;
    server.run_stdio().await
}

/// `mcp status` reports what is actually true: which serve processes are alive right now, which
/// client servers are configured, and whether `mcp serve` could start with this configuration.
fn mcp_status() -> Result<(), String> {
    let config = vikram_runtime::config::McpConfig::load();
    // `McpConfig::load` treats an unreadable or unparseable file as "empty"; say so here instead
    // of letting a corrupt mcp.json look like a clean machine.
    let mcp_path = vikram_runtime::config::mcp_config_path();
    let config_problem = if mcp_path.exists() {
        std::fs::read_to_string(&mcp_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<vikram_runtime::config::McpConfig>(&raw).err())
            .map(|err| format!("{}: {err}", mcp_path.display()))
    } else {
        None
    };

    let mut pids = registered_serve_pids();
    for pid in proc_serve_pids() {
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    if pids.is_empty() {
        println!("MCP server: not running (MCP clients spawn it with `vikram mcp serve`)");
    } else {
        for pid in &pids {
            println!("MCP server: running (pid {pid})");
        }
    }

    let enabled = config
        .servers
        .iter()
        .filter(|server| server.enabled)
        .count();
    if config.servers.is_empty() {
        println!("client servers: none configured");
    } else {
        println!(
            "client servers: {} ({} enabled)",
            config.servers.len(),
            enabled
        );
        for server in &config.servers {
            println!(
                "  {}  {}  {}",
                server.name,
                if server.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                server.command
            );
        }
    }

    // The same gates `mcp serve` enforces before it binds stdio, so a problem here is a problem
    // the operator would hit on the next client connect.
    let mut problems: Vec<String> = Vec::new();
    if let Some(problem) = config_problem {
        problems.push(format!("mcp config unreadable: {problem}"));
    }
    if config.approved_tools.is_empty() {
        problems.push("no `approved_tools` configured; serve would expose nothing".to_owned());
    }
    let registry = vikram_runtime::tools::ToolRegistry::with_builtins();
    for name in &config.approved_tools {
        if registry.get(name).is_none() {
            problems.push(format!("approved tool `{name}` is not a known tool"));
        }
    }
    let server_cfg = vikram_mcp::ServerConfig {
        approved_tools: config.approved_tools.clone(),
        auth_required: config.auth_required,
        auth_token: config.auth_token.clone(),
        ..vikram_mcp::ServerConfig::default()
    };
    if let Err(err) = server_cfg.validate() {
        problems.push(format!("server config invalid: {err}"));
    }

    if problems.is_empty() {
        println!(
            "serve: ready ({} approved tool(s))",
            config.approved_tools.len()
        );
        Ok(())
    } else {
        for problem in &problems {
            println!("serve: {problem}");
        }
        Err("`vikram mcp serve` cannot start with this configuration".to_owned())
    }
}

/// Where `mcp serve` processes register themselves: one file per pid under the runtime home.
fn mcp_serve_dir() -> PathBuf {
    vikram_home().join("mcp").join("serve")
}

/// A live `mcp serve` writes `<pid>.json` here on start and removes it on exit. A file whose pid
/// is gone is a crash leftover: reported as stale and cleaned up, never counted as running.
struct ServePidfile {
    path: PathBuf,
}

impl ServePidfile {
    fn register() -> Result<Self, String> {
        let dir = mcp_serve_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("could not create {}: {err}", dir.display()))?;
        let pid = std::process::id();
        let path = dir.join(format!("{pid}.json"));
        let body = serde_json::json!({
            "pid": pid,
            "started_ms": vikram_runtime::types::now_ms(),
            "exe": std::env::current_exe().ok(),
        });
        std::fs::write(&path, body.to_string())
            .map_err(|err| format!("could not write {}: {err}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for ServePidfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Pids of `mcp serve` processes that are still alive, from the pidfile registry.
fn registered_serve_pids() -> Vec<u32> {
    let dir = mcp_serve_dir();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let Ok(pid) = stem.parse::<u32>() else {
            continue;
        };
        if pid_alive(pid) {
            pids.push(pid);
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    pids
}

/// On Linux and Android (Termux exposes /proc too), find `vikram mcp serve` processes directly so
/// a server started before pidfiles existed is still reported. Other platforms rely on the
/// pidfile registry alone.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_serve_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline_is_serve(&cmdline) {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn proc_serve_pids() -> Vec<u32> {
    Vec::new()
}

/// `/proc/<pid>/cmdline` is NUL-separated argv. A serve is `vikram mcp serve` — the binary's own
/// name may be a path, so the check is on the argument tail, not argv[0].
#[cfg(any(target_os = "linux", target_os = "android"))]
fn cmdline_is_serve(cmdline: &[u8]) -> bool {
    let args: Vec<&[u8]> = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .collect();
    args.windows(2)
        .any(|pair| pair[0] == b"mcp".as_slice() && pair[1] == b"serve".as_slice())
        && args
            .first()
            .is_some_and(|arg| arg.ends_with(b"vikram") || arg.ends_with(b"vikram.exe"))
}

/// Whether a process exists. `kill(pid, 0)` is the portable unix check; EPERM still means it does.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// No cheap liveness probe off unix; a pidfile is reported as recorded but unverified.
#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

fn config_command(action: ConfigAction, config: Config) -> std::process::ExitCode {
    match action {
        ConfigAction::Show => {
            println!("path: {}", vikram_runtime::config::config_path().display());
            println!(
                "{}",
                serde_json::to_string_pretty(&config).expect("config serializes")
            );
            println!(
                "api key: {}",
                if config.api_key().is_some() {
                    "present"
                } else {
                    "not set"
                }
            );
            std::process::ExitCode::SUCCESS
        }
        ConfigAction::Path => {
            println!("{}", vikram_runtime::config::config_path().display());
            println!("home: {}", vikram_home().display());
            std::process::ExitCode::SUCCESS
        }
        ConfigAction::Validate { path } => {
            let Some(path) = path else {
                // Reload from the default path so validation reflects the durable file rather than
                // any in-memory overrides applied by global flags.
                let loaded = match Config::load() {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!("vikram: {err}");
                        return std::process::ExitCode::FAILURE;
                    }
                };
                return config_validate(&loaded);
            };
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!("vikram: {}: {err}", path.display());
                    return std::process::ExitCode::FAILURE;
                }
            };
            match serde_json::from_str::<Config>(&raw) {
                Ok(_) => {
                    println!("valid: {}", path.display());
                    std::process::ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("vikram: {}: {err}", path.display());
                    std::process::ExitCode::FAILURE
                }
            }
        }
        ConfigAction::Init => {
            // Write what is on disk (or defaults), not this process's flag overrides: a global
            // `--model`/`--mode` is a one-run choice and must not be persisted by `config init`.
            let config = match Config::load() {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("vikram: {err}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            match config.save() {
                Ok(()) => {
                    println!("wrote {}", vikram_runtime::config::config_path().display());
                    std::process::ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("vikram: {err}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        ConfigAction::SetToolPermission { tool, permission } => {
            // Same write path as `vikram tools set-permission`; kept here for the old command.
            match tools::set_permission(&tool, &permission) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("vikram: {err}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        ConfigAction::Set { key, value } => {
            // Persist against the durable file, not this process's config: global flags
            // (`--model`, `--mode`, `--workspace`, ...) are one-run overrides and must not be
            // written back by `config set`.
            let mut config = match Config::load() {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("vikram: {err}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            let outcome = settings::apply_setting(&mut config, &key, &value).and_then(|()| {
                config
                    .save()
                    .map_err(|err| format!("could not write config: {err}"))
            });
            match outcome {
                Ok(()) => {
                    println!("set {key}");
                    std::process::ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("vikram: {err}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
    }
}

/// Validate a configuration loaded from the default path, printing one line per check.
fn config_validate(config: &Config) -> std::process::ExitCode {
    // Each entry: (label, ok, detail).
    let mut checks: Vec<(&str, bool, String)> = Vec::new();

    let model_ok = !config.model.trim().is_empty();
    checks.push((
        "model",
        model_ok,
        if model_ok {
            config.model.clone()
        } else {
            "empty".to_owned()
        },
    ));

    let base_ok = !config.base_url.trim().is_empty();
    checks.push((
        "base_url",
        base_ok,
        if base_ok {
            config.base_url.clone()
        } else {
            "empty".to_owned()
        },
    ));

    let env_name_ok = !config.api_key_env.trim().is_empty();
    let key_present = config.api_key().is_some();
    let api_ok = env_name_ok && key_present;
    let api_detail = if !env_name_ok {
        "env var name is empty".to_owned()
    } else if key_present {
        format!("{} is set", config.api_key_env)
    } else {
        format!("{} is not set", config.api_key_env)
    };
    checks.push(("api_key_env", api_ok, api_detail));

    let (workspace_ok, workspace_detail) = match &config.workspace_root {
        Some(path) => {
            if path.exists() {
                (true, path.display().to_string())
            } else {
                (false, format!("{} does not exist", path.display()))
            }
        }
        None => (true, "not set".to_owned()),
    };
    checks.push(("workspace_root", workspace_ok, workspace_detail));

    let steps_ok = config.max_steps > 0;
    checks.push(("max_steps", steps_ok, config.max_steps.to_string()));

    let (tokens_ok, tokens_detail) = match config.max_output_tokens {
        Some(n) => {
            if n == 0 {
                (false, "0 is not reasonable".to_owned())
            } else if n > 1_000_000 {
                (false, format!("{n} is not reasonable"))
            } else {
                (true, n.to_string())
            }
        }
        None => (true, "not set".to_owned()),
    };
    checks.push(("max_output_tokens", tokens_ok, tokens_detail));

    let total = checks.len();
    let mut passed = 0usize;
    for (label, ok, detail) in &checks {
        if *ok {
            passed += 1;
            println!("\u{2705} {label}: {detail}");
        } else {
            println!("\u{274c} {label}: {detail}");
        }
    }
    println!();
    if passed == total {
        println!("summary: all {total} checks passed");
        std::process::ExitCode::SUCCESS
    } else {
        println!("summary: {passed}/{total} checks passed");
        std::process::ExitCode::FAILURE
    }
}

/// Print what a command answered. These verbs report rather than stay silent, so a person who
/// typed one can see it worked without opening a log.
fn report(result: Result<String, String>) -> std::process::ExitCode {
    match result {
        Ok(text) => {
            if !text.trim().is_empty() {
                println!("{text}");
            }
            std::process::ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("vikram: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn daemon(action: DaemonAction) -> std::process::ExitCode {
    use vikram_daemon::cli;
    match action {
        DaemonAction::Start { foreground: true } => run_async(cli::run(true)),
        DaemonAction::Start { foreground: false } => report(cli::spawn()),
        DaemonAction::Stop => report(cli::stop()),
        DaemonAction::Restart => report(cli::restart()),
        DaemonAction::Status => report(cli::status()),
        DaemonAction::Health => report(cli::health()),
        DaemonAction::Install => report(cli::install()),
        DaemonAction::Uninstall => report(cli::uninstall()),
        DaemonAction::Enable => report(cli::set_service_enabled(true)),
        DaemonAction::Disable => report(cli::set_service_enabled(false)),
        DaemonAction::Reload => report(cli::reload()),
        DaemonAction::Quiet { start, end, off } => match (start, end, off) {
            (None, None, false) => report(cli::quiet_status()),
            (None, None, true) => report(cli::quiet_off()),
            (Some(start), Some(end), false) => report(cli::quiet_set(&start, &end)),
            _ => report(Err(
                "usage: vikram daemon quiet [<start> <end>] [--off]".to_string()
            )),
        },
        DaemonAction::Presence => report(cli::presence_status()),
        DaemonAction::Sleep => report(cli::sleep()),
        DaemonAction::Wake => report(cli::wake()),
        DaemonAction::Doze => report(cli::doze()),
    }
}

fn heartbeat(action: HeartbeatAction) -> std::process::ExitCode {
    use vikram_daemon::cli;
    match action {
        HeartbeatAction::Status => report(cli::heartbeat_status()),
        HeartbeatAction::Enable => report(cli::heartbeat_set_enabled(true)),
        HeartbeatAction::Disable => report(cli::heartbeat_set_enabled(false)),
        HeartbeatAction::Pause => report(cli::heartbeat_set_paused(true)),
        HeartbeatAction::Resume => report(cli::heartbeat_set_paused(false)),
        HeartbeatAction::Interval { ms } => report(cli::heartbeat_set_interval(ms)),
        HeartbeatAction::Run => report(cli::heartbeat_run()),
    }
}

fn cron(action: CronAction) -> std::process::ExitCode {
    use vikram_daemon::cli;
    match action {
        CronAction::List => report(cli::cron_list()),
        CronAction::Add(args) => report(add_job(&args)),
        CronAction::Show { id, upcoming } => report(cli::cron_show_upcoming(&id, upcoming)),
        CronAction::Edit { id, job } => report(edit_job(&id, &job)),
        CronAction::Pause { id } => report(cli::cron_pause(&id)),
        CronAction::Resume { id } => report(cli::cron_resume(&id)),
        CronAction::Run { id } => report(cli::cron_run(&id)),
        CronAction::Remove { id } => report(cli::cron_remove(&id)),
        CronAction::History { id, limit } => report(cli::cron_history(&id, limit)),
        CronAction::Signal {
            event,
            subject,
            detail,
        } => report(cli::trigger_signal(
            &event,
            subject.as_deref(),
            detail.as_deref(),
        )),
    }
}

fn jobs(action: JobsAction) -> std::process::ExitCode {
    use vikram_daemon::cli;
    match action {
        JobsAction::List { limit, json } => {
            if json {
                report(cli::jobs_list_json(limit))
            } else {
                report(cli::jobs_list(limit))
            }
        }
        JobsAction::Inspect { id } => report(cli::jobs_inspect(&id)),
        JobsAction::Cancel { id, agent } => match agent {
            Some(agent) => report(cli::jobs_cancel_member(&id, &agent)),
            None => report(cli::jobs_cancel(&id)),
        },
    }
}

fn add_job(args: &JobArgs) -> Result<String, String> {
    let draft = draft_of(
        &args.changes(),
        Some(args.name.clone()),
        Some(args.schedule.clone()),
    )?;
    vikram_daemon::cli::cron_add_script(
        &args.name,
        &args.schedule,
        &draft,
        &args.env,
        args.output_file.as_deref(),
    )
}

fn edit_job(id: &str, changes: &JobChanges) -> Result<String, String> {
    if changes.enable && changes.disable {
        return Err("--enable and --disable cannot be used together".to_owned());
    }
    if changes.auto_approve && changes.no_auto_approve {
        return Err("--auto-approve and --no-auto-approve cannot be used together".to_owned());
    }
    let draft = draft_of(changes, None, None)?;
    vikram_daemon::cli::cron_edit(id, &draft)
}

/// A draft is the set of changes a command asks for: the add path fills name and schedule, the
/// edit path leaves them as the flags they came from.
fn draft_of(
    changes: &JobChanges,
    name: Option<String>,
    schedule: Option<String>,
) -> Result<vikram_daemon::cli::Draft, String> {
    let enabled = match (changes.enable, changes.disable) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    };
    let auto_approve = match (changes.auto_approve, changes.no_auto_approve) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    };
    let mode = match changes.job_mode.as_deref() {
        None => None,
        Some(text) => Some(vikram_daemon::store::JobMode::parse(text).ok_or_else(|| {
            format!(
                "unknown job mode `{text}`; expected agent, script, workflow, delegate or maintenance"
            )
        })?),
    };
    Ok(vikram_daemon::cli::Draft {
        name,
        schedule: schedule.or_else(|| changes.schedule.clone()),
        payload: changes.payload.clone(),
        mode,
        target: changes.target.clone(),
        timezone: changes.timezone.clone(),
        description: changes.description.clone(),
        agent: changes.agent.clone(),
        bot: changes.bot.clone(),
        retries: changes.retries,
        timeout: changes.timeout.clone(),
        priority: changes.priority,
        order: changes.order.clone(),
        enabled,
        auto_approve,
        verify_command: changes.verify_command.clone(),
    })
}

fn init(path: Option<PathBuf>) -> std::process::ExitCode {
    let result = (|| -> Result<(), String> {
        let target =
            path.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if target.exists() && !target.is_dir() {
            return Err(format!("{} is not a directory", target.display()));
        }
        std::fs::create_dir_all(&target)
            .map_err(|e| format!("create {}: {e}", target.display()))?;

        let mut created: Vec<&str> = Vec::new();

        let agents_path = target.join("AGENTS.md");
        if !agents_path.exists() {
            let body = "# AGENTS.md — Project Instructions\n\n\
                        ## Overview\n\n\
                        Describe this project for AI agents working in the repository.\n\n\
                        ## Conventions\n\n\
                        - Use existing patterns and module structure.\n\
                        - Run `cargo fmt`, `cargo clippy`, and `cargo test` before finishing.\n";
            std::fs::write(&agents_path, body)
                .map_err(|e| format!("write {}: {e}", agents_path.display()))?;
            created.push("AGENTS.md");
        }

        let vikram_dir = target.join(".vikram");
        std::fs::create_dir_all(&vikram_dir)
            .map_err(|e| format!("create {}: {e}", vikram_dir.display()))?;
        let config_path = vikram_dir.join("config.json");
        if !config_path.exists() {
            // A scaffolded config has to pass `vikram config validate` on its own, so it
            // carries the default endpoint's suggested model rather than the empty strings
            // `Config::default` leaves for the operator to discover.
            let mut cfg = Config::default();
            if let Some(preset) = vikram_runtime::providers::provider_preset("openai") {
                preset.apply(&mut cfg);
            }
            let body =
                serde_json::to_string_pretty(&cfg).map_err(|e| format!("serialize config: {e}"))?;
            std::fs::write(&config_path, body)
                .map_err(|e| format!("write {}: {e}", config_path.display()))?;
            created.push(".vikram/config.json");
        }

        let readme_path = target.join("README.md");
        if !readme_path.exists() {
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Project");
            let body = format!("# {name}\n\nProject scaffolded by `vikram init`.\n");
            std::fs::write(&readme_path, body)
                .map_err(|e| format!("write {}: {e}", readme_path.display()))?;
            created.push("README.md");
        }

        if created.is_empty() {
            println!("nothing to create (all files already exist)");
        } else {
            for file in &created {
                println!("created {file}");
            }
        }
        if created.contains(&".vikram/config.json") {
            println!(
                "note: vikram reads $VIKRAM_HOME/config.json — to use this project's config, \
                 run with VIKRAM_HOME={} (e.g. `VIKRAM_HOME={} vikram chat`), or copy it into \
                 your own home",
                vikram_dir.display(),
                vikram_dir.display()
            );
        }
        Ok(())
    })();
    exit(result)
}

/// A headless turn reports its own exit code: 0 completed, 1 failed, 130 cancelled. The stderr
/// line a failed turn has always printed stays exactly where it was — a script that greps for it
/// keeps working, and the cause above it is unchanged.
fn exit_turn(turn: Result<chat::Outcome, String>) -> std::process::ExitCode {
    match turn {
        Ok(outcome) => {
            let code = outcome.exit_code();
            if code == 1 {
                eprintln!("vikram: turn did not complete");
            }
            std::process::ExitCode::from(code)
        }
        Err(err) => {
            eprintln!("vikram: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Write a completion script for `shell` to stdout so it can be sourced or
/// installed (`vikram completions zsh > ~/.zfunc/_vikram`).
fn completions(shell: &str) -> Result<(), String> {
    use clap::CommandFactory;
    let shell = match shell.to_ascii_lowercase().as_str() {
        "bash" => clap_complete::Shell::Bash,
        "zsh" => clap_complete::Shell::Zsh,
        "fish" => clap_complete::Shell::Fish,
        "powershell" | "pwsh" => clap_complete::Shell::PowerShell,
        "elvish" => clap_complete::Shell::Elvish,
        other => {
            return Err(format!(
                "unknown shell `{other}`; use bash, zsh, fish, powershell or elvish"
            ));
        }
    };
    let mut command = Cli::command();
    clap_complete::generate(shell, &mut command, "vikram", &mut std::io::stdout());
    Ok(())
}

fn list_custom_commands(json: bool) -> Result<(), String> {
    let workspace = std::env::current_dir()
        .map_err(|error| format!("cannot read the current directory: {error}"))?;
    let home = vikram_runtime::config::vikram_home();
    let commands = vikram_runtime::custom_commands::discover(&workspace, &home);
    if json {
        let values: Vec<serde_json::Value> = commands
            .iter()
            .map(|command| {
                serde_json::json!({
                    "name": command.name,
                    "description": command.description,
                    "path": command.path,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&values).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if commands.is_empty() {
        println!(
            "no custom commands; add `.vikram/commands/<name>.md` in this project or \
             `{}`",
            home.join("commands").display()
        );
        return Ok(());
    }
    for command in commands {
        println!(
            "/{:<20} {:<48} {}",
            command.name,
            command.description,
            command.path.display()
        );
    }
    Ok(())
}

fn inbox(limit: usize, clear: bool) -> Result<(), String> {
    let text = if clear {
        vikram_daemon::cli::inbox_clear()?
    } else {
        vikram_daemon::cli::inbox_tail(limit)?
    };
    println!("{text}");
    Ok(())
}

fn exit(result: Result<(), String>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("vikram: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_pack(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for file in ["SOUL.md", "INSTRUCTIONS.md", "MEMORY.md", "TOOLS.md"] {
            std::fs::write(dir.join(file), format!("# {file}\ncontent\n")).unwrap();
        }
    }

    fn open_test_store(home: &Path) -> Store {
        std::fs::create_dir_all(home).unwrap();
        Store::open(&home.join("vikram.db")).unwrap()
    }

    fn test_session(
        id: &str,
        title: &str,
        created_ms: u64,
        updated_ms: u64,
        project: Option<&str>,
    ) -> vikram_store::SessionRow {
        vikram_store::SessionRow {
            id: vikram_contracts::SessionId::new(id),
            title: title.to_owned(),
            cwd: PathBuf::from("/tmp/work"),
            model: Some("test-model".to_owned()),
            bot: Some(vikram_contracts::BotId::new("bot-1")),
            created_ms,
            updated_ms,
            status: "active".to_owned(),
            project_id: project.map(vikram_contracts::ProjectId::new),
            title_source: "manual".to_owned(),
            title_status: "ready".to_owned(),
            parent_session: None,
            forked_from: None,
        }
    }

    fn test_project(id: &str, path: &str) -> vikram_store::ProjectRow {
        vikram_store::ProjectRow {
            id: vikram_contracts::ProjectId::new(id),
            name: "project".to_owned(),
            path: PathBuf::from(path),
            status: "active".to_owned(),
            created_ms: 1,
            updated_ms: 1,
        }
    }

    #[test]
    fn session_json_has_the_published_shape() {
        let row = test_session("ses-1", "One", 10, 20, Some("proj-1"));
        let value = session_json(&row);
        assert_eq!(
            value,
            serde_json::json!({
                "id": "ses-1",
                "title": "One",
                "cwd": "/tmp/work",
                "model": "test-model",
                "bot": "bot-1",
                "status": "active",
                "project_id": "proj-1",
                "created_ms": 10,
                "updated_ms": 20,
            })
        );
    }

    #[test]
    fn session_sorting_orders_loaded_rows_in_memory() {
        let mut rows = vec![
            test_session("ses-a", "beta", 3, 30, None),
            test_session("ses-b", "Alpha", 1, 10, None),
            test_session("ses-c", "gamma", 2, 20, None),
        ];

        sort_sessions(&mut rows, None);
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["ses-a", "ses-b", "ses-c"],
            "default order is untouched"
        );

        sort_sessions(&mut rows, Some(SessionSort::Updated));
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["ses-a", "ses-c", "ses-b"]);

        sort_sessions(&mut rows, Some(SessionSort::Created));
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["ses-b", "ses-c", "ses-a"]);

        sort_sessions(&mut rows, Some(SessionSort::Title));
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["ses-b", "ses-a", "ses-c"],
            "titles compare case-insensitively"
        );
    }

    #[test]
    fn project_filter_keeps_only_sessions_attached_to_that_path() {
        let projects = vec![
            test_project("proj-1", "/tmp/one"),
            test_project("proj-2", "/tmp/two"),
        ];
        let rows = vec![
            test_session("ses-a", "A", 1, 1, Some("proj-1")),
            test_session("ses-b", "B", 2, 2, Some("proj-2")),
            test_session("ses-c", "C", 3, 3, None),
        ];
        let kept = filter_sessions_by_project(rows, &projects, Path::new("/tmp/two"));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id.as_str(), "ses-b");

        let none = filter_sessions_by_project(kept, &projects, Path::new("/tmp/three"));
        assert!(none.is_empty());
    }

    #[test]
    fn session_list_flags_parse_and_unknown_sorts_are_refused() {
        use clap::Parser;

        let cli = Cli::try_parse_from([
            "vikram",
            "sessions",
            "list",
            "--sort",
            "title",
            "--project",
            "/tmp/one",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Sessions {
                action: SessionsAction::List { sort, project, .. },
            }) => {
                assert!(matches!(sort, Some(SessionSort::Title)));
                assert_eq!(project.as_deref(), Some(Path::new("/tmp/one")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(
            Cli::try_parse_from(["vikram", "sessions", "list", "--sort", "bogus"]).is_err(),
            "an unknown sort is a clap error"
        );
    }

    #[test]
    fn sessions_show_accepts_json_and_commands_accepts_json() {
        use clap::Parser;

        let cli = Cli::try_parse_from(["vikram", "sessions", "show", "ses-1", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Sessions {
                action: SessionsAction::Show { json: true, .. }
            })
        ));

        let cli = Cli::try_parse_from(["vikram", "commands", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Commands { json: true })
        ));
    }

    #[test]
    fn config_validate_takes_an_optional_candidate_path() {
        use clap::Parser;

        let cli = Cli::try_parse_from(["vikram", "config", "validate"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Config {
                action: ConfigAction::Validate { path: None }
            })
        ));

        let cli =
            Cli::try_parse_from(["vikram", "config", "validate", "/tmp/candidate.json"]).unwrap();
        match cli.command {
            Some(Command::Config {
                action: ConfigAction::Validate { path: Some(path) },
            }) => assert_eq!(path, Path::new("/tmp/candidate.json")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn tui_launch_flags_pick_a_session_or_a_fresh_one() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["vikram", "tui", "--session", "sess-1"]).unwrap();
        match cli.command {
            Some(Command::Tui {
                session,
                fresh,
                attach: false,
            }) => {
                assert_eq!(session.as_deref(), Some("sess-1"));
                assert!(!fresh, "a named session is not also a fresh one");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["vikram", "tui", "--fresh"]).unwrap();
        match cli.command {
            Some(Command::Tui {
                session,
                fresh,
                attach: false,
            }) => {
                assert!(fresh);
                assert!(session.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["vikram", "tui"]).unwrap();
        match cli.command {
            Some(Command::Tui {
                session,
                fresh,
                attach: false,
            }) => {
                assert!(session.is_none(), "a bare launch keeps the usual pick");
                assert!(!fresh);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(
            Cli::try_parse_from(["vikram", "tui", "--session", "sess-1", "--fresh"]).is_err(),
            "--session and --fresh name two different starts and cannot be combined"
        );
    }

    #[test]
    fn kanban_verbs_parse() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["vikram", "kanban", "list", "--status", "ready"]).unwrap();
        match cli.command {
            Some(Command::Kanban {
                action: KanbanAction::List { status, assignee },
            }) => {
                assert_eq!(status.as_deref(), Some("ready"));
                assert_eq!(assignee, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = Cli::try_parse_from([
            "vikram",
            "kanban",
            "new",
            "audit the board",
            "--priority",
            "3",
            "--assignee",
            "bot-a",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Kanban {
                action:
                    KanbanAction::New {
                        title,
                        priority,
                        assignee,
                        ..
                    },
            }) => {
                assert_eq!(title, "audit the board");
                assert_eq!(priority, 3);
                assert_eq!(assignee.as_deref(), Some("bot-a"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn learning_undo_parses_the_proposal_id() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["vikram", "learning", "undo", "lrn-1"]).unwrap();
        match cli.command {
            Some(Command::Learning {
                action: LearningAction::Undo { id },
            }) => assert_eq!(id, "lrn-1"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn learning_reject_and_approve_accept_both_display_and_store_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let store = vikram_evolution::EvolutionStore::open(home.join("evolution.db")).unwrap();

        let mk_evo =
            |id: &str, kind: vikram_evolution::ProposalKind, details: serde_json::Value| {
                vikram_evolution::LearningProposal {
                    id: id.to_owned(),
                    experience_id: None,
                    agent_id: "main".to_owned(),
                    kind,
                    summary: format!("summary-{id}"),
                    details,
                    confidence: 0.8,
                    requires_approval: true,
                    created_ms: 100,
                    status: vikram_evolution::ProposalStatus::Pending,
                }
            };

        let evo_a = mk_evo(
            "prop-exp-1-0",
            vikram_evolution::ProposalKind::CreateSkill,
            serde_json::json!({"category": "code", "tools": ["fs.read"]}),
        );
        let evo_b = mk_evo(
            "prop-exp-2-0",
            vikram_evolution::ProposalKind::CreateSkill,
            serde_json::json!({"category": "test", "tools": ["verify"]}),
        );
        let evo_only = mk_evo(
            "prop-exp-3-0",
            vikram_evolution::ProposalKind::AddMemory,
            serde_json::json!({"layer": "user", "content": "prefer pnpm"}),
        );
        store.save_proposal(&evo_a).unwrap();
        store.save_proposal(&evo_b).unwrap();
        store.save_proposal(&evo_only).unwrap();

        let mgr = vikram_runtime::LearningManager::open(Some(home.join("learning.json")));
        let session = vikram_contracts::SessionId::new("ses-1");
        let staged_a = vikram_runtime::learning::proposal_from_evolution(&evo_a, &session).unwrap();
        let staged_b = vikram_runtime::learning::proposal_from_evolution(&evo_b, &session).unwrap();
        let lrn_a = staged_a.id.clone();
        let lrn_b = staged_b.id.clone();
        mgr.stage_proposal(staged_a);
        mgr.stage_proposal(staged_b);
        mgr.save();

        // Pending prints `lrn-...` ids and their linked `prop-...` store ids.
        let pending_lines = learning_at(LearningAction::Pending, home).unwrap();
        assert!(pending_lines.iter().any(|l| l.starts_with(&lrn_a)));
        assert!(pending_lines.iter().any(|l| l.contains("prop-exp-1-0")));

        // 1) Reject using the `lrn-...` id printed by `vikram learning pending`: updates BOTH
        //    learning.json and evolution.db.
        let out = learning_at(LearningAction::Reject { id: lrn_a.clone() }, home).unwrap();
        assert_eq!(out, vec![format!("rejected {lrn_a}")]);
        assert_eq!(
            store.get_proposal("prop-exp-1-0").unwrap().unwrap().status,
            vikram_evolution::ProposalStatus::Rejected
        );

        // 2) Reject using the `prop-...` store id directly: updates BOTH learning.json and
        //    evolution.db.
        let out = learning_at(
            LearningAction::Reject {
                id: "prop-exp-2-0".to_owned(),
            },
            home,
        )
        .unwrap();
        assert_eq!(out, vec!["rejected prop-exp-2-0".to_owned()]);
        let reopened = vikram_runtime::LearningManager::open(Some(home.join("learning.json")));
        assert_eq!(reopened.find_proposal(&lrn_b).unwrap().status, "rejected");
        assert_eq!(
            store.get_proposal("prop-exp-2-0").unwrap().unwrap().status,
            vikram_evolution::ProposalStatus::Rejected
        );

        // 3) Show and approve a `prop-...` proposal that exists only in evolution.db.
        let shown = learning_at(
            LearningAction::Show {
                id: "prop-exp-3-0".to_owned(),
            },
            home,
        )
        .unwrap();
        assert!(shown.join("\n").contains("prop-exp-3-0"));
        let approved = learning_at(
            LearningAction::Approve {
                id: "prop-exp-3-0".to_owned(),
            },
            home,
        )
        .unwrap();
        assert_eq!(
            approved,
            vec!["approved and applied prop-exp-3-0".to_owned()]
        );
        assert_eq!(
            store.get_proposal("prop-exp-3-0").unwrap().unwrap().status,
            vikram_evolution::ProposalStatus::Applied
        );
    }

    #[test]
    fn install_entity_pack_registers_the_entity_and_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        let home = tmp.path().join("home");
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        let pack = tmp.path().join("my-bot");
        write_pack(&pack);
        std::fs::write(
            pack.join("entity.json"),
            r#"{"kind":"bot","name":"My Bot","title":"Lead","role":"bot","specialization":"ops","description":"does bot things"}"#,
        )
        .unwrap();
        let store = open_test_store(&home);
        install_entity_pack(&store, &pack).unwrap();
        let entities = store.list_entities().unwrap();
        assert_eq!(entities.len(), 1);
        let row = &entities[0];
        assert_eq!(row.slug, "my-bot");
        assert_eq!(row.name, "My Bot");
        assert_eq!(row.kind, vikram_store::EntityKind::Bot);
        assert_eq!(row.role, "bot");
        assert_eq!(row.specialization, "ops");
        let dir = home.join("bots").join("my-bot");
        for file in ["SOUL.md", "INSTRUCTIONS.md", "MEMORY.md", "TOOLS.md"] {
            assert!(dir.join(file).is_file(), "{file} missing");
        }
        // entity.example.json and README.md are pack scaffolding, not context files.
        assert!(!dir.join("entity.json").exists());
        // A second install of the same pack is refused, not duplicated.
        let err = install_entity_pack(&store, &pack).unwrap_err();
        assert!(err.contains("already installed"), "{err}");
        assert_eq!(store.list_entities().unwrap().len(), 1);
    }

    #[test]
    fn install_entity_pack_accepts_a_packed_archive() {
        if std::process::Command::new("tar")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        let home = tmp.path().join("home");
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        let pack = tmp.path().join("src").join("pack-agent");
        write_pack(&pack);
        let archive = tmp.path().join("pack-agent.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(tmp.path().join("src"))
            .arg("pack-agent")
            .status()
            .unwrap();
        assert!(status.success());
        let store = open_test_store(&home);
        install_entity_pack(&store, &archive).unwrap();
        let entities = store.list_entities().unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].slug, "pack-agent");
        assert_eq!(entities[0].kind, vikram_store::EntityKind::Agent);
        assert!(
            home.join("agents")
                .join("pack-agent")
                .join("SOUL.md")
                .is_file()
        );
    }

    #[test]
    fn install_entity_pack_refuses_a_non_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        let home = tmp.path().join("home");
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
        let dir = tmp.path().join("random");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        let store = open_test_store(&home);
        let err = install_entity_pack(&store, &dir).unwrap_err();
        assert!(err.contains("not a module directory"), "{err}");
    }

    #[test]
    fn entities_list_and_new_take_an_optional_profile() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["vikram", "entities", "list"]).unwrap();
        match cli.command {
            Some(Command::Entities {
                action: EntitiesAction::List { kind, profile },
            }) => {
                assert_eq!(kind, None);
                assert_eq!(profile, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["vikram", "entities", "list", "--profile", "prof-1"]).unwrap();
        match cli.command {
            Some(Command::Entities {
                action: EntitiesAction::List { kind, profile },
            }) => {
                assert_eq!(kind, None);
                assert_eq!(profile.as_deref(), Some("prof-1"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "vikram",
            "entities",
            "new",
            "agent",
            "Rudra",
            "rudra",
            "--profile",
            "prof-1",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Entities {
                action: EntitiesAction::New { slug, profile, .. },
            }) => {
                assert_eq!(slug, "rudra");
                assert_eq!(profile.as_deref(), Some("prof-1"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn voice_model_flag_does_not_collide_with_the_global_model_flag() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "vikram",
            "--model",
            "opencode-go/deepseek-v4.1-flash",
            "voice",
            "listen",
            "--enable",
            "--asr-model",
            "/tmp/ggml-base.en.bin",
        ])
        .expect("global --model and voice --asr-model must parse together");
        assert_eq!(
            cli.model.as_deref(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        match cli.command {
            Some(Command::Voice {
                action: voice::VoiceAction::Listen { asr_model, .. },
            }) => assert_eq!(
                asr_model.as_deref(),
                Some(std::path::Path::new("/tmp/ggml-base.en.bin"))
            ),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn voice_listen_parses_every_override_flag() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "vikram",
            "voice",
            "listen",
            "--enable",
            "--language",
            "en",
            "--input-device",
            "USB Mic",
            "--output-device",
            "Speakers",
            "--threshold",
            "0.02",
            "--min-speech",
            "300",
            "--floor-ratio",
            "4.5",
        ])
        .expect("every override flag parses");
        match cli.command {
            Some(Command::Voice {
                action:
                    voice::VoiceAction::Listen {
                        enable, overrides, ..
                    },
            }) => {
                assert!(enable);
                assert_eq!(overrides.language.as_deref(), Some("en"));
                assert_eq!(overrides.input_device.as_deref(), Some("USB Mic"));
                assert_eq!(overrides.output_device.as_deref(), Some("Speakers"));
                assert_eq!(overrides.threshold, Some(0.02));
                assert_eq!(overrides.min_speech_ms, Some(300));
                assert_eq!(overrides.floor_ratio, Some(4.5));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn voice_chat_parses_every_override_flag() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "vikram",
            "voice",
            "chat",
            "--enable",
            "--asr-model",
            "/tmp/ggml-base.en.bin",
            "--language",
            "de",
            "--input-device",
            "USB Mic",
            "--output-device",
            "Speakers",
            "--threshold",
            "0.03",
            "--min-speech",
            "150",
            "--floor-ratio",
            "3.5",
            "--fresh",
        ])
        .expect("every override flag parses on chat too");
        match cli.command {
            Some(Command::Voice {
                action:
                    voice::VoiceAction::Chat {
                        asr_model,
                        fresh,
                        overrides,
                        ..
                    },
            }) => {
                assert_eq!(
                    asr_model.as_deref(),
                    Some(std::path::Path::new("/tmp/ggml-base.en.bin"))
                );
                assert!(fresh);
                assert_eq!(overrides.language.as_deref(), Some("de"));
                assert_eq!(overrides.input_device.as_deref(), Some("USB Mic"));
                assert_eq!(overrides.output_device.as_deref(), Some("Speakers"));
                assert_eq!(overrides.threshold, Some(0.03));
                assert_eq!(overrides.min_speech_ms, Some(150));
                assert_eq!(overrides.floor_ratio, Some(3.5));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn voice_overrides_default_to_none_so_the_saved_config_wins() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["vikram", "voice", "listen", "--enable"])
            .expect("no override flags is a valid invocation");
        match cli.command {
            Some(Command::Voice {
                action: voice::VoiceAction::Listen { overrides, .. },
            }) => assert_eq!(overrides, voice::OverrideArgs::default()),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn serve_policy_runs_a_workspace_command_and_still_asks_for_a_denylisted_one() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = vikram_runtime::config::lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", tmp.path().join("home")) };

        let policy = serve_policy(&Config::default(), tmp.path());
        let command = |resource: &str| {
            vikram_contracts::PermissionRequest::new(
                vikram_contracts::ActionKind::Execute,
                "shell.run",
                resource,
                vikram_contracts::SideEffect::LocalMutation,
                vikram_contracts::Trust::Model,
            )
        };

        let ordinary = policy.evaluate_at_depth(&command("cargo test -p vikram-cli"), 0);
        assert!(
            matches!(ordinary, vikram_contracts::Decision::Allow),
            "the serve path must share the runtime's table, not the old every-command wall: \
             {ordinary:?}"
        );

        let denylisted = policy.evaluate_at_depth(&command("rm -rf /"), 0);
        assert!(
            matches!(
                denylisted,
                vikram_contracts::Decision::RequireApproval { .. }
            ),
            "a denylisted command must still ask: {denylisted:?}"
        );
    }

    #[test]
    fn voice_config_set_parses_a_key_and_a_value() {
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "vikram",
            "voice",
            "config",
            "set",
            "input_device",
            "USB Mic",
        ])
        .expect("config set takes two positionals");
        match cli.command {
            Some(Command::Voice {
                action:
                    voice::VoiceAction::Config {
                        action: voice::VoiceConfigAction::Set { key, value },
                    },
            }) => {
                assert_eq!(key, "input_device");
                assert_eq!(value, "USB Mic");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = Cli::try_parse_from(["vikram", "voice", "config", "path"]).expect("path parses");
        assert!(matches!(
            cli.command,
            Some(Command::Voice {
                action: voice::VoiceAction::Config {
                    action: voice::VoiceConfigAction::Path
                }
            })
        ));
    }

    #[test]
    fn sandbox_rules_and_env_accept_json_and_emit_redacted_shapes() {
        use clap::Parser;

        let cli = Cli::try_parse_from(["vikram", "sandbox", "rules", "--json"])
            .expect("sandbox rules --json parses");
        assert!(matches!(
            cli.command,
            Some(Command::Sandbox {
                action: SandboxAction::Rules { json: true }
            })
        ));

        let cli = Cli::try_parse_from(["vikram", "sandbox", "env", "--json"])
            .expect("sandbox env --json parses");
        assert!(matches!(
            cli.command,
            Some(Command::Sandbox {
                action: SandboxAction::Env { json: true }
            })
        ));

        let mut config = Config::default();
        config.security.sandbox.enabled = false;
        let sandbox = sandbox_for_config(&config);
        let workspace = PathBuf::from("/work/project");

        let report = sandbox.rules_report_for(&workspace);
        let value = serde_json::to_value(&report).expect("rules serialize");
        for key in [
            "profile",
            "mechanism",
            "enforced",
            "unenforced_reason",
            "workspace_root",
            "writable_roots",
            "read_only_roots",
            "write_guards",
            "network_allowed",
            "home_hidden",
            "env_passthrough",
            "bwrap_missing_flag",
        ] {
            assert!(value.get(key).is_some(), "missing JSON key {key}");
        }
        assert_eq!(value["profile"], "off");
        assert_eq!(value["mechanism"], "pass_through");
        assert!(value["writable_roots"].is_array());
        assert!(value["read_only_roots"].is_array());
        assert!(value["write_guards"].is_array());
        assert!(
            value["env_passthrough"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "PATH")
        );
        assert!(!value.to_string().contains("super-secret"));

        let env = sandbox
            .rules_for(&workspace)
            .env_report_with(|name| matches!(name, "PATH" | "HOME"));
        let value = serde_json::to_value(&env).expect("env serialize");
        let variables = value["variables"].as_array().expect("variables array");
        let path = variables
            .iter()
            .find(|entry| entry["name"] == "PATH")
            .expect("PATH is allow-listed");
        assert_eq!(path["set"], true);
        assert_eq!(path["value"], "<redacted>");
        let term = variables
            .iter()
            .find(|entry| entry["name"] == "TERM")
            .expect("TERM is allow-listed");
        assert_eq!(term["set"], false);
        assert!(term["value"].is_null());
        assert!(!value.to_string().contains("super-secret"));
        assert!(env.to_prose().contains("PATH=<redacted>"));
    }
}
