# VIKRAM

<p align="center">
  <b>A personal AI assistant.</b> One Rust binary — interactive TUI, headless chat, multi-platform gateway,
  scheduled jobs, and a desktop companion — over one permission-based permission model and one durable SQLite store.
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust&style=flat-square"></a>
  <a href="#"><img alt="Edition" src="https://img.shields.io/badge/edition-2024-blue?style=flat-square"></a>
  <a href="#"><img alt="Status" src="https://img.shields.io/badge/status-0.2.0-brightgreen?style=flat-square"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue?style=flat-square"></a>
</p>

VIKRAM is built as a *presence* rather than a prompt box: it keeps a durable journal per session,
delegates work to bots, hives and workers, answers from messaging platforms, and runs scheduled
jobs while you are away. Where a feature is partial, this README and the docs say so.

**Target class: the companion.** What that means, and how it differs from an LLM, a chatbot, an agent
or an Alexa-class assistant, is defined in [`docs/companion-class.md`](docs/companion-class.md) —
including what is still missing.

---

## Why VIKRAM

| | |
|---|---|
| **Journal-first execution** | Every message, tool call, tool result and policy decision is appended to a per-session journal before the next step depends on it; records with an outside effect carry an idempotency key (`effect`). A restart replays the journal through `project_from_journal` instead of re-running work. |
| **Permission-based permissions** | A `Deny` outranks every `Allow`, and a mandatory security floor cannot be widened by config, plugins, or policy files. Untrusted content can never grant itself `grant.*`, `policy.*`, or `self.*` verbs. |
| **Real multi-entity work** | Hives (agent teams), bots (persistent workers), and sub-agents share one Ticket engine: conversations, assignments, reports, and recovery all live in SQLite. |
| **Beyond the terminal** | A gateway carries 28 platform modules behind per-sender authorization. A daemon runs cron- and event-triggered agent jobs with retries, delivery targets, and heartbeats. |
| **A tool surface that admits what it costs** | 180 built-in tools registered, but a request carries **23** by default; optional families are admitted by detected facts, capped at 40 tools / 14,800 schema tokens. Anything left out stays reachable through `tools.search`. |

---

## Quick install

```sh
curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh
vikram --version
vikram setup            # choose endpoint / model / key variable (first run)
vikram doctor
```

The installer downloads the latest release for Linux/macOS (x86_64/aarch64), verifies its SHA-256
when `SHA256SUMS` is published, and installs into `~/.local/bin` without sudo. Add `--add-to-path`
to write the PATH line to your shell rc, or `--system` from a checkout for `/usr/local` plus
systemd units.

Prefer to build from source:

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli
sh install.sh --bin target/release/vikram --no-service
```

Requires **Rust 1.89+**. SQLite is bundled (`rusqlite/bundled`) — no system dependencies.
Full per-OS install guide: [`docs/install.md`](docs/install.md).

---

## Quick start

```sh
vikram                    # interactive TUI
vikram chat "explain this repo"
vikram chat --interactive # REPL-style session on one session
vikram doctor             # check local prerequisites and config
```

First run creates `~/.vikram/` (mode `0700`) and the SQLite database. Point it at a model with
`--model` / `--base-url` or `~/.vikram/config.json`; the key is read from the env var named by
`api_key_env`, with `~/.vikram/.env` as fallback. Any OpenAI-compatible endpoint works, plus a
native Anthropic backend.

### Three surfaces, one runtime

The same binary gives you three ways in. They share one `~/.vikram` store, one policy and one
journal, so a headless `vikram chat` run lands in the session list the TUI shows.

| Surface | Start it with | What it is |
|---|---|---|
| **TUI** | `vikram` | Full terminal interface: tabs, transcript, panels, approvals |
| **Browser** | `vikram web` | The same TUI in a tab — a PTY in, a WebSocket out, no second UI |
| **CLI** | `vikram chat "…"` + `vikram <verb> …` | One-shot turns and operator commands |
| **Companion** | `vikram companion` | The sphere on a desktop overlay — a presence over your work |

---

## The terminal interface

`vikram` opens a responsive TUI: session tabs, transcript, optional BOTS and HIVE panes, a notice
row, and a composer with an explicit send mode (while a turn runs, `Enter` steers by default like
OpenCode; `Ctrl+X` then `Enter` queues; `Tab` flips between *queue* and *steer*).

- **50 slash commands** behind one table — popup, `/help`, and palette read the same list.
- **Mouse = keyboard** — every chip, tab, picker row, suggestion, approval request, and pane
  records its hit region while drawing; a click runs the same handler the chord does.
- **Honest panels** — read-only views carry `esc close` and nothing else; empty states explain
  themselves.
- **Approvals that stay reachable** — pending permission requests queue up; `a`/`d`/`p` chords and
  `allow` rules persist what you decide.
- **Voice, local by default** — wavo ASR and piper/espeak-ng TTS run on this machine; Cactus is
  opt-in and off by default. `/voice` toggles hands-free mode; `Ctrl+G` dictates one utterance.
- **Media control** — `media.play`, `media.stop`, `media.status` drive a local player from a search
  query or an http(s) link.

Key map and hit-region contract: [`docs/tui.md`](docs/tui.md).

### The same interface in a browser

`vikram web` puts the TUI in a browser tab without a second UI. Loopback by default, with direct
TLS (`--tls-cert`/`--tls-key`) or a TLS reverse proxy (`--trust-proxy`). Each account keeps one
PTY across reloads (30 minutes idle, replayed on reconnect). Setup, modes, roles, security model:
[`docs/web.md`](docs/web.md).

---

## Architecture

```
User (TUI / headless chat / gateway platforms / daemon jobs)
  └─► Runtime::boot ── store · memory · provider · MCP · plugins · skills · evolution
        └─► Turn loop ── skills/identity injection → provider stream → tools under policy → journal
  └─► Shutdown (cancel all, flush journal)
