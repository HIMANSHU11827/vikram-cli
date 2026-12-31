//! `vikram` entry point: unified CLI and 4-Plane daemon for VIKRAM-OS v2.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};

use vikram_loop::TurnPolicyConfig;
use vikram_os::app::VikramOsApp;
use vikram_os::commands;
use vikram_os::runtime::{effective_profile, parse_sandbox_profile, resolve_provider};
use vikram_os::verify::{CargoCheckRunner, CommandVerifyRunner};
use vikram_providers::vikram_home_dir;
use vikram_sandbox::ConfinementMode;

#[derive(Debug, Parser)]
#[command(
    name = "vikram",
    version,
    about = "VIKRAM-OS v2 — durable Rust coding agent, bots, hives, memory, and gateway",
    long_about = None
)]
struct Cli {
    /// Workspace root the agent may read and write.
    #[arg(long, global = true, default_value = ".")]
    workspace: PathBuf,

    /// Durable state directory (SQLite WAL, memory, artifacts). Defaults to <workspace>/.vikram.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// OS sandbox profile for shell tools: off | build | strict.
    #[arg(long, global = true, default_value = "strict")]
    sandbox: String,

    /// Execution confinement: none | sandbox | docker. Overrides `$VIKRAM_HOME/config.json`.
    ///
    /// Omitted means "use the saved choice". If nothing is saved yet, the first run that
    /// executes commands asks once and remembers the answer.
    #[arg(long, global = true)]
    confinement: Option<String>,

    /// Permission posture: ask | accept edit | plan | auto | unattended | bypass | allow list.
    /// Overrides `$VIKRAM_HOME/config.json`. Independent of confinement: this decides whether
    /// actions are put to you first, not where commands may run. If nothing is saved yet, the
    /// first run that executes commands asks once and remembers the answer.
    #[arg(long, global = true)]
    permissions: Option<String>,

    /// Enable the `code.execute` Code Mode tool (runs model-written scripts).
    #[arg(long, global = true)]
    allow_code_mode: bool,

    /// Use an isolated Vikram home at `<HOME>/.vikram-<name>`.
    ///
    /// Cannot be combined with `VIKRAM_HOME`. Scopes config, `.env`, skills, commands,
    /// plugins, and MCP config; kernel state still follows `--data-dir`.
    #[arg(long, global = true)]
    profile: Option<String>,

    /// Provider backend override: openai | anthropic | nvidia.
    #[arg(long, global = true)]
    provider: Option<String>,

    /// Route requests to a specific model (e.g. claude-sonnet-4-20250514, gpt-4o).
    #[arg(long, global = true)]
    model: Option<String>,

    /// Override the provider API base URL (e.g. http://127.0.0.1:8080/v1).
    #[arg(long, global = true)]
    base_url: Option<String>,

    /// Attach to a running Gateway v2 instance by URL (e.g. http://127.0.0.1:7720).
    #[arg(long, value_name = "URL")]
    attach: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the interactive OpenCode-ditto terminal UI (default when no subcommand is given).
    Tui,

    /// Check workspace, SQLite WAL, MemFS, provider config, sandbox, and tool registry.
    Doctor {
        /// Create missing state directories and tighten $VIKRAM_HOME/.env permissions.
        #[arg(long)]
        fix: bool,
    },

    /// Run one autonomous turn and stream its output.
    Run {
        /// The task for the agent. Use `-` to read the prompt from stdin.
        prompt: String,

        /// Repeatable image file attachment (png, jpg, jpeg, webp, gif).
        #[arg(long = "image")]
        images: Vec<PathBuf>,

        /// Maximum LLM steps before the turn is stopped (default: unlimited).
        #[arg(long)]
        max_steps: Option<u32>,

        /// Skip the verification gate entirely.
        #[arg(long, conflicts_with = "verify_command")]
        no_verify: bool,

        /// Run in this explicit session id instead of generating a new one.
        #[arg(long, value_name = "ID")]
        session: Option<String>,

        /// Resume the most recently updated session (or the explicit `--session` id).
        #[arg(long = "continue")]
        continue_session: bool,

        /// Repeatable file appended to the prompt as context (`-` reads stdin).
        #[arg(long = "file", value_name = "PATH")]
        files: Vec<PathBuf>,

        /// Print the final result as machine-readable JSON instead of streaming the answer.
        ///
        /// Compatibility alias for `--output-format json`.
        #[arg(long)]
        json: bool,

        /// Output format for the run result: text (default) | json | stream-json.
        #[arg(long, value_name = "FORMAT")]
        output_format: Option<commands::RunOutputFormat>,

        /// Shell command run in the workspace as the verification gate instead of `cargo check`.
        #[arg(long = "verify-command", value_name = "CMD")]
        verify_command: Option<String>,
    },

    /// Interactive REPL with live streaming, /steer, /interrupt, /compact, /approve, /status.
    Chat {
        /// Maximum LLM steps per turn (default: unlimited).
        #[arg(long)]
        max_steps: Option<u32>,
    },

    /// Run one ephemeral subagent on an isolated objective.
    Subagent {
        /// What the subagent must accomplish.
        objective: String,

        /// Subagent name used in logs and sessions.
        #[arg(long, default_value = "subagent")]
        name: String,

        /// Run inside an isolated git worktree.
        #[arg(long)]
        worktree: bool,

        /// Maximum LLM steps (default: unlimited).
        #[arg(long)]
        max_steps: Option<u32>,
    },

    /// Manage permanent, reusable specialist bots.
    Bot {
        #[command(subcommand)]
        cmd: BotCommand,
    },

    /// Manage collaborative hives (multi-bot / multi-agent groups).
    Hive {
        #[command(subcommand)]
        cmd: HiveCommand,
    },

    /// Manage workspace tickets (create, list, show).
    Tickets {
        #[command(subcommand)]
        cmd: TicketsCommand,
    },

    /// Answer one utterance on the Plane 1 talker and print the Plane 0 decision + pet frame.
    Presence {
        /// What the user says.
        utterance: String,

        /// Session id the talker should address.
        #[arg(long, default_value = "presence")]
        session: String,

        /// Optional ambient event summary to run through the Plane 0 reflex router.
        #[arg(long)]
        ambient: Option<String>,
    },

    /// Run a 4-phase sleep-time memory consolidation cycle.
    Dream {
        /// Session id whose journal should be consolidated.
        #[arg(long, default_value = "default")]
        session: String,
    },

    /// Start the always-on 4-Plane HTTP/SSE + MCP + A2A daemon.
    Serve {
        /// Listen address.
        #[arg(long, default_value = "127.0.0.1:7720")]
        bind: String,

        /// Optional bearer token required for authenticated gateway routes.
        #[arg(long)]
        token: Option<String>,
    },

    /// Start the embedded dark Web UI and gateway server.
    Web {
        /// Listen address.
        #[arg(long, default_value = "127.0.0.1:7890")]
        bind: SocketAddr,

        /// Optional bearer token required for authenticated gateway routes.
        #[arg(long)]
        token: Option<String>,

        /// Open the Web UI URL in the default browser on startup.
        #[arg(long)]
        open: bool,
    },

    /// Run the messaging gateway for configured chat platforms, or manage platform
    /// credentials and on/off toggles.
    Gateway {
        #[command(subcommand)]
        action: Option<vikram_gateway_host::GatewayAction>,
    },

    /// Launch the Vikram Desktop GUI (or open the Web App with `--web`, or compile with `--build`).
    Desktop {
        /// Compile `vikram-desktop` release binary on demand before launching.
        #[arg(long)]
        build: bool,
        /// Open the default Vikram Web App (`vikram web`) instead of native desktop.
        #[arg(long)]
        web: bool,
    },

    /// Launch the desktop companion UI with live voice capture and TTS.
    Companion {
        /// Placement mode (`docked`, `float`, `rail`, or `paired`).
        /// Legacy `cursor` maps to `float`, `notch` to `rail`, `both` to `paired`.
        #[arg(long, default_value = "docked")]
        mode: String,

        /// Presence form (`knot`/`companion`, `spindle`, or `reed`; legacy aliases accepted).
        #[arg(long, default_value = "companion")]
        form: String,

        /// Companion look/skin: `weft` (default), `kiln`, `orchard`, `dusk`, `carbon`, or
        /// `newsprint`. Legacy look names are accepted. Omit to reuse the picked look.
        #[arg(long)]
        look: Option<String>,

        /// Gateway listen address for the V2 SSE stream.
        #[arg(long, default_value = "127.0.0.1:4096")]
        bind: String,

        /// Optional bearer token required for authenticated gateway routes.
        #[arg(long)]
        token: Option<String>,

        /// Disable live voice capture and TTS (voice is enabled by default).
        #[arg(long)]
        no_voice: bool,
    },

    /// Serve the Agent Client Protocol over stdio (for IDEs).
    Acp,

    /// Manage durable cron, interval, and one-shot scheduled jobs.
    Cron {
        #[command(subcommand)]
        cmd: CronCommand,
    },

