//! Configuration and home-directory discovery.
//!
//! Every value here comes from a file the operator can inspect. Nothing is inferred from the
//! environment except the API key, which is read from the environment or from the operator's own
//! `$VIKRAM_HOME/.env` and is never written to disk by us.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use vikram_contracts::PermissionMode;

use crate::error::RuntimeError;

pub use crate::config_schema::*;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// OpenAI-compatible endpoint. Any provider speaking `/chat/completions` works.
    pub base_url: String,
    /// Which backend answers: "openai" (default, OpenAI-compatible) or "anthropic" (native
    /// Messages API). Other names are reserved for future backends.
    #[serde(default = "default_provider_kind")]
    pub provider: String,
    /// Model the same backend retries with when the primary request fails before producing
    /// any output. Empty disables failover. The fallback is a second provider on the same
    /// endpoint, key and kind — only the model name changes.
    #[serde(default)]
    pub fallback_model: String,
    /// Ordered fallback *endpoints* tried, in order, when the provider before them fails
    /// transiently before producing any output. Where `fallback_model` is a second model on
    /// the same endpoint, these entries can name a different kind, gateway and key entirely —
    /// an OpenAI-compatible relay behind the primary, an Anthropic endpoint behind that, and
    /// so on. Entries whose `model` is empty or whose key cannot be resolved are skipped.
    #[serde(default)]
    pub fallback_endpoints: Vec<FallbackEndpoint>,
    /// The providers the operator has added, by name. Empty in a file written before this
    /// list existed — and kept empty on save — until an edit materializes it: see
    /// [`Config::configured_providers`]. The single-provider fields above (`provider`,
    /// `base_url`, `api_key_env`, `model`) stay the active copy of one entry; this list is
    /// the catalogue `/provider` manages and `/models` aggregates over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ConfiguredProvider>,
    /// Which memory backend feeds recall and prompt hooks: "builtin" (default) or the name of
    /// another compiled-in provider. Unknown names are refused at startup.
    #[serde(default = "default_memory_provider")]
    pub memory_provider: String,
    /// Model identifier. Empty means unconfigured, and the runtime reports that rather than
    /// inventing a name.
    pub model: String,
    /// Environment variable holding the bearer token.
    pub api_key_env: String,
    /// Which backend answers `web.search`, and where it lives.
    #[serde(default)]
    pub search: SearchConfig,
    /// Context window advertised by the chosen model, if the operator knows it.
    pub context_window: Option<u64>,
    /// Context engineering and token budgeting.
    #[serde(default)]
    pub context: ContextConfig,
    /// Root that writes are confined to. Defaults to the process working directory.
    pub workspace_root: Option<PathBuf>,
    /// Soft step-budget notice threshold inside one turn. The hard ceiling is
    /// `context.hard_step_limit`.
    pub max_steps: u32,
    /// Cap on generated tokens per completion request.
    pub max_output_tokens: Option<u32>,
    /// How long a provider may stay completely silent before the turn abandons the request. The
    /// HTTP client tolerates thirty minutes of total request time, but silence is abandoned far
    /// sooner — this is the watchdog that matters. Defaults to 60.
    #[serde(default = "default_stream_silence_secs")]
    pub stream_silence_secs: u64,
    /// Every Nth tool-bearing turn gets a background model review of its transcript, which spends
    /// tokens. `0` — the default — never asks a model to review; the free experience pipeline runs
    /// regardless.
    pub learning_review_every: u64,
    /// Every Nth message in a session nudges the runtime to review the conversation for durable
    /// memory. `0` disables the nudge. Defaults to 10.
    #[serde(default = "default_memory_nudge_interval")]
    pub memory_nudge_interval: u64,
    /// How many times a turn is sent back before its answer is delivered — the turn-wide cap on
    /// every stop gate's nudges, and the bound on a turn that keeps announcing, claiming or
    /// leaving edits unproved. The answer being held is delivered when the budget runs out, so `0`
    /// is legal and simply delivers the first text-only answer. Defaults to 3.
    #[serde(default = "default_verification_nudge_limit")]
    pub verification_nudge_limit: u32,
    /// How many times a failed `verify` result may be handed back to the model for another fix
    /// attempt in one turn. Each hand-back must carry new information: an identical failure
    /// repeated with no edit in between buys one stronger instruction instead of a credit, and
    /// identical failures that keep repeating stop the loop before the budget is spent. `0`
    /// hands nothing back and reports every failure as it stands. Defaults to 3.
    #[serde(default = "default_verify_repair_limit")]
    pub verify_repair_limit: u32,
    /// Wall-clock budget for one turn, separate from `max_steps`: a step count cannot bound a turn
    /// whose steps each take minutes. On expiry the turn stops where it stands, commits the answer
    /// it was holding, and records `budget_exhausted`. Defaults to four hours — long enough for a
    /// genuinely hard interactive turn, short enough that a wedged one cannot run forever; `0`
    /// disables the deadline entirely. Worker sessions are exempt: their own turn and token
    /// budgets are the tighter bound, and a restored worker must not be cut by the interactive
    /// default.
    #[serde(default = "default_turn_deadline_secs")]
    pub turn_deadline_secs: Option<u64>,
    /// A cheaper model used only to name sessions. Empty means the main model is used. Title
    /// generation is a few words of output, so spending the reasoning model on it is waste the
    /// operator pays for on every new conversation.
    pub title_model: String,
    /// Two-frame ASCII fallback for terminals without the Unicode set.
    pub ascii_fallback: bool,
    /// Whether the selected model/provider has thinking/reasoning enabled. Drives Thinking vs Working labels.
    #[serde(default)]
    pub thinking: bool,
    /// Token budget to ask for when `thinking` is on, for providers whose models take one.
    /// `None` — the default — means [`crate::provider::ThinkingConfig::DEFAULT_BUDGET_TOKENS`],
    /// so a file written when `thinking` was a bare boolean keeps its old meaning.
    #[serde(default)]
    pub thinking_budget_tokens: Option<u32>,
    /// Reasoning level to ask for, for models that take a level instead of a token budget
    /// (OpenAI's `reasoning_effort`, Anthropic's adaptive `output_config.effort`). `None` sends
    /// nothing rather than a level the operator never chose.
    #[serde(default)]
    pub thinking_effort: Option<ThinkingEffort>,
    /// The permission method this process starts in. Defaults to `accept edit`: editing the workspace
    /// is the job, so it does not wait for a human. Changeable live in the terminal interface; the
    /// headless path takes it from here or from `--permission`.
    pub mode: PermissionMode,
    /// Settings from the layer that decides which postures may be turned on at all.
    #[serde(default)]
    pub security: SecurityConfig,
    /// Colours the terminal interface draws with. The shipped values are the charcoal window and
    /// the orange accent; they live in the config file so an operator can change the look without
    /// a rebuild.
    #[serde(default)]
    pub theme: ThemeConfig,
    /// Screen layout presets and toggles.
    #[serde(default)]
    pub layout: LayoutConfig,
    /// How this instance reaches a runtime (local, remote link, SSH, peer).
    #[serde(default)]
    pub connection: ConnectionConfig,
    /// Per-tool permission overrides: tool name -> "allow"/"deny"/"ask". Checked before the
    /// ordinary rules when evaluating a tool call. Empty by default. (May also be set under
    /// `security.tool_permissions`; both are honoured.)
    #[serde(default)]
    pub tool_permissions: std::collections::HashMap<String, String>,
    /// Structural admission gate on learned skill proposals: before a create/patch/improve
    /// lands, the SKILL.md it would write must pass the skills crate's own
    /// frontmatter/metadata validation, and a patch's target must still exist and parse.
    /// `false` restores apply-without-preflight. This is structural only — whether the
    /// skill is any good is a behavioral question the gate does not answer.
    #[serde(default = "default_true")]
    pub skill_proposal_gate: bool,
    /// Scheduled self-evolution. Opt-in: with the defaults the runtime never mutates the
    /// evolution store on a timer — cycles and benchmarks stay operator-run.
    #[serde(default)]
    pub evolution: EvolutionConfig,
    /// Where the desktop companion was last put: `off`, `docked` or `cursor`. The overlay itself
    /// is a process, not a setting, so this records the operator's choice and never asserts that
    /// a sphere is on screen — the interface asks the process, not the file.
    #[serde(default)]
    pub companion: CompanionMode,
    /// Which body the desktop companion draws inside its frame: `sphere` (the default) or
    /// `cursor`. This is the drawn form, not the placement above — placement says where the
    /// frame lives, form says what is in it.
    #[serde(default)]
    pub companion_form: CompanionForm,
    /// Whether the companion's body is drawn at half scale. The window frame keeps its size;
    /// only the body shrinks.
    #[serde(default)]
    pub companion_small: bool,
    /// The presence session: the one designated "talk to Vikram" conversation interactive
    /// surfaces resolve to unless the operator opened another (docs/always-on.md §4.1).
    /// CLI one-shots are unaffected either way.
    #[serde(default)]
    pub presence: PresenceConfig,
    /// Who may sign in to the browser: only owners, owners and users, or only users.
    #[serde(default)]
    pub usage_mode: UsageMode,
    /// Browser surface settings, editable locally or from the owner console.
    #[serde(default)]
    pub web: WebConfig,
    /// Operator-configured model prices, keyed by the exact model name recorded in the
    /// usage ledger. Empty by default — and the default stays empty: there are no built-in
    /// prices, so a model with no entry simply shows no cost rather than a guessed one.
    #[serde(default)]
    pub pricing: std::collections::HashMap<String, ModelPrice>,
    /// Cumulative per-session estimated cost (USD) at which turn finish warns
    /// once. `None` disables the warning; the per-turn `cost_usd` journal field
    /// still appears whenever the turn's model is priced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost_warn_usd: Option<f64>,
    /// OpenCode-compatible ordered permission rules. Loads merge legacy
    /// `permission` rules with native `permissions` rules in that order.
    /// Vikram's permission posture lives in the `permission_posture` top-level
    /// settings key (preserved in [`Self::extra`]) and its per-tool overrides
    /// stay in `tool_permissions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission: Vec<PermissionRule>,
    /// Named agent definitions/overrides, keyed by agent name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentConfig>,
    /// Named custom commands from the top-level `commands` map.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub commands: BTreeMap<String, CommandConfig>,
    /// Additional ambient instruction paths or URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instructions: Vec<String>,
    /// Additional paths or URLs to discover skills from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Built-in formatter enablement or per-formatter overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatter: Option<FormatterConfig>,
    /// Built-in language server enablement or per-server overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<LspConfig>,
    /// Whether snapshots for undo/revert are enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshots: Option<bool>,
    /// Filesystem watcher configuration.
    #[serde(default, skip_serializing_if = "WatcherConfig::is_empty")]
    pub watcher: WatcherConfig,
    /// Defaults for local worktree creation.
    #[serde(default, skip_serializing_if = "WorktreeConfig::is_empty")]
    pub worktree: WorktreeConfig,
    /// Web search provider selection (`false` or `{ "provider": ... }`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websearch: Option<WebSearchSelection>,
    /// Conversation compaction compatibility knobs (`auto`, `background`,
    /// `keep.tokens`, `buffer`). Vikram's native context compaction settings
    /// remain under [`Config::context`].
    #[serde(default, skip_serializing_if = "CompactionConfig::is_empty")]
    pub compaction: CompactionConfig,
    /// Unknown top-level keys tolerated and preserved across load/save so newer
    /// keys, other tools' settings, and native settings keys such as
    /// `confinement`/`permissions` are never rejected or clobbered.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Who the browser surface is for. The mode is the single switch: it decides which roles may
/// sign in, and the owner console turns it into concrete policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageMode {
    /// One trusted operator: only `owner` accounts may sign in.
    #[default]
    Owner,
    /// A small team: owners and users may sign in; users start at `web.user_permission`.
    Team,
    /// Hand the box to users: only `user` accounts may sign in; administration stays local.
    Users,
}

impl UsageMode {
    pub const ALL: [UsageMode; 3] = [UsageMode::Owner, UsageMode::Team, UsageMode::Users];

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "owner" | "owner-only" | "solo" | "private" => Some(Self::Owner),
            "team" | "owner+users" | "owner-and-users" | "mixed" => Some(Self::Team),
            "users" | "users-only" | "shared" | "public" => Some(Self::Users),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Team => "team",
            Self::Users => "users",
        }
    }

    /// Whether an account with `role` may sign in through the browser in this mode.
    pub fn allows(self, role: &str) -> bool {
        match self {
            Self::Owner => role == "owner",
            Self::Team => role == "owner" || role == "user",
            Self::Users => role == "user",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Owner => {
                "owner accounts only; user accounts are refused, and administration is local"
            }
            Self::Team => {
                "owners and users; users start at web.user_permission and get their own home"
            }
            Self::Users => {
                "user accounts only; owners administer locally and cannot sign in through the browser"
            }
        }
    }
}

/// The browser surface's defaults. `vikram web` flags override these for one run; the owner
/// console edits them for every run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebConfig {
    #[serde(default = "default_web_listen")]
    pub listen: String,
    #[serde(default = "default_web_port")]
    pub port: u16,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub trust_proxy: bool,
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,
    #[serde(default)]
    pub tls_key: Option<PathBuf>,
    #[serde(default)]
    pub allow_host: Vec<String>,
    /// Starting posture for `user` accounts in team/users mode.
    #[serde(default = "default_web_user_permission")]
    pub user_permission: String,
    #[serde(default = "default_true")]
    pub open_browser: bool,
}

fn default_web_listen() -> String {
    "127.0.0.1".to_owned()
}

fn default_web_port() -> u16 {
    7777
}

fn default_web_user_permission() -> String {
    "ask".to_owned()
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            listen: default_web_listen(),
            port: default_web_port(),
            public: false,
            trust_proxy: false,
            tls_cert: None,
            tls_key: None,
            allow_host: Vec::new(),
            user_permission: default_web_user_permission(),
            open_browser: default_true(),
        }
    }
}

/// One entry in [`Config::fallback_endpoints`]: a complete endpoint specification.
///
/// Empty fields inherit the primary configuration's value — `provider`, `base_url` and
/// `api_key_env` default to whatever the primary uses — so the common case ("same gateway,
/// different key or model") needs only the fields that differ. `model` is the exception: it
/// has no inherited default that makes sense, and an entry without one is skipped rather than
/// guessed at.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FallbackEndpoint {
    /// Provider kind: `openai` or `anthropic`. Empty inherits the primary's.
    pub provider: String,
    /// Endpoint base URL (`/chat/completions` or `/v1/messages` is appended). Empty inherits
    /// the primary's.
    pub base_url: String,
    /// Model this endpoint answers with. Empty disables the entry.
    pub model: String,
    /// Environment variable holding this endpoint's key, resolved like `api_key_env`. Empty
    /// inherits the primary's.
    pub api_key_env: String,
    /// Context window this endpoint's model advertises, if the operator knows it. `None`
    /// inherits the primary's.
    pub context_window: Option<u64>,
}

/// One provider the operator added, kept in [`Config::providers`].
///
/// This is an endpoint identity — name, kind, base URL and the *name* of the key variable —
/// plus an optional default model. It deliberately carries no chosen model of its own beyond
/// that default: which model runs is a `/models` decision, and activating a provider here
/// never silently picks one. The active provider's entry is copied into the single-provider
/// fields at the top of [`Config`]; the rest of the list is what its models are read from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfiguredProvider {
    /// Human-facing name (`OpenCode Go`, `NVIDIA NIM`, a host name for a custom endpoint).
    pub name: String,
    /// Provider kind: `openai` (any `/chat/completions` endpoint) or `anthropic`.
    #[serde(default = "default_provider_kind")]
    pub provider: String,
    /// Endpoint base URL, without a trailing slash once normalized.
    pub base_url: String,
    /// Environment variable holding this provider's key. Empty is the keyless-local sentinel
    /// for the `openai` kind, exactly as on [`Config::api_key_env`].
    pub api_key_env: String,
    /// Suggested first model for this endpoint. Empty means the endpoint's own listing
    /// decides; it is a suggestion for the catalogue, not the model in force.
    pub model: String,
    /// Context window this provider's default model advertises, if the operator knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

fn normalized_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_owned()
}

fn normalized_provider_kind(kind: &str) -> String {
    match kind.trim().to_ascii_lowercase().as_str() {
        "" | "openai" => "openai".to_owned(),
        "claude" | "anthropic" => "anthropic".to_owned(),
        other => other.to_owned(),
    }
}

impl ConfiguredProvider {
    /// Trimmed, canonical-kinded copy with a usable name: an unnamed entry takes the name
    /// the preset table gives its endpoint, or `default` when even that has nothing to say.
    pub fn normalized(mut self) -> Self {
        self.provider = normalized_provider_kind(&self.provider);
        self.base_url = normalized_base_url(&self.base_url);
        self.api_key_env = self.api_key_env.trim().to_owned();
        self.model = self.model.trim().to_owned();
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            let named = crate::providers::display_name(&self.provider, &self.base_url);
            self.name = if named.is_empty() {
                "default".to_owned()
            } else {
                named
            };
        }
        self
    }

    /// Whether both entries name the same endpoint: same kind, URL and key variable. The
    /// display name is not part of identity — two spellings of one endpoint are one provider.
    pub fn same_endpoint(&self, other: &ConfiguredProvider) -> bool {
        normalized_provider_kind(&self.provider) == normalized_provider_kind(&other.provider)
            && normalized_base_url(&self.base_url) == normalized_base_url(&other.base_url)
            && self.api_key_env.trim() == other.api_key_env.trim()
    }
}

/// One model's price in [`Config::pricing`]: USD per million tokens, as the operator's
/// provider bills them. `input_per_mtok`/`output_per_mtok` are required — an entry that
/// silently priced a slice at 0 would understate the total — while the cache rates are
/// optional and fall back to the input rate when unset. Nothing here ships with a value:
/// an absent entry means "unpriced", never "free".
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    /// Plain input tokens, USD per million.
    pub input_per_mtok: f64,
    /// Completion tokens, USD per million.
    pub output_per_mtok: f64,
    /// Cache-read tokens, USD per million. Unset falls back to `input_per_mtok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_mtok: Option<f64>,
    /// Cache-write tokens, USD per million. Unset falls back to `input_per_mtok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
}

impl ModelPrice {
    /// Estimated USD for one token slice set at this price's per-million rates.
    ///
    /// `prompt_tokens` is the whole prompt on both wires (see the usage ledger's
    /// convention in `vikram-cli`'s usage view, whose formula this mirrors):
    /// cache reads and writes are subsets of it, so the plain slice is
    /// `prompt - cache_read - cache_write` saturating, and each cache slice
    /// falls back to the input rate when no cache rate was configured. One
    /// cache-write rate is an approximation across provider tiers; read the
    /// result as an estimate, not a bill.
    pub fn estimated_cost_usd(
        &self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    ) -> f64 {
        const PER_MTOK: f64 = 1_000_000.0;
        let billable_input = prompt_tokens
            .saturating_sub(cache_read_tokens)
            .saturating_sub(cache_write_tokens) as f64;
        billable_input / PER_MTOK * self.input_per_mtok
            + cache_read_tokens as f64 / PER_MTOK
                * self.cache_read_per_mtok.unwrap_or(self.input_per_mtok)
            + cache_write_tokens as f64 / PER_MTOK
                * self.cache_write_per_mtok.unwrap_or(self.input_per_mtok)
            + completion_tokens as f64 / PER_MTOK * self.output_per_mtok
    }
}

/// The desktop companion's placement, as the operator last chose it in `/settings`.
///
/// `off` is the default and the only value that means "not running". Kept as an enum so a typo
/// in the file is a parse error the operator hears about rather than a mode nothing honours.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionMode {
    /// No overlay.
    #[default]
    Off,
    /// Pinned to the corner of the output.
    Docked,
    /// Beside the pointer.
    Cursor,
}

impl CompanionMode {
    /// The three words the file accepts, in the order a cycle visits them.
    pub const NAMES: &'static str = "off, docked, cursor";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Docked => "docked",
            Self::Cursor => "cursor",
        }
    }

    /// Parse one of [`Self::NAMES`], ignoring surrounding whitespace and case.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "docked" => Some(Self::Docked),
            "cursor" => Some(Self::Cursor),
            _ => None,
        }
    }

    /// The placement one press of Enter lands on: off -> docked -> cursor -> off.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Docked,
            Self::Docked => Self::Cursor,
            Self::Cursor => Self::Off,
        }
    }

    /// Whether this placement means "a sphere belongs on screen".
    pub fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Which body the desktop companion draws inside its frame, as the operator last chose it in
/// `/settings`.
///
/// Kept as an enum for the same reason [`CompanionMode`] is: a typo in the file is a parse
/// error the operator hears about rather than a form nothing honours. `sphere` is the default
/// and the only value a file written before this key existed can mean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionForm {
    /// The golden-spiral globe.
    #[default]
    Sphere,
    /// The small HUD reticle instead of the globe.
    Cursor,
}

impl CompanionForm {
    /// The two words the file accepts, in the order a cycle visits them.
    pub const NAMES: &'static str = "sphere, cursor";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sphere => "sphere",
            Self::Cursor => "cursor",
        }
    }

    /// Parse one of [`Self::NAMES`], ignoring surrounding whitespace and case.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sphere" => Some(Self::Sphere),
            "cursor" => Some(Self::Cursor),
            _ => None,
        }
    }

    /// The form one press of Enter lands on: sphere -> cursor -> sphere.
    pub fn next(self) -> Self {
        match self {
            Self::Sphere => Self::Cursor,
            Self::Cursor => Self::Sphere,
        }
    }
}

/// How much reasoning to ask a model for, on endpoints that take a level rather than a token
/// budget. Kept as an enum so a typo in the file is a parse error the operator hears about rather
/// than a level nothing honours.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingEffort {
    Low,
    Medium,
    High,
}

impl ThinkingEffort {
    /// The three words the file accepts, in the order a cycle visits them.
    pub const NAMES: &'static str = "low, medium, high";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Parse one of [`Self::NAMES`], ignoring surrounding whitespace and case.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// Restrictions on mode *availability*, as distinct from the mode itself. `mode` says what this
/// process does; these say what it is allowed to say.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// `bypass` may not be activated by anything, including this file. `disable_yolo` is the
    /// spelling earlier versions wrote; it still loads.
    #[serde(alias = "disable_yolo")]
    pub disable_bypass: bool,
    /// No posture that approves without a human: `accept edit`, `auto`, `bypass`.
    pub disable_auto_approve: bool,
    /// Nothing may be written to the durable allow-list, so every approval is good for one request
    /// only. This is about persistence, not about the run itself: `ask` still works, it just forgets.
    pub disable_always_allow: bool,
    /// When present, only these postures exist. Anything outside the list is refused at activation.
    pub allowed_modes: Option<Vec<PermissionMode>>,
    /// OS-level process isolation for shell/build/test tools. On by default.
    #[serde(default)]
    pub sandbox: SandboxSettings,
    /// Per-tool permission overrides: tool name -> "allow"/"deny"/"ask". Checked before the
    /// ordinary rules when evaluating a tool call. Empty by default.
    #[serde(default)]
    pub tool_permissions: std::collections::HashMap<String, String>,
    /// Ask before every command, as the runtime did before commands whose effect stays inside the
    /// workspace ran quietly. Saved allow-list entries still end their own prompts; this only
    /// changes the default posture for commands no rule covers. Off by default.
    #[serde(default)]
    pub ask_for_every_command: bool,
    /// Let `git push` through the command denylist. Off by default: a push publishes to a remote
    /// that no sandbox contains, so opening it is an explicit operator decision.
    #[serde(default)]
    pub allow_push: bool,
}

/// Sandbox configuration. `enabled` defaults to true; the platform decides which mechanism to
/// use (bubblewrap on Linux, Seatbelt on macOS, Job objects on Windows where available).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Which isolation profile a sandboxed command gets. `build` (the default) also lets the
    /// toolchain and its caches work, which is what a `cargo` invocation inside a tool call needs;
    /// `strict` allows only the workspace; `off` runs unsandboxed while `enabled` stays true.
    #[serde(default)]
    pub profile: crate::sandbox::SandboxProfile,
    #[serde(default)]
    pub allow_network: bool,
    /// Extra read-only mounts granted to the sandbox (absolute paths).
    #[serde(default)]
    pub read_only_paths: Vec<PathBuf>,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            // A coding assistant whose sandbox cannot run `cargo build` is a sandbox that has to
            // be turned off to work. Build keeps `$HOME` hidden and the workspace writable while
            // leaving the toolchain reachable; the network stays off until asked for.
            profile: crate::sandbox::SandboxProfile::Build,
            allow_network: false,
            read_only_paths: Vec::new(),
        }
    }
}

fn default_provider_kind() -> String {
    "openai".to_owned()
}

fn default_memory_provider() -> String {
    "builtin".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_memory_nudge_interval() -> u64 {
    10
}

fn default_verification_nudge_limit() -> u32 {
    3
}

fn default_verify_repair_limit() -> u32 {
    3
}

pub const DEFAULT_HARD_STEP_LIMIT: u32 = 120;

fn default_hard_step_limit() -> u32 {
    DEFAULT_HARD_STEP_LIMIT
}

/// Twenty minutes: long enough for a build or a test suite a tool was asked to run,
/// short enough that a tool wedged past it cannot hold a turn forever. `0` (an
/// explicit config value, never this default) disables the ceiling.
fn default_tool_timeout_secs() -> u64 {
    1200
}

/// A minute of silence from a model endpoint is already the wrong experience; ten is a hang.
fn default_stream_silence_secs() -> u64 {
    60
}

/// Four hours: the backstop for an interactive turn that has genuinely gone wrong, not a budget
/// a healthy turn should ever meet. `0` in the config disables the deadline.
fn default_turn_deadline_secs() -> Option<u64> {
    Some(14_400)
}

impl SecurityConfig {
    fn forbids(&self, mode: PermissionMode) -> Option<&'static str> {
        if mode.is_bypass() && self.disable_bypass {
            return Some("`security.disable_bypass`");
        }
        if mode.auto_approves() && self.disable_auto_approve {
            return Some("`security.disable_auto_approve`");
        }
        if let Some(allowed) = &self.allowed_modes
            && !allowed.contains(&mode)
        {
            return Some("`security.allowed_modes`");
        }
        None
    }
}

/// Which backend answers `web.search`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchBackend {
    /// The keyed backend when its key is present, the keyless HTML backend otherwise.
    #[default]
    Auto,
    /// Brave's JSON API. Needs a key.
    Brave,
    /// Bing's HTML endpoint. Needs no key.
    Bing,
}

/// Search settings. Defaults are usable without any key: the keyless backend answers, and a key
/// only switches the traffic to the JSON API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// `auto`, `brave`, or `bing`.
    pub backend: SearchBackend,
    /// Environment variable holding the keyed backend's key. Read at call time, never stored here.
    pub api_key_env: String,
    /// Brave's web-search endpoint. Overridable for a mirror or a labelled proxy.
    pub brave_endpoint: String,
    /// Bing's HTML search endpoint.
    pub bing_endpoint: String,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            backend: SearchBackend::Auto,
            api_key_env: "VIKRAM_SEARCH_API_KEY".into(),
            brave_endpoint: "https://api.search.brave.com/res/v1/web/search".into(),
            bing_endpoint: "https://www.bing.com/search".into(),
        }
    }
}

/// Every layer that can forbid a posture, merged. Strictest wins: the booleans are ORed across
/// layers and an allow-list, if any layer sets one, constrains all of them.
///
/// `/etc/vikram/requirements.json` sits above the operator's own config so a plugin, a substituted
/// policy, or a session cannot widen it — the same shape Codex uses with `requirements.toml` and
/// Gemini with `security.disableYoloMode`, which is documented to win "even if enabled by a flag".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModeAvailability {
    layers: Vec<(&'static str, SecurityConfig)>,
}

impl ModeAvailability {
    /// Build from the system requirements file, the environment, and the operator's config, in that
    /// order. A missing or unreadable requirements file means no extra restriction, which is the
    /// normal state on a personal machine.
    pub fn resolve(config: &SecurityConfig) -> Self {
        Self::try_resolve(config).unwrap_or_else(|e| {
            eprintln!("vikram: {e}; ignoring system requirements");
            Self::empty().with_env_and_config(config)
        })
    }

    pub fn try_resolve(config: &SecurityConfig) -> Result<Self, RuntimeError> {
        let mut layers = Vec::new();
        let system = load_requirements(&requirements_path())?;
        if system != SecurityConfig::default() {
            layers.push(("system requirements", system));
        }
        let from_env = env_requirements();
        if from_env != SecurityConfig::default() {
            layers.push(("environment", from_env));
        }
        if *config != SecurityConfig::default() {
            layers.push(("config", config.clone()));
        }
        Ok(Self { layers })
    }

    fn with_env_and_config(mut self, config: &SecurityConfig) -> Self {
        let from_env = env_requirements();
        if from_env != SecurityConfig::default() {
            self.layers.push(("environment", from_env));
        }
        if *config != SecurityConfig::default() {
            self.layers.push(("config", config.clone()));
        }
        self
    }

    pub fn empty() -> Self {
        Self { layers: Vec::new() }
    }

    /// Whether a permission may be written down at all. Distinct from mode availability: an
    /// operator can be allowed to run `cargo test` on approval but never to keep that approval.
    pub fn always_allow_refusal(&self) -> Option<(&'static str, &'static str)> {
        self.layers
            .iter()
            .find(|(_, config)| config.disable_always_allow)
            .map(|(layer, _)| ("`security.disable_always_allow`", *layer))
    }