```

23 workspace crates, layered:

```
vikram-contracts   IDs, messages, policy types, journal, trust, tickets
vikram-policy      permission-based evaluation + non-widenable mandatory floor
vikram-store       SQLite durable state (WAL)
vikram-runtime     host: sessions, agents, providers, tools, MCP, plugins, skills, memory,
                   context engine, learning, workspace, sandbox, tickets
vikram-gateway     28 platform modules + access control + ingress
vikram-daemon      scheduled jobs: claim/settle transactions, retries, delivery, heartbeats
vikram-evolution   experience → reflection → proposals learning pipeline
vikram-link        remote devices over HTTP + WebSocket; per-device tiers, audited actions
vikram-companion   CPU renderer for the companion sphere (RGBA, no GPU, unsafe forbidden)
vikram-tui         ratatui interface
vikram-cli         the `vikram` binary
supporting         vikram-skills · vikram-mcp · vikram-sandbox · vikram-terminals ·
                   vikram-codeindex · vikram-acp · vikram-bench · vikram-voice ·
                   vikram-cactus · vikram-cactus-sys · vikram-gpu
```

---

## Security model

- **Permission-based.** You choose one of 7 postures — `ask`, `accept edit`, `plan`, `auto`,
  `unattended`, `bypass`, `allow list`:
  - `ask` — reads, in-workspace writes and ordinary commands run; gated actions prompt.
  - `accept edit` — ask + workspace writes auto-approved.
  - `plan` — read-only; mutations refused.
  - `auto` — deterministic risk tiers; `Destructive` is never auto-approved.
  - `unattended` — prompts become denials.
  - `bypass` — prompts auto-approved; the safety floor still applies.
  - `allow list` — only saved rules run quietly.
- **Safety floor** — a few dangerous cases are always blocked, no matter the posture.
- **Gateway authorization** — inbound platform messages are checked before they reach the runtime.
- **Sandboxed execution** — shell/PTY/verify tools honour the sandbox profile (bubblewrap on
  Linux, Seatbelt on macOS; pass-through on Windows with the reason reported).
- **Plugin isolation** — plugin ids are validated and canonicalized under the plugin root.
- **File-integrity watch** — watched paths are re-hashed every pass; changes are reported.

📖 [`docs/security.md`](docs/security.md) · [`docs/permissions.md`](docs/permissions.md) ·
[`docs/gateway-platforms.md`](docs/gateway-platforms.md)

---

## Entities and work

| Concept | What it is |
|---|---|
| **Session** | One conversation with full history, workspace, and journal |
| **Bot** | Persistent worker with its own context files and Tickets |
| **Sub-agent** | Delegated worker under a parent, narrowed capability scope, authorized reports |
| **Hive** | Team chat of agents/bots with shared authorized context |
| **Ticket** | One durable unit of work shared across all participant types |
| **Entity** | User/profile-scoped named thing (agent, bot, org, project…) with scaffolded context |

---

## Gateway and daemon

**Gateway** (`vikram gateway`) connects the runtime to messaging platforms: 28 modules — Telegram,
Discord, Slack, WhatsApp (bridge and Cloud API), email, IRC, Matrix, Mattermost, Signal, SimpleX,
BlueBubbles, Google Chat, Teams, Feishu, LINE, DingTalk (+ stream), QQ Bot, WeChat (Weixin/WeCom),
Twilio SMS, ntfy, Photon, Yuanbao, Buzz/Nostr, raft and A2A. Webhook signatures verified per
platform; `/a2a` requires `A2A_TOKEN`.

**Daemon** (`vikram cron`) runs scheduled agent jobs — prompts or shell commands on cron
expressions or `on <trigger>` events, with retries, per-job delivery targets, pause/resume,
history, quiet hours and heartbeat monitoring.

---

## CLI surface

```sh
vikram                  # TUI
vikram mode owner|team|users
vikram web              # the same TUI in a browser
vikram companion …      # desktop companion (cursor/docked, drag+pin)
vikram chat "…"         # one-shot headless turn
vikram sessions|project|workspace|files …
vikram entities|users|profiles …
vikram hive|tickets …
vikram bots …
vikram kanban …
vikram cron …
vikram daemon …
vikram gateway …
vikram workers …
vikram link …
vikram evolution …
vikram plugins|skills|mcp|tools …
vikram presets providers|use|provider-add|provider-remove
vikram voice setup
vikram doctor [--fix]
vikram config|allow|presets|learning …
```

---

## Providers

Vikram speaks the OpenAI `/chat/completions` API and Anthropic's native Messages API. Twenty-plus
endpoints built in — OpenAI, Anthropic, DeepSeek, OpenRouter, Gemini, Groq, Cerebras, Mistral,
Together, Fireworks, xAI, Perplexity, Qwen, Ollama, LM Studio, vLLM and more — with free,
free-tier, paid and local labels. Keys are read from the named environment variable or `.env`,
never stored in config. See [`docs/providers.md`](docs/providers.md).

## Configuration

`~/.vikram/config.json` (example, not the built-in defaults):

```json
{
  "model": "…", "base_url": "…", "provider": "openai",
  "api_key_env": "OPENAI_API_KEY",
  "context_window": 128000, "workspace_root": "/work",
  "max_steps": 24, "max_output_tokens": 4096,
  "mode": "ask", "thinking": false, "ascii_fallback": false
}
```

Built-in defaults differ: `base_url` is `https://api.openai.com/v1`, `model` is empty,
`context_window` and `max_output_tokens` are unset (resolved per model), `max_steps` is 24,
`mode` is `ask`, `thinking` is false. `max_steps` is advisory for interactive turns.

