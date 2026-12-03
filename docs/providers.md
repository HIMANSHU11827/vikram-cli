# Providers

Vikram talks to any endpoint that speaks the OpenAI `/chat/completions` API, and to Anthropic's
native Messages API. A provider is a name, a kind (`openai` or `anthropic`), a base URL, the *name*
of the environment variable holding the key, and a suggested model. The key itself is never stored
in config or in the provider list.

## Built-in providers

`vikram presets providers` prints the live table with the endpoint in force marked. The short list:

| id | What it is | Access |
| --- | --- | --- |
| `openai` | OpenAI | paid |
| `anthropic` | Anthropic, native Messages API | paid |
| `deepseek` | DeepSeek | paid |
| `opencode` | OpenCode Go subscription (sends the required session header) | paid |
| `opencode-console` | OpenCode Console pay-as-you-go credits | paid |
| `openrouter` | OpenRouter (one key, many vendors) | mixed (free and paid models) |
| `gemini` | Google Gemini, OpenAI-compatible surface | free tier |
| `groq` | Groq | free tier |
| `cerebras` | Cerebras | free tier |
| `mistral` | Mistral | free tier |
| `sambanova` | SambaNova | free tier |
| `cohere` | Cohere, OpenAI-compatible surface | free tier |
| `nvidia` | NVIDIA NIM | free tier |
| `qwen` | Qwen via DashScope (OpenAI-compatible mode) | free tier |
| `xai` | xAI (Grok) | paid |
| `together` | Together AI | paid |
| `fireworks` | Fireworks AI | paid |
| `perplexity` | Perplexity (search-grounded) | paid |
| `moonshot` | Moonshot (Kimi) | paid |
| `deepinfra` | DeepInfra | paid |
| `hyperbolic` | Hyperbolic | paid |
| `nebius` | Nebius AI Studio | paid |
| `ollama` | Ollama on this machine | local |
| `lmstudio` | LM Studio on this machine | local |
| `vllm` | vLLM on this machine | local |
| `llamacpp` | llama.cpp server on this machine | local |

Access labels are guidance, not billing promises: the provider's own pricing wins, and model ids
change. `presets use` writes a suggested model; `vikram config set model <id>` overrides it.

## Apply one

```sh
vikram presets providers                 # the full table, current endpoint marked
vikram presets use deepseek --yes        # writes provider, base_url, key env, model
vikram setup --provider-preset gemini    # the same, from the setup surface
```

Then put the key where the preset says (never in `config.json`):

```sh
export DEEPSEEK_API_KEY=...
# or append DEEPSEEK_API_KEY=... to ~/.vikram/.env (mode 0600)
```

Local presets have an empty key variable on purpose: `api_key_env` empty is the sentinel the
provider layer reads as "no key needed". Start the server first (`ollama serve`, LM Studio's server,
`vllm serve <model>`, `llama-server -m <model>`), then set a model.

The TUI's provider picker (`/provider` or the provider row) reads the same catalogue, so a provider
added on the CLI appears there too.

## Add your own

Any OpenAI-compatible endpoint — a company relay, Azure OpenAI, a self-hosted gateway, an
Anthropic-compatible proxy:

```sh
vikram presets provider-add relay \
  --name "Company relay" \
  --kind openai \
  --base-url https://relay.example.com/v1 \
  --api-key-env RELAY_API_KEY \
  --model gpt-4.1-mini \
  --access paid \
  --notes "internal gateway; ask #platform for a key"

vikram presets providers | grep relay
vikram presets use relay --yes
```

Anthropic-native endpoints use `--kind anthropic` and a base URL without the `/v1` suffix, because
the runtime appends `/v1/messages`:

```sh
vikram presets provider-add claude-relay \
  --kind anthropic \
  --base-url https://anthropic-proxy.example.com \
  --api-key-env ANTHROPIC_PROXY_KEY
```

Rules the registry enforces:

- the id is lowercase letters, digits, `-`, `_`, and cannot shadow a built-in;
- the base URL must be `http://` or `https://`;
- a remote (`https://`) endpoint needs a key variable name; only a local `http://` endpoint may omit
  it;
- the key variable must look like `RELAY_API_KEY`;
- `--access` is one of `local`, `free`, `free tier`, `mixed`, `paid`, `custom`.

Entries live in `$VIKRAM_HOME/providers.json` (mode 0600, no secrets). Remove one with:

```sh
vikram presets provider-remove relay
```

`presets use` only changes the endpoint fields (`provider`, `base_url`, `api_key_env`, `model`).
Fallbacks, context budgeting, posture and everything else stay yours.

## Keys and precedence

The runtime resolves the key named by `api_key_env` from the process environment first, then from
`$VIKRAM_HOME/.env`. `vikram doctor` reports whether the configured endpoint and key look usable.
`vikram setup` never reads a secret from the terminal into `config.json`; it points you at `.env`.