    /// The rule and the layer that refuse this posture, so the interface can name where to look.
    pub fn refusal(&self, mode: PermissionMode) -> Option<(&'static str, &'static str)> {
        self.layers
            .iter()
            .find_map(|(layer, config)| config.forbids(mode).map(|rule| (rule, *layer)))
    }

    pub fn permits(&self, mode: PermissionMode) -> bool {
        self.refusal(mode).is_none()
    }

    /// The permission method to fall back on when the requested one is forbidden. `ask` first,
    /// because it is the method that can always do the work it is asked to do with a human in the
    /// loop; `plan` only when the layers left nothing else, since it refuses every mutation. This
    /// is the *fallback* for a forbidden method, not the default — the default is `accept edit`.
    pub fn fallback_mode(&self) -> PermissionMode {
        if self.permits(PermissionMode::Ask) {
            return PermissionMode::Ask;
        }
        // Listed by how little authority the posture grants on its own, with the vocabulary
        // derived from the type so a mode added later cannot be left out of the ordering.
        let order = [
            PermissionMode::Plan,
            PermissionMode::AllowList,
            PermissionMode::Unattended,
            PermissionMode::AcceptEdits,
            PermissionMode::Auto,
            PermissionMode::AutoSafe,
            PermissionMode::Bypass,
        ];
        order
            .into_iter()
            .find(|mode| self.permits(*mode))
            .unwrap_or(PermissionMode::Ask)
    }

    /// Everything the operator can still turn on, for `vikram doctor` and the mode picker.
    /// Derived from [`PermissionMode::all`] rather than a copy of it: a mode that is not listed
    /// here cannot be selected from the interface, and the seventh mode was forgotten that way once.
    pub fn available(&self) -> Vec<PermissionMode> {
        PermissionMode::all()
            .into_iter()
            .filter(|mode| self.permits(*mode))
            .collect()
    }
}

/// Where the system-level requirements live. `VIKRAM_REQUIREMENTS` overrides it for tests and for
/// operators who keep the file somewhere else.
pub fn requirements_path() -> PathBuf {
    if let Some(path) = std::env::var_os("VIKRAM_REQUIREMENTS")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    PathBuf::from("/etc/vikram/requirements.json")
}

fn load_requirements(path: &Path) -> Result<SecurityConfig, RuntimeError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<SecurityConfig>(&raw).map_err(|e| RuntimeError::Config {
            path: path.to_path_buf(),
            reason: format!("system requirements: {e}"),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SecurityConfig::default()),
        Err(e) => Err(RuntimeError::Config {
            path: path.to_path_buf(),
            reason: format!("system requirements unreadable: {e}"),
        }),
    }
}

/// Host-controlled switches, so a machine can forbid a posture without editing anyone's config.
fn env_requirements() -> SecurityConfig {
    let forbidden = |name: &str| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    };
    let allowed = std::env::var("VIKRAM_ALLOWED_MODES").ok().and_then(|raw| {
        let modes: Vec<PermissionMode> = raw
            .split(',')
            .filter_map(|name| PermissionMode::parse(name.trim()))
            .collect();
        (!modes.is_empty()).then_some(modes)
    });
    SecurityConfig {
        disable_bypass: forbidden("VIKRAM_DISABLE_BYPASS") || forbidden("VIKRAM_DISABLE_YOLO"),
        disable_auto_approve: forbidden("VIKRAM_DISABLE_AUTO_APPROVE"),
        disable_always_allow: forbidden("VIKRAM_DISABLE_ALWAYS_ALLOW"),
        allowed_modes: allowed,
        ..SecurityConfig::default()
    }
}

/// Context engineering knobs. Every default is safe: compaction is on, and the thresholds leave
/// real headroom rather than running the model up to its published limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    /// Turn automatic compaction off. Manual `/compact` still works.
    pub auto_compact: bool,
    /// Percentage of the usable window at which a fold begins.
    pub trigger_percent: u8,
    /// Messages kept verbatim at the end of the transcript after a fold.
    pub keep_recent: u32,
    /// Absolute token ceiling for the auto-compact trigger. When set it wins over the percentage,
    /// which is what a fixed-cost workflow needs.
    pub auto_compact_limit: Option<u64>,
    /// Percentage of the model window held back from all budgeting.
    pub safety_margin_percent: u8,
    /// A single tool result above this many characters is digested in place.
    pub tool_output_ceiling: u32,
    /// Central per-tool wall-clock ceiling, in seconds: one tool call that runs longer
    /// than this is cancelled, abandoned and reported to the model as a timeout
    /// failure, and the turn carries on. This is a ceiling, not a per-tool budget —
    /// a tool's own shorter timeout still applies inside the tool and bites first,
    /// while a longer timeout a tool was asked for (e.g. a `shell.run` timeout
    /// argument above this value) is capped at it. Defaults to 1200 (20 minutes);
    /// `0` disables the central ceiling entirely.
    #[serde(default = "default_tool_timeout_secs")]
    pub tool_timeout_secs: u64,
    /// Retrieve relevant memory into the prompt each turn, within `memory_budget_tokens`.
    pub memory_retrieval: bool,
    /// Ceiling on tokens spent on retrieved memory per turn.
    pub memory_budget_tokens: u64,
    /// Ceiling on the project and entity instructions (AGENTS.md, SOUL.md and the rest) that are
    /// assembled into every request. The loader stops adding files once the bundle reaches it.
    pub project_budget_tokens: u64,
    /// Ceiling on what crosses a delegation boundary in either direction: the brief a parent sends
    /// down and the answer a child sends back. Neither is the whole transcript.
    pub delegation_budget_tokens: u64,
    /// Ceiling on the shared transcript a Hive participant is asked to answer from. Participants get
    /// the most recent exchange that fits, not the whole hive log.
    pub hive_budget_tokens: u64,
    /// How many worker turns one session may have live at once. `spawn_worker` refuses past it, so
    /// a model that emits twenty spawns in one turn cannot start twenty detached turns spending
    /// the operator's tokens: the delegation depth bounds nesting, this bounds width. `0` leaves
    /// the width uncapped.
    pub max_live_workers: usize,
    /// Token ceiling for one worker's run, read from that worker's own meter. A worker past it
    /// stops where it stands and is left partial and resumable, the same wall `max_turns` is.
    /// `0` disables the ceiling.
    pub worker_budget_tokens: u64,
    /// Hard ceiling on completed provider rounds in one turn. Unlike the soft `max_steps`
    /// notice, reaching this stops the turn with `budget_exhausted` and commits the answer it was
    /// holding. Worker sessions are exempt because their own turn and token walls already bound
    /// them. Defaults to 120.
    #[serde(default = "default_hard_step_limit")]
    pub hard_step_limit: u32,
    /// Whether a turn that edited files must finish with passing evidence after the last edit.
    /// A turn that cannot prove its change ends as `budget_exhausted` and journals
    /// `completion_unverified`, instead of reporting `completed`. Defaults to true for headless
    /// runs; worker sessions are exempt because their handoff and optional `verify_command` settle
    /// completion, and interactive surfaces (`chat --interactive`) turn it off before starting the
    /// runtime, because a human can see the warning and accept the unverified change knowingly.
    #[serde(default = "default_true")]
    pub strict_completion: bool,
    /// Vikram-native dialectic user modelling: heuristic, local derivation of preferences,
    /// habits and goals from conversation turns.
    #[serde(default)]
    pub dialectic: crate::dialectic::DialecticConfig,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            auto_compact: true,
            trigger_percent: 72,
            keep_recent: 12,
            auto_compact_limit: None,
            safety_margin_percent: 8,
            tool_output_ceiling: 6_000,
            tool_timeout_secs: default_tool_timeout_secs(),
            memory_retrieval: true,
            memory_budget_tokens: 1_200,
            project_budget_tokens: 4_000,
            delegation_budget_tokens: 1_200,
            hive_budget_tokens: 2_000,
            max_live_workers: 4,
            // A full 24-step worker turn with a large prompt is a few hundred thousand tokens;
            // half a million leaves that room and still catches a loop long before it is expensive.
            worker_budget_tokens: 500_000,
            hard_step_limit: default_hard_step_limit(),
            strict_completion: true,
            dialectic: crate::dialectic::DialecticConfig::default(),
        }
    }
}

/// Scheduled self-evolution knobs. Everything here is off or read-only by default: enabling
/// `auto_cycle` lets the runtime's self-check schedule run one bounded MAPE-K cycle per
/// interval — the same `mapek.run_cycle` `vikram evolution cycle` runs — but proposals it
/// records still pass through the ordinary approval gates; nothing is auto-approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EvolutionConfig {
    /// Run one MAPE-K cycle per `cycle_interval_hours`. `false` — the default — means cycles
    /// only ever run when an operator asks (`vikram evolution cycle`).
    pub auto_cycle: bool,
    /// Minimum hours between scheduled cycles, measured against a durable last-run record so
    /// a restart cannot fire early. `0` runs on every self-check tick.
    pub cycle_interval_hours: u64,
    /// After each scheduled cycle, also run every recorded evaluation benchmark — the same
    /// `self_evaluation.run_benchmark` `vikram evolution benchmark <id>` runs. Results land
    /// in the store as evaluations; benchmarks the engine did not load at boot are skipped.
    pub auto_benchmark: bool,
    /// Endpoint the self-check's reachability probe asks instead of the default gateway:
    /// `host` (an IP address, so the probe can never hang on name resolution), `port` and
    /// `timeout_ms`. `None` — the default — keeps the gateway probe and reports no network
    /// activity. A loss and its recovery are each reported once, on the tick they are seen.
    pub endpoint_probe: Option<vikram_evolution::mapek::EndpointProbeConfig>,
    /// Absolute paths the self-check's integrity probe hashes with `sha256sum` every pass:
    /// a watched file whose hash changed, one that became readable, and one that stopped
    /// being readable are each reported once, on the pass they are seen. `None` or an empty
    /// list — the default — runs no integrity watch at all. A path the probe cannot read is
    /// reported as unreadable, never claimed clean.
    pub integrity_watch: Option<Vec<String>>,
}

impl Default for EvolutionConfig {
    fn default() -> Self {
        Self {
            auto_cycle: false,
            cycle_interval_hours: 24,
            auto_benchmark: false,
            endpoint_probe: None,
            integrity_watch: None,
        }
    }
}

/// Presence-session routing. `enabled` defaults to true: interactive surfaces resolve "talk to
/// Vikram" to the recorded presence session; `false` restores per-surface sessions everywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresenceConfig {
    pub enabled: bool,
}

impl Default for PresenceConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// How this Vikram instance reaches its runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionConfig {
    /// local | remote | ssh | peer
    pub mode: String,
    /// Display label used to tell peers and connections apart.
    pub name: String,
    /// remote/peer: http(s) URL of the other instance's link server.
    pub remote_url: String,
    /// Environment variable holding the bearer token (never the token itself).
    pub token_env: String,
    /// ssh: user@host[:port]
    pub ssh_host: String,
    /// ssh: optional identity file.
    pub ssh_identity: String,
    /// ssh: remote vikram binary path, when not on PATH.
    pub ssh_vikram: String,
    /// Probe timeout in milliseconds.
    pub timeout_ms: u64,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            mode: "local".into(),
            name: "This device".into(),
            remote_url: String::new(),
            token_env: "VIKRAM_LINK_TOKEN".into(),
            ssh_host: String::new(),
            ssh_identity: String::new(),
            ssh_vikram: "vikram".into(),
            timeout_ms: 5000,
        }
    }
}

/// Screen layout: the arrangement shipped as a preset, with explicit toggles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutConfig {
    /// classic, focus, left, minimal, zen or compact.
    pub preset: String,
    /// right, left or hidden.
    pub panels: String,
    pub tabs: bool,
    pub status: bool,
    pub shortcuts: bool,
    /// comfortable or compact.
    pub density: String,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            preset: "classic".into(),
            panels: "hidden".into(),
            tabs: true,
            status: true,
            shortcuts: false,
            density: "comfortable".into(),
        }
    }
}

/// The two colours an operator is most likely to have an opinion about. The rest of the palette
/// either derives from these or stays fixed, so the section stays short enough to edit by hand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    /// Built-in preset: vikram, midnight, forest, mono, neon, ocean, rose, solar.
    #[serde(default = "default_theme_preset")]
    pub preset: String,
    /// Window and panel body, six hex digits, no leading `#`.
    pub background: String,
    /// Frames, titles and the prompt, six hex digits.
    pub accent: String,
    /// Per-colour overrides. Empty means "use the preset".
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub dim: String,
    #[serde(default)]
    pub faint: String,
    #[serde(default)]
    pub border: String,
    #[serde(default)]
    pub surface: String,
    #[serde(default)]
    pub prompt_band: String,
    #[serde(default)]
    pub selection: String,
    #[serde(default)]
    pub ok: String,
    #[serde(default)]
    pub warn: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub tool: String,
}

