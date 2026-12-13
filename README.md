# VIKRAM

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

**A personal AI runtime.** One Rust binary that runs an interactive TUI, a headless chat, a
multi-platform message gateway, a scheduled-job daemon, and a desktop companion — all over one
deny-first permission model and one durable SQLite store.

VIKRAM is built as a presence rather than a prompt box: it keeps a durable journal per session,
delegates work to bots, hives and workers, answers from messaging platforms, and runs scheduled
jobs while you are away. Where a feature is partial, this README and the docs say so.

**Target class: the companion.** What that means, and how it differs from an LLM, a chatbot, an agent or
an Alexa-class assistant, is defined in [`docs/companion-class.md`](docs/companion-class.md) — including
what is still missing.

[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Edition](https://img.shields.io/badge/edition-2024-blue)]()
[![Status](https://img.shields.io/badge/status-0.2.0-brightgreen)]()
[![Tests](https://img.shields.io/badge/tests-4707%20annotations-brightgreen)]()

---

## Why VIKRAM

- **Journal-first execution** — every message, tool call, tool result and policy decision is
  appended to a per-session journal before the next step depends on it, and records with an outside
  effect carry an idempotency key (`effect`). A restart replays the journal through
  `project_from_journal` instead of re-running work (`crates/vikram-contracts/src/journal.rs`,
  `crates/vikram-runtime/src/compaction.rs`).
- **Deny-first permissions** — a `Deny` outranks every `Allow`, and a mandatory security floor
  cannot be widened by config, plugins, or policy files. Untrusted content can never grant itself
  `grant.*`, `policy.*`, or `self.*` verbs.
- **Real multi-entity work** — hives (agent teams), bots (persistent workers), and sub-agents
  share one Ticket engine: conversations, assignments, reports, and recovery all live in SQLite.
- **Beyond the terminal** — a gateway carries 28 platform modules (Telegram, Discord, Slack,
  WhatsApp bridge + Cloud API, email, IRC, Matrix, Mattermost, Signal and more) behind
  per-sender authorization. A daemon runs cron- and event-triggered agent jobs with retries,
  delivery targets, and heartbeats.
- **A tool surface that admits what it costs** — 180 built-in tools are registered, but a request
  carries **23** by default: a working set of files (`fs.glob/list/read/stat/edit/patch/write`),
  search (`search.text`, `git`, `web.search`), execution (`shell.run`, `verify`), memory
  (`memory.search/save`), output (`output.read/list`), workers (`worker.collect/status`,
  `spawn_worker`), planning (`update_plan`), skills (`skill.load`), discovery (`tools.search`) and
  one question to the operator (`ask_user`). Optional families are admitted by detected facts (a
  code index, a display, installed plugins, an enabled gateway, a media player), capped at 40 tools
  and 14,800 schema tokens, and anything left out stays reachable through `tools.search`. See
  [`docs/tools.md`](docs/tools.md).

---

## Quick start

```sh
curl -fsSL https://raw.githubusercontent.com/HIMANSHU11827/vikram-cli/master/install.sh | sh
vikram --version
vikram setup            # choose endpoint/model/key variable (first run)
vikram doctor
```

The installer downloads the latest release for Linux/macOS (x86_64/aarch64), verifies its
SHA-256 when `SHA256SUMS` is published, and installs into `~/.local/bin` without sudo. Add
`--add-to-path` to write the PATH line to your shell rc, or `--system` from a checkout for
`/usr/local` plus systemd units.

Prefer to build from source:

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release --locked -p vikram-cli
sh install.sh --bin target/release/vikram --no-service
```

Requires **Rust 1.89+** for the source build. SQLite is bundled (`rusqlite/bundled`) — no system
dependencies. Full per-OS install guide (Linux, macOS, Windows, Termux):
[`docs/install.md`](docs/install.md)

```sh
vikram                    # interactive TUI
vikram chat "explain this repo"
vikram chat --interactive # REPL-style session on one session
vikram doctor             # check local prerequisites and config
```

First run creates `~/.vikram/` with mode `0700` and the SQLite database; a config file is written
by `vikram config init` (the runtime otherwise runs on built-in defaults). Point it at a model with
`--model` / `--base-url` or `~/.vikram/config.json`; the key is read from the env var named by
`api_key_env`, with `~/.vikram/.env` as the fallback — any OpenAI-compatible endpoint works, plus a
native Anthropic backend.

### Three surfaces, one runtime

The same binary gives you three ways in. The **companion is the overlay** — the sphere on the
desktop — and the TUI and the CLI are the normal work surfaces. They share one `~/.vikram` store,
one policy and one journal, so a headless `vikram chat` run lands in the session list the TUI shows,
and the companion reacts to the same runtime's event feed.

| Surface | Start it with | What it is |
|---|---|---|
| **TUI** | `vikram` | the full terminal interface: tabs, transcript, panels, approvals |
| **Browser** | `vikram web` | the same TUI in a tab — a PTY in, a WebSocket out, no second UI |
| **CLI** | `vikram chat "…"` + `vikram <verb> …` | one-shot turns and the operator commands (sessions, bots, cron, gateway, link, evolution) |
| **Companion** | `vikram companion` | the sphere on a desktop overlay — a presence over your work, not a separate assistant |

### Release 0.2.0 — build and run

```sh
cargo build --release
./target/release/vikram --version     # 0.2.0
./target/release/vikram               # the TUI, from the one `vikram` binary
```

The desktop companion is the same build: `vikram companion` starts it, and it draws the companion
sphere on a `zwlr_layer_surface_v1` surface, so it needs a wlroots compositor (Hyprland included).

```sh
./target/release/vikram companion --mode docked                        # pinned to a corner
./target/release/vikram companion --mode cursor --connect ws://host:7717/ws   # follow the pointer, live feed
./target/release/vikram companion --with-tui                           # sphere beside the terminal
```

`--connect` takes a URL (a running `vikram link serve`); without it the overlay is fed from this
process's own event bus, so no port and no token are involved. `--connect ''` is treated as absent.

Grab the sphere to drag it, drop to pin that spot, double-click to send it back to the corner.
Only the sphere's own input region takes the pointer — every other pixel of the panel stays
click-through, so the desktop keeps working underneath. It fades out after 1.5 s of quiet and wakes
on the next event, plays a materialize/CRT/drop/none entrance on the first frame and on each wake,
bounces when a tool succeeds, and dims for a moment when a turn fails. Ten moods drive the
animation. See [`docs/companion.md`](docs/companion.md).

---

## The terminal interface

`vikram` opens a responsive TUI: session tabs, transcript, optional BOTS and HIVE panes, a notice
row, and a composer with an explicit send mode (while a turn runs `Enter` steers by default like
OpenCode, `Ctrl+X` then `Enter` queues, and `Tab` flips between *queue* and *steer* — the
border title always says which is armed).

- **50 slash commands** behind one table — popup, `/help`, and palette read the same list
  (`crates/vikram-tui/src/commands.rs`).
- **Mouse = keyboard** — every chip, tab, picker row, suggestion, approval request, and pane
  records its hit region while drawing; a click runs the same handler the chord does.
- **Honest panels** — read-only views carry `esc close` and nothing else; empty states explain
  themselves; pickers scroll, filter, and answer clicks.
- **Approvals that stay reachable** — pending permission requests queue up and each is answerable
  by key or click; `a`/`d`/`p` chords and `allow` rules persist what you decide.
- **Voice, local by default** — wavo ASR (`whisper-base.en`, pulled on demand) and piper/espeak-ng
  TTS run on this machine; Cactus is an opt-in engine and is off by default. `/voice` toggles
  hands-free mode, `Ctrl+G` dictates one utterance into the prompt, and
  `vikram voice config set <key> <value>` persists a device, language or VAD gate.
  `stt_enabled` and `tts_enabled` are independent switches.
- **Media control** — `media.play`, `media.stop` and `media.status` drive a local player from a
  search query or an http(s) link; the player runs in its own process group, so a stop kills the
  player and not the agent that launched it.

Key map and hit-region contract: [`docs/tui.md`](docs/tui.md)

### The same interface in a browser

`vikram web` puts the TUI in a browser tab without a second UI: the interface runs unchanged in a
PTY child, xterm.js renders it, and a WebSocket carries keystrokes and resizes. A local run opens
the page for you; sign-in uses the accounts in Vikram's store — the same users, passwords and roles
as the CLI. `vikram mode owner|team|users` is the one switch for who may sign in, and the owner
console at `/admin` manages accounts, the mode and the saved web server settings. Loopback by
default, with direct TLS (`--tls-cert`/`--tls-key`) or a TLS reverse proxy (`--trust-proxy`).

```sh
vikram users new alice --role owner         # create the account locally (never from the browser)
vikram web                                  # http://127.0.0.1:7777
vikram web --public --listen 0.0.0.0 --tls-cert cert.pem --tls-key key.pem \
  --allow-host vikram.example.com           # reachable from the network, over TLS
```

Each account keeps one PTY across reloads and dropped connections (30 minutes idle, replayed on
reconnect), so closing a tab no longer ends a turn. Accounts get their own home and workspace under
`$VIKRAM_HOME/accounts/`; that separates Vikram data, not the host OS. `owner` accounts keep the
configured permission posture; `user` accounts start at `--user-permission` (default `ask`).
`vikram login` applies the same account to the CLI. Setup, modes, roles, security model and limits:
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
vikram-policy      deny-first evaluation + non-widenable mandatory floor
vikram-store       SQLite durable state (WAL)
vikram-runtime     host: sessions, agents, providers, tools, MCP, plugins, skills, memory,
                   context engine, learning, workspace, sandbox, tickets
vikram-gateway     28 platform modules + access control + ingress
vikram-daemon      scheduled jobs: claim/settle transactions, retries, delivery, heartbeats
vikram-evolution   experience → reflection → proposals learning pipeline
vikram-link        remote devices over HTTP + WebSocket; per-device tiers, audited actions
vikram-companion   CPU renderer for the Vikram companion sphere (RGBA, no GPU, `unsafe` forbidden)
vikram-companion-overlay  Wayland layer-shell presence: cursor/docked modes, click-through
vikram-tui         ratatui interface
vikram-cli         the `vikram` binary: TUI, chat, operator commands, gateway, daemon, mcp serve
supporting         vikram-skills · vikram-mcp · vikram-sandbox · vikram-terminals ·
                   vikram-codeindex · vikram-acp · vikram-bench · vikram-voice ·
                   vikram-cactus · vikram-cactus-sys · vikram-gpu
```

---

## Security model

- **Deny-first policy** with posture modes: `ask`, `accept edit` (default), `plan` (read-only),
  `auto`, `auto safe`, `unattended`, `bypass`, `allow list`.
- **The default posture is permissive where the effect is local.** In `accept edit`, reads run, writes
  inside the workspace run, and ordinary commands (`cargo build`, `git status`) run — the command
  denylist still stops for a prompt on `sudo`, `mkfs`, recursive deletes outside the workspace,
  device writes, power-state changes, download-piped-to-shell and `git push`. Network reads run;
  network writes ask. `security.ask_for_every_command` restores ask-before-every-command, and
  `security.allow_push` is what lets `git push` through.
- **Mandatory floor** — mutations outside the workspace root are always denied; delegation depth
  is capped at 3; shell commands that smuggle redirection/substitution past an allow rule are caught
  by segment-level matching.
- **Gateway authorization** — every inbound platform message passes `authorize_source`
  (default-deny) before it can reach the runtime. Allow senders via `GATEWAY_ALLOWED_USERS`,
  `GATEWAY_ALLOW_ALL_USERS=true`, per-platform `<PLATFORM>_ALLOWED_USERS`, or pairing approvals.
- **Sandboxed execution** — shell/PTY/verify tools honour the sandbox profile (bubblewrap on
  Linux, Seatbelt on macOS, pass-through on Windows where only a Job-Objects stub exists); timeouts
  kill the whole process group.
- **Plugin isolation** — plugin ids are validated and canonicalized under the plugin root;
  `plugin.uninstall` cannot escape it.
- **File-integrity watch** — `evolution.integrity_watch` lists absolute paths whose SHA-256 the
  MAPEK loop re-hashes every pass; a changed hash, a path that became readable, or a path that
  stopped being readable is reported once per crossing. A path the probe cannot read is reported
  as unreadable, never as clean.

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

Tickets carry conversations, participants (with `can_read`/`can_write` enforced), assignments,
reports, follow-ups, and recovery — in SQLite, surviving restarts.

---

## Gateway and daemon

**Gateway** (`vikram gateway`) connects the runtime to messaging platforms. There are 28 modules
under `crates/vikram-gateway/src/platforms/`: Telegram, Discord, Slack, WhatsApp (bridge and Cloud
API), email, IRC, Matrix, Mattermost, Signal, SimpleX, BlueBubbles, Google Chat, Teams, Feishu,
LINE, DingTalk (+ stream), QQ Bot, WeChat (Weixin/WeCom), Twilio SMS, ntfy, Photon, Yuanbao,
Buzz/Nostr, raft and A2A. Webhook signatures are verified per platform; `/a2a` requires
`A2A_TOKEN`. Inbound senders are authorized centrally; replies route back to the originating
platform.

**Daemon** (`vikram cron`) runs scheduled agent jobs — prompts or shell commands on cron
expressions or `on <trigger>` events, with retries, per-job delivery targets (session report,
webhook, none), pause/resume, history, quiet hours and heartbeat monitoring. Claim/settle writes
are transactional.

---

## Presence and remote access

- **The companion on the desktop** — `vikram companion` runs it from the one binary. The sphere is
  rendered into an in-memory RGBA buffer (pure `std`: no GPU, no display, `#![forbid(unsafe_code)]`)
  and drawn on a layer-shell surface at 60 fps, in `cursor` (follows the pointer) or `docked` mode.
  Drag it to move, drop to pin, double-click to re-dock; the pin survives restarts. Outside the
  sphere's input region the surface is click-through. Ten moods, entrances, blink, emotes, bubble
  text streaming and cards drawn from plan events all come from the same renderer.
- **Linked devices** — `vikram link serve` exposes an HTTP + WebSocket API where each linked device
  carries its own tier and every remote action is audited; events cross the wire as one DTO,
  `WireEvent` (`crates/vikram-link/src/wire.rs`).
- **Workers that survive a turn budget** — `worker.resume` continues a partial worker from its
  persisted record with the same narrowed scope and turn budget, and on boot the runtime
  re-launches the workers it left mid-turn instead of leaving them as idle rows.
- **Model routing and a judge** — a turn resolves its model per agent and session, and
  `cross_check` asks a judge drawn from the model in force to score two answers, degrading to
  "no verdict" rather than inventing one when the judge fails or times out.

---

## CLI surface

```sh
vikram                  # TUI
vikram mode owner|team|users   # who the browser is for
vikram web              # the same TUI in a browser (accounts, loopback by default)
vikram companion …      # desktop companion (cursor/docked, drag+pin)
vikram chat "…"         # one-shot headless turn
vikram sessions|project|workspace|files …
vikram entities|users|profiles …
vikram hive|tickets …   # teams and unified work items
vikram bots …           # bot lifecycle
vikram kanban …         # durable work board sessions and bots claim from
vikram cron …           # scheduled jobs (list/add/show/edit/pause/resume/run/remove/history/signal)
vikram daemon …         # background daemon (start/stop/restart/status/health/presence/sleep/wake/…)
vikram gateway …        # platform gateway
vikram workers …        # delegated workers on record (list/show)
vikram link …           # link API for remote devices (serve, token add/rm/list)
vikram evolution …      # learning loop (status, proposals, mapek, cycle)
vikram plugins|skills|mcp|tools …
vikram presets providers|use|provider-add|provider-remove   # endpoint catalogue
vikram voice setup    # Whisper/Cactus + Piper, downloaded and configured
vikram doctor [--fix]  # real checks, safe reversible repairs
vikram config|allow|presets|learning …
```

Mutating verbs check the target before printing success; the store's keyed mutators return
`StoreError::NotFound` on a zero-row update rather than a phantom `Ok`.

---

## Providers

Vikram speaks the OpenAI `/chat/completions` API and Anthropic's native Messages API. Twenty-plus
endpoints are built in — OpenAI, Anthropic, DeepSeek, OpenRouter, Gemini, Groq, Cerebras, Mistral,
Together, Fireworks, xAI, Perplexity, Qwen, Ollama, LM Studio, vLLM and more — with free, free-tier,
paid and local labels. `vikram presets providers` lists them, `vikram presets use <id>` applies one,
and `vikram presets provider-add` stores your own endpoint in `$VIKRAM_HOME/providers.json`. Keys are
read from the named environment variable or `.env`, never stored in config. See
[`docs/providers.md`](docs/providers.md).

## Configuration

`~/.vikram/config.json` (an example, not the built-in defaults):

```json
{
  "model": "…", "base_url": "…", "provider": "openai",
  "api_key_env": "OPENAI_API_KEY",
  "context_window": 128000, "workspace_root": "/work",
  "max_steps": 24, "max_output_tokens": 4096,
  "mode": "ask", "thinking": false, "ascii_fallback": false
}
```

Built-in defaults differ: `base_url` is `https://api.openai.com/v1`, `model` is empty (the runtime
reports that instead of inventing a name), `context_window` and `max_output_tokens` are unset
(limits are resolved per model), `max_steps` is 24, `mode` is `ask`, `thinking` is false.
`max_steps` is advisory for interactive turns — reaching it raises a notice, it does not end the
turn; only a worker's `max_turns` is a hard wall.

Flags: `--model --base-url --workspace --mode --ascii`. See [`docs/cli.md`](docs/cli.md).

---

## Development

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets
```

Rust 2024 edition, MSRV 1.89. Tests live in crate-local `#[cfg(test)]` modules: at this commit
`crates/` carries **4,707** `#[test]`/`#[tokio::test]` annotations across **278** of its **352**
Rust files (~330k lines). Vendored trees under `vendor/` are excluded from that count.

Project conventions for agents: [`AGENTS.md`](AGENTS.md) · refinement log:
[`REFINEMENT.md`](REFINEMENT.md)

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
| [`docs/extension-surfaces.md`](docs/extension-surfaces.md) | Tools vs skills vs plugins vs MCP; bot vs hive vs worker vs ticket vs kanban |
| [`docs/plugins.md`](docs/plugins.md) · [`docs/skills/`](docs/skills/) | Extension systems |
| [`docs/memory.md`](docs/memory.md) · [`docs/context.md`](docs/context.md) | Memory and context management |
| [`docs/evolution.md`](docs/evolution.md) | Learning pipeline |
| [`docs/cli.md`](docs/cli.md) | Operator command reference |
| [`docs/session-workspace.md`](docs/session-workspace.md) | Workspaces, projects, checkpoints |
| [`docs/link.md`](docs/link.md) | Link API, device tiers, token lifecycle |
| [`docs/comparison.md`](docs/comparison.md) | Parity table against other agent frameworks, with evidence |
| [`docs/roadmap.md`](docs/roadmap.md) | Priorities |
| [`docs/voice-plan.md`](docs/voice-plan.md) | Voice pipeline plan (companion-class track) |
| [`docs/companion.md`](docs/companion.md) | Desktop companion: run it, modes, drag and pin, failure paths |
| [`docs/design/companion.md`](docs/design/companion.md) · [`docs/design/ui-language.md`](docs/design/ui-language.md) | Companion renderer internals and the UI design language |
| [`docs/companion-class.md`](docs/companion-class.md) | What a companion is, and what is still missing |
| [`docs/always-on.md`](docs/always-on.md) | Always-on presence-session design |
| [`docs/docker.md`](docs/docker.md) · [`docs/kubernetes.md`](docs/kubernetes.md) · [`docs/termux.md`](docs/termux.md) | Deployment guides |

---

## License

MIT OR Apache-2.0