Flags: `--model --base-url --workspace --mode --ascii`. See [`docs/cli.md`](docs/cli.md).

---

## Development

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets
```

Rust 2024 edition, MSRV 1.89. Tests live in crate-local `#[cfg(test)]` modules. Project
conventions for agents: [`AGENTS.md`](AGENTS.md) · refinement log: [`REFINEMENT.md`](REFINEMENT.md).

---

## Documentation

| Doc | Contents |
|---|---|
| [`HARNESS.md`](HARNESS.md) | Architecture deep-dive |
| [`docs/tui.md`](docs/tui.md) | TUI layout, keys, mouse contract, commands |
| [`docs/concepts.md`](docs/concepts.md) | Users, profiles, entities, sessions, permissions |
| [`docs/tickets.md`](docs/tickets.md) | Unified Ticket System |
| [`docs/agents.md`](docs/agents.md) | Agents, bots, hives, assignments |
| [`docs/permissions.md`](docs/permissions.md) | Policy model, postures, floor, allow-list |
| [`docs/security.md`](docs/security.md) | Security model and known gaps |
| [`docs/gateway-platforms.md`](docs/gateway-platforms.md) | Platform adapters, auth env, webhook routes |
| [`docs/runtime.md`](docs/runtime.md) | Turn loop and runtime host |
| [`docs/store.md`](docs/store.md) | SQLite schema and durability |
| [`docs/tools.md`](docs/tools.md) | Tool surface |
| [`docs/extension-surfaces.md`](docs/extension-surfaces.md) | Tools vs skills vs plugins vs MCP |
| [`docs/plugins.md`](docs/plugins.md) · [`docs/skills/`](docs/skills/) | Extension systems |
| [`docs/memory.md`](docs/memory.md) · [`docs/context.md`](docs/context.md) | Memory and context management |
| [`docs/evolution.md`](docs/evolution.md) | Learning pipeline |
| [`docs/cli.md`](docs/cli.md) | Operator command reference |
| [`docs/session-workspace.md`](docs/session-workspace.md) | Workspaces, projects, checkpoints |
| [`docs/link.md`](docs/link.md) | Link API, device tiers, token lifecycle |
| [`docs/comparison.md`](docs/comparison.md) | Parity table against other agent frameworks |
| [`docs/roadmap.md`](docs/roadmap.md) | Priorities |
| [`docs/companion.md`](docs/companion.md) | Desktop companion |
| [`docs/companion-class.md`](docs/companion-class.md) | What a companion is, and what is still missing |
| [`docs/always-on.md`](docs/always-on.md) | Always-on presence-session design |
| [`docs/docker.md`](docs/docker.md) · [`docs/kubernetes.md`](docs/kubernetes.md) · [`docs/termux.md`](docs/termux.md) | Deployment guides |

---

## License

MIT OR Apache-2.0