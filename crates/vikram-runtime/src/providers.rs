//! Named provider presets: the curated endpoint table behind `vikram presets providers`
//! and `vikram presets use`.
//!
//! The table is data, not code: each row names the provider kind the runtime builds
//! (`openai` for anything speaking `/chat/completions`, `anthropic` for the native
//! Messages API), the base URL that kind appends its path to, the *name* of the
//! environment variable that should hold the key — empty for keyless local servers —
//! and a suggested first model. No secret is ever stored here; a preset carries the
//! variable's name exactly like `config.api_key_env` does.

use crate::config::Config;

/// One row of [`PROVIDER_PRESETS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderPreset {
    /// The id `vikram presets use <id>` accepts. Also the name a user preset would shadow
    /// in spirit, so keep them distinct from `~/.vikram/presets/*.json` stems where possible.
    pub id: &'static str,
    /// Human-facing name for `vikram presets providers`.
    pub name: &'static str,
    /// Provider kind written to `config.provider`: `openai` or `anthropic`.
    pub kind: &'static str,
    /// Endpoint base URL. The openai kind appends `/chat/completions`, the anthropic kind
    /// `/v1/messages`, and model listing appends `/models` to it (plus `/v1` for anthropic).
    pub base_url: &'static str,
    /// Environment variable expected to hold the bearer key. Empty means the endpoint is
    /// keyless — only honest for a local server the operator runs themselves.
    pub api_key_env: &'static str,
    /// Suggested first `config.model`. Empty means "the endpoint's own choice" (a local
    /// server's model is whichever one the operator pulled), so `use` leaves `model` alone.
    pub model: &'static str,
    /// What using it costs, in one word: `local`, `free`, `free tier`, `mixed` or `paid`.
    /// Suggested rows, not a billing promise — the provider's own pricing is the truth.
    pub access: &'static str,
    /// One line on what the operator needs before this endpoint answers.
    pub notes: &'static str,
}

impl ProviderPreset {
    /// Whether this endpoint expects a key at all. Local presets are keyless.
    pub fn requires_key(&self) -> bool {
        !self.api_key_env.trim().is_empty()
    }

    /// Write this preset's fields into `config`, in memory. Only `provider`, `base_url`,
    /// `api_key_env` and (when the preset names one) `model` are touched — fallbacks,
    /// context budgeting and everything else stay the operator's.
    pub fn apply(&self, config: &mut Config) {
        config.provider = self.kind.to_owned();
        config.base_url = self.base_url.to_owned();
        config.api_key_env = self.api_key_env.to_owned();
        if !self.model.is_empty() {
            config.model = self.model.to_owned();
        }
    }
}