    /// Inspect discovered SKILL.md skills.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCommand,
    },

    /// Inspect signed Wasm LoopHook plugins.
    Plugins {
        #[command(subcommand)]
        cmd: PluginsCommand,
    },

    /// Inspect configured external MCP servers (mcp.json).
    Mcp {
        #[command(subcommand)]
        cmd: McpCommand,
    },

    /// Manage built-in & custom/local LLM providers, API keys, active model, and /models discovery.
    Provider {
        #[command(subcommand)]
        cmd: ProviderCommand,
    },

    /// Show aggregated token usage and turn counts across persisted sessions.
    Usage {
        #[arg(long, default_value_t = 50)]
        limit: usize,

        #[arg(long)]
        json: bool,
    },

    /// List or restore pre-mutation workspace file checkpoints.
    Undo {
        /// Specific checkpoint ID to restore (defaults to latest checkpoint).
        #[arg(long)]
        id: Option<String>,
        /// List recorded checkpoints instead of restoring.
        #[arg(long)]
        list: bool,
        /// Maximum checkpoints to show when using `--list`.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// List, capture, diff, or restore whole-turn workspace Git tree snapshots.
    #[command(group(
        clap::ArgGroup::new("rewind_action")
            .args(["list", "capture", "restore", "diff"])
            .required(true)
    ))]
    Rewind {
        /// List captured workspace Git tree snapshots from snapshots.json.
        #[arg(long)]
        list: bool,
        /// Capture a new workspace Git tree snapshot with an optional label.
        #[arg(long, value_name = "LABEL", num_args = 0..=1, default_missing_value = "")]
        capture: Option<String>,
        /// Restore the workspace to a captured Git tree SHA.
        #[arg(long, value_name = "TREE_SHA")]
        restore: Option<String>,
        /// Print changed files between two captured Git tree SHAs.
        #[arg(long, num_args = 2, value_names = ["FROM_SHA", "TO_SHA"])]
        diff: Option<Vec<String>>,
    },

    /// Run first-time setup: choose the confinement mode and permission posture (asked once,
    /// saved to config.json; change either later with `config set`).
    Setup,

    /// Scaffold AGENTS.md and .vikram/commands/review.md in a project directory.
    Init {
        /// Target directory (defaults to `--workspace`).
        dir: Option<PathBuf>,
    },

    /// Generate shell completion scripts for vikram.
    Completions {
        /// Target shell (bash, zsh, fish, elvish, powershell).
        shell: clap_complete::Shell,
    },

    /// Inspect and manage Plane 3 memory (MemFS & knowledge graph).
    Memory {
        #[command(subcommand)]
        cmd: MemoryCommand,
    },

    /// List, inspect, or delete persisted sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCommand,
    },

    /// Inspect or revoke persisted AllowAlways tool approval rules.
    Approvals {
        #[command(subcommand)]
        cmd: ApprovalsCommand,
    },

    /// Read or change `$VIKRAM_HOME/config.json` (confinement mode, sandbox profile, permissions).
    Config {
        #[command(subcommand)]
        cmd: ConfigCommand,
    },

    /// Inspect the effective OS sandbox rules and inherited environment (read-only).
    Sandbox {
        #[command(subcommand)]
        cmd: SandboxCommand,
    },

    /// Inspect voice readiness, enroll the owner's voiceprint, or listen for one utterance.
    Voice {
        #[command(subcommand)]
        action: VoiceAction,
    },

    /// Manage the default-on Cactus Compute local inference plugin and models.
    Cactus {
        #[command(subcommand)]
        action: CactusAction,
    },
}