fn default_theme_preset() -> String {
    "vikram".to_string()
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: default_theme_preset(),
            background: "232528".into(),
            accent: "ff8a00".into(),
            text: String::new(),
            dim: String::new(),
            faint: String::new(),
            border: String::new(),
            surface: String::new(),
            prompt_band: String::new(),
            selection: String::new(),
            ok: String::new(),
            warn: String::new(),
            error: String::new(),
            user: String::new(),
            tool: String::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: default_provider_kind(),
            fallback_model: String::new(),
            fallback_endpoints: Vec::new(),
            providers: Vec::new(),
            memory_provider: default_memory_provider(),
            base_url: "https://api.openai.com/v1".into(),
            model: String::new(),
            api_key_env: "OPENAI_API_KEY".into(),
            search: SearchConfig::default(),
            context_window: None,
            context: ContextConfig::default(),
            workspace_root: None,
            max_steps: 24,
            max_output_tokens: None,
            stream_silence_secs: 60,
            learning_review_every: 0,
            memory_nudge_interval: 10,
            verification_nudge_limit: 3,
            verify_repair_limit: 3,
            turn_deadline_secs: default_turn_deadline_secs(),
            title_model: String::new(),
            ascii_fallback: false,
            thinking: false,
            thinking_budget_tokens: None,
            thinking_effort: None,
            mode: PermissionMode::default(),
            security: SecurityConfig::default(),
            theme: ThemeConfig::default(),
            layout: LayoutConfig::default(),
            connection: ConnectionConfig::default(),
            tool_permissions: std::collections::HashMap::new(),
            skill_proposal_gate: true,
            evolution: EvolutionConfig::default(),
            companion: CompanionMode::Off,
            companion_form: CompanionForm::Sphere,
            companion_small: false,
            presence: PresenceConfig::default(),
            usage_mode: UsageMode::default(),
            web: WebConfig::default(),
            pricing: std::collections::HashMap::new(),
            session_cost_warn_usd: None,
            permission: Vec::new(),
            agents: BTreeMap::new(),
            commands: BTreeMap::new(),
            instructions: Vec::new(),
            skills: Vec::new(),
            formatter: None,
            lsp: None,
            snapshots: None,
            watcher: WatcherConfig::default(),
            worktree: WorktreeConfig::default(),
            websearch: None,
            compaction: CompactionConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

/// Reserved top-level key carrying per-provider OpenCode overlay fields
/// (`settings`, `headers`, `body`, `models`, `package`, `env`, ...) between
/// deserialization and [`Config::save_to_path`]. It is stripped from the
/// serialized provider array on save and rebuilt on load, so it never appears
/// in the written config file.
const PROVIDER_OVERLAYS_KEY: &str = "__vikram_provider_overlays";

const CONFIGURED_PROVIDER_FIELDS: &[&str] = &[
    "name",
    "provider",
    "base_url",
    "api_key_env",
    "model",
    "context_window",
];

/// Normalize OpenCode-compatible top-level config shapes into Vikram's
/// canonical typed fields before deserialization.
///
/// - `permissions` rules array + legacy `permission` array are combined into
///   `permission` with legacy rules first and native rules last (so last-match-
///   wins keeps the native rules on top) and `permissions` is removed.
/// - A legacy `permissions` posture string is migrated to `permission_posture`
///   when that key is absent/null, then removed. An existing
///   `permission_posture` wins over the legacy string.
/// - `model` object `{providerID, model, variant?}` becomes the short
///   `providerID/model[#variant]` string, and `provider_id` is filled in when
///   absent.
/// - An OpenCode `providers` map is converted to the native provider array.
///   Provider overlays/unknown fields are preserved across load/save via a
///   reserved side map.
///
/// Already-canonical documents pass through unchanged.
pub fn normalize_config_document(map: &mut Map<String, Value>) {
    normalize_model_selection(map);
    normalize_permission_fields(map);
    normalize_providers_map(map);
}

fn normalize_model_selection(map: &mut Map<String, Value>) {
    let Some(Value::Object(model)) = map.get("model") else {
        return;
    };
    let Some(provider_id) = model
        .get("providerID")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let Some(model_id) = model
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let variant = model
        .get("variant")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let selection = match variant {
        Some(variant) => format!("{provider_id}/{model_id}#{variant}"),
        None => format!("{provider_id}/{model_id}"),
    };
    map.insert("model".to_owned(), Value::String(selection));
    if !map.contains_key("provider_id") {
        map.insert("provider_id".to_owned(), Value::String(provider_id));
    }
}

fn normalize_permission_fields(map: &mut Map<String, Value>) {
    let Some(permissions) = map.remove("permissions") else {
        return;
    };
    match permissions {
        Value::Array(native_rules) => {
            let mut combined = match map.remove("permission") {
                Some(Value::Array(legacy_rules)) => legacy_rules,
                Some(other) => {
                    map.insert("permission".to_owned(), other);
                    return;
                }
                None => Vec::new(),
            };
            combined.extend(native_rules);
            map.insert("permission".to_owned(), Value::Array(combined));
        }
        Value::String(posture) => {
            if matches!(map.get("permission_posture"), None | Some(Value::Null)) {
                map.insert("permission_posture".to_owned(), Value::String(posture));
            }
        }
        other => {
            map.insert("permissions".to_owned(), other);
        }
    }
}

/// Extract `(provider_id, model_id)` from either OpenCode model shape.
fn model_selection_parts(value: &Value) -> Option<(String, String)> {
    match value {
        Value::String(raw) => {
            let (provider, rest) = raw.trim().split_once('/')?;
            let model = rest.split_once('#').map_or(rest, |(model, _)| model);
            let provider = provider.trim();
            let model = model.trim();
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            Some((provider.to_owned(), model.to_owned()))
        }
        Value::Object(object) => {
            let provider = object.get("providerID").and_then(Value::as_str)?.trim();
            let model = object.get("model").and_then(Value::as_str)?.trim();
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            Some((provider.to_owned(), model.to_owned()))
        }
        _ => None,
    }
}

fn nested_string<'a>(entry: &'a Map<String, Value>, path: &[&str]) -> Option<&'a str> {
    let mut current = entry.get(*path.first()?)?;
    for key in &path[1..] {
        current = current.get(*key)?;
    }
    current
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn collect_provider_overlay(entry: &Map<String, Value>) -> Map<String, Value> {
    entry
        .iter()
        .filter(|(key, _)| !CONFIGURED_PROVIDER_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn normalize_providers_map(map: &mut Map<String, Value>) {
    let Some(providers) = map.remove("providers") else {
        return;
    };
    let selection = map.get("model").and_then(model_selection_parts);
    let mut overlays = Map::new();
    match providers {
        Value::Object(entries) => {
            if entries.values().any(|entry| !entry.is_object()) {
                map.insert("providers".to_owned(), Value::Object(entries));
                return;
            }
            let mut converted = Vec::with_capacity(entries.len());
            for (provider_id, entry_value) in &entries {
                let Some(entry) = entry_value.as_object() else {
                    continue;
                };
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| provider_id.clone());
                let base_url = [
                    &["settings", "baseURL"][..],
                    &["settings", "base_url"][..],
                    &["baseURL"][..],
                    &["base_url"][..],
                    &["options", "baseURL"][..],
                    &["options", "base_url"][..],
                ]
                .into_iter()
                .find_map(|path| nested_string(entry, path))
                .unwrap_or("")
                .to_owned();
                let package = entry.get("package").and_then(Value::as_str).unwrap_or("");
                let signal = format!("{provider_id} {package} {base_url}").to_ascii_lowercase();
                let kind = if signal.contains("anthropic") {
                    "anthropic"
                } else {
                    "openai"
                };
                let api_key_env = entry
                    .get("env")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items.iter().find_map(|item| {
                            item.as_str()
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                        })
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if kind == "anthropic" {
                            "ANTHROPIC_API_KEY".to_owned()
                        } else {
                            "OPENAI_API_KEY".to_owned()
                        }
                    });
                let selected_model = selection
                    .as_ref()
                    .filter(|(selected_provider, _)| selected_provider == provider_id)
                    .map(|(_, model)| model.clone());
                let models = entry.get("models").and_then(Value::as_object);
                let model = selected_model
                    .or_else(|| models.and_then(|models| models.keys().next().cloned()))
                    .unwrap_or_default();
                let context_window = models
                    .and_then(|models| models.get(&model))
                    .and_then(|model| model.get("limit"))
                    .and_then(|limit| limit.get("context"))
                    .and_then(Value::as_u64);

                let mut provider = Map::new();
                provider.insert("name".to_owned(), Value::String(name.clone()));
                provider.insert("provider".to_owned(), Value::String(kind.to_owned()));
                provider.insert("base_url".to_owned(), Value::String(base_url));
                provider.insert("api_key_env".to_owned(), Value::String(api_key_env));
                provider.insert("model".to_owned(), Value::String(model));
                if let Some(context_window) = context_window {
                    provider.insert("context_window".to_owned(), Value::from(context_window));
                }
                converted.push(Value::Object(provider));

                let overlay = collect_provider_overlay(entry);
                if !overlay.is_empty() {
                    overlays.insert(name, Value::Object(overlay));
                }
            }
            map.insert("providers".to_owned(), Value::Array(converted));
        }
        Value::Array(entries) => {
            for entry in &entries {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                let Some(name) = object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let overlay = collect_provider_overlay(object);
                if !overlay.is_empty() {
                    overlays.insert(name.to_owned(), Value::Object(overlay));
                }
            }
            map.insert("providers".to_owned(), Value::Array(entries));
        }
        other => {
            map.insert("providers".to_owned(), other);
            return;
        }
    }
    if !overlays.is_empty() {
        map.insert(PROVIDER_OVERLAYS_KEY.to_owned(), Value::Object(overlays));
    }
}

/// Top-level keys owned by [`Config`]. Used when saving so unrelated keys
/// (settings the runtime does not own, future keys, foreign tool keys) survive.
const KNOWN_CONFIG_KEYS: &[&str] = &[
    "base_url",
    "provider",
    "fallback_model",
    "fallback_endpoints",
    "providers",
    "memory_provider",
    "model",
    "api_key_env",
    "search",
    "context_window",
    "context",
    "workspace_root",
    "max_steps",
    "max_output_tokens",
    "stream_silence_secs",
    "learning_review_every",
    "memory_nudge_interval",
    "verification_nudge_limit",
    "verify_repair_limit",
    "turn_deadline_secs",
    "title_model",
    "ascii_fallback",
    "thinking",
    "thinking_budget_tokens",
    "thinking_effort",
    "mode",
    "security",
    "theme",
    "layout",
    "connection",
    "tool_permissions",
    "skill_proposal_gate",
    "evolution",
    "companion",
    "companion_form",
    "companion_small",
    "presence",
    "usage_mode",
    "web",
    "pricing",
    "session_cost_warn_usd",
    "permission",
    "permissions",
    "permission_posture",
    "agents",
    "commands",
    "instructions",
    "skills",
    "formatter",
    "lsp",
    "snapshots",
    "watcher",
    "worktree",
    "websearch",
    "compaction",
];

impl Config {
    /// Load the layered config for the current workspace:
    /// system → global `$VIKRAM_HOME/config.json[c]` → explicit `VIKRAM_CONFIG`
    /// → project `.vikram/config.json[c]` ancestors (closer wins).
    ///
    /// A single-file `$VIKRAM_HOME/config.json` loads exactly as before, with
    /// JSONC comments/trailing commas and `{env:}`/`{file:}` substitution added.
    pub fn load() -> Result<Self, RuntimeError> {
        let options = crate::config_layers::DiscoveryOptions::from_env();
        let sources = crate::config_layers::discover_sources(&options);
        Self::load_from_layers(&sources)
    }

    /// Load the layered config with `workspace` supplying project ancestors and
    /// the process `VIKRAM_HOME` supplying the global layer (no system or
    /// OpenCode compatibility layers).
    pub fn load_in_workspace(workspace: &Path) -> Result<Self, RuntimeError> {
        let options =
            crate::config_layers::DiscoveryOptions::for_workspace(workspace, vikram_home());
        let sources = crate::config_layers::discover_sources(&options);
        Self::load_from_layers(&sources)
    }

    /// Read, substitute, validate, and merge explicit sources in priority order
    /// (lowest first), then deserialize into `Config`.
    pub fn load_from_layers(
        sources: &[crate::config_layers::ConfigSource],
    ) -> Result<Self, RuntimeError> {
        if sources.is_empty() {
            return Ok(Self::default());
        }
        let mut document = crate::config_layers::load_merged_document(sources)?;
        if let Value::Object(map) = &mut document {
            normalize_config_document(map);
        }
        let error_path = sources
            .last()
            .map(|source| source.path.clone())
            .unwrap_or_else(config_path);
        serde_json::from_value(document).map_err(|err| RuntimeError::Config {
            path: error_path,
            reason: err.to_string(),
        })
    }

    /// Load explicit files in priority order (lowest first), useful for tests
    /// and programmatic layering.
    pub fn load_from_files<P: AsRef<Path>>(paths: &[P]) -> Result<Self, RuntimeError> {
        let sources: Vec<crate::config_layers::ConfigSource> = paths
            .iter()
            .map(|path| crate::config_layers::ConfigSource::explicit(path.as_ref().to_path_buf()))
            .collect();
        Self::load_from_layers(&sources)
    }

    pub fn save(&self) -> Result<(), RuntimeError> {
        let path = config_path();
        // A test that forgets VIKRAM_HOME would otherwise rewrite the operator's real config —
        // which is exactly how "test-model" ended up in a live config once. Refuse loudly instead.
        if cfg!(test)
            && std::env::var_os("VIKRAM_HOME").is_none()
            && std::env::var_os("VIKRAM_ALLOW_REAL_HOME").is_none()
        {
            return Err(RuntimeError::Config {
                path,
                reason: "a test tried to write the real config; set VIKRAM_HOME to a temp dir \
                         (or VIKRAM_ALLOW_REAL_HOME=1 if that is genuinely intended)"
                    .into(),
            });
        }
        self.save_to_path(&path)
    }

    /// Write this config to `path`, replacing keys `Config` owns while keeping
    /// unrelated keys from an existing document. Comments in the existing file
    /// are not preserved (the rewritten file is plain pretty JSON).
    pub fn save_to_path(&self, path: &Path) -> Result<(), RuntimeError> {
        let serialized = serde_json::to_value(self).map_err(|e| RuntimeError::Config {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
        let Value::Object(mut serialized) = serialized else {
            return Err(RuntimeError::Config {
                path: path.to_path_buf(),
                reason: "config did not serialize to a JSON object".into(),
            });
        };
        if let Some(Value::Object(overlays)) = serialized.remove(PROVIDER_OVERLAYS_KEY)
            && let Some(Value::Array(providers)) = serialized.get_mut("providers")
        {
            for provider in providers.iter_mut() {
                let Some(object) = provider.as_object_mut() else {
                    continue;
                };
                let Some(name) = object.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let Some(Value::Object(overlay)) = overlays.get(name) else {
                    continue;
                };
                for (key, value) in overlay {
                    if !object.contains_key(key) {
                        object.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        let mut document = Map::new();
        if let Ok(existing_raw) = std::fs::read_to_string(path)
            && let Ok(Value::Object(existing)) = crate::config_jsonc::parse_jsonc(&existing_raw)
        {
            document = existing;
        }
        // Drop every key Config owns (including skipped-when-default fields),
        // then write this config's own fields plus its preserved extra keys.
        document.remove(PROVIDER_OVERLAYS_KEY);
        for key in KNOWN_CONFIG_KEYS {
            document.remove(*key);
        }
        for (key, value) in serialized {
            document.insert(key, value);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| RuntimeError::Config {
                path: parent.to_path_buf(),
                reason: e.to_string(),
            })?;
        }
        let body =
            serde_json::to_string_pretty(&Value::Object(document)).expect("config is serializable");
        std::fs::write(path, body).map_err(|e| RuntimeError::Config {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })
    }

    /// The key plus the place it was found in, so diagnostics can name the source instead of
    /// guessing from the variable name.
    pub fn api_key_with_source(&self) -> Option<(String, &'static str)> {
        key_with_source(&self.api_key_env)
    }

    /// The keyed search backend's key, resolved exactly like the model key: the environment first,
    /// then `$VIKRAM_HOME/.env`. `None` means the keyless backend is the only one available.
    pub fn search_api_key_with_source(&self) -> Option<(String, &'static str)> {
        key_with_source(&self.search.api_key_env)
    }

    /// The key is read at call time and never persisted by us. It comes from the environment
    /// variable named in the config, or, if that is unset, from `KEY=value` lines in
    /// `$VIKRAM_HOME/.env` — a file the operator owns and we only read.
    pub fn api_key(&self) -> Option<String> {
        self.api_key_with_source().map(|(value, _)| value)
    }

    /// Whether the variable `env` holds a key, resolved exactly like [`Self::api_key`]. The name is
    /// given without its `$`, so a chooser can say which endpoints are already usable without
    /// claiming the key of the endpoint currently in force.
    pub fn key_present(env: &str) -> bool {
        key_with_source(env).is_some()
    }

    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// A request is possible only when both an endpoint and a way to authenticate exist.
    /// An *empty* `api_key_env` names no variable at all: the openai-compatible kind then
    /// talks to a keyless local server (Ollama, LM Studio) and sends no bearer token. Every
    /// other kind — and an unset-but-named variable — still needs the key to resolve.
    pub fn is_model_configured(&self) -> bool {
        if self.model.trim().is_empty() {
            return false;
        }
        if self.api_key().is_some() {
            return true;
        }
        self.api_key_env.trim().is_empty() && matches!(self.provider.trim(), "" | "openai")
    }

    /// Resolve the key named by any provider's `api_key_env`, the same way [`Self::api_key`]
    /// resolves the primary's. `/models` aggregation reads each configured provider's key by
    /// its own variable name; the secret itself is never stored or returned to a picker.
    pub fn key_for_env(env: &str) -> Option<String> {
        key_with_source(env).map(|(value, _)| value)
    }

    /// The single-provider fields as one provider entry: the active endpoint, named by its
    /// preset or host, carrying the model in force as its default.
    fn primary_provider(&self) -> ConfiguredProvider {
        ConfiguredProvider {
            name: String::new(),
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            model: self.model.clone(),
            context_window: self.context_window,
        }
        .normalized()
    }

    /// One `fallback_endpoints` entry resolved against the primary, the way the provider
    /// layer resolves it: empty fields inherit the primary's values.
    fn fallback_provider(&self, endpoint: &FallbackEndpoint) -> ConfiguredProvider {
        ConfiguredProvider {
            name: String::new(),
            provider: if endpoint.provider.trim().is_empty() {
                self.provider.clone()
            } else {
                endpoint.provider.clone()
            },
            base_url: if endpoint.base_url.trim().is_empty() {
                self.base_url.clone()
            } else {
                endpoint.base_url.clone()
            },
            api_key_env: if endpoint.api_key_env.trim().is_empty() {
                self.api_key_env.clone()
            } else {
                endpoint.api_key_env.clone()
            },
            model: endpoint.model.clone(),
            context_window: endpoint.context_window.or(self.context_window),
        }
        .normalized()
    }

    /// Every provider `/provider` manages and `/models` reads models from, in order.
    ///
    /// A file written before the list existed has `providers == []`; this is its in-memory
    /// migration — the primary becomes one entry named for its endpoint (`default` when the
    /// endpoint has no name), its model preserved as that entry's default, and no file is
    /// rewritten by reading. Hand-written or previously-added entries lead, the active
    /// primary is always present (appended when a hand edit pointed it somewhere new), and
    /// each `fallback_endpoints` entry that names a different endpoint joins as a provider
    /// too, deduped against what is already listed by endpoint — same kind, URL and key
    /// variable, or same URL under the same name. Persisting this view is
    /// [`Self::materialize_providers`], and it happens only on an actual provider edit.
    pub fn configured_providers(&self) -> Vec<ConfiguredProvider> {
        fn push_merged(out: &mut Vec<ConfiguredProvider>, entry: ConfiguredProvider) {
            let entry = entry.clone().normalized();
            if entry.base_url.is_empty() && entry.name == "default" {
                return;
            }
            if let Some(existing) = out.iter_mut().find(|listed| {
                listed.same_endpoint(&entry)
                    || (normalized_base_url(&listed.base_url) == entry.base_url
                        && listed.name.eq_ignore_ascii_case(&entry.name))
            }) {
                if existing.model.is_empty() {
                    existing.model = entry.model;
                }
                if existing.context_window.is_none() {
                    existing.context_window = entry.context_window;
                }
                return;
            }
            out.push(entry);
        }

        let mut out: Vec<ConfiguredProvider> = Vec::new();
        for entry in &self.providers {
            push_merged(&mut out, entry.clone());
        }
        push_merged(&mut out, self.primary_provider());
        for endpoint in &self.fallback_endpoints {
            push_merged(&mut out, self.fallback_provider(endpoint));
        }
        out
    }

    /// Write the migrated view into [`Config::providers`]. Call this only when the operator
    /// actually edits providers (add, remove, activate, switch a model onto another entry):
    /// a plain load followed by an unrelated save keeps the old file shape byte for byte,
    /// because an empty list serializes to nothing.
    pub fn materialize_providers(&mut self) {
        self.providers = self.configured_providers();
    }

    /// Whether `entry` is the provider the single-provider fields currently name.
    pub fn is_active_provider(&self, entry: &ConfiguredProvider) -> bool {
        entry.same_endpoint(&self.primary_provider())
    }

    /// Add a provider, or replace the listed entry for the same endpoint and name. The list
    /// is materialized first, so adding to a legacy single-provider file keeps that provider
    /// as its first entry rather than replacing the file around it. An incoming entry with
    /// no default model does not erase one the listed entry already carries.
    pub fn upsert_provider(&mut self, entry: ConfiguredProvider) -> ConfiguredProvider {
        self.materialize_providers();
        let mut entry = entry.normalized();
        if let Some(existing) = self.providers.iter_mut().find(|listed| {
            listed.same_endpoint(&entry)
                || (normalized_base_url(&listed.base_url) == entry.base_url
                    && listed.name.eq_ignore_ascii_case(&entry.name))
        }) {
            if entry.model.is_empty() {
                entry.model = existing.model.clone();
            }
            if entry.context_window.is_none() {
                entry.context_window = existing.context_window;
            }
            *existing = entry;
            return existing.clone();
        }
        self.providers.push(entry.clone());
        entry
    }

    /// Remove the provider `name` (or its base URL) from the list. The active provider is
    /// refused: it is still the endpoint the primary fields name, so removing its listing
    /// would read as removal while the process kept using it — activate another provider
    /// first. Matching fallback entries are dropped with it, or the failover list would
    /// resurrect the provider in [`Self::configured_providers`] on the next read.
    pub fn remove_provider(&mut self, name: &str) -> Result<bool, String> {
        self.materialize_providers();
        let wanted = name.trim();
        let Some(target) = self
            .providers
            .iter()
            .find(|entry| {
                entry.name.eq_ignore_ascii_case(wanted)
                    || normalized_base_url(&entry.base_url) == normalized_base_url(wanted)
            })
            .cloned()
        else {
            return Ok(false);
        };
        if self.is_active_provider(&target) {
            return Err(format!(
                "`{}` is the active provider; activate another provider before removing it",
                target.name
            ));
        }
        self.providers.retain(|entry| !entry.same_endpoint(&target));
        let mut keep: std::collections::VecDeque<bool> = self
            .fallback_endpoints
            .iter()
            .map(|e| !self.fallback_provider(e).same_endpoint(&target))
            .collect();
        self.fallback_endpoints
            .retain(|_| keep.pop_front().unwrap_or(true));
        Ok(true)
    }

    /// Point the single-provider fields at `entry` — and nothing else. In particular the
    /// model in force is left exactly as it is: choosing a model is `/models`' decision,
    /// and `/provider` activating an endpoint must not silently substitute the entry's
    /// suggested default for the operator's current model.
    pub fn activate_provider(&mut self, entry: &ConfiguredProvider) {
        let entry = entry.clone().normalized();
        self.provider = entry.provider;
        self.base_url = entry.base_url;
        self.api_key_env = entry.api_key_env;
    }
}

/// Read a key named by a config field, reporting which of the two allowed places it came from.
fn key_with_source(name: &str) -> Option<(String, &'static str)> {
    let from_env = std::env::var(name).ok();
    if let Some(value) = from_env.filter(|v| !v.trim().is_empty()) {
        return Some((value, "environment"));
    }
    home_dotenv()
        .get(name)
        .cloned()
        .filter(|v| !v.trim().is_empty())
        .map(|value| (value, "$VIKRAM_HOME/.env"))
}

/// Root for runtime state: `$VIKRAM_HOME`, else `~/.vikram`.
pub fn vikram_home() -> PathBuf {
    if let Some(home) = std::env::var_os("VIKRAM_HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(".vikram")
}

pub fn config_path() -> PathBuf {
    vikram_home().join("config.json")
}

pub fn database_path() -> PathBuf {
    vikram_home().join("vikram.db")
}

/// Create the runtime home with private permissions on Unix.
pub fn ensure_home() -> Result<PathBuf, RuntimeError> {
    let home = vikram_home();
    std::fs::create_dir_all(&home).map_err(|e| RuntimeError::Config {
        path: home.clone(),
        reason: e.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `home` holds `.env` with provider API keys. A directory we could not make private must
        // not be reported as ready, or the keys keep being written somewhere world-readable.
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
            RuntimeError::Config {
                path: home.clone(),
                reason: format!("could not make the secrets directory private (0o700): {e}"),
            }
        })?;
    }
    Ok(home)
}

pub fn mcp_config_path() -> PathBuf {
    vikram_home().join("mcp.json")
}

/// Read `KEY=value` lines from a dotenv file.
pub fn parse_dotenv(raw: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_owned(), unquote(value.trim()).to_owned());
    }
    map
}

fn unquote(value: &str) -> &str {
    let quote = value.chars().next().unwrap_or(' ');
    let wrapped = (quote == '"' || quote == '\'') && value.len() > 1 && value.ends_with(quote);
    if wrapped {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Settings from `$VIKRAM_HOME/.env`, if the operator keeps one. A missing file is normal.
fn home_dotenv() -> std::collections::BTreeMap<String, String> {
    let path = vikram_home().join(".env");
    std::fs::read_to_string(path)
        .map(|raw| parse_dotenv(&raw))
        .unwrap_or_default()
}

/// Set, replace or (with an empty `value`) forget one secret in `$VIKRAM_HOME/.env`.
///
/// The file belongs to the operator: comments and unrelated lines survive, and one variable is
/// rewritten in place rather than the whole file being replaced by a map. It is created 0600 and
/// swapped in by rename, so an interrupted write cannot truncate a key that was already there.
/// Returns the file that changed so the caller can say where the secret went without echoing it.
pub fn write_secret(name: &str, value: &str) -> Result<PathBuf, RuntimeError> {
    let path = vikram_home().join(".env");
    let name = name.trim();
    let value = value.trim();
    let valid_name = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_name {
        return Err(RuntimeError::Config {
            path,
            reason: format!("`{name}` is not an environment variable name"),
        });
    }
    if value.contains(['\n', '\r']) {
        return Err(RuntimeError::Config {
            path,
            reason: "a secret cannot span lines".into(),
        });
    }
    let home = ensure_home()?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    let mut replaced = false;
    let mut kept = Vec::with_capacity(lines.len() + 1);
    for line in lines.drain(..) {
        let bare = line.trim().strip_prefix("export ").unwrap_or(line.trim());
        let is_target = bare
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == name);
        if !is_target {
            kept.push(line);
            continue;
        }
        replaced = true;
        if !value.is_empty() {
            kept.push(format!("{name}={value}"));
        }
    }
    if value.is_empty() && !replaced {
        // Forgetting a variable that was never there is already the desired state.
        return Ok(path);
    }
    if !value.is_empty() && !replaced {
        kept.push(format!("{name}={value}"));
    }
    if kept.is_empty() {
        kept.push("# VIKRAM secrets — one KEY=VALUE per line, never commit this file.".to_owned());
    }
    let body = format!("{}\n", kept.join("\n"));
    let temporary = home.join(format!(".env.{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|e| RuntimeError::Config {
            path: temporary.clone(),
            reason: e.to_string(),
        })?;
        file.write_all(body.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| RuntimeError::Config {
                path: temporary.clone(),
                reason: e.to_string(),
            })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(RuntimeError::Config {
            path,
            reason: error.to_string(),
        });
    }
    Ok(path)
}

pub fn plugins_dir() -> PathBuf {
    vikram_home().join("plugins")
}

/// A configured MCP server entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// A disabled server stays in the file but is never spawned: `into_specs` filters it out, so
    /// the runtime, doctor and `mcp status` all agree it is off.
    #[serde(default = "mcp_server_enabled_default")]
    pub enabled: bool,
    /// Deadline for one `tools/call` on this server, in seconds. Clamped to
    /// 1..=3600 by the client; unset uses the client's 120 s default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

fn mcp_server_enabled_default() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
    /// `vikram mcp serve` exposes exactly these tools over STDIO. Empty means nothing is exposed.
    #[serde(default)]
    pub approved_tools: Vec<String>,
    #[serde(default)]
    pub auth_required: bool,
    #[serde(default)]
    pub auth_token: Option<String>,
}

impl McpConfig {
    pub fn load() -> Self {
        Self::load_result().unwrap_or_default()
    }

    /// `load`, but a missing file is empty while an unreadable or unparseable one is an error —
    /// the difference between "nothing configured" and "configuration is broken".
    pub fn load_result() -> Result<Self, RuntimeError> {
        let path = mcp_config_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => {
                return Err(RuntimeError::Config {
                    path,
                    reason: err.to_string(),
                });
            }
        };
        serde_json::from_str(&raw).map_err(|err| RuntimeError::Config {
            path,
            reason: err.to_string(),
        })
    }

    pub fn save(&self) -> Result<(), RuntimeError> {
        let path = mcp_config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| RuntimeError::Config {
                path: parent.to_path_buf(),
                reason: err.to_string(),
            })?;
        }
        let body = serde_json::to_string_pretty(self).expect("mcp config is serializable");
        std::fs::write(&path, body).map_err(|err| RuntimeError::Config {
            path,
            reason: err.to_string(),
        })
    }

    /// The same servers in the wire-level shape the `vikram-mcp` client consumes. Disabled servers
    /// are left out here so every consumer agrees they are off.
    pub fn into_specs(self) -> Vec<vikram_mcp::ServerSpec> {
        self.servers
            .into_iter()
            .filter(|server| server.enabled)
            .map(|server| vikram_mcp::ServerSpec {
                name: server.name,
                command: server.command,
                args: server.args,
                env: server.env,
                timeout_secs: server.timeout_secs,
            })
            .collect()
    }
}

/// Resolve a path against the workspace root and refuse escapes. Symlinks are resolved
/// component by component so `..` applies to the resolved target, not the lexical spelling.
pub fn resolve_within(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let canonical_root = resolve_symlinks(root)?;
    let resolved = if candidate.is_absolute() {
        resolve_symlinks(candidate)?
    } else {
        resolve_symlinks(&canonical_root.join(candidate))?
    };
    (resolved == canonical_root || resolved.starts_with(&canonical_root)).then_some(resolved)
}

/// Resolve `path` one component at a time, canonicalizing every component that exists so symlink
/// targets — including the parent a `..` climbs to — are the real ones. A component that exists
/// but cannot be canonicalized refuses the whole path; a not-yet-existing tail is kept verbatim
/// because it cannot contain symlinks.
fn resolve_symlinks(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        use std::path::Component;
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                current.pop();
            }
            Component::Normal(name) => {
                current.push(name);
                match current.canonicalize() {
                    Ok(canonical) => current = canonical,
                    Err(_) => {
                        if current.symlink_metadata().is_ok() {
                            return None;
                        }
                    }
                }
            }
        }
    }
    Some(current)
}

/// `VIKRAM_HOME` and the security switches are process-global, and `ModeAvailability` reads them
/// while a runtime is being built, so every test that touches either takes turns on this one lock.
pub static SECURITY_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Clear every environment input, then hold the lock for the calling test. A test that sets one of
/// these without clearing it itself leaks into whichever test runs next in the same process — the
/// list is the backstop, not the test's own hygiene.
pub fn lock_security_env() -> std::sync::MutexGuard<'static, ()> {
    let guard = SECURITY_ENV.lock().unwrap_or_else(|err| err.into_inner());
    for name in [
        "VIKRAM_HOME",
        "VIKRAM_REQUIREMENTS",
        "VIKRAM_DISABLE_BYPASS",
        "VIKRAM_DISABLE_YOLO",
        "VIKRAM_DISABLE_AUTO_APPROVE",
        "VIKRAM_DISABLE_ALWAYS_ALLOW",
        "VIKRAM_ALLOWED_MODES",
        "VIKRAM_TEST_KEY",
        "VIKRAM_SEARCH_API_KEY",
    ] {
        unsafe { std::env::remove_var(name) };
    }
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_home(dir: &Path) -> std::sync::MutexGuard<'static, ()> {
        let guard = lock_security_env();
        unsafe { std::env::set_var("VIKRAM_HOME", dir) };
        guard
    }

    #[test]
    fn a_key_in_the_home_dotenv_is_found_when_the_environment_lacks_it() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(dir.path().join(".env"), "VIKRAM_TEST_KEY=from-the-file\n").unwrap();

        let cfg = Config {
            api_key_env: "VIKRAM_TEST_KEY".into(),
            ..Config::default()
        };
        assert_eq!(cfg.api_key().as_deref(), Some("from-the-file"));
    }

    #[test]
    fn the_environment_wins_over_the_home_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(dir.path().join(".env"), "VIKRAM_TEST_KEY=from-the-file\n").unwrap();
        unsafe { std::env::set_var("VIKRAM_TEST_KEY", "from-the-environment") };

        let cfg = Config {
            api_key_env: "VIKRAM_TEST_KEY".into(),
            ..Config::default()
        };
        assert_eq!(cfg.api_key().as_deref(), Some("from-the-environment"));
    }

    #[cfg(unix)]
    #[test]
    fn the_secrets_home_is_made_private_instead_of_left_as_created() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("vikram");
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _guard = isolated_home(&home);
        ensure_home().expect("a creatable home is ready");
        let mode = std::fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "the home holds `.env` keys, so a group/world-readable one must be tightened"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_home_that_cannot_be_created_is_reported_instead_of_reported_ready() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"").unwrap();
        let home = blocker.join("vikram-home");

        let _guard = isolated_home(&home);
        let err =
            ensure_home().expect_err("a home that does not exist and cannot be made is not ready");
        let text = err.to_string();
        assert!(
            text.contains("vikram-home"),
            "the error names the path the operator has to fix: {text}"
        );
    }

    #[test]
    fn dotenv_comments_quotes_and_export_prefixes_are_handled() {
        let map = parse_dotenv(
            "# comment\n\
             \n\
             PLAIN=value\n\
             export EXPORTED=second\n\
             QUOTED=\"third value\"\n\
             SINGLE='fourth'\n\
             =no-key\n",
        );
        assert_eq!(map.get("PLAIN").map(String::as_str), Some("value"));
        assert_eq!(map.get("EXPORTED").map(String::as_str), Some("second"));
        assert_eq!(map.get("QUOTED").map(String::as_str), Some("third value"));
        assert_eq!(map.get("SINGLE").map(String::as_str), Some("fourth"));
        assert_eq!(map.len(), 4, "a line without a key is not a setting");
    }

    #[test]
    fn writing_a_secret_creates_a_private_file_the_runtime_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());

        let path = write_secret("VIKRAM_TEST_KEY", "  sk-live  ").expect("write a secret");
        assert_eq!(path, dir.path().join(".env"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "VIKRAM_TEST_KEY=sk-live\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "a secret file must not be group/world readable"
            );
        }

        let cfg = Config {
            api_key_env: "VIKRAM_TEST_KEY".into(),
            ..Config::default()
        };
        assert_eq!(cfg.api_key().as_deref(), Some("sk-live"));
    }

    #[test]
    fn writing_a_secret_keeps_the_operator_s_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join(".env"),
            "# mine\nexport OTHER=keep\nVIKRAM_TEST_KEY=old\n",
        )
        .unwrap();

        write_secret("VIKRAM_TEST_KEY", "new").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env")).unwrap(),
            "# mine\nexport OTHER=keep\nVIKRAM_TEST_KEY=new\n"
        );

        write_secret("VIKRAM_TEST_KEY", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env")).unwrap(),
            "# mine\nexport OTHER=keep\n",
            "an empty value forgets the variable and nothing else"
        );
    }

    #[test]
    fn a_secret_needs_a_variable_name() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        for name in ["", "1BAD", "not a name", "A-B"] {
            let error = write_secret(name, "value").expect_err("a bad name is refused");
            assert!(
                error
                    .to_string()
                    .contains("not an environment variable name"),
                "{name}: {error}"
            );
        }
        assert!(
            !dir.path().join(".env").exists(),
            "a refused write must not leave a file behind"
        );
    }

    #[test]
    fn an_empty_or_absent_key_counts_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(dir.path().join(".env"), "VIKRAM_TEST_KEY=   \n").unwrap();

        let cfg = Config {
            api_key_env: "VIKRAM_TEST_KEY".into(),
            model: "some-model".into(),
            ..Config::default()
        };
        assert_eq!(cfg.api_key(), None);
        assert!(!cfg.is_model_configured());
    }

    #[test]
    fn the_key_reports_which_of_the_two_places_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(dir.path().join(".env"), "VIKRAM_TEST_KEY=from-the-file\n").unwrap();
        unsafe { std::env::remove_var("VIKRAM_TEST_KEY") };

        let cfg = Config {
            api_key_env: "VIKRAM_TEST_KEY".into(),
            ..Config::default()
        };
        assert_eq!(
            cfg.api_key_with_source().map(|(_, source)| source),
            Some("$VIKRAM_HOME/.env")
        );

        unsafe { std::env::set_var("VIKRAM_TEST_KEY", "from-the-environment") };
        assert_eq!(
            cfg.api_key_with_source().map(|(_, source)| source),
            Some("environment")
        );
    }

    #[test]
    fn the_memory_nudge_interval_defaults_to_ten() {
        assert_eq!(Config::default().memory_nudge_interval, 10);
    }

    #[test]
    fn autonomy_limits_have_safe_defaults_and_accept_older_files() {
        let defaults = ContextConfig::default();
        assert_eq!(defaults.hard_step_limit, 120);
        assert!(defaults.strict_completion);
        let older: Config = serde_json::from_str(r#"{"model":"m","api_key_env":"K"}"#)
            .expect("a file written before these keys existed still loads");
        assert_eq!(older.context.hard_step_limit, 120);
        assert!(older.context.strict_completion);
    }

    #[test]
    fn tool_timeout_defaults_to_1200_and_an_explicit_zero_round_trips() {
        assert_eq!(ContextConfig::default().tool_timeout_secs, 1200);
        // A file written before `tool_timeout_secs` existed gets the default, not 0
        // (which would silently disable the ceiling).
        let older: Config = serde_json::from_str(r#"{"model":"m","api_key_env":"K"}"#)
            .expect("a file written before this key existed still loads");
        assert_eq!(older.context.tool_timeout_secs, 1200);
        // An explicit 0 is the operator disabling the ceiling, and it survives a
        // serialize/deserialize round-trip instead of snapping back to the default.
        let disabled: ContextConfig =
            serde_json::from_str(r#"{"tool_timeout_secs":0}"#).expect("explicit zero parses");
        assert_eq!(disabled.tool_timeout_secs, 0);
        let round_tripped: ContextConfig =
            serde_json::from_str(&serde_json::to_string(&disabled).expect("serializes"))
                .expect("round-trips");
        assert_eq!(round_tripped.tool_timeout_secs, 0);
        let explicit: ContextConfig =
            serde_json::from_str(r#"{"tool_timeout_secs":1200}"#).expect("explicit default parses");
        assert_eq!(explicit.tool_timeout_secs, 1200);
    }

    #[test]
    fn tool_permissions_default_to_empty() {
        assert!(Config::default().security.tool_permissions.is_empty());
        assert!(Config::default().tool_permissions.is_empty());
        assert!(SecurityConfig::default().tool_permissions.is_empty());
    }

    #[test]
    fn an_unconfigured_model_is_reported_as_unconfigured() {
        let cfg = Config::default();
        assert!(!cfg.is_model_configured());
        assert!(cfg.model.is_empty());
    }

    #[test]
    fn path_escapes_are_refused() {
        let root = Path::new("/work/proj");
        assert!(resolve_within(root, Path::new("src/main.rs")).is_some());
        assert!(resolve_within(root, Path::new("../etc/passwd")).is_none());
        assert!(resolve_within(root, Path::new("/etc/passwd")).is_none());
    }

    #[cfg(unix)]
    fn symlinked_workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        (dir, root)
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_workspace_cannot_read_outside_it() {
        let (dir, root) = symlinked_workspace();
        std::fs::write(dir.path().join("outside/secret.txt"), "x").unwrap();
        assert!(resolve_within(&root, Path::new("link/secret.txt")).is_none());
        assert!(
            resolve_within(&root, Path::new("link/../secret.txt")).is_none(),
            "`..` must apply to the resolved symlink target, not the lexical spelling"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_cannot_be_written_through() {
        let (_dir, root) = symlinked_workspace();
        assert!(resolve_within(&root, Path::new("link/new-file.txt")).is_none());
        assert!(resolve_within(&root, Path::new("link/sub/dir/file.txt")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_paths_still_resolve_including_new_files() {
        let (_dir, root) = symlinked_workspace();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        let existing = resolve_within(&root, Path::new("src/main.rs")).unwrap();
        assert!(existing.ends_with("src/main.rs"));
        let created = resolve_within(&root, Path::new("src/new/module.rs")).unwrap();
        assert!(created.ends_with("src/new/module.rs"));
        assert!(resolve_within(&root, Path::new(".")).is_some());
        assert!(resolve_within(&root, Path::new("../escape")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_workspace_root_still_confines() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-ws");
        std::fs::create_dir_all(&real).unwrap();
        let link_root = dir.path().join("link-ws");
        std::os::unix::fs::symlink(&real, &link_root).unwrap();
        let resolved = resolve_within(&link_root, Path::new("file.txt")).unwrap();
        assert!(resolved.starts_with(real.canonicalize().unwrap()));
        assert!(resolve_within(&link_root, Path::new("../outside")).is_none());
    }

    /// Neutralise every layer a test is not deliberately setting, then restore on the same lock.
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        lock_security_env()
    }

    #[test]
    fn a_config_written_before_modes_exist_still_loads_as_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"base_url":"https://x/v1","model":"m","api_key_env":"K","max_steps":8}"#,
        )
        .unwrap();
        let config = Config::load().unwrap();
        assert_eq!(config.mode, PermissionMode::AcceptEdits);
        assert_eq!(config.security, SecurityConfig::default());
        assert_eq!(config.search, SearchConfig::default());
    }

    #[test]
    fn the_search_key_is_read_like_the_model_key_and_never_stored() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join(".env"),
            "VIKRAM_SEARCH_API_KEY=from-the-file\n",
        )
        .unwrap();
        unsafe { std::env::remove_var("VIKRAM_SEARCH_API_KEY") };

        let cfg = Config::default();
        assert_eq!(
            cfg.search_api_key_with_source().map(|(_, source)| source),
            Some("$VIKRAM_HOME/.env")
        );
        unsafe { std::env::set_var("VIKRAM_SEARCH_API_KEY", "from-the-environment") };
        assert_eq!(
            cfg.search_api_key_with_source().map(|(_, source)| source),
            Some("environment")
        );
    }

    #[test]
    fn a_posture_forbidden_by_the_system_file_cannot_be_turned_on() {
        let _env = lock_env();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requirements.json");
        std::fs::write(&path, r#"{"disable_bypass":true}"#).unwrap();
        unsafe { std::env::set_var("VIKRAM_REQUIREMENTS", &path) };

        let availability = ModeAvailability::resolve(&SecurityConfig::default());
        assert!(!availability.permits(PermissionMode::Bypass));
        assert_eq!(
            availability.refusal(PermissionMode::Bypass),
            Some(("`security.disable_bypass`", "system requirements"))
        );
        // The spelling earlier versions wrote still loads through the serde alias.
        let legacy: SecurityConfig = serde_json::from_str(r#"{"disable_yolo":true}"#).unwrap();
        assert!(legacy.disable_bypass);
        // The operator's own config cannot widen what the system layer refused.
        let widened = ModeAvailability::resolve(&SecurityConfig {
            allowed_modes: Some(vec![PermissionMode::Bypass]),
            ..Default::default()
        });
        assert!(!widened.permits(PermissionMode::Bypass));
    }

    #[test]
    fn a_machine_switch_forbids_keeping_an_approval_without_forbidding_asking() {
        let _guard = lock_env();
        let open = ModeAvailability::resolve(&SecurityConfig::default());
        assert_eq!(open.always_allow_refusal(), None);
        unsafe { std::env::set_var("VIKRAM_DISABLE_ALWAYS_ALLOW", "1") };
        let closed = ModeAvailability::resolve(&SecurityConfig::default());
        assert_eq!(
            closed.always_allow_refusal(),
            Some(("`security.disable_always_allow`", "environment"))
        );
        // Nothing about the postures themselves changed: the runtime still asks, it just forgets.
        assert_eq!(closed.available(), open.available());
        unsafe { std::env::remove_var("VIKRAM_DISABLE_ALWAYS_ALLOW") };
    }

    #[test]
    fn an_environment_switch_forbids_a_posture_without_editing_anyones_config() {
        let _env = lock_env();
        unsafe { std::env::set_var("VIKRAM_DISABLE_AUTO_APPROVE", "1") };
        let availability = ModeAvailability::resolve(&SecurityConfig::default());
        for mode in [
            PermissionMode::Bypass,
            PermissionMode::Auto,
            PermissionMode::AcceptEdits,
        ] {
            assert!(
                !availability.permits(mode),
                "{mode} approves without a human"
            );
        }
        // Denying on the operator's behalf is not an auto-approval, so it survives.
        assert!(availability.permits(PermissionMode::Ask));
        assert!(availability.permits(PermissionMode::Plan));
        assert!(availability.permits(PermissionMode::Unattended));
    }

    #[test]
    fn an_allow_list_restricts_rather_than_prefers() {
        let _env = lock_env();
        unsafe { std::env::set_var("VIKRAM_ALLOWED_MODES", "ask,plan") };
        let availability = ModeAvailability::resolve(&SecurityConfig::default());
        assert_eq!(
            availability.available(),
            vec![PermissionMode::Ask, PermissionMode::Plan]
        );
        assert!(!availability.permits(PermissionMode::Auto));
    }

    #[test]
    fn a_forbidden_starting_mode_falls_back_to_the_strictest_one_left() {
        let _env = lock_env();
        let availability = ModeAvailability::resolve(&SecurityConfig {
            allowed_modes: Some(vec![PermissionMode::Bypass, PermissionMode::Auto]),
            ..Default::default()
        });
        assert_eq!(availability.fallback_mode(), PermissionMode::Auto);
        let nothing_but_yolo = ModeAvailability::resolve(&SecurityConfig {
            allowed_modes: Some(vec![PermissionMode::Bypass]),
            ..Default::default()
        });
        assert_eq!(nothing_but_yolo.fallback_mode(), PermissionMode::Bypass);
        // A layer that permits nothing at all still leaves the prompting posture.
        assert_eq!(
            ModeAvailability::empty().fallback_mode(),
            PermissionMode::Ask
        );
    }

    #[test]
    fn every_posture_is_offered_until_a_layer_refuses_it() {
        let _env = lock_env();
        let open = ModeAvailability::resolve(&SecurityConfig::default());
        assert_eq!(open.available().len(), PermissionMode::all().len());
        assert!(
            open.available().contains(&PermissionMode::AllowList),
            "the picker cannot omit a mode the runtime accepts: {:?}",
            open.available()
        );
        // `allow list` prompts for what is not listed, so it is not an auto-approval and survives
        // the switch that forbids approving without a human.
        unsafe { std::env::set_var("VIKRAM_DISABLE_AUTO_APPROVE", "1") };
        let strict = ModeAvailability::resolve(&SecurityConfig::default());
        assert!(strict.permits(PermissionMode::AllowList));
        assert!(!strict.available().contains(&PermissionMode::Bypass));
        unsafe { std::env::remove_var("VIKRAM_DISABLE_AUTO_APPROVE") };
    }

    #[test]
    fn provider_seams_default_to_builtin_and_no_fallback() {
        let cfg = Config::default();
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.memory_provider, "builtin");
        assert!(cfg.fallback_model.is_empty());
    }

    #[test]
    fn provider_seams_parse_from_json() {
        let cfg: Config = serde_json::from_str(
            r#"{"provider":"anthropic","fallback_model":"claude-haiku","memory_provider":"builtin","model":"m"}"#,
        )
        .unwrap();
        assert_eq!(cfg.provider, "anthropic");
        assert_eq!(cfg.fallback_model, "claude-haiku");
        assert_eq!(cfg.memory_provider, "builtin");
    }

    #[test]
    fn fallback_endpoints_round_trip_and_default_to_empty() {
        assert!(Config::default().fallback_endpoints.is_empty());
        let cfg: Config = serde_json::from_str(
            r#"{"model":"m","fallback_endpoints":[
                {"model":"gpt-4o-mini","api_key_env":"OPENAI_API_KEY"},
                {"provider":"anthropic","base_url":"https://proxy.example.com","model":"claude-haiku","api_key_env":"ANTHROPIC_API_KEY","context_window":200000}
            ]}"#,
        )
        .unwrap();
        assert_eq!(cfg.fallback_endpoints.len(), 2);
        assert_eq!(cfg.fallback_endpoints[0].model, "gpt-4o-mini");
        assert_eq!(cfg.fallback_endpoints[0].provider, "");
        assert_eq!(cfg.fallback_endpoints[1].provider, "anthropic");
        assert_eq!(cfg.fallback_endpoints[1].context_window, Some(200_000));
        let body = serde_json::to_string(&cfg).unwrap();
        let again: Config = serde_json::from_str(&body).unwrap();
        assert_eq!(again.fallback_endpoints, cfg.fallback_endpoints);
    }

    #[test]
    fn a_legacy_single_provider_file_migrates_in_memory_to_one_entry() {
        let cfg: Config = serde_json::from_str(
            r#"{"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","model":"gpt-4o"}"#,
        )
        .unwrap();
        assert!(
            cfg.providers.is_empty(),
            "the stored list stays empty until an edit"
        );
        let listed = cfg.configured_providers();
        assert_eq!(listed.len(), 1, "one provider, listed once: {listed:?}");
        assert_eq!(listed[0].name, "OpenAI");
        assert_eq!(listed[0].provider, "openai");
        assert_eq!(listed[0].base_url, "https://api.openai.com/v1");
        assert_eq!(listed[0].api_key_env, "OPENAI_API_KEY");
        assert_eq!(listed[0].model, "gpt-4o", "the model in force is preserved");
        assert!(cfg.is_active_provider(&listed[0]));
        assert!(
            !serde_json::to_string(&cfg)
                .unwrap()
                .contains("\"providers\""),
            "reading never rewrites the file into the new shape"
        );
    }

    #[test]
    fn providers_materialize_only_on_edit_and_round_trip() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","model":"gpt-4o"}"#,
        )
        .unwrap();
        let added = cfg.upsert_provider(ConfiguredProvider {
            name: "NVIDIA NIM".to_owned(),
            provider: "openai".to_owned(),
            base_url: "https://integrate.api.nvidia.com/v1".to_owned(),
            api_key_env: "NVIDIA_API_KEY".to_owned(),
            model: "z-ai/glm-5.3-flash".to_owned(),
            context_window: None,
        });
        assert_eq!(added.name, "NVIDIA NIM");
        assert_eq!(
            cfg.providers.len(),
            2,
            "legacy primary kept, new provider added"
        );
        assert_eq!(cfg.providers[0].model, "gpt-4o");
        // Upserting the same endpoint again replaces rather than duplicates, and an empty
        // incoming model keeps the listed default.
        cfg.upsert_provider(ConfiguredProvider {
            name: "NVIDIA NIM".to_owned(),
            provider: "openai".to_owned(),
            base_url: "https://integrate.api.nvidia.com/v1/".to_owned(),
            api_key_env: "NVIDIA_API_KEY".to_owned(),
            model: String::new(),
            context_window: None,
        });
        assert_eq!(cfg.providers.len(), 2);
        assert_eq!(cfg.providers[1].model, "z-ai/glm-5.3-flash");

        let body = serde_json::to_string(&cfg).unwrap();
        assert!(
            body.contains("\"providers\""),
            "an edited list is written: {body}"
        );
        let again: Config = serde_json::from_str(&body).unwrap();
        assert_eq!(again.providers, cfg.providers);
        assert_eq!(again.configured_providers().len(), 2);
    }

    #[test]
    fn fallback_endpoints_join_the_provider_list_once() {
        let cfg: Config = serde_json::from_str(
            r#"{"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","model":"gpt-4o","fallback_endpoints":[
                {"model":"gpt-4o-mini"},
                {"provider":"anthropic","base_url":"https://proxy.example.com","model":"claude-haiku","api_key_env":"ANTHROPIC_API_KEY"}
            ]}"#,
        )
        .unwrap();
        let listed = cfg.configured_providers();
        assert_eq!(
            listed.len(),
            2,
            "the same-endpoint fallback merges into the primary; the other endpoint joins: {listed:?}"
        );
        assert_eq!(listed[0].model, "gpt-4o");
        assert_eq!(listed[1].provider, "anthropic");
        assert_eq!(listed[1].model, "claude-haiku");
        assert_eq!(listed[1].api_key_env, "ANTHROPIC_API_KEY");
    }

    #[test]
    fn removing_the_active_provider_is_refused_and_other_removals_stick() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","model":"gpt-4o","fallback_endpoints":[
                {"provider":"openai","base_url":"https://integrate.api.nvidia.com/v1","model":"z-ai/glm-5.3-flash","api_key_env":"NVIDIA_API_KEY"}
            ]}"#,
        )
        .unwrap();
        let error = cfg.remove_provider("OpenAI").unwrap_err();
        assert!(error.contains("active provider"), "{error}");

        assert!(cfg.remove_provider("nvidia nim").unwrap());
        assert!(
            cfg.configured_providers()
                .iter()
                .all(|entry| entry.name != "NVIDIA NIM"),
            "a removed fallback provider does not reappear from the failover list"
        );
        assert!(cfg.fallback_endpoints.is_empty());
        assert!(!cfg.remove_provider("nope").unwrap());
    }

    #[test]
    fn activating_a_provider_changes_the_endpoint_and_never_the_model() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","model":"gpt-4o"}"#,
        )
        .unwrap();
        let nvidia = ConfiguredProvider {
            name: "NVIDIA NIM".to_owned(),
            provider: "openai".to_owned(),
            base_url: "https://integrate.api.nvidia.com/v1".to_owned(),
            api_key_env: "NVIDIA_API_KEY".to_owned(),
            model: "z-ai/glm-5.3-flash".to_owned(),
            context_window: None,
        };
        cfg.upsert_provider(nvidia.clone());
        cfg.activate_provider(&nvidia);
        assert_eq!(cfg.base_url, "https://integrate.api.nvidia.com/v1");
        assert_eq!(cfg.api_key_env, "NVIDIA_API_KEY");
        assert_eq!(cfg.model, "gpt-4o", "activation does not pick a model");
        assert!(cfg.is_active_provider(&nvidia));
    }

    #[test]
    fn pricing_defaults_to_empty_and_round_trips() {
        assert!(Config::default().pricing.is_empty(), "no built-in prices");
        let older: Config = serde_json::from_str(r#"{"model":"m","api_key_env":"K"}"#).unwrap();
        assert!(
            older.pricing.is_empty(),
            "a file written before pricing existed still loads, unpriced"
        );

        let cfg: Config = serde_json::from_str(
            r#"{"model":"m","pricing":{
                "priced-model":{"input_per_mtok":2.0,"output_per_mtok":8.0,"cache_read_per_mtok":0.5,"cache_write_per_mtok":4.0},
                "plain-model":{"input_per_mtok":1.5,"output_per_mtok":6.0}
            }}"#,
        )
        .unwrap();
        assert_eq!(cfg.pricing.len(), 2);
        assert_eq!(cfg.pricing["priced-model"].input_per_mtok, 2.0);
        assert_eq!(cfg.pricing["priced-model"].output_per_mtok, 8.0);
        assert_eq!(cfg.pricing["priced-model"].cache_read_per_mtok, Some(0.5));
        assert_eq!(cfg.pricing["priced-model"].cache_write_per_mtok, Some(4.0));
        assert_eq!(
            cfg.pricing["plain-model"].cache_read_per_mtok, None,
            "an unset cache rate stays unset so the input rate applies at display time"
        );
        assert_eq!(cfg.pricing["plain-model"].cache_write_per_mtok, None);

        let body = serde_json::to_string(&cfg).unwrap();
        let again: Config = serde_json::from_str(&body).unwrap();
        assert_eq!(again.pricing, cfg.pricing);
        assert_eq!(
            cfg.session_cost_warn_usd, None,
            "no warning until configured"
        );
    }

    #[test]
    fn estimated_cost_subtracts_cache_slices_and_falls_back_to_input_rate() {
        let priced = ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(4.0),
        };
        // Plain slice 1M of a 1.5M prompt: 2 + 0.125 + 1 + 4 = 7.125.
        let cost = priced.estimated_cost_usd(1_500_000, 500_000, 250_000, 250_000);
        assert!((cost - 7.125).abs() < 1e-9, "{cost}");
        let plain = ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        };
        // Cache slices at the input rate: 2 + 0.5 + 0.5 + 4 = 7.0.
        let cost = plain.estimated_cost_usd(1_500_000, 500_000, 250_000, 250_000);
        assert!((cost - 7.0).abs() < 1e-9, "{cost}");
        // Saturating: cache slices larger than the prompt never go negative.
        let cost = plain.estimated_cost_usd(10, 0, 999, 999);
        assert!((cost - 0.003996).abs() < 1e-12, "{cost}");
    }

    #[test]
    fn scheduled_evolution_is_opt_in() {
        let cfg = Config::default();
        assert!(!cfg.evolution.auto_cycle);
        assert!(!cfg.evolution.auto_benchmark);
        assert_eq!(cfg.evolution.cycle_interval_hours, 24);

        let cfg: Config = serde_json::from_str(
            r#"{"model":"m","evolution":{"auto_cycle":true,"cycle_interval_hours":6,"auto_benchmark":true}}"#,
        )
        .unwrap();
        assert!(cfg.evolution.auto_cycle);
        assert!(cfg.evolution.auto_benchmark);
        assert_eq!(cfg.evolution.cycle_interval_hours, 6);
    }

    #[test]
    fn a_bool_thinking_flag_still_loads_and_means_a_default_budget() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"model":"m","api_key_env":"K","max_steps":8,"thinking":true}"#,
        )
        .unwrap();

        let config = Config::load().unwrap();
        let thinking = crate::provider::ThinkingConfig::from_config(&config);
        assert!(thinking.is_enabled(), "a bare `thinking: true` turns it on");
        assert_eq!(
            thinking.budget_tokens(),
            crate::provider::ThinkingConfig::DEFAULT_BUDGET_TOKENS,
            "an old file names no budget, so the sane default is the one used"
        );
        assert_eq!(
            thinking.effort(),
            None,
            "no level was chosen in the file, so none is invented"
        );
    }

    #[test]
    fn thinking_false_stays_disabled_whatever_budget_or_effort_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"model":"m","api_key_env":"K","thinking":false,"thinking_budget_tokens":8192,"thinking_effort":"high"}"#,
        )
        .unwrap();

        let config = Config::load().unwrap();
        assert_eq!(config.thinking_budget_tokens, Some(8192));
        assert_eq!(config.thinking_effort, Some(ThinkingEffort::High));
        assert!(
            !crate::provider::ThinkingConfig::from_config(&config).is_enabled(),
            "`thinking: false` is the switch, and it is off"
        );
    }

    #[test]
    fn an_explicit_budget_and_effort_reach_the_request_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let _home = isolated_home(dir.path());
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"model":"m","api_key_env":"K","thinking":true,"thinking_budget_tokens":6144,"thinking_effort":"low"}"#,
        )
        .unwrap();

        let thinking = crate::provider::ThinkingConfig::from_config(&Config::load().unwrap());
        assert_eq!(thinking.budget_tokens(), 6144);
        assert_eq!(thinking.effort(), Some(ThinkingEffort::Low));
    }

    #[test]
    fn an_unknown_effort_level_is_refused_rather_than_dropped() {
        let refused = serde_json::from_str::<Config>(r#"{"thinking_effort":"maximum"}"#);
        assert!(
            refused.is_err(),
            "a typo must be a parse error the operator hears about, not a level nothing honours"
        );
    }

    #[test]
    fn companion_form_and_small_default_to_sphere_and_full_size() {
        assert_eq!(Config::default().companion_form, CompanionForm::Sphere);
        assert!(!Config::default().companion_small);
        let older: Config = serde_json::from_str(r#"{"model":"m","api_key_env":"K"}"#)
            .expect("a file written before companion_form/companion_small existed still loads");
        assert_eq!(older.companion_form, CompanionForm::Sphere);
        assert!(!older.companion_small);
    }

    #[test]
    fn companion_form_and_small_round_trip_and_cycle() {
        let cfg: Config = serde_json::from_str(
            r#"{"model":"m","companion_form":"cursor","companion_small":true}"#,
        )
        .unwrap();
        assert_eq!(cfg.companion_form, CompanionForm::Cursor);
        assert!(cfg.companion_small);
        let body = serde_json::to_string(&cfg).unwrap();
        assert!(
            body.contains("\"companion_form\":\"cursor\""),
            "the form is written under its own key: {body}"
        );
        assert!(
            body.contains("\"companion_small\":true"),
            "the small choice is written under its own key: {body}"
        );
        let again: Config = serde_json::from_str(&body).unwrap();
        assert_eq!(again.companion_form, CompanionForm::Cursor);
        assert!(again.companion_small);

        assert_eq!(CompanionForm::Sphere.next(), CompanionForm::Cursor);
        assert_eq!(CompanionForm::Cursor.next(), CompanionForm::Sphere);
        assert_eq!(
            CompanionForm::parse(" Cursor "),
            Some(CompanionForm::Cursor)
        );
        assert_eq!(CompanionForm::parse("globe"), None);
        assert_eq!(CompanionForm::Sphere.as_str(), "sphere");
        assert_eq!(CompanionForm::Cursor.as_str(), "cursor");
    }

    #[test]
    fn the_sandbox_profile_defaults_to_build_and_can_be_narrowed() {
        let defaults = SandboxSettings::default();
        assert!(defaults.enabled);
        assert_eq!(
            defaults.profile,
            crate::sandbox::SandboxProfile::Build,
            "the default has to let a build run, or the assistant cannot build"
        );
        assert!(!defaults.allow_network, "the network is opt-in");

        let narrowed: SandboxSettings = serde_json::from_str(r#"{"profile": "strict"}"#)
            .expect("a strict profile is a legal value");
        assert_eq!(narrowed.profile, crate::sandbox::SandboxProfile::Strict);
        assert!(narrowed.enabled, "an absent key keeps its default");

        let refused = serde_json::from_str::<SandboxSettings>(r#"{"profile": "wide-open"}"#);
        assert!(
            refused.is_err(),
            "an unknown profile must not be guessed at"
        );
    }

    #[test]
    fn existing_native_fields_load_and_save_through_layers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.jsonc");
        std::fs::write(
            &path,
            r#"{
                // native fields keep their existing names and defaults
                "base_url": "https://example.test/v1",
                "model": "gpt-test",
                "api_key_env": "TEST_KEY",
                "max_steps": 12,
                "thinking": true,
                "search": {"backend": "brave", "api_key_env": "SEARCH_KEY"},
                "context": {"tool_timeout_secs": 0},
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.base_url, "https://example.test/v1");
        assert_eq!(config.model, "gpt-test");
        assert_eq!(config.api_key_env, "TEST_KEY");
        assert_eq!(config.max_steps, 12);
        assert!(config.thinking);
        assert_eq!(config.search.backend, SearchBackend::Brave);
        assert_eq!(config.context.tool_timeout_secs, 0);

        let out = dir.path().join("out.json");
        config.save_to_path(&out).unwrap();
        let raw = std::fs::read_to_string(&out).unwrap();
        let reparsed = Config::load_from_files(&[&out]).unwrap();
        assert_eq!(reparsed, config);
        assert!(raw.contains("\"model\": \"gpt-test\""), "{raw}");
    }

    #[test]
    fn layer_precedence_project_overrides_user_and_arrays_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let project = dir.path().join("project.jsonc");
        std::fs::write(
            &user,
            r#"{
                "model": "user-model",
                "instructions": ["user-a", "user-b"],
                "search": {"backend": "bing", "api_key_env": "USER_KEY"}
            }"#,
        )
        .unwrap();
        std::fs::write(
            &project,
            r#"{
                "model": "project-model",
                "instructions": ["project-only",],
                "search": {"api_key_env": "PROJECT_KEY"}
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&user, &project]).unwrap();
        assert_eq!(config.model, "project-model");
        assert_eq!(config.instructions, vec!["project-only"]);
        assert_eq!(
            config.search.backend,
            SearchBackend::Bing,
            "objects deep-merge"
        );
        assert_eq!(config.search.api_key_env, "PROJECT_KEY");
    }

    #[test]
    fn unknown_keys_are_tolerated_and_preserved_across_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "model": "m",
                "confinement": "sandbox",
                "permissions": "accept edit",
                "future_tool_option": {"nested": [1, 2, 3]}
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.model, "m");
        assert_eq!(config.extra["confinement"], serde_json::json!("sandbox"));
        assert_eq!(
            config.extra["permission_posture"],
            serde_json::json!("accept edit")
        );
        assert!(!config.extra.contains_key("permissions"));
        assert_eq!(
            config.extra["future_tool_option"],
            serde_json::json!({"nested": [1, 2, 3]})
        );

        config.save_to_path(&path).unwrap();
        let doc: Value =
            crate::config_jsonc::parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["confinement"], serde_json::json!("sandbox"));
        assert_eq!(doc["permission_posture"], serde_json::json!("accept edit"));
        assert!(doc.get("permissions").is_none());
        assert_eq!(
            doc["future_tool_option"],
            serde_json::json!({"nested": [1, 2, 3]})
        );
        assert_eq!(Config::load_from_files(&[&path]).unwrap(), config);
    }

    #[test]
    fn new_typed_fields_parse_from_config_layers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.jsonc");
        std::fs::write(
            &path,
            r#"{
                "model": "m",
                "permission": [
                    {"action": "bash", "resource": "*", "effect": "ask"},
                    {"action": "edit", "resource": "src/**", "effect": "allow"},
                ],
                "agents": {
                    "build": {"model": "anthropic/claude-sonnet", "mode": "primary"},
                    "review": {"mode": "subagent", "hidden": true},
                },
                "instructions": ["CONTRIBUTING.md"],
                "skills": ["./skills"],
                "formatter": {"prettier": {"command": ["prettier", "--write"]}},
                "lsp": {"rust": {"command": ["rust-analyzer"]}},
                "snapshots": false,
                "watcher": {"ignore": ["target/"]},
                "worktree": {"directory": "../worktrees"},
                "websearch": {"provider": "exa"},
                "compaction": {"auto": true, "keep": {"tokens": 4000}, "buffer": "20%"},
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.permission.len(), 2);
        assert_eq!(config.permission[0].effect, PermissionEffect::Ask);
        assert!(matches!(
            config.agents["build"].model,
            Some(ModelSelection::Short(_))
        ));
        assert_eq!(config.agents["review"].mode, Some(AgentMode::Subagent));
        assert_eq!(config.instructions, vec!["CONTRIBUTING.md"]);
        assert_eq!(config.skills, vec!["./skills"]);
        assert!(config.formatter.is_some());
        assert!(config.lsp.is_some());
        assert_eq!(config.snapshots, Some(false));
        assert_eq!(config.watcher.ignore, vec!["target/"]);
        assert_eq!(config.worktree.directory.as_deref(), Some("../worktrees"));
        assert!(matches!(
            config.websearch,
            Some(WebSearchSelection::Provider(_))
        ));
        assert_eq!(config.compaction.auto, Some(true));
    }

    #[test]
    fn invalid_known_field_type_is_a_clear_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"model": "m", "max_steps": "many"}"#).unwrap();
        let err = Config::load_from_files(&[&path]).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("max_steps"), "{text}");
        assert!(text.contains("number"), "{text}");
        assert!(text.contains("config.json"), "{text}");
    }

    #[test]
    fn opencode_permissions_array_loads_merges_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.jsonc");
        std::fs::write(
            &path,
            r#"{
                "model": "gpt-test",
                "permission": [
                    {"action": "bash", "resource": "git *", "effect": "allow"}
                ],
                "permissions": [
                    {"action": "bash", "resource": "git *", "effect": "deny"},
                    {"action": "bash", "resource": "cargo *", "effect": "ask", "note": "kept"}
                ]
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.permission.len(), 3);
        assert_eq!(config.permission[0].effect, PermissionEffect::Allow);
        assert_eq!(config.permission[1].effect, PermissionEffect::Deny);
        assert_eq!(config.permission[2].effect, PermissionEffect::Ask);
        assert_eq!(
            config.permission[2].extra["note"],
            serde_json::json!("kept")
        );
        assert!(
            !config.extra.contains_key("permissions"),
            "array is folded into canonical permission"
        );

        let out = dir.path().join("out.json");
        config.save_to_path(&out).unwrap();
        let raw = std::fs::read_to_string(&out).unwrap();
        assert!(raw.contains("\"permission\""), "{raw}");
        assert!(!raw.contains("\"permissions\""), "{raw}");
        let reparsed = Config::load_from_files(&[&out]).unwrap();
        assert_eq!(reparsed, config);
    }

    #[test]
    fn legacy_permissions_string_migrates_to_permission_posture_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"model": "m", "permissions": "auto"}"#).unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert!(config.permission.is_empty());
        assert_eq!(
            config.extra.get("permission_posture"),
            Some(&serde_json::json!("auto"))
        );
        assert!(!config.extra.contains_key("permissions"));

        let out = dir.path().join("out.json");
        config.save_to_path(&out).unwrap();
        let raw = std::fs::read_to_string(&out).unwrap();
        assert!(raw.contains("\"permission_posture\""), "{raw}");
        assert!(!raw.contains("\"permissions\""), "{raw}");
        let reparsed = Config::load_from_files(&[&out]).unwrap();
        assert_eq!(reparsed, config);

        let both = dir.path().join("both.json");
        std::fs::write(
            &both,
            r#"{"model": "m", "permission_posture": "plan", "permissions": "auto"}"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&both]).unwrap();
        assert_eq!(
            config.extra.get("permission_posture"),
            Some(&serde_json::json!("plan")),
            "canonical posture wins over legacy string"
        );
        assert!(!config.extra.contains_key("permissions"));
    }

    #[test]
    fn opencode_model_object_and_providers_map_normalize_and_preserve_overlays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        std::fs::write(
            &path,
            r#"{
                "model": {"providerID": "anthropic", "model": "claude-sonnet", "variant": "high"},
                "providers": {
                    "anthropic": {
                        "name": "Anthropic Proxy",
                        "env": ["MY_ANTHROPIC_KEY", "FALLBACK"],
                        "package": "@ai-sdk/anthropic",
                        "settings": {"baseURL": "https://proxy.example/v1"},
                        "headers": {"x-test": "1"},
                        "body": {"temperature": 0.2},
                        "models": {
                            "claude-sonnet": {"limit": {"context": 200000}},
                            "other": {"limit": {"context": 1000}}
                        }
                    },
                    "openrouter": {
                        "baseURL": "https://openrouter.example/v1",
                        "models": {"qwen/qwen3": {"limit": {"context": 32768}}}
                    }
                }
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.model, "anthropic/claude-sonnet#high");
        assert_eq!(
            config.extra.get("provider_id"),
            Some(&serde_json::json!("anthropic"))
        );
        assert_eq!(config.providers.len(), 2);
        let first = &config.providers[0];
        assert_eq!(first.name, "Anthropic Proxy");
        assert_eq!(first.provider, "anthropic");
        assert_eq!(first.base_url, "https://proxy.example/v1");
        assert_eq!(first.api_key_env, "MY_ANTHROPIC_KEY");
        assert_eq!(first.model, "claude-sonnet");
        assert_eq!(first.context_window, Some(200000));
        let second = &config.providers[1];
        assert_eq!(second.name, "openrouter");
        assert_eq!(second.provider, "openai");
        assert_eq!(second.base_url, "https://openrouter.example/v1");
        assert_eq!(second.api_key_env, "OPENAI_API_KEY");
        assert_eq!(second.model, "qwen/qwen3");
        assert_eq!(second.context_window, Some(32768));

        let out = dir.path().join("out.json");
        config.save_to_path(&out).unwrap();
        let raw = std::fs::read_to_string(&out).unwrap();
        assert!(!raw.contains("__vikram_provider_overlays"), "{raw}");
        let saved: Value = serde_json::from_str(&raw).unwrap();
        let saved_providers = saved["providers"].as_array().unwrap();
        assert_eq!(saved_providers[0]["headers"]["x-test"], "1");
        assert_eq!(
            saved_providers[0]["settings"]["baseURL"],
            "https://proxy.example/v1"
        );
        assert_eq!(saved_providers[0]["package"], "@ai-sdk/anthropic");
        assert_eq!(
            saved_providers[0]["models"]["claude-sonnet"]["limit"]["context"],
            200000
        );
        assert_eq!(
            saved_providers[1]["baseURL"],
            "https://openrouter.example/v1"
        );

        let reparsed = Config::load_from_files(&[&out]).unwrap();
        assert_eq!(reparsed, config, "overlays survive load/save round-trip");
    }

    #[test]
    fn native_model_string_and_providers_array_round_trip_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "model": "openai/gpt-4o",
                "providers": [
                    {
                        "name": "NVIDIA NIM",
                        "provider": "openai",
                        "base_url": "https://integrate.api.nvidia.com/v1",
                        "api_key_env": "NVIDIA_API_KEY",
                        "model": "z-ai/glm-5.3-flash",
                        "context_window": 128000
                    }
                ]
            }"#,
        )
        .unwrap();
        let config = Config::load_from_files(&[&path]).unwrap();
        assert_eq!(config.model, "openai/gpt-4o");
        assert!(config.extra.get("provider_id").is_none());
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].name, "NVIDIA NIM");
        assert_eq!(config.providers[0].context_window, Some(128000));
        assert!(!config.extra.contains_key("__vikram_provider_overlays"));

        let out = dir.path().join("out.json");
        config.save_to_path(&out).unwrap();
        let reparsed = Config::load_from_files(&[&out]).unwrap();
        assert_eq!(reparsed, config);
    }
}