/// The curated table. OpenAI-compatible endpoints are the realistic v1: OAuth and
/// credential pools are deliberately absent — the config names one env var per endpoint.
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        kind: "openai",
        base_url: "https://api.openai.com/v1",
        api_key_env: "OPENAI_API_KEY",
        model: "gpt-4o",
        access: "paid",
        notes: "needs OPENAI_API_KEY",
    },
    ProviderPreset {
        id: "opencode",
        name: "OpenCode Go",
        kind: "openai",
        base_url: "https://opencode.ai/inference/go/openai/v1",
        api_key_env: "OPENCODE_API_KEY",
        model: "glm-5.3-flash",
        access: "paid",
        notes: "OpenCode Go subscription; sends the session header Go requires",
    },
    ProviderPreset {
        id: "opencode-console",
        name: "OpenCode Console",
        kind: "openai",
        base_url: "https://opencode.ai/inference/openai/v1",
        api_key_env: "OPENCODE_API_KEY",
        model: "kimi-k3",
        access: "paid",
        notes: "pay-as-you-go Console credits, not the Go subscription",
    },
    ProviderPreset {
        id: "openrouter",
        name: "OpenRouter",
        kind: "openai",
        base_url: "https://openrouter.ai/api/v1",
        api_key_env: "OPENROUTER_API_KEY",
        model: "openai/gpt-4o-mini",
        access: "mixed",
        notes: "one key, many vendors; needs OPENROUTER_API_KEY",
    },
    ProviderPreset {
        id: "groq",
        name: "Groq",
        kind: "openai",
        base_url: "https://api.groq.com/openai/v1",
        api_key_env: "GROQ_API_KEY",
        model: "llama-3.3-70b-versatile",
        access: "free tier",
        notes: "fast open-weight models; needs GROQ_API_KEY",
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        kind: "openai",
        base_url: "https://api.together.xyz/v1",
        api_key_env: "TOGETHER_API_KEY",
        model: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        access: "paid",
        notes: "open-weight hosting; needs TOGETHER_API_KEY",
    },
    ProviderPreset {
        id: "fireworks",
        name: "Fireworks AI",
        kind: "openai",
        base_url: "https://api.fireworks.ai/inference/v1",
        api_key_env: "FIREWORKS_API_KEY",
        model: "accounts/fireworks/models/llama-v3p3-70b-instruct",
        access: "paid",
        notes: "open-weight hosting; needs FIREWORKS_API_KEY",
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama (local)",
        kind: "openai",
        base_url: "http://localhost:11434/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local, no key; `ollama pull <model>` first, then `config set model`",
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio (local)",
        kind: "openai",
        base_url: "http://localhost:1234/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local, no key; start the server in LM Studio, then `config set model`",
    },
    ProviderPreset {
        id: "nvidia",
        name: "NVIDIA NIM",
        kind: "openai",
        base_url: "https://integrate.api.nvidia.com/v1",
        api_key_env: "NVIDIA_API_KEY",
        model: "z-ai/glm-5.3-flash",
        access: "free tier",
        notes: "build.nvidia.com catalog; models rotate, so check `vikram presets providers`/`/model`",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        kind: "openai",
        base_url: "https://api.deepseek.com/v1",
        api_key_env: "DEEPSEEK_API_KEY",
        model: "deepseek-chat",
        access: "paid",
        notes: "needs DEEPSEEK_API_KEY",
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral",
        kind: "openai",
        base_url: "https://api.mistral.ai/v1",
        api_key_env: "MISTRAL_API_KEY",
        model: "mistral-large-latest",
        access: "free tier",
        notes: "needs MISTRAL_API_KEY",
    },
    ProviderPreset {
        id: "gemini",
        name: "Gemini (OpenAI-compat)",
        kind: "openai",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_key_env: "GEMINI_API_KEY",
        model: "gemini-2.5-flash",
        access: "free tier",
        notes: "Google's OpenAI-compatible surface; needs GEMINI_API_KEY",
    },
    ProviderPreset {
        id: "xai",
        name: "xAI (Grok)",
        kind: "openai",
        base_url: "https://api.x.ai/v1",
        api_key_env: "XAI_API_KEY",
        model: "grok-4",
        access: "paid",
        notes: "needs XAI_API_KEY",
    },
    ProviderPreset {
        id: "anthropic",
        name: "Anthropic (native)",
        kind: "anthropic",
        base_url: "https://api.anthropic.com",
        api_key_env: "ANTHROPIC_API_KEY",
        model: "claude-sonnet-4-5",
        access: "paid",
        notes: "native Messages API, not OpenAI-compatible; needs ANTHROPIC_API_KEY",
    },
    ProviderPreset {
        id: "cerebras",
        name: "Cerebras",
        kind: "openai",
        base_url: "https://api.cerebras.ai/v1",
        api_key_env: "CEREBRAS_API_KEY",
        model: "llama-3.3-70b",
        access: "free tier",
        notes: "very fast inference; free tier, needs CEREBRAS_API_KEY",
    },
    ProviderPreset {
        id: "perplexity",
        name: "Perplexity",
        kind: "openai",
        base_url: "https://api.perplexity.ai",
        api_key_env: "PERPLEXITY_API_KEY",
        model: "sonar",
        access: "paid",
        notes: "search-grounded models; needs PERPLEXITY_API_KEY",
    },
    ProviderPreset {
        id: "cohere",
        name: "Cohere",
        kind: "openai",
        base_url: "https://api.cohere.ai/compatibility/v1",
        api_key_env: "COHERE_API_KEY",
        model: "command-r-plus",
        access: "free tier",
        notes: "OpenAI-compatible surface; needs COHERE_API_KEY",
    },
    ProviderPreset {
        id: "moonshot",
        name: "Moonshot (Kimi)",
        kind: "openai",
        base_url: "https://api.moonshot.ai/v1",
        api_key_env: "MOONSHOT_API_KEY",
        model: "",
        access: "paid",
        notes: "set the model your account exposes; needs MOONSHOT_API_KEY",
    },
    ProviderPreset {
        id: "qwen",
        name: "Qwen (DashScope)",
        kind: "openai",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        api_key_env: "DASHSCOPE_API_KEY",
        model: "qwen-plus",
        access: "free tier",
        notes: "Alibaba's OpenAI-compatible mode; needs DASHSCOPE_API_KEY",
    },
    ProviderPreset {
        id: "deepinfra",
        name: "DeepInfra",
        kind: "openai",
        base_url: "https://api.deepinfra.com/v1/openai",
        api_key_env: "DEEPINFRA_API_KEY",
        model: "meta-llama/Meta-Llama-3.1-70B-Instruct",
        access: "paid",
        notes: "open-weight hosting; needs DEEPINFRA_API_KEY",
    },
    ProviderPreset {
        id: "hyperbolic",
        name: "Hyperbolic",
        kind: "openai",
        base_url: "https://api.hyperbolic.xyz/v1",
        api_key_env: "HYPERBOLIC_API_KEY",
        model: "meta-llama/Llama-3.3-70B-Instruct",
        access: "paid",
        notes: "open-weight hosting; needs HYPERBOLIC_API_KEY",
    },
    ProviderPreset {
        id: "nebius",
        name: "Nebius AI Studio",
        kind: "openai",
        base_url: "https://api.studio.nebius.com/v1",
        api_key_env: "NEBIUS_API_KEY",
        model: "meta-llama/Llama-3.3-70B-Instruct",
        access: "paid",
        notes: "open-weight hosting; needs NEBIUS_API_KEY",
    },
    ProviderPreset {
        id: "sambanova",
        name: "SambaNova",
        kind: "openai",
        base_url: "https://api.sambanova.ai/v1",
        api_key_env: "SAMBANOVA_API_KEY",
        model: "Meta-Llama-3.3-70B-Instruct",
        access: "free tier",
        notes: "free tier for open-weight models; needs SAMBANOVA_API_KEY",
    },
    ProviderPreset {
        id: "vllm",
        name: "vLLM (local)",
        kind: "openai",
        base_url: "http://localhost:8000/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local, no key; start `vllm serve <model>` first",
    },
    ProviderPreset {
        id: "llamacpp",
        name: "llama.cpp (local)",
        kind: "openai",
        base_url: "http://localhost:8080/v1",
        api_key_env: "",
        model: "",
        access: "local",
        notes: "local, no key; start `llama-server` first",
    },
];

/// Look a preset up by id, ignoring case and surrounding whitespace.
pub fn provider_preset(id: &str) -> Option<&'static ProviderPreset> {
    let id = id.trim();
    PROVIDER_PRESETS
        .iter()
        .find(|preset| preset.id.eq_ignore_ascii_case(id))
}

/// The name a person knows the configured endpoint by, for interfaces that have room for a name
/// rather than a protocol. `openai-compat` describes how we speak, not who answers.
///
/// A preset that matches both the kind and the URL wins; otherwise the host is the most honest
/// label a custom endpoint can give. An unconfigured endpoint has no name at all, so callers can
/// keep saying "unset" instead of inventing one.
pub fn display_name(kind: &str, base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    if let Some(preset) = PROVIDER_PRESETS.iter().find(|preset| {
        preset.kind.eq_ignore_ascii_case(kind.trim())
            && preset
                .base_url
                .trim_end_matches('/')
                .eq_ignore_ascii_case(base)
    }) {
        return preset.name.to_owned();
    }
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    match after_scheme.split('/').next() {
        Some(host) if !host.is_empty() => host.to_owned(),
        _ => base.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_table_is_well_formed() {
        let mut ids = std::collections::BTreeSet::new();
        for preset in PROVIDER_PRESETS {
            assert!(ids.insert(preset.id), "duplicate preset id {}", preset.id);
            assert!(!preset.name.is_empty(), "{}: empty name", preset.id);
            assert!(
                matches!(
                    preset.access,
                    "local" | "free" | "free tier" | "mixed" | "paid"
                ),
                "{}: unknown access label {}",
                preset.id,
                preset.access
            );
            assert!(
                matches!(preset.kind, "openai" | "anthropic"),
                "{}: bad kind {}",
                preset.id,
                preset.kind
            );
            let url = reqwest::Url::parse(preset.base_url)
                .unwrap_or_else(|e| panic!("{}: base_url does not parse: {e}", preset.id));
            assert!(
                matches!(url.scheme(), "http" | "https"),
                "{}: base_url scheme must be http(s)",
                preset.id
            );
            assert!(
                !preset.api_key_env.trim().is_empty() || preset.base_url.starts_with("http://"),
                "{}: a keyless preset must be a plain-http local endpoint",
                preset.id
            );
            if preset.requires_key() {
                assert!(
                    preset
                        .api_key_env
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
                    "{}: api_key_env should look like an env var name",
                    preset.id
                );
            }
        }
        // The two local presets stay keyless; everything else names a key.
        for id in ["ollama", "lmstudio"] {
            assert!(!provider_preset(id).unwrap().requires_key());
        }
        assert!(
            provider_preset("OPENAI").is_some(),
            "ids match case-insensitively"
        );
        assert!(provider_preset("nope").is_none());
    }

    #[test]
    fn an_endpoint_is_named_the_way_the_operator_knows_it() {
        assert_eq!(
            display_name("openai", "https://opencode.ai/inference/go/openai/v1/"),
            "OpenCode Go"
        );
        assert_eq!(
            display_name("openai", "https://integrate.api.nvidia.com/v1"),
            "NVIDIA NIM"
        );
        assert_eq!(
            display_name("anthropic", "https://api.anthropic.com"),
            "Anthropic (native)"
        );
        assert_eq!(
            display_name("openai", "https://example.com/v1"),
            "example.com",
            "a custom endpoint is named by its host, not by its protocol"
        );
        assert_eq!(
            display_name("openai", ""),
            "",
            "nothing configured has no name to show"
        );
    }

    #[test]
    fn apply_writes_the_endpoint_fields_and_leaves_the_rest() {
        let mut config = Config {
            fallback_model: "keep-me".to_owned(),
            max_steps: 7,
            ..Config::default()
        };

        provider_preset("groq").unwrap().apply(&mut config);
        assert_eq!(config.provider, "openai");
        assert_eq!(config.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(config.api_key_env, "GROQ_API_KEY");
        assert_eq!(config.model, "llama-3.3-70b-versatile");
        assert_eq!(config.fallback_model, "keep-me");
        assert_eq!(config.max_steps, 7);

        // A keyless local preset empties api_key_env on purpose: that is the sentinel the
        // provider layer reads as "no key needed".
        provider_preset("ollama").unwrap().apply(&mut config);
        assert_eq!(config.api_key_env, "");
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        assert!(
            config.is_model_configured(),
            "a keyless endpoint with any model name is configured"
        );

        // A preset with no suggested model does not clobber the operator's choice.
        config.model = "qwen3:32b".to_owned();
        provider_preset("lmstudio").unwrap().apply(&mut config);
        assert_eq!(config.model, "qwen3:32b");

        provider_preset("anthropic").unwrap().apply(&mut config);
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.base_url, "https://api.anthropic.com");
    }
}
