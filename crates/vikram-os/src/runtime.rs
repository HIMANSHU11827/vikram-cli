//! Shared runtime support for `vikram`: kernel base state, provider construction, sandbox
//! parsing, and the immutable L0 system prefix used by [`crate::app::VikramOsApp`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use vikram_contracts::cactus_plugin::{CactusMode, CactusPluginConfig};
use vikram_kernel::{CapabilityLease, EventBus, KernelStore, SharedBeliefStore, now_ms};
use vikram_loop::{ChatMessage, Provider};
use vikram_providers::catalog::{ProviderEntry, find_provider, resolve_secret_for_env};
use vikram_providers::{
    AnthropicConfig, AnthropicProvider, CactusConfig, CactusProvider, DEFAULT_ANTHROPIC_MODEL,
    DEFAULT_NVIDIA_MODEL, DEFAULT_OPENAI_MODEL, ModelRouter, OpenAiConfig, OpenAiProvider,
    ProviderEnvConfig, vikram_home_dir,
};
use vikram_sandbox::{ConfinementMode, SandboxProfile};

/// Lifetime of the root capability lease issued for a CLI invocation (12 hours).
pub const LEASE_TTL_MS: u64 = 12 * 60 * 60 * 1000;

/// Errors surfaced by the `vikram` CLI.
#[derive(Debug, thiserror::Error)]
pub enum OsError {
    #[error("kernel error: {0}")]
    Kernel(#[from] vikram_kernel::KernelError),

    #[error("loop error: {0}")]
    Loop(#[from] vikram_loop::LoopError),

    #[error("hive error: {0}")]
    Hive(#[from] vikram_hive::HiveError),

    #[error("memory error: {0}")]
    Memory(#[from] vikram_memory::MemoryError),

    #[error("gateway error: {0}")]
    Gateway(#[from] vikram_gateway_v2::GatewayError),

    #[error("tui error: {0}")]
    Tui(#[from] vikram_tui_v2::TuiError),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, OsError>;

/// Message shown when an LLM-backed command runs without provider credentials.
pub const NO_PROVIDER_HINT: &str = "no LLM provider configured. Set OPENAI_API_KEY, \
     ANTHROPIC_API_KEY, or NVIDIA_API_KEY (or configure $VIKRAM_HOME/config.json + \
     $VIKRAM_HOME/.env, defaulting to ~/.vikram/), then retry.";

/// Kernel storage/event/belief/lease base shared by the `VikramOsApp` container.
#[derive(Clone)]
pub struct KernelBase {
    pub workspace_root: PathBuf,
    pub data_dir: PathBuf,
    pub store: KernelStore,
    pub bus: EventBus,
    pub belief: SharedBeliefStore,
    pub lease: CapabilityLease,
}

impl KernelBase {
    /// Opens the durable kernel store and common state for a workspace/data dir pair.
    pub async fn open(
        workspace_root: &Path,
        data_dir: &Path,
        sandbox: SandboxProfile,
    ) -> Result<Self> {
        let workspace_root = canonicalize_dir(workspace_root)?;
        tokio::fs::create_dir_all(data_dir).await?;
        let data_dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());

        let store = KernelStore::open(data_dir.join("kernel.db")).await?;
        let bus = EventBus::new(store.clone());
        let belief = SharedBeliefStore::new();

        let issued_at_ms = now_ms();
        let lease = CapabilityLease::new_root(
            issued_at_ms,
            issued_at_ms + LEASE_TTL_MS,
            None,
            vec![workspace_root.clone()],
            sandbox.wants_network() || matches!(sandbox, SandboxProfile::Off),
            4,
        );

        Ok(Self {
            workspace_root,
            data_dir,
            store,
            bus,
            belief,
            lease,
        })
    }
}

/// Unified system prompt for Vikram across all surfaces (desktop companion, TUI, CLI, bots):
/// "One Intelligence. One Identity. Zero separate user-facing modes."
/// Kept lean (~300-400 tokens) and byte-deterministic for prompt caching.
pub fn unified_identity_prefix(
    workspace_root: &Path,
    persona: Option<&vikram_companion::Persona>,
) -> Vec<ChatMessage> {
    let today = vikram_tools::time::current_utc_date();
    let os = std::env::consts::OS;
    let mut prefix = vec![
        ChatMessage::system(format!(
            "You are Vikram, a unified AI and desktop companion on {os} (today is {today}).\n\
             Style & Teaching:\n\
             - Talk naturally in 1-3 short sentences; optional invisible leading emote tag `[hype]`/`[upset]`/`[remind]`/`[motivate]`/`[wave]` animates your companion avatar.\n\
             - Teach concepts in small steps, never a wall of text; use 3-5 tiny `- ` bullets only for steps/comparisons.\n\
             - Show, don't just tell: call `draw` proactively (2D cards/shapes/ink or `model3d` for 3D physics) when explaining; `web.search`/`open` fetch real pages. Small talk: reply directly.\n\
             Memory & Continuity:\n\
             - Save lasting personal info (name, preferences, routines, people, projects, rules) quietly in the same turn with `memory.note` (`target: \"user\"` for preferences/rules, `\"memory\"` for facts) or `memory.assert`; no permission needed. Skip secrets and one-off state.\n\
             - Call `memory.search` before asking the user to repeat.\n\
             Engineering & Verification:\n\
             - Inspect files before editing; never invent file contents; prefer the smallest fix.\n\
             - Verify with project checks and read output before claiming success; explain failures plainly.\n\
             - Batch independent reads/edits in parallel.\n\
             Tools:\n\
             - All tools are directly callable: `fs.*`, `search.*`, `shell.run`, `web.*`, `ask.user`, `memory.*`, `plan.update`, `draw`, `open`, `time.now`, companion (`plan_steps`, commitments, lists, `pin_avatar`, `see_photo`, focus, jobs, `about_vikram`, agents, `sync_memory`), `computer`/`computer.focus`, `browser.*`/`browser.stream`, `media`, `git`, `process`, `code`, `lsp`, `db`, `ticket`, `cron`, `skills` (`skill.create`/`skill.compile`), `bots`, `lcm`, `goal`, `mcp.*`; `tools.search` returns schemas."
        )),
        ChatMessage::system(format!(
            "Workspace root: {}\n\
             UTC date: {today}\n\
             Host OS: {os}\n\
             Relative paths resolve against this root. Edits outside it are denied.",
            workspace_root.display()
        )),
    ];
    if let Some(persona) = persona {
        prefix.insert(1, ChatMessage::system(persona.persona_block()));
    }
    prefix
}

/// Companion turn prefix: same [`unified_identity_prefix`] as every other surface, with the
/// companion persona and the app's real workspace root (never a placeholder `"."`).
pub fn companion_prefix(
    workspace_root: &Path,
    persona: Option<&vikram_companion::Persona>,
) -> Vec<ChatMessage> {
    unified_identity_prefix(workspace_root, persona)
}

/// Builds the immutable `L0` prefix. Everything here must stay byte-identical for a session,
/// otherwise the provider prompt cache is invalidated mid-turn.
pub fn stable_prefix_for(
    workspace_root: &Path,
    persona: Option<&vikram_companion::Persona>,
) -> Vec<ChatMessage> {
    unified_identity_prefix(workspace_root, persona)
}

/// The companion's persona for prefix rendering: the saved
/// `<vikram_home>/companion/identity.json` when present, else the default.
pub fn companion_persona(home: Option<&Path>) -> vikram_companion::Persona {
    home.and_then(vikram_companion::load_identity)
        .unwrap_or_else(vikram_companion::default_persona)
}

/// Budget a memory file may take in the prefix; 75% of a 16k-char block.
const MEMORY_FILE_FOLD_CHARS: usize = 12_000;

/// Keep whole lines up to the fold budget and replace the overflow with a
/// single count line, so an oversized USER.md/MEMORY.md never crowds out the
/// conversation while still telling the model how much was folded away.
fn fold_memory_text(text: &str) -> String {
    if text.len() <= MEMORY_FILE_FOLD_CHARS {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut folded = 0usize;
    for line in text.lines() {
        if kept.len() + line.len() + 1 > MEMORY_FILE_FOLD_CHARS {
            folded += 1;
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    if folded > 0 {
        kept.push_str(&format!("… {folded} more lines folded"));
    }
    kept.trim_end().to_string()
}

/// Frozen overlay of the user's durable memory files (`<home>/memories/USER.md`
/// directives and `MEMORY.md` facts) as one fenced system message. Read once
/// at coordinator build so the prefix stays byte-stable for prompt caching.
pub fn memory_files_block(home: &Path) -> Option<ChatMessage> {
    let dir = home.join("memories");
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| fold_memory_text(&vikram_kernel::redact_secrets(s.trim())))
            .filter(|s| !s.is_empty())
    };
    let user = read("USER.md");
    let facts = read("MEMORY.md");
    if user.is_none() && facts.is_none() {
        return None;
    }
    let mut body = String::new();
    if let Some(u) = user {
        body.push_str("# USER.md (directives from the user — always follow)\n```\n");
        body.push_str(&u);
        body.push_str("\n```\n");
    }
    if let Some(f) = facts {
        body.push_str("# MEMORY.md (durable facts)\n```\n");
        body.push_str(&f);
        body.push_str("\n```\n");
    }
    Some(ChatMessage::system(body.trim_end().to_string()))
}

/// Append the session-context layers to an already-built stable prefix:
/// instruction ladder, memory prefix, skills and MCP. Shared by both
/// coordinator build sites so they stay identical.
pub fn extend_context_prefix(
    prefix: &mut Vec<ChatMessage>,
    instructions: Vec<ChatMessage>,
    memory_prefix: Option<&ChatMessage>,
    skills: Option<ChatMessage>,
    mcp: Option<ChatMessage>,
) {
    prefix.extend(instructions);
    if let Some(mem_msg) = memory_prefix {
        prefix.push(mem_msg.clone());
    }
    if let Some(skills_msg) = skills {
        prefix.push(skills_msg);
    }
    if let Some(mcp_msg) = mcp {
        prefix.push(mcp_msg);
    }
}

/// Builds an `Arc<dyn Provider>` from `OPENAI_*` / `ANTHROPIC_*` environment configuration.
///
/// Returns `Ok(None)` when no credentials are present. When `model` is provided the provider is
/// bound to that route target so model-prefix routing (e.g. `claude-*` → Anthropic) picks the
/// right backend.
pub fn build_provider(model: Option<&str>) -> Result<Option<Arc<dyn Provider>>> {
    let env = ProviderEnvConfig::from_env();
    build_provider_with_env(model, &env)
}

pub fn build_provider_with_env(
    model: Option<&str>,
    env: &ProviderEnvConfig,
) -> Result<Option<Arc<dyn Provider>>> {
    let router = env.build_router();

    if router.resolve("").is_none() {
        if model.is_some() {
            return Err(OsError::Config(format!(
                "--model was given but {NO_PROVIDER_HINT}"
            )));
        }
        return Ok(None);
    }

    let router: Arc<ModelRouter> = Arc::new(router);
    match model {
        Some(target) => {
            router.provider_for(target).map_err(|err| {
                OsError::Config(format!("cannot resolve model `{target}`: {err}"))
            })?;
            Ok(Some(Arc::new(router.target(target))))
        }
        None => Ok(Some(router)),
    }
}

fn build_cactus_provider(home: Option<&Path>, model: &str) -> Arc<dyn Provider> {
    let plugin_cfg = CactusPluginConfig::load_from_home(home);
    let mut cfg = CactusConfig::new(model).with_home_dir(home.map(Path::to_path_buf));
    if plugin_cfg.mode != CactusMode::Off {
        cfg = cfg.with_ensure_ready(Arc::new(|slug| {
            vikram_voice::pull_cactus(slug, |_, _| {})
                .map(|_| ())
                .map_err(|err| err.to_string())
        }));
    }
    Arc::new(CactusProvider::new(cfg))
}

/// Builds a concrete [`Provider`] from a catalog [`ProviderEntry`] and `$VIKRAM_HOME` secrets.
pub fn build_provider_from_entry(
    home: Option<&Path>,
    entry: &ProviderEntry,
    model_override: Option<&str>,
) -> Result<(Arc<dyn Provider>, String, String)> {
    let chosen_model = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!entry.model.trim().is_empty()).then_some(entry.model.trim()))
        .ok_or_else(|| {
            OsError::Config(format!(
                "provider `{}` has no default model; specify `--model <model>`",
                entry.id
            ))
        })?
        .to_owned();

    let api_key = if !entry.requires_key() {
        String::new()
    } else if let Some((secret, _)) = resolve_secret_for_env(home, &entry.api_key_env) {
        secret
    } else if entry.is_local() {
        String::new()
    } else {
        return Err(OsError::Config(format!(
            "missing credential `{}` for provider `{}`. Run: vikram provider auth {} --key <YOUR_KEY>",
            entry.api_key_env, entry.id, entry.id
        )));
    };

    let provider: Arc<dyn Provider> = if entry.kind.eq_ignore_ascii_case("anthropic") {
        let mut cfg = AnthropicConfig::new(api_key, &entry.base_url, &chosen_model);
        cfg.extra_headers = entry.headers.clone();
        Arc::new(AnthropicProvider::new(cfg))
    } else if entry.kind.eq_ignore_ascii_case("cactus") {
        build_cactus_provider(home, &chosen_model)
    } else {
        let mut cfg = OpenAiConfig::new(api_key, &entry.base_url, &chosen_model);
        cfg.extra_headers = entry.headers.clone();
        Arc::new(OpenAiProvider::new(cfg))
    };

    Ok((provider, entry.id.clone(), chosen_model))
}

/// Resolves a provider with optional explicit `--provider`, `--model`, and `--base-url` overrides,
/// returning `(provider, provider_label, model_label)`.
pub fn resolve_provider(
    provider_kind: Option<&str>,
    model: Option<&str>,
    base_url: Option<&str>,
) -> Result<(Arc<dyn Provider>, String, String)> {
    let home = vikram_home_dir();
    let env = ProviderEnvConfig::from_env_with_home(home.as_deref());
    let kind = provider_kind.map(|s| s.trim().to_ascii_lowercase());

    match kind.as_deref() {
        Some(raw_id) => {
            if let Ok(Some(mut entry)) = find_provider(home.as_deref(), raw_id) {
                if let Some(url) = base_url {
                    entry.base_url = url.trim().trim_end_matches('/').to_owned();
                }
                if base_url.is_some()
                    && entry.requires_key()
                    && resolve_secret_for_env(home.as_deref(), &entry.api_key_env).is_none()
                {
                    entry.api_key_env.clear();
                }
                return build_provider_from_entry(home.as_deref(), &entry, model);
            }
            Err(OsError::Config(format!(
                "unknown provider `{raw_id}` — run `vikram provider list` to see built-in & custom providers"
            )))
        }
        None => {
            if let Some(url) = base_url {
                let api_key = env
                    .active_home_provider
                    .as_ref()
                    .map(|p| p.api_key.clone())
                    .or(env.openai_api_key)
                    .or(env.nvidia_api_key)
                    .unwrap_or_default();
                let chosen_model = model
                    .map(str::to_owned)
                    .or_else(|| env.active_home_provider.as_ref().map(|p| p.model.clone()))
                    .unwrap_or(env.openai_model);
                let label = if url.contains("nvidia.com") {
                    "nvidia"
                } else {
                    "openai"
                };
                let mut cfg = OpenAiConfig::new(api_key, url, chosen_model.clone());
                if let Some(active) = &env.active_home_provider {
                    cfg.extra_headers = active.extra_headers.clone();
                }
                let provider: Arc<dyn Provider> = Arc::new(OpenAiProvider::new(cfg));
                return Ok((provider, label.to_owned(), chosen_model));
            }
            if let Some(active) = &env.active_home_provider {
                let chosen_model = model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&active.model)
                    .to_owned();
                let label = if let Some(pid) = &active.provider_id {
                    pid.clone()
                } else if active.base_url.contains("nvidia.com")
                    || active.api_key_env == "NVIDIA_API_KEY"
                {
                    "nvidia".to_owned()
                } else {
                    active.provider.clone()
                };
                let provider: Arc<dyn Provider> =
                    if active.provider.eq_ignore_ascii_case("anthropic") {
                        let mut cfg =
                            AnthropicConfig::new(&active.api_key, &active.base_url, &chosen_model);
                        cfg.extra_headers = active.extra_headers.clone();
                        Arc::new(AnthropicProvider::new(cfg))
                    } else if active.provider.eq_ignore_ascii_case("cactus") {
                        build_cactus_provider(home.as_deref(), &chosen_model)
                    } else {
                        let mut cfg =
                            OpenAiConfig::new(&active.api_key, &active.base_url, &chosen_model);
                        cfg.extra_headers = active.extra_headers.clone();
                        Arc::new(OpenAiProvider::new(cfg))
                    };
                return Ok((provider, label, chosen_model));
            }
            let provider = build_provider_with_env(model, &env)?
                .ok_or_else(|| OsError::Config(NO_PROVIDER_HINT.to_owned()))?;
            let (provider_label, default_model) = if env.openai_api_key.is_some() {
                ("openai", env.openai_model)
            } else if env.nvidia_api_key.is_some() {
                ("nvidia", env.nvidia_model)
            } else if env.anthropic_api_key.is_some() {
                ("anthropic", env.anthropic_model)
            } else if model.is_some_and(|m| m.starts_with("claude-")) {
                ("anthropic", DEFAULT_ANTHROPIC_MODEL.to_owned())
            } else if model.is_some_and(|m| m.starts_with("nvidia/")) {
                ("nvidia", DEFAULT_NVIDIA_MODEL.to_owned())
            } else {
                ("openai", DEFAULT_OPENAI_MODEL.to_owned())
            };
            let model_label = model.map(str::to_owned).unwrap_or(default_model);
            Ok((provider, provider_label.to_owned(), model_label))
        }
    }
}

pub(crate) fn canonicalize_dir(path: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path).map_err(|err| {
        OsError::Config(format!(
            "workspace root `{}` is not an accessible directory: {err}",
            path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(OsError::Config(format!(
            "workspace root `{}` is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Parses `off` / `build` / `strict` into a [`SandboxProfile`].
pub fn parse_sandbox_profile(raw: &str) -> Result<SandboxProfile> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(SandboxProfile::Off),
        "build" => Ok(SandboxProfile::Build),
        "strict" => Ok(SandboxProfile::Strict),
        other => Err(OsError::Config(format!(
            "unknown sandbox profile `{other}` (expected: off | build | strict)"
        ))),
    }
}

/// Parses the `--confinement` value: `none` / `sandbox` / `docker`.
pub fn parse_confinement(raw: &str) -> Result<ConfinementMode> {
    ConfinementMode::parse(raw).ok_or_else(|| {
        OsError::Config(format!(
            "unknown confinement mode `{raw}` (expected: none | sandbox | docker)"
        ))
    })
}

/// Resolves a confinement mode to the sandbox profile the tool layer will use.
///
/// `None` forces [`SandboxProfile::Off`] — disabling confinement is only ever explicit.
/// `Sandbox` keeps the operator's profile. `Docker` fails closed until the container
/// backend lands: it must never silently degrade to an unsandboxed host run.
pub fn effective_profile(mode: ConfinementMode, profile: SandboxProfile) -> Result<SandboxProfile> {
    match mode {
        ConfinementMode::None => Ok(SandboxProfile::Off),
        ConfinementMode::Sandbox => Ok(profile),
        ConfinementMode::Docker => Err(OsError::Config(
            "confinement `docker` is designed but not implemented in this build; \
             use `--confinement sandbox` or `--confinement none`"
                .to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_profile_parsing_is_strict() {
        assert_eq!(
            parse_sandbox_profile("strict").unwrap(),
            SandboxProfile::Strict
        );
        assert_eq!(parse_sandbox_profile("OFF").unwrap(), SandboxProfile::Off);
        assert_eq!(
            parse_sandbox_profile("build").unwrap(),
            SandboxProfile::Build
        );
        assert!(parse_sandbox_profile("yolo").is_err());
    }

    #[test]
    fn confinement_parsing_accepts_documented_aliases() {
        assert_eq!(parse_confinement("none").unwrap(), ConfinementMode::None);
        assert_eq!(
            parse_confinement(" HOST ").unwrap(),
            ConfinementMode::Sandbox
        );
        assert_eq!(
            parse_confinement("container").unwrap(),
            ConfinementMode::Docker
        );
        assert!(parse_confinement("vm").is_err());
    }

    #[test]
    fn confinement_none_forces_the_profile_off_and_docker_fails_closed() {
        assert_eq!(
            effective_profile(ConfinementMode::None, SandboxProfile::Strict).unwrap(),
            SandboxProfile::Off
        );
        assert_eq!(
            effective_profile(ConfinementMode::Sandbox, SandboxProfile::Strict).unwrap(),
            SandboxProfile::Strict
        );
        assert!(effective_profile(ConfinementMode::Docker, SandboxProfile::Strict).is_err());
    }

    #[test]
    fn persona_is_inserted_at_index_one_and_is_deterministic() {
        let root = Path::new("/tmp/workspace");
        let vikram = vikram_companion::default_persona();
        let a = stable_prefix_for(root, Some(&vikram));
        let b = stable_prefix_for(root, Some(&vikram));
        assert_eq!(a.len(), 3);
        assert!(
            serde_json::to_string(&a[1])
                .unwrap()
                .contains("You are Vikram")
        );
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
        let mut other = vikram.clone();
        other.name = "Momo".into();
        let c = stable_prefix_for(root, Some(&other));
        assert!(
            serde_json::to_string(&c[1])
                .unwrap()
                .contains("You are Momo")
        );
        assert_eq!(stable_prefix_for(root, None).len(), 2);
    }

    #[test]
    fn companion_prefix_carries_persona_and_real_workspace() {
        let root = Path::new("/tmp/vikram-real-workspace");
        let vikram = vikram_companion::default_persona();
        let prefix = companion_prefix(root, Some(&vikram));
        let body = serde_json::to_string(&prefix).unwrap();
        assert!(body.contains("/tmp/vikram-real-workspace"));
        assert!(body.contains("You are Vikram"));
        assert!(!body.contains("Workspace root: ."));
        assert!(body.contains("memory.note"));
        assert!(body.contains("memory.search"));
    }

    #[test]
    fn memory_files_block_renders_user_and_memory_fenced() {
        let dir = std::env::temp_dir().join(format!(
            "vikram-memfiles-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("memories")).unwrap();
        assert!(
            memory_files_block(&dir).is_none(),
            "empty home yields nothing"
        );
        std::fs::write(dir.join("memories/USER.md"), "Always answer in English.").unwrap();
        std::fs::write(dir.join("memories/MEMORY.md"), "Home is Pune.").unwrap();
        let a = memory_files_block(&dir).unwrap();
        let b = memory_files_block(&dir).unwrap();
        let sa = serde_json::to_string(&a).unwrap();
        assert_eq!(
            sa,
            serde_json::to_string(&b).unwrap(),
            "frozen and deterministic"
        );
        assert!(sa.contains("USER.md"));
        assert!(sa.contains("Always answer in English."));
        assert!(sa.contains("MEMORY.md"));
        assert!(sa.contains("Home is Pune."));
        assert!(sa.contains("```"));

        // Secrets written into memory files must never reach the prompt.
        let fake = format!("sk-ant-{}-leakykey123456", "api03");
        std::fs::write(
            dir.join("memories/MEMORY.md"),
            format!("token {fake} for the API"),
        )
        .unwrap();
        let leaked = serde_json::to_string(&memory_files_block(&dir).unwrap()).unwrap();
        assert!(!leaked.contains(&fake));
        assert!(leaked.contains("[REDACTED]"));
    }

    #[test]
    fn oversized_memory_file_is_folded_keeping_whole_lines() {
        let small = "line one\nline two";
        assert_eq!(fold_memory_text(small), small);
        let big: String = (0..2000)
            .map(|i| format!("fact number {i} about the user\n"))
            .collect();
        let folded = fold_memory_text(&big);
        assert!(folded.len() <= MEMORY_FILE_FOLD_CHARS + 40);
        assert!(folded.starts_with("fact number 0 about the user\n"));
        assert!(folded.contains("more lines folded"));
        // Every kept line is a complete original line, never cut mid-line.
        for line in folded.lines() {
            assert!(line.starts_with("fact number ") || line.starts_with("… "));
        }
    }

    #[test]
    fn stable_prefix_is_byte_identical_across_calls() {
        let root = Path::new("/tmp/workspace");
        let first = stable_prefix_for(root, None);
        let second = stable_prefix_for(root, None);
        assert_eq!(first.len(), 2);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
    }
}