#[derive(Debug, Subcommand)]
enum CactusAction {
    /// Show plugin enabled/mode state, engine library status, and model statuses.
    Status,
    /// Enable the Cactus plugin.
    Enable,
    /// Disable the Cactus plugin.
    Disable,
    /// Set Cactus download/loading mode (`on_demand`, `all`, `off`).
    Mode {
        /// Policy mode: on_demand | all | off.
        mode: String,
    },
    /// Toggle individual or all Cactus models (`on` or `off`).
    Model {
        /// Action: on | off.
        #[arg(value_enum)]
        action: CactusModelToggle,
        /// Model slug (`whistle`, `mirage`, `needle3`, or `all`).
        slug: Option<String>,
        /// Toggle all known models.
        #[arg(long)]
        all: bool,
    },
    /// Download the Cactus engine and weights (`whistle`, `mirage`, `needle3`, or `all`).
    Pull {
        /// Target model slug (`whistle`, `mirage`, `needle3`, or `all`).
        #[arg(default_value = "all")]
        slug: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CactusModelToggle {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
enum VoiceAction {
    /// Probe mic, ASR, TTS, and playback readiness.
    Status,
    /// Record one utterance, transcribe it, and optionally run it as a turn.
    Listen {
        /// Maximum recording duration in milliseconds.
        #[arg(long, default_value_t = 10_000)]
        max_ms: u64,
        /// Run the transcribed utterance as an agent turn.
        #[arg(long)]
        run: bool,
    },
    /// Record your voice samples and save an owner voiceprint for speaker ID.
    Enroll {
        /// Number of valid utterances to record (1-20).
        #[arg(long, default_value_t = 3)]
        samples: usize,
        /// Maximum recording duration per sample in milliseconds (1000-60000).
        #[arg(long, default_value_t = 4000)]
        max_ms: u64,
        /// Where to write the voiceprint JSON (defaults to voice_id_enrollment or
        /// <vikram home>/voiceid/owner.json).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Overwrite an existing voiceprint.
        #[arg(long)]
        force: bool,
    },
    /// Inspect or change voice.json settings (eagerness, engine, language, barge, wake, ...).
    Config {
        #[command(subcommand)]
        action: VoiceConfigAction,
    },
    /// Download or list local voice models.
    Model {
        #[command(subcommand)]
        action: VoiceModelAction,
    },
}

#[derive(Debug, Subcommand)]
enum VoiceModelAction {
    /// Pull TinyASR model files (`tinyasr` or `tinyasr-all` for all five files, or
    /// `tinyasr-en`, `tinyasr-hi`, `tinyasr-vad`, `tinyasr-lid`, `tinyasr-par`), or an
    /// optional wavo hub model by name (e.g. `whisper-base`, multilingual).
    Pull { name: String },
    /// List installed TinyASR model files and models already downloaded in the optional wavo cache.
    List,
}

#[derive(Debug, Subcommand)]
enum VoiceConfigAction {
    /// Print the full effective voice configuration.
    List,
    /// Print one setting, e.g. `eot_eagerness`.
    Get { key: String },
    /// Set one setting, e.g. `eot_eagerness patient` or `barge_in on`.
    Set { key: String, value: String },
}

#[derive(Debug, Subcommand)]
enum MemoryCommand {
    /// List MemFS files with sizes and line counts.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Search MemFS files and the knowledge graph.
    Search { query: String },
    /// Remove a MemFS file by relative path.
    Forget { target: String },
}

#[derive(Debug, Subcommand)]
enum SandboxCommand {
    /// Show the resolved sandbox filesystem/network rules for this workspace.
    Rules,
    /// Show the environment variables a sandboxed command would receive (values redacted).
    Env,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print one setting.
    Get {
        /// `confinement`, `sandbox`, or `permissions`.
        key: String,
    },
    /// Change one setting, e.g. `config set confinement sandbox`.
    Set {
        /// `confinement`, `sandbox`, or `permissions`.
        key: String,
        /// `none|sandbox|docker` for confinement, `off|build|strict` for sandbox,
        /// posture names for permissions.
        value: String,
    },
    /// List every setting stored in `config.json`.
    List,
}

#[derive(Debug, Subcommand)]
enum ApprovalsCommand {
    /// List active permanent tool approval rules.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Clear all active permanent tool approval rules.
    Clear,
    /// Revoke the permanent approval rule for a specific tool.
    Revoke { tool: String },
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List recent sessions.
    List {
        /// Maximum number of sessions to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,

        #[arg(long)]
        json: bool,
    },
    /// Show a session summary, state, and recent events.
    Show {
        /// Session id to inspect.
        id: String,
    },
    /// Print the latest durable report for a session as JSON.
    Report {
        /// Session id whose report to print.
        id: String,
    },
    /// Export one session as a canonical, secret-free JSON bundle.
    Export {
        /// Session id to export.
        id: String,
        /// Destination path for the bundle (must not be a symlink).
        #[arg(long)]
        output: PathBuf,
    },
    /// Delete a persisted session and its related rows.
    Delete {
        /// Session id to delete.
        id: String,
    },
    /// Rewind a session's history/state to a target step (or latest checkpoint).
    Rewind {
        /// Session id to rewind.
        id: String,
        /// Step sequence to rewind to (inclusive). Defaults to the latest checkpoint.
        #[arg(long)]
        step: Option<u64>,
    },
    /// Branch a session into a new session id, copying history/state.
    Branch {
        /// Source session id to branch from.
        id: String,
        /// New session id to create.
        new_id: String,
        /// Step sequence to branch from (inclusive). Defaults to full history.
        #[arg(long)]
        from_step: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum CronCommand {
    /// Add a recurring cron/interval (`*/15 * * * *`, `@every 5m`) or one-shot (`in 10m`) job.
    Add {
        name: String,
        schedule: String,
        prompt: String,
        #[arg(long)]
        bot: Option<String>,
    },
    /// List scheduled jobs.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Remove a scheduled job by id or name.
    Remove { id: String },
    /// Enable a scheduled job.
    Enable { id: String },
    /// Disable a scheduled job.
    Disable { id: String },
    /// Trigger a scheduled job immediately and stream its run.
    Run { id: String },
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// List discovered skills.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show full instructions for a discovered skill.
    Show {
        name: String,

        #[arg(long)]
        json: bool,
    },
    /// Create a SKILL.md skill under .vikram/skills/ or ~/.vikram/skills/.
    Create {
        name: String,
        #[arg(long)]
        description: String,
        #[arg(long)]
        globs: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        global: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PluginsCommand {
    /// List verified signed Wasm plugins and any verification warnings.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Scaffold and Ed25519-sign a sandboxed Wasm plugin (v1 hooks or v2 ABI).
    Init {
        name: String,
        #[arg(long, default_value = "PreToolUse,PostToolUse")]
        hooks: String,
        #[arg(long)]
        global: bool,
        /// Plugin ABI version: 1 (legacy hooks) or 2 (registration/capability ABI).
        #[arg(long, default_value_t = 1)]
        api_version: u32,
    },
    /// Verify and execute a signed Wasm plugin's first declared hook/event.
    Verify { name: String },
    /// Reload plugins from disk into the live catalog without restarting.
    Reload,
    /// Sign a built Wasm plugin artifact and write manifest.json + public key.
    Sign {
        name: String,
        /// Path to the built .wasm module.
        #[arg(long)]
        wasm: std::path::PathBuf,
        /// Ed25519 signing key hex (32 bytes). Generated and stored when omitted.
        #[arg(long)]
        key: Option<String>,
        #[arg(long, default_value_t = 2)]
        api_version: u32,
        /// Comma-separated capabilities: tools,skills,commands,agents,config,events
        #[arg(long, default_value = "tools,skills,commands,agents,config,events")]
        capabilities: String,
        /// Comma-separated host capabilities (fs.read, fs.list, fs.write, host.info)
        #[arg(long, default_value = "")]
        host_capabilities: String,
        /// Installed under $VIKRAM_HOME/plugins instead of the workspace.
        #[arg(long)]
        global: bool,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// List configured MCP servers and discovered deferred tool counts.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add or update a stdio or HTTP MCP server entry in mcp.json.
    Add {
        name: String,
        #[arg(long)]
        command: Option<String>,
        #[arg(long = "arg")]
        args: Vec<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        global: bool,
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        #[arg(long = "header", value_name = "KEY=VALUE")]
        headers: Vec<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long = "startup-timeout")]
        startup_timeout: Option<u64>,
        #[arg(long = "catalog-timeout")]
        catalog_timeout: Option<u64>,
        #[arg(long = "execution-timeout")]
        execution_timeout: Option<u64>,
        #[arg(long)]
        protocol: Option<String>,
        #[arg(long = "no-codemode")]
        no_codemode: bool,
        /// Accepted for config parity; no-op because pooled connections require the
        /// modern `2026-07-28` protocol, which this runtime does not support.
        #[arg(long)]
        pool: bool,
        #[arg(long = "type", value_name = "local|remote|stdio|http")]
        transport_type: Option<String>,
    },
    /// Remove an MCP server entry from mcp.json.
    Remove {
        name: String,
        #[arg(long)]
        global: bool,
    },
    /// Trust this (or the given) workspace's `.vikram/mcp.json` for loading.
    Trust { path: Option<String> },
    /// Revoke trust for this (or the given) workspace's `.vikram/mcp.json`.
    Untrust { path: Option<String> },
    /// Invoke a tool on a configured external MCP server (`tools/call`).
    Call {
        server: String,
        tool: String,
        #[arg(long, default_value = "{}")]
        input: String,
    },
}

#[derive(Debug, Subcommand)]
enum ProviderCommand {
    /// List built-in presets and custom/local providers with key & active status.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add or update a custom/local OpenAI-compatible or Anthropic provider.
    Add {
        id: String,
        #[arg(long)]
        base_url: String,
        #[arg(long, default_value = "openai")]
        kind: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long = "header")]
        headers: Vec<String>,
    },
    /// Remove a custom provider from providers.json.
    Remove { id: String },
    /// Store an API key securely in $VIKRAM_HOME/.env (0600 permissions).
    Auth {
        id: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        key_env: Option<String>,
    },
    /// Set the active provider (and optional default model) in $VIKRAM_HOME/config.json.
    Use {
        id: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Fetch live available models from the active or specified provider's /models endpoint.
    Models { id: Option<String> },
}

#[derive(Debug, Subcommand)]
enum BotCommand {
    /// List saved bots.
    List {
        #[arg(long)]
        json: bool,
    },

    /// Create or update a bot.
    Create {
        name: String,

        /// Short role label, e.g. reviewer or devops.
        #[arg(long, default_value = "specialist")]
        role: String,

        /// Standing instructions bound into the bot's immutable prefix.
        #[arg(long)]
        soul: String,

        /// Preferred model for this bot.
        #[arg(long)]
        model: Option<String>,

        /// Comma-separated allowlist of tool names (default: all core tools).
        #[arg(long)]
        tools: Option<String>,
    },

    /// Run a bot against an objective.
    Run {
        name: String,
        objective: String,

        /// Run inside an isolated git worktree.
        #[arg(long)]
        worktree: bool,

        /// Maximum LLM steps (default: unlimited).
        #[arg(long)]
        max_steps: Option<u32>,
    },

    /// Delete a bot.
    Delete { name: String },

    /// Show one bot's details.
    Show {
        name: String,

        #[arg(long)]
        json: bool,
    },

    /// Send a direct message from one bot to another (recorded, observable).
    Chat {
        from: String,
        to: String,
        message: String,
    },

    /// List recorded direct bot-to-bot messages.
    Chats {
        #[arg(long)]
        from: Option<String>,

        #[arg(long)]
        to: Option<String>,

        #[arg(long)]
        clear: bool,

        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HiveCommand {
    /// List saved hives.
    List {
        #[arg(long)]
        json: bool,
    },

    /// Create or update a hive.
    Create {
        name: String,

        #[arg(long, default_value = "")]
        description: String,

        /// Repeatable member: `bot:<bot_name>:<role>` or `subagent:<name>:<role>`.
        #[arg(long = "member", required = true)]
        members: Vec<String>,
    },

    /// Show a hive definition and recent blackboard messages.
    #[command(alias = "show")]
    Status {
        name: String,

        #[arg(long)]
        json: bool,
    },

    /// Delete a hive.
    Delete { name: String },

    /// Open (or create) a bot lounge where all bots can chat directly.
    Lounge {
        #[arg(default_value = "")]
        name: String,
    },

    /// Execute a hive mission.
    Run {
        name: String,

        /// Acceptance criteria handed to the adversarial verifier.
        #[arg(long, default_value = "")]
        acceptance: String,

        /// Repeatable task: `<id>:<member_id>:<prompt>`.
        #[arg(long = "task", required = true)]
        tasks: Vec<String>,

        /// Repeatable dependency: `<task_id>:<dep1,dep2>`.
        #[arg(long = "after")]
        deps: Vec<String>,

        /// Branch the integrator merges verified work into.
        #[arg(long, default_value = "vikram-hive")]
        target_branch: String,

        /// Skip the `cargo check` workspace gate before merging.
        #[arg(long)]
        no_verify: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TicketsCommand {
    /// List workspace tickets.
    List {
        #[arg(long)]
        status: Option<String>,

        #[arg(long)]
        priority: Option<String>,

        #[arg(long)]
        assignee: Option<String>,

        #[arg(long)]
        json: bool,

        #[arg(long)]
        limit: Option<usize>,

        #[arg(long)]
        sort: Option<String>,
    },

    /// Show one ticket.
    Show {
        id: String,

        #[arg(long)]
        json: bool,
    },

    /// Create a new ticket.
    New {
        title: String,

        #[arg(long, default_value = "medium")]
        priority: String,

        #[arg(long)]
        assignee: Option<String>,
    },

    /// Assign a ticket to a bot/agent.
    Assign { id: String, assignee: String },

    /// Update ticket status/priority/assignee.
    Update {
        id: String,

        #[arg(long)]
        status: Option<String>,

        #[arg(long)]
        priority: Option<String>,

        #[arg(long)]
        assignee: Option<String>,
    },

    /// Add a comment to a ticket.
    Comment { id: String, text: String },

    /// Delete a ticket.
    Delete { id: String },

    /// Export all tickets to a JSON file.
    Export { path: String },

    /// Search tickets by title/text.
    Search { query: String },

    /// Show ticket counts by status and priority.
    Stats,
}

fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = Cli::parse();
    if let Some(raw) = cli.profile.as_deref() {
        let vikram_home = std::env::var_os("VIKRAM_HOME");
        let user_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let home = match vikram_os::profile::resolve_profile_home(
            raw,
            vikram_home.as_deref(),
            user_home.as_deref(),
        ) {
            Ok(home) => home,
            Err(err) => exit_with(vikram_os::OsError::Config(err)),
        };
        // SAFETY: parsed before the tokio runtime is built, so no other thread can read
        // the environment concurrently.
        unsafe { std::env::set_var("VIKRAM_HOME", &home) };
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => exit_with(vikram_os::OsError::Io(err)),
    };
    runtime.block_on(async_main(cli));
}

async fn async_main(cli: Cli) {
    if let Some(attach_url) = cli.attach.as_deref() {
        if let Some(cmd) = &cli.command
            && !matches!(cmd, Command::Tui)
        {
            exit_with(vikram_os::OsError::Config(
                "--attach cannot be combined with subcommands".to_owned(),
            ));
        }
        if let Err(err) = vikram_os::attach::attach_and_report(attach_url).await {
            exit_with(err);
        }
        return;
    }

    let data_dir = cli
        .data_dir
        .clone()
        .unwrap_or_else(|| cli.workspace.join(".vikram"));

    let command = cli.command.unwrap_or(Command::Tui);

    // Confinement is a setting, not a flag default: a user who never chose a mode gets
    // asked once (when a terminal is present) and the answer is remembered.
    let home = vikram_home_dir();
    let runs_agent = runs_agent_commands(&command);
    let resolution =
        match vikram_os::settings::resolve(cli.confinement.as_deref(), home.as_deref(), runs_agent)
        {
            Ok(resolution) => resolution,
            Err(err) => exit_with(vikram_os::OsError::Config(err)),
        };
    let confinement = resolution.mode;
    if runs_agent {
        vikram_os::settings::announce_default(&resolution);
    }

    // Same one-time-question treatment for the permission posture. The two resolutions are
    // independent: neither reads the other.
    let permissions_resolution = match vikram_os::settings::resolve_permissions(
        cli.permissions.as_deref(),
        home.as_deref(),
        runs_agent,
    ) {
        Ok(resolution) => resolution,
        Err(err) => exit_with(vikram_os::OsError::Config(err)),
    };
    let permissions = permissions_resolution.posture;
    if runs_agent {
        vikram_os::settings::announce_default_permissions(&permissions_resolution);
    }
    let thinking = match home.as_deref() {
        Some(home) => match vikram_os::settings::configured_thinking(home) {
            Ok(mode) => mode,
            Err(err) => exit_with(vikram_os::OsError::Config(err)),
        },
        None => vikram_loop::ReasoningMode::default(),
    };
    let base_policy = TurnPolicyConfig {
        permissions,
        reasoning: thinking,
        ..TurnPolicyConfig::default()
    };
    let requested_profile = match parse_sandbox_profile(&cli.sandbox) {
        Ok(profile) => profile,
        Err(err) => exit_with(err),
    };
    let sandbox = match effective_profile(confinement, requested_profile) {
        Ok(profile) => profile,
        Err(err) => exit_with(err),
    };
    if runs_agent && confinement == ConfinementMode::None {
        eprintln!(
            "warning: confinement disabled — commands run with full host authority and can \
             reach the network and the rest of $HOME"
        );
    }

    match command {
        Command::Tui => {
            let (provider, provider_label, model_label) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let swappable = std::sync::Arc::new(vikram_providers::SwappableProvider::new(provider));
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                std::sync::Arc::clone(&swappable) as std::sync::Arc<dyn vikram_loop::Provider>,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res =
                commands::run_tui_swappable(&app, &provider_label, &model_label, swappable).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Run {
            prompt,
            images,
            max_steps,
            no_verify,
            session,
            continue_session,
            files,
            json,
            output_format,
            verify_command,
        } => {
            let output_format = match commands::resolve_run_output_format(output_format, json) {
                Ok(format) => format,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(vikram_os::exit_policy::ExitCode::InvalidInvocation.code());
                }
            };
            let prompt = match commands::build_run_prompt(&prompt, &files) {
                Ok(prompt) => prompt,
                Err(err) => exit_with(err),
            };
            let attachments = match commands::load_image_attachments(&images) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let verify: Option<std::sync::Arc<dyn vikram_loop::VerifyRunner>> = if no_verify {
                None
            } else if let Some(command) = verify_command {
                Some(std::sync::Arc::new(CommandVerifyRunner::new(
                    sandbox, command,
                )))
            } else {
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox)))
            };
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                provider,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                verify.clone(),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let session_id =
                match commands::resolve_run_session(&app.store, session, continue_session).await {
                    Ok(id) => id,
                    Err(err) => {
                        app.shutdown().await;
                        exit_with(err);
                    }
                };
            let res = commands::run_app_prompt_with_options(
                &app,
                commands::RunOptions {
                    prompt: &prompt,
                    images: &attachments,
                    max_steps,
                    session_id,
                    output_format,
                    verify_runner: verify,
                    cancel: None,
                },
            )
            .await;
            app.shutdown().await;
            match res {
                Ok(result) => {
                    if output_format == commands::RunOutputFormat::Json {
                        match serde_json::to_string_pretty(&result.report.to_json()) {
                            Ok(out) => write_stdout_line(&out),
                            Err(err) => exit_with(err.into()),
                        }
                    }
                    let code = vikram_os::exit_policy::exit_code_for_outcome(
                        result.report.outcome.as_ref(),
                        result.timed_out,
                    );
                    if code != vikram_os::exit_policy::ExitCode::Success {
                        std::process::exit(code.code());
                    }
                }
                Err(err) => exit_with(err),
            }
        }
        Command::Chat { max_steps } => {
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let swappable = std::sync::Arc::new(vikram_providers::SwappableProvider::new(provider));
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                std::sync::Arc::clone(&swappable) as std::sync::Arc<dyn vikram_loop::Provider>,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res = commands::chat(&app, max_steps, Some(swappable)).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Serve { bind, token } => {
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                provider,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res = commands::serve(&app, &bind, token).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Web { bind, token, open } => {
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                provider,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res = commands::web(&app, bind, token, open).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Acp => {
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                provider,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res = commands::acp(&app).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Cron {
            cmd: CronCommand::Run { id },
        } => {
            let (provider, _, _) = match resolve_provider(
                cli.provider.as_deref(),
                cli.model.as_deref(),
                cli.base_url.as_deref(),
            ) {
                Ok(v) => v,
                Err(err) => exit_with(err),
            };
            let app = match VikramOsApp::open_with_options(
                &cli.workspace,
                &data_dir,
                provider,
                sandbox,
                cli.allow_code_mode,
                base_policy.clone(),
                Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
            )
            .await
            {
                Ok(app) => app,
                Err(err) => exit_with(err),
            };
            let res = commands::cron_run_now(&app, &id).await;
            app.shutdown().await;
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Provider { cmd } => {
            let res = match cmd {
                ProviderCommand::List { json } => commands::provider_list(json),
                ProviderCommand::Add {
                    id,
                    base_url,
                    kind,
                    name,
                    key_env,
                    api_key,
                    model,
                    headers,
                } => commands::provider_add(
                    &id,
                    &base_url,
                    &kind,
                    name.as_deref(),
                    key_env.as_deref(),
                    api_key.as_deref(),
                    model.as_deref(),
                    &headers,
                ),
                ProviderCommand::Remove { id } => commands::provider_remove(&id),
                ProviderCommand::Auth { id, key, key_env } => {
                    commands::provider_auth(&id, &key, key_env.as_deref())
                }
                ProviderCommand::Use { id, model } => commands::provider_use(&id, model.as_deref()),
                ProviderCommand::Models { id } => commands::provider_models(id.as_deref()).await,
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Init { dir } => {
            let target = dir.unwrap_or(cli.workspace);
            if let Err(err) = commands::init(&target) {
                exit_with(err);
            }
            let mut stdin = std::io::stdin().lock();
            let mut stdout = std::io::stdout().lock();
            if let Err(err) = vikram_os::settings::onboard(
                cli.confinement.as_deref(),
                home.as_deref(),
                &mut stdin,
                &mut stdout,
            ) {
                exit_with(vikram_os::OsError::Config(err));
            }
            if let Err(err) = vikram_os::settings::onboard_permissions(
                cli.permissions.as_deref(),
                home.as_deref(),
                &mut stdin,
                &mut stdout,
            ) {
                exit_with(vikram_os::OsError::Config(err));
            }
        }
        Command::Setup => {
            let mut stdin = std::io::stdin().lock();
            let mut stdout = std::io::stdout().lock();
            if let Err(err) = vikram_os::settings::setup_menu(
                cli.confinement.as_deref(),
                cli.permissions.as_deref(),
                home.as_deref(),
                &mut stdin,
                &mut stdout,
            ) {
                exit_with(vikram_os::OsError::Config(err));
            }
        }
        Command::Config { cmd } => {
            let Some(home) = home.as_deref() else {
                exit_with(vikram_os::OsError::Config(
                    "cannot determine VIKRAM_HOME directory; set VIKRAM_HOME".to_owned(),
                ));
            };
            let result = match cmd {
                ConfigCommand::Get { key } => commands::config_get(home, &key),
                ConfigCommand::Set { key, value } => commands::config_set(home, &key, &value),
                ConfigCommand::List => commands::config_list(home),
            };
            if let Err(err) = result {
                exit_with(err);
            }
        }
        Command::Sandbox { cmd } => {
            let result = match cmd {
                SandboxCommand::Rules => commands::sandbox_rules(&cli.workspace, sandbox),
                SandboxCommand::Env => commands::sandbox_env(&cli.workspace, sandbox),
            };
            if let Err(err) = result {
                exit_with(err);
            }
        }
        Command::Voice {
            action: VoiceAction::Status,
        } => {
            if let Err(err) = commands::voice_status().await {
                exit_with(err);
            }
        }
        Command::Voice {
            action: VoiceAction::Config { action },
        } => {
            let res = match action {
                VoiceConfigAction::List => commands::voice_config_list(),
                VoiceConfigAction::Get { key } => commands::voice_config_get(&key),
                VoiceConfigAction::Set { key, value } => commands::voice_config_set(&key, &value),
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Voice {
            action: VoiceAction::Model { action },
        } => {
            let res = match action {
                VoiceModelAction::Pull { name } => commands::voice_model_pull(&name).await,
                VoiceModelAction::List => commands::voice_model_list(),
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Voice {
            action:
                VoiceAction::Enroll {
                    samples,
                    max_ms,
                    output,
                    force,
                },
        } => {
            if let Err(err) =
                commands::voice_enroll(samples, max_ms, output.as_deref(), force).await
            {
                exit_with(err);
            }
        }
        Command::Cactus { action } => {
            let res = match action {
                CactusAction::Status => commands::cactus_status().await,
                CactusAction::Enable => commands::cactus_set_enabled(true).await,
                CactusAction::Disable => commands::cactus_set_enabled(false).await,
                CactusAction::Mode { mode } => commands::cactus_set_mode(&mode).await,
                CactusAction::Model { action, slug, all } => {
                    commands::cactus_set_model(
                        action == CactusModelToggle::On,
                        slug.as_deref(),
                        all,
                    )
                    .await
                }
                CactusAction::Pull { slug } => commands::cactus_pull(&slug).await,
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Completions { shell } => {
            commands::completions(shell, &mut Cli::command());
        }
        Command::Desktop { build, web } => {
            if web {
                let (provider, _, _) = match resolve_provider(
                    cli.provider.as_deref(),
                    cli.model.as_deref(),
                    cli.base_url.as_deref(),
                ) {
                    Ok(v) => v,
                    Err(err) => exit_with(err),
                };
                let app = match VikramOsApp::open_with_options(
                    &cli.workspace,
                    &data_dir,
                    provider,
                    sandbox,
                    cli.allow_code_mode,
                    base_policy.clone(),
                    Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
                )
                .await
                {
                    Ok(app) => app,
                    Err(err) => exit_with(err),
                };
                let bind: std::net::SocketAddr = "127.0.0.1:4096".parse().expect("loopback addr");
                let res = commands::web(&app, bind, None, true).await;
                app.shutdown().await;
                if let Err(err) = res {
                    exit_with(err);
                }
            } else if let Err(err) = commands::desktop(&cli.workspace, build) {
                exit_with(err);
            }
        }
        Command::Memory { cmd } => {
            let res = match cmd {
                MemoryCommand::List { json } => commands::memory_list(&data_dir, json).await,
                MemoryCommand::Search { query } => commands::memory_search(&data_dir, &query).await,
                MemoryCommand::Forget { target } => {
                    commands::memory_forget(&data_dir, &target).await
                }
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Approvals { cmd } => {
            let res = match cmd {
                ApprovalsCommand::List { json } => commands::approvals_list(&data_dir, json).await,
                ApprovalsCommand::Clear => commands::approvals_clear(&data_dir).await,
                ApprovalsCommand::Revoke { tool } => {
                    commands::approvals_revoke(&data_dir, &tool).await
                }
            };
            if let Err(err) = res {
                exit_with(err);
            }
        }
        Command::Gateway { action } => {
            if let Some(action) = action {
                if let Err(err) = vikram_gateway_host::gateway_config::run(action) {
                    exit_with(vikram_os::OsError::Config(err));
                }
            } else {
                let mut config = match vikram_runtime::Config::load_in_workspace(&cli.workspace) {
                    Ok(config) => config,
                    Err(err) => {
                        eprintln!("vikram: using default runtime config: {err}");
                        vikram_runtime::Config::default()
                    }
                };
                config.workspace_root = Some(cli.workspace.clone());
                config.mode = vikram_contracts::PermissionMode::parse(permissions.as_str())
                    .unwrap_or_default();
                if let Some(model) = cli.model.clone() {
                    config.model = model;
                }
                if let Some(base_url) = cli.base_url.clone() {
                    config.base_url = base_url;
                }
                if let Some(provider) = cli.provider.clone() {
                    config.provider = provider;
                }
                if let Err(err) = vikram_gateway_host::run(config).await {
                    exit_with(vikram_os::OsError::Config(err));
                }
            }
        }
        other_cmd => {
            let pre_fixes = if matches!(&other_cmd, Command::Doctor { fix: true }) {
                match commands::apply_doctor_fixes(&data_dir, vikram_home_dir().as_deref()) {
                    Ok(actions) => actions,
                    Err(err) => exit_with(err),
                }
            } else {
                Vec::new()
            };

            // Run commands execute on the NEW loop's full wiring (VikramOsApp:
            // full tool registry incl. bot/hive/memory/cron/MCP tools, coordinator,
            // hooks, verify runner). CRUD/info commands below use the same
            // VikramOsApp type opened kernel-only and keep working without credentials.
            let full_run_cmd = matches!(
                &other_cmd,
                Command::Subagent { .. }
                    | Command::Bot {
                        cmd: BotCommand::Run { .. }
                    }
                    | Command::Hive {
                        cmd: HiveCommand::Run { .. }
                    }
                    | Command::Voice {
                        action: VoiceAction::Listen { run: true, .. }
                    }
                    | Command::Companion { .. }
            );
            if full_run_cmd {
                let (provider, _, _) = match resolve_provider(
                    cli.provider.as_deref(),
                    cli.model.as_deref(),
                    cli.base_url.as_deref(),
                ) {
                    Ok(v) => v,
                    Err(err) => exit_with(err),
                };
                let app = match VikramOsApp::open_with_options(
                    &cli.workspace,
                    &data_dir,
                    provider,
                    sandbox,
                    cli.allow_code_mode,
                    base_policy.clone(),
                    Some(std::sync::Arc::new(CargoCheckRunner::new(sandbox))),
                )
                .await
                {
                    Ok(app) => app,
                    Err(err) => exit_with(err),
                };
                let result = match other_cmd {
                    Command::Subagent {
                        objective,
                        name,
                        worktree,
                        max_steps,
                    } => commands::subagent(&app, &name, &objective, worktree, max_steps).await,
                    Command::Bot {
                        cmd:
                            BotCommand::Run {
                                name,
                                objective,
                                worktree,
                                max_steps,
                            },
                    } => commands::bot_run(&app, &name, &objective, worktree, max_steps).await,
                    Command::Hive {
                        cmd:
                            HiveCommand::Run {
                                name,
                                acceptance,
                                tasks,
                                deps,
                                target_branch,
                                no_verify,
                            },
                    } => {
                        commands::hive_run(
                            &app,
                            &name,
                            &acceptance,
                            &tasks,
                            &deps,
                            &target_branch,
                            !no_verify,
                        )
                        .await
                    }
                    Command::Voice {
                        action: VoiceAction::Listen { max_ms, run },
                    } => commands::voice_listen(&app, max_ms, run).await,
                    Command::Companion {
                        mode,
                        form,
                        look,
                        bind,
                        token,
                        no_voice,
                    } => {
                        commands::companion(
                            &app,
                            &mode,
                            &form,
                            look.as_deref(),
                            &bind,
                            token.as_deref(),
                            !no_voice,
                        )
                        .await
                    }
                    _ => Ok(()),
                };
                app.shutdown().await;
                if let Err(err) = result {
                    exit_with(err);
                }
                return;
            }

            // Kernel-only path (no provider credentials required): CRUD/info commands.
            {
                let app = match VikramOsApp::open_kernel_only(
                    cli.workspace.clone(),
                    data_dir.clone(),
                    sandbox,
                )
                .await
                {
                    Ok(app) => app,
                    Err(err) => exit_with(err),
                };
                let result = match other_cmd {
                    Command::Doctor { .. } => commands::doctor_with_fixes(&app, &pre_fixes).await,
                    Command::Setup => Ok(()),
                    Command::Bot { cmd } => match cmd {
                        BotCommand::List { json } => commands::bot_list(&app, json).await,
                        BotCommand::Create {
                            name,
                            role,
                            soul,
                            model,
                            tools,
                        } => commands::bot_create(&app, &name, &role, &soul, model, tools).await,
                        BotCommand::Delete { name } => commands::bot_delete(&app, &name).await,
                        BotCommand::Show { name, json } => {
                            commands::bot_show(&app, &name, json).await
                        }
                        BotCommand::Chat { from, to, message } => {
                            commands::bot_chat(&app, &from, &to, &message).await
                        }
                        BotCommand::Chats {
                            from,
                            to,
                            clear,
                            json,
                        } => {
                            if clear {
                                commands::bot_chats_clear(&app).await
                            } else {
                                commands::bot_chats(&app, from.as_deref(), to.as_deref(), json)
                                    .await
                            }
                        }
                        BotCommand::Run { .. } => unreachable!(),
                    },
                    Command::Hive { cmd } => match cmd {
                        HiveCommand::List { json } => commands::hive_list(&app, json).await,
                        HiveCommand::Create {
                            name,
                            description,
                            members,
                        } => commands::hive_create(&app, &name, &description, &members).await,
                        HiveCommand::Status { name, json } => {
                            commands::hive_show(&app, &name, json).await
                        }
                        HiveCommand::Delete { name } => commands::hive_delete(&app, &name).await,
                        HiveCommand::Lounge { name } => commands::hive_lounge(&app, &name).await,
                        HiveCommand::Run { .. } => unreachable!(),
                    },
                    Command::Tickets { cmd } => match cmd {
                        TicketsCommand::List {
                            status,
                            priority,
                            assignee,
                            json,
                            limit,
                            sort,
                        } => {
                            commands::tickets_list(
                                &app,
                                status.as_deref(),
                                priority.as_deref(),
                                assignee.as_deref(),
                                json,
                                limit,
                                sort.as_deref(),
                            )
                            .await
                        }
                        TicketsCommand::Show { id, json } => {
                            commands::tickets_show(&app, &id, json).await
                        }
                        TicketsCommand::New {
                            title,
                            priority,
                            assignee,
                        } => {
                            commands::tickets_new(&app, &title, &priority, assignee.as_deref())
                                .await
                        }
                        TicketsCommand::Assign { id, assignee } => {
                            commands::tickets_assign(&app, &id, &assignee).await
                        }
                        TicketsCommand::Update {
                            id,
                            status,
                            priority,
                            assignee,
                        } => {
                            commands::tickets_update(
                                &app,
                                &id,
                                status.as_deref(),
                                priority.as_deref(),
                                assignee.as_deref(),
                            )
                            .await
                        }
                        TicketsCommand::Comment { id, text } => {
                            commands::tickets_comment(&app, &id, &text).await
                        }
                        TicketsCommand::Delete { id } => commands::tickets_delete(&app, &id).await,
                        TicketsCommand::Export { path } => {
                            commands::tickets_export(&app, &path).await
                        }
                        TicketsCommand::Search { query } => {
                            commands::tickets_search(&app, &query).await
                        }
                        TicketsCommand::Stats => commands::tickets_stats(&app).await,
                    },
                    Command::Presence {
                        utterance,
                        session,
                        ambient,
                    } => commands::presence(&app, &session, &utterance, ambient.as_deref()).await,
                    Command::Dream { session } => commands::dream(&app, &session).await,
                    Command::Cron { cmd } => match cmd {
                        CronCommand::Add {
                            name,
                            schedule,
                            prompt,
                            bot,
                        } => commands::cron_add(&app, &name, &schedule, &prompt, bot).await,
                        CronCommand::List { json } => commands::cron_list(&app, json).await,
                        CronCommand::Remove { id } => commands::cron_remove(&app, &id).await,
                        CronCommand::Enable { id } => {
                            commands::cron_set_enabled(&app, &id, true).await
                        }
                        CronCommand::Disable { id } => {
                            commands::cron_set_enabled(&app, &id, false).await
                        }
                        CronCommand::Run { .. } => unreachable!(),
                    },
                    Command::Skills { cmd } => match cmd {
                        SkillsCommand::List { json } => commands::skills_list(&app, json),
                        SkillsCommand::Show { name, json } => {
                            commands::skills_show(&app, &name, json).await
                        }
                        SkillsCommand::Create {
                            name,
                            description,
                            globs,
                            body,
                            global,
                        } => commands::skills_create(
                            &app,
                            &name,
                            &description,
                            globs.as_deref(),
                            body.as_deref(),
                            global,
                        ),
                    },
                    Command::Plugins { cmd } => match cmd {
                        PluginsCommand::List { json } => commands::plugins_list(&app, json),
                        PluginsCommand::Init {
                            name,
                            hooks,
                            global,
                            api_version,
                        } => commands::plugins_init(&app, &name, &hooks, global, api_version),
                        PluginsCommand::Verify { name } => commands::plugins_verify(&app, &name),
                        PluginsCommand::Reload => commands::plugins_reload(&app),
                        PluginsCommand::Sign {
                            name,
                            wasm,
                            key,
                            api_version,
                            capabilities,
                            host_capabilities,
                            global,
                        } => commands::plugins_sign(
                            &app,
                            &name,
                            &wasm,
                            key.as_deref(),
                            api_version,
                            &capabilities,
                            &host_capabilities,
                            global,
                        ),
                    },
                    Command::Mcp { cmd } => match cmd {
                        McpCommand::List { json } => commands::mcp_list(&app, json).await,
                        McpCommand::Add {
                            name,
                            command,
                            args,
                            url,
                            global,
                            env,
                            headers,
                            cwd,
                            timeout,
                            startup_timeout,
                            catalog_timeout,
                            execution_timeout,
                            protocol,
                            no_codemode,
                            pool,
                            transport_type,
                        } => commands::mcp_add(
                            &app,
                            &name,
                            &commands::McpAddOptions {
                                command,
                                args,
                                url,
                                global,
                                env,
                                headers,
                                cwd,
                                timeout_ms: timeout,
                                startup_timeout_ms: startup_timeout,
                                catalog_timeout_ms: catalog_timeout,
                                execution_timeout_ms: execution_timeout,
                                protocol,
                                no_codemode,
                                pool,
                                transport_type,
                            },
                        ),
                        McpCommand::Remove { name, global } => {
                            commands::mcp_remove(&app, &name, global)
                        }
                        McpCommand::Trust { path } => commands::mcp_trust(&app, path.as_deref()),
                        McpCommand::Untrust { path } => {
                            commands::mcp_untrust(&app, path.as_deref())
                        }
                        McpCommand::Call {
                            server,
                            tool,
                            input,
                        } => commands::mcp_call(&app, &server, &tool, &input).await,
                    },
                    Command::Sessions { cmd } => match cmd {
                        SessionsCommand::List { limit, json } => {
                            commands::sessions_list(&app, limit, json).await
                        }
                        SessionsCommand::Show { id } => commands::sessions_show(&app, &id).await,
                        SessionsCommand::Report { id } => {
                            commands::sessions_report(&app, &id).await
                        }
                        SessionsCommand::Export { id, output } => {
                            commands::sessions_export(&app, &id, &output).await
                        }
                        SessionsCommand::Delete { id } => {
                            commands::sessions_delete(&app, &id).await
                        }
                        SessionsCommand::Rewind { id, step } => {
                            commands::sessions_rewind(&app, &id, step).await
                        }
                        SessionsCommand::Branch {
                            id,
                            new_id,
                            from_step,
                        } => commands::sessions_branch(&app, &id, &new_id, from_step).await,
                    },
                    Command::Usage { limit, json } => commands::usage(&app, limit, json).await,
                    Command::Undo { id, list, limit } => {
                        commands::undo(&app, id.as_deref(), list, limit).await
                    }
                    Command::Rewind {
                        list,
                        capture,
                        restore,
                        diff,
                    } => {
                        let diff_pair = diff.as_deref().and_then(|v| match v {
                            [from, to] => Some((from.as_str(), to.as_str())),
                            _ => None,
                        });
                        commands::rewind(
                            &app,
                            list,
                            capture.as_deref(),
                            restore.as_deref(),
                            diff_pair,
                        )
                        .await
                    }
                    Command::Voice {
                        action: VoiceAction::Listen { max_ms, run },
                    } => commands::voice_listen(&app, max_ms, run).await,
                    Command::Voice {
                        action: VoiceAction::Status,
                    }
                    | Command::Voice {
                        action: VoiceAction::Config { .. },
                    }
                    | Command::Voice {
                        action: VoiceAction::Model { .. },
                    }
                    | Command::Voice {
                        action: VoiceAction::Enroll { .. },
                    }
                    | Command::Subagent { .. }
                    | Command::Provider { .. }
                    | Command::Init { .. }
                    | Command::Config { .. }
                    | Command::Sandbox { .. }
                    | Command::Completions { .. }
                    | Command::Memory { .. }
                    | Command::Approvals { .. }
                    | Command::Tui
                    | Command::Run { .. }
                    | Command::Chat { .. }
                    | Command::Serve { .. }
                    | Command::Web { .. }
                    | Command::Desktop { .. }
                    | Command::Companion { .. }
                    | Command::Acp
                    | Command::Cactus { .. }
                    | Command::Gateway { .. } => unreachable!(),
                };
                app.shutdown().await;
                if let Err(err) = result {
                    exit_with(err);
                }
            }
        }
    }
}

/// Commands that execute model-chosen commands on this machine.
///
/// Only these may ask the one-time confinement question: only they depend on the answer, and
/// prompting during `config`/`doctor` would be noise.
fn runs_agent_commands(command: &Command) -> bool {
    matches!(
        command,
        Command::Tui
            | Command::Run { .. }
            | Command::Chat { .. }
            | Command::Subagent { .. }
            | Command::Bot { .. }
            | Command::Hive { .. }
            | Command::Presence { .. }
            | Command::Dream { .. }
            | Command::Serve { .. }
            | Command::Web { .. }
            | Command::Gateway { action: None }
            | Command::Companion { .. }
            | Command::Acp
            | Command::Voice {
                action: VoiceAction::Listen { run: true, .. }
            }
    )
}

fn exit_with(err: vikram_os::OsError) -> ! {
    eprintln!("error: {err}");
    std::process::exit(vikram_os::exit_policy::exit_code_for_error(&err).code())
}

/// Writes one stdout line, mapping a closed stdout to the broken-pipe exit code.
fn write_stdout_line(text: &str) {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    match writeln!(stdout, "{text}") {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
            std::process::exit(vikram_os::exit_policy::ExitCode::BrokenPipe.code());
        }
        Err(err) => {
            eprintln!("error writing stdout: {err}");
            std::process::exit(vikram_os::exit_policy::ExitCode::InternalError.code());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_parses_session_continue_files_json_and_verify_command() {
        let cli = Cli::try_parse_from([
            "vikram",
            "run",
            "summarize",
            "--session",
            "custom-id",
            "--continue",
            "--file",
            "a.txt",
            "--file",
            "-",
            "--json",
            "--verify-command",
            "cargo test",
        ])
        .expect("flags should parse");

        let Some(Command::Run {
            prompt,
            session,
            continue_session,
            files,
            json,
            verify_command,
            no_verify,
            ..
        }) = cli.command
        else {
            panic!("expected run subcommand");
        };
        assert_eq!(prompt, "summarize");
        assert_eq!(session.as_deref(), Some("custom-id"));
        assert!(continue_session);
        assert_eq!(files, vec![PathBuf::from("a.txt"), PathBuf::from("-")]);
        assert!(json);
        assert_eq!(verify_command.as_deref(), Some("cargo test"));
        assert!(!no_verify);
    }

    #[test]
    fn run_parses_output_format_and_keeps_json_as_an_alias() {
        let cli = Cli::try_parse_from(["vikram", "run", "hi", "--output-format", "stream-json"])
            .expect("output format should parse");
        let Some(Command::Run {
            output_format,
            json,
            ..
        }) = cli.command
        else {
            panic!("expected run subcommand");
        };
        assert_eq!(output_format, Some(commands::RunOutputFormat::StreamJson));
        assert!(!json);

        let cli =
            Cli::try_parse_from(["vikram", "run", "hi", "--json"]).expect("--json should parse");
        let Some(Command::Run {
            output_format,
            json,
            ..
        }) = cli.command
        else {
            panic!("expected run subcommand");
        };
        assert_eq!(output_format, None);
        assert!(json);
        assert_eq!(
            commands::resolve_run_output_format(output_format, json).unwrap(),
            commands::RunOutputFormat::Json
        );

        Cli::try_parse_from(["vikram", "run", "hi", "--output-format", "yaml"])
            .expect_err("unknown output formats must be rejected");
    }

    #[test]
    fn cactus_subcommands_parse() {
        let cli = Cli::try_parse_from(["vikram-os", "cactus", "status"]).expect("cactus status");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Status
            })
        ));

        let cli = Cli::try_parse_from(["vikram-os", "cactus", "enable"]).expect("cactus enable");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Enable
            })
        ));

        let cli = Cli::try_parse_from(["vikram-os", "cactus", "disable"]).expect("cactus disable");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Disable
            })
        ));

        let cli = Cli::try_parse_from(["vikram-os", "cactus", "mode", "all"]).expect("cactus mode");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Mode { ref mode }
            }) if mode == "all"
        ));

        let cli = Cli::try_parse_from(["vikram-os", "cactus", "model", "off", "mirage"])
            .expect("cactus model off");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Model {
                    action: CactusModelToggle::Off,
                    slug: Some(ref slug),
                    all: false,
                }
            }) if slug == "mirage"
        ));

        let cli = Cli::try_parse_from(["vikram-os", "cactus", "model", "on", "--all"])
            .expect("cactus model on --all");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Model {
                    action: CactusModelToggle::On,
                    slug: None,
                    all: true,
                }
            })
        ));

        let cli =
            Cli::try_parse_from(["vikram-os", "cactus", "pull", "needle3"]).expect("cactus pull");
        assert!(matches!(
            cli.command,
            Some(Command::Cactus {
                action: CactusAction::Pull { ref slug }
            }) if slug == "needle3"
        ));
    }

    #[test]
    fn run_rejects_no_verify_with_verify_command() {
        let err = Cli::try_parse_from([
            "vikram",
            "run",
            "hi",
            "--no-verify",
            "--verify-command",
            "true",
        ])
        .expect_err("conflicting verification flags must be rejected");
        assert!(
            err.to_string().contains("cannot be used with"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn run_help_mentions_new_flags() {
        let mut cmd = Cli::command();
        let run = cmd
            .find_subcommand_mut("run")
            .expect("run subcommand exists");
        let help = run.render_long_help().to_string();
        for flag in [
            "--session",
            "--continue",
            "--file",
            "--json",
            "--verify-command",
        ] {
            assert!(help.contains(flag), "help is missing {flag}:\n{help}");
        }
    }

    #[test]
    fn sandbox_rules_and_env_parse() {
        let rules = Cli::try_parse_from(["vikram", "sandbox", "rules"]).expect("rules parse");
        assert!(matches!(
            rules.command,
            Some(Command::Sandbox {
                cmd: SandboxCommand::Rules
            })
        ));

        let env = Cli::try_parse_from([
            "vikram",
            "--sandbox",
            "build",
            "--workspace",
            "/tmp/ws",
            "sandbox",
            "env",
        ])
        .expect("env parse");
        assert_eq!(env.sandbox, "build");
        assert_eq!(env.workspace, PathBuf::from("/tmp/ws"));
        assert!(matches!(
            env.command,
            Some(Command::Sandbox {
                cmd: SandboxCommand::Env
            })
        ));
    }

    #[test]
    fn sessions_commands_parse() {
        let list = Cli::try_parse_from(["vikram", "sessions", "list"]).expect("list parse");
        match list.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::List { limit, json },
            }) => {
                assert_eq!(limit, 20);
                assert!(!json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let list_limit = Cli::try_parse_from(["vikram", "sessions", "list", "--limit", "5"])
            .expect("list --limit parse");
        match list_limit.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::List { limit, json },
            }) => {
                assert_eq!(limit, 5);
                assert!(!json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let show =
            Cli::try_parse_from(["vikram", "sessions", "show", "ses-123"]).expect("show parse");
        match show.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Show { id },
            }) => assert_eq!(id, "ses-123"),
            other => panic!("unexpected command: {other:?}"),
        }

        let delete =
            Cli::try_parse_from(["vikram", "sessions", "delete", "ses-123"]).expect("delete parse");
        match delete.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Delete { id },
            }) => assert_eq!(id, "ses-123"),
            other => panic!("unexpected command: {other:?}"),
        }

        let rewind =
            Cli::try_parse_from(["vikram", "sessions", "rewind", "ses-123"]).expect("rewind parse");
        match rewind.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Rewind { id, step },
            }) => {
                assert_eq!(id, "ses-123");
                assert_eq!(step, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let rewind_step =
            Cli::try_parse_from(["vikram", "sessions", "rewind", "ses-123", "--step", "7"])
                .expect("rewind --step parse");
        match rewind_step.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Rewind { id, step },
            }) => {
                assert_eq!(id, "ses-123");
                assert_eq!(step, Some(7));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let branch = Cli::try_parse_from(["vikram", "sessions", "branch", "ses-123", "ses-new"])
            .expect("branch parse");
        match branch.command {
            Some(Command::Sessions {
                cmd:
                    SessionsCommand::Branch {
                        id,
                        new_id,
                        from_step,
                    },
            }) => {
                assert_eq!(id, "ses-123");
                assert_eq!(new_id, "ses-new");
                assert_eq!(from_step, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let branch_from = Cli::try_parse_from([
            "vikram",
            "sessions",
            "branch",
            "ses-123",
            "ses-new",
            "--from-step",
            "3",
        ])
        .expect("branch --from-step parse");
        match branch_from.command {
            Some(Command::Sessions {
                cmd:
                    SessionsCommand::Branch {
                        id,
                        new_id,
                        from_step,
                    },
            }) => {
                assert_eq!(id, "ses-123");
                assert_eq!(new_id, "ses-new");
                assert_eq!(from_step, Some(3));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn sessions_report_subcommand_parses() {
        let parsed = Cli::try_parse_from(["vikram", "sessions", "report", "ses-123"])
            .expect("sessions report parse");
        match parsed.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Report { id },
            }) => assert_eq!(id, "ses-123"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn sessions_export_subcommand_parses() {
        let parsed = Cli::try_parse_from([
            "vikram",
            "sessions",
            "export",
            "ses-123",
            "--output",
            "bundle.json",
        ])
        .expect("sessions export parse");
        match parsed.command {
            Some(Command::Sessions {
                cmd: SessionsCommand::Export { id, output },
            }) => {
                assert_eq!(id, "ses-123");
                assert_eq!(output, PathBuf::from("bundle.json"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["vikram", "sessions", "export", "ses-123"]).is_err(),
            "--output must be required"
        );
    }

    #[test]
    fn profile_flag_parses_globally_before_and_after_subcommand() {
        let before = Cli::try_parse_from(["vikram", "--profile", "work", "doctor"])
            .expect("profile before subcommand");
        assert_eq!(before.profile.as_deref(), Some("work"));

        let after = Cli::try_parse_from(["vikram", "doctor", "--profile", "work"])
            .expect("profile after subcommand");
        assert_eq!(after.profile.as_deref(), Some("work"));

        let nested = Cli::try_parse_from([
            "vikram",
            "config",
            "get",
            "confinement",
            "--profile",
            "work",
        ])
        .expect("profile after nested subcommand");
        assert_eq!(nested.profile.as_deref(), Some("work"));
    }

    #[test]
    fn desktop_subcommand_parses() {
        let parsed = Cli::try_parse_from(["vikram", "desktop"]).expect("desktop should parse");
        assert!(matches!(
            parsed.command,
            Some(Command::Desktop {
                build: false,
                web: false
            })
        ));
        let build_parsed =
            Cli::try_parse_from(["vikram", "desktop", "--build"]).expect("desktop --build");
        assert!(matches!(
            build_parsed.command,
            Some(Command::Desktop {
                build: true,
                web: false
            })
        ));
        let web_parsed =
            Cli::try_parse_from(["vikram", "desktop", "--web"]).expect("desktop --web");
        assert!(matches!(
            web_parsed.command,
            Some(Command::Desktop {
                build: false,
                web: true
            })
        ));
    }

    #[test]
    fn rewind_list_subcommand_parses() {
        let parsed = Cli::try_parse_from(["vikram", "rewind", "--list"])
            .expect("rewind --list should parse");
        match parsed.command {
            Some(Command::Rewind {
                list,
                capture,
                restore,
                diff,
            }) => {
                assert!(list);
                assert!(capture.is_none());
                assert!(restore.is_none());
                assert!(diff.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rewind_capture_subcommand_parses() {
        let parsed = Cli::try_parse_from(["vikram", "rewind", "--capture"])
            .expect("rewind --capture should parse");
        match parsed.command {
            Some(Command::Rewind {
                list,
                capture,
                restore,
                diff,
            }) => {
                assert!(!list);
                assert_eq!(capture.as_deref(), Some(""));
                assert!(restore.is_none());
                assert!(diff.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let labeled = Cli::try_parse_from(["vikram", "rewind", "--capture", "before-refactor"])
            .expect("rewind --capture with label should parse");
        match labeled.command {
            Some(Command::Rewind { capture, .. }) => {
                assert_eq!(capture.as_deref(), Some("before-refactor"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rewind_restore_subcommand_parses() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let parsed = Cli::try_parse_from(["vikram", "rewind", "--restore", sha])
            .expect("rewind --restore should parse");
        match parsed.command {
            Some(Command::Rewind {
                list,
                capture,
                restore,
                diff,
            }) => {
                assert!(!list);
                assert!(capture.is_none());
                assert_eq!(restore.as_deref(), Some(sha));
                assert!(diff.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rewind_diff_subcommand_parses() {
        let from = "0123456789abcdef0123456789abcdef01234567";
        let to = "fedcba9876543210fedcba9876543210fedcba98";
        let parsed = Cli::try_parse_from(["vikram", "rewind", "--diff", from, to])
            .expect("rewind --diff should parse");
        match parsed.command {
            Some(Command::Rewind { diff, .. }) => {
                assert_eq!(diff, Some(vec![from.to_owned(), to.to_owned()]));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn voice_subcommands_parse() {
        let status =
            Cli::try_parse_from(["vikram-os", "voice", "status"]).expect("voice status parse");
        assert!(matches!(
            status.command,
            Some(Command::Voice {
                action: VoiceAction::Status
            })
        ));

        let listen_default = Cli::try_parse_from(["vikram-os", "voice", "listen"])
            .expect("voice listen default parse");
        match listen_default.command {
            Some(Command::Voice {
                action: VoiceAction::Listen { max_ms, run },
            }) => {
                assert_eq!(max_ms, 10_000);
                assert!(!run);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let config_set = Cli::try_parse_from([
            "vikram-os",
            "voice",
            "config",
            "set",
            "eot_eagerness",
            "patient",
        ])
        .expect("voice config set parse");
        assert!(matches!(
            config_set.command,
            Some(Command::Voice {
                action: VoiceAction::Config {
                    action: VoiceConfigAction::Set { key, value }
                }
            }) if key == "eot_eagerness" && value == "patient"
        ));
        let model_pull =
            Cli::try_parse_from(["vikram-os", "voice", "model", "pull", "whisper-base"])
                .expect("voice model pull parse");
        assert!(matches!(
            model_pull.command,
            Some(Command::Voice {
                action: VoiceAction::Model {
                    action: VoiceModelAction::Pull { name }
                }
            }) if name == "whisper-base"
        ));

        let config_list = Cli::try_parse_from(["vikram-os", "voice", "config", "list"])
            .expect("voice config list parse");
        assert!(matches!(
            config_list.command,
            Some(Command::Voice {
                action: VoiceAction::Config {
                    action: VoiceConfigAction::List
                }
            })
        ));

        let listen_run =
            Cli::try_parse_from(["vikram-os", "voice", "listen", "--max-ms", "5000", "--run"])
                .expect("voice listen --run parse");
        match listen_run.command {
            Some(Command::Voice {
                action: VoiceAction::Listen { max_ms, run },
            }) => {
                assert_eq!(max_ms, 5_000);
                assert!(run);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let enroll_default = Cli::try_parse_from(["vikram-os", "voice", "enroll"])
            .expect("voice enroll default parse");
        match enroll_default.command {
            Some(Command::Voice {
                action:
                    VoiceAction::Enroll {
                        samples,
                        max_ms,
                        output,
                        force,
                    },
            }) => {
                assert_eq!(samples, 3);
                assert_eq!(max_ms, 4_000);
                assert_eq!(output, None);
                assert!(!force);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let enroll_opts = Cli::try_parse_from([
            "vikram-os",
            "voice",
            "enroll",
            "--samples",
            "5",
            "--max-ms",
            "6000",
            "--output",
            "/tmp/owner.json",
            "--force",
        ])
        .expect("voice enroll options parse");
        match enroll_opts.command {
            Some(Command::Voice {
                action:
                    VoiceAction::Enroll {
                        samples,
                        max_ms,
                        output,
                        force,
                    },
            }) => {
                assert_eq!(samples, 5);
                assert_eq!(max_ms, 6_000);
                assert_eq!(output, Some(PathBuf::from("/tmp/owner.json")));
                assert!(force);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn companion_subcommand_parses() {
        let defaults = Cli::try_parse_from(["vikram-os", "companion"]).expect("companion default");
        match defaults.command {
            Some(Command::Companion {
                mode,
                form,
                look,
                bind,
                token,
                no_voice,
            }) => {
                assert_eq!(mode, "docked");
                assert_eq!(form, "companion");
                assert_eq!(look, None);
                assert_eq!(bind, "127.0.0.1:4096");
                assert_eq!(token, None);
                assert!(!no_voice);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cursor = Cli::try_parse_from([
            "vikram-os",
            "companion",
            "--mode",
            "cursor",
            "--form",
            "spindle",
            "--look",
            "kiln",
        ])
        .expect("companion cursor");
        match cursor.command {
            Some(Command::Companion {
                mode,
                form,
                look,
                no_voice,
                ..
            }) => {
                assert_eq!(mode, "cursor");
                assert_eq!(form, "spindle");
                assert_eq!(look.as_deref(), Some("kiln"));
                assert!(!no_voice);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let silent = Cli::try_parse_from(["vikram-os", "companion", "--no-voice"])
            .expect("companion --no-voice");
        match silent.command {
            Some(Command::Companion { no_voice, .. }) => {
                assert!(no_voice);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for flag in [
            vec!["--renderer", "v2"],
            vec!["--renderer", "v1"],
            vec!["--companion", "v2"],
            vec!["--v1"],
            vec!["--v2"],
        ] {
            let mut args = vec!["vikram-os", "companion"];
            args.extend(flag.iter().copied());
            assert!(
                Cli::try_parse_from(args).is_err(),
                "removed renderer flag {flag:?} must fail clap parsing"
            );
        }
    }
}
