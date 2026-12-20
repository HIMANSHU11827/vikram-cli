# VIKRAM

<p align="center">
  <b>One Rust Kernel. Five Interacting Loops. Unified Surfaces.</b><br/>
  A durable, local-first autonomous engineering &amp; computer-use runtime — interactive TUI, full V3 Web App, headless CLI, Gateway v2 control plane, multi-agent Hives, and optional native desktop.
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust&style=flat-square"></a>
  <a href="#"><img alt="Edition" src="https://img.shields.io/badge/edition-2024-blue?style=flat-square"></a>
  <a href="#"><img alt="Architecture" src="https://img.shields.io/badge/architecture-v3-7aa2f7?style=flat-square"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue?style=flat-square"></a>
</p>

VIKRAM v3 is built as a durable autonomous runtime rather than a single-turn prompt wrapper. One Rust kernel (`vikram-kernel` + `vikram-os`) owns state, leases, write-ahead session claims, 3-lane tool execution, sleep-time memory consolidation, multi-agent coordination, continuous desktop perception, and kernel-enforced sandboxing — exposed uniformly over **Gateway v2** (`/v2/*` HTTP + SSE + JSON-RPC + ACP).

> **Full V3 A-to-Z Architecture Docs:** Start at [`docs/v3/README.md`](docs/v3/README.md) — covering all 6 layers, the 5 interacting loops, tools/skills/plugins/MCP, Hive & Board coordination, Gateway v2, perception/safety, and the 20-point lifecycle playbook.

---

## Why VIKRAM v3

| Pillar | What It Delivers |
| :--- | :--- |
| **Five Interacting Loops** | **1. Outer Durable Runtime** (`effect_log`, `awakeables`, `session_claims`, cron/webhooks) · **2. Dual-Horizon Cognitive** (`PromptCacheGuard`, `StallMonitor`, `TurnTelemetry`, $H=2$ `LookaheadEvaluator`, Layer-4 anomaly guard) · **3. Streaming Concurrent Execution** (3-lane tool dispatch, CAS spill `output.read`, `code.execute`) · **4. Continuous Perception & Subsumptive Safety** (4 FPS live streams, `grim -l 0`, `<25ms` Layer-0 reflex probe, `TakeControlGuard` human preemption, 4-layer safety lattice, whole-turn Git snapshots) · **5. Sleep-Time Consolidation & Evolution** (`Dreamer`, `BiTemporalStore` with ACT-R decay, `SandboxedSkillEvaluator` + auto-quarantine) |
| **Zero-Collision Hive & Board** | **Agents** (ephemeral workers with KV-cache prefix forking), **Bots** (persistent role-bound assistants), and **Hives** (collaborative teams) coordinate on a SQLite WAL Blackboard (`vikram-hive`) with `PathLeaseRegistry`, `BlackboardReadCache`, and isolated Git worktrees for parallel writers |
| **Unified Gateway v2 Control Plane** | One authenticated HTTP/SSE/JSON-RPC/ACP server (`vikram serve` / `vikram web`) serving `/v2/submit`, `/v2/events`, `/v2/status`, `/v2/sessions`, `/v2/agents`, `/v2/bots`, `/v2/hives`, `/v2/cron`, `/v2/memory`, `/v2/tasks`, `/v2/dreamer`, `/v2/skills`, `/v2/tools`, `/v2/mcp/pool`, and `/v2/approvals/resolve` |
| **Web App by Default, Native Desktop Optional** | `vikram web` opens the full V3 Web App in your browser with zero extra build time. Prefer a native desktop window? Run `vikram desktop --build` to compile and launch `vikram-desktop` on demand |
| **Cache-Safe & Reversible** | Immutable KV-cache prefixes with trailing-delta injection, `tools.search` deferred schema loading, empirical skill evaluation, and whole-turn Git tree snapshots (`vikram rewind`, TUI `/undo` & `/rewind`) |
| **Confinement & Posture Control** | Interactive Ratatui first-run onboarding for **Confinement** (`sandbox` via `bwrap` / `docker` / `none`) and **Permission Posture** (`ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`, `allow list`), backed by a non-widenable safety floor |

---

## Architecture at a Glance

```text
Layer 6  Surfaces       vikram (TUI) · vikram web (Web App) · vikram --attach · Chat/ACP · vikram desktop --build
                              │
                         Gateway v2 (/v2/submit · /v2/events SSE · JSON-RPC · /mcp · Webhooks)
                              │
Layer 5  Perception     4 FPS live desktop/browser streams · grim -l 0 · Layer-0 reflex probe · TakeControlGuard
Layer 4  Hive & Board   SQLite WAL Blackboard · PathLeaseRegistry · BlackboardReadCache · Prefix Forking · Worktrees
Layer 3  Cognitive      PromptCacheGuard · StallMonitor · TurnTelemetry · H=2 Lookahead · Layer-4 Anomaly Guard
Layer 2  Memory         Dreamer 4-Phase Consolidation · BiTemporalStore (ACT-R decay) · SandboxedSkillEvaluator
Layer 1  Kernel         SQLite WAL · effect_log · session_claims · 4-Layer Safety Lattice · bwrap · Git Snapshots
```

---

## Quick Start

### Install or Build from Source

```sh
git clone https://github.com/HIMANSHU11827/vikram-cli.git
cd vikram-cli
cargo build --release -p vikram-os
ln -sf "$(pwd)/target/release/vikram" ~/.local/bin/vikram
```

Requires **Rust 1.89+** (2024 edition). SQLite is bundled (`rusqlite/bundled`). `vikram-desktop` is excluded from default workspace builds so `cargo build` / `cargo test` stay fast; build it on demand with `vikram desktop --build` or `cargo build --release -p vikram-desktop`.

### Everyday Commands

```sh
# Launch the interactive Ratatui TUI (with first-run confinement & posture wizards)
vikram

# Start the default V3 Web App in your browser (Chat, Agents/Bots/Hives, Cron, Dreamer, Skills/Tools, MCP Pool)
vikram web

# Run headless Gateway v2 control plane, or attach an interactive SSE REPL from any terminal
vikram serve
vikram --attach http://127.0.0.1:4096

# Run a single non-interactive turn (with optional JSON event streaming)
vikram run "Audit crates/vikram-kernel for lease leaks"
vikram run --json "Summarize recent test failures"

# Whole-turn Git tree snapshots & rollback
vikram rewind --list
vikram rewind --capture "before refactor"
vikram rewind --restore <TREE_SHA>

# Diagnostics (kernel, bwrap, providers, MCP, Dreamer, snapshots, desktop)
vikram doctor

# Optional native desktop app (compiles vikram-desktop on demand, or opens Web App with --web)
vikram desktop --build
vikram desktop --web
```

---

## Surfaces

| Surface | Command | Description |
| :--- | :--- | :--- |
| **Terminal UI (TUI)** | `vikram` | Ratatui interface with multi-tab workspaces, live `AGENTS` / `BOTS` / `HIVES` activity sidebar (6-frame spinner + Hive Plasma indicator), `/dream`, `/rewind`, `/undo`, image paste/drag-drop, and live viewport streaming |
| **Web App (Default GUI)** | `vikram web` | Embedded V3 Web App served by Gateway v2 (`/web`) with live SSE activity, Markdown/code rendering, approvals, Agents/Bots/Hives, Cron, Memory/Tasks, Dreamer, Skills/Tools, and MCP Pool |
| **Attached Gateway REPL** | `vikram --attach <URL>` | Interactive CLI client streaming `/v2/events` SSE and submitting turns via `/v2/submit` (supports `VIKRAM_GATEWAY_TOKEN`) |
| **Headless CLI** | `vikram run` / `rewind` / `doctor` | Scriptable turns, JSONL streaming, workspace Git snapshots, and diagnostics |
| **Native Desktop (Optional)** | `vikram desktop --build` | Tauri 2 desktop shell compiled on demand into `vikram-desktop` |

---

## Workspace Crates (V3 Core)

| Crate | Responsibility |
| :--- | :--- |
| [`vikram-kernel`](crates/vikram-kernel) | SQLite WAL store, `effect_log`, `awakeables`, `session_claims` (suspend/lease expiry), Blackboard tuples, capability leases |
| [`vikram-loop`](crates/vikram-loop) | Dual-horizon turn loop, `PromptCacheGuard`, 3-lane `StreamingToolExecutor`, `StallMonitor`, `TurnTelemetry`, $H=2$ `LookaheadEvaluator`, Layer-4 anomaly guard |
| [`vikram-tools`](crates/vikram-tools) | Windowed ACI tools, CAS `output.read`, `code.execute`, `HookPoint27` `wasmi` plugins, `git_snapshot`, 4 FPS perception, `TakeControlGuard` |
| [`vikram-memory`](crates/vikram-memory) | `MemoryFabric`, `Dreamer` consolidation & `DreamerHealthSummary`, `BiTemporalStore` with ACT-R decay, `SandboxedSkillEvaluator` |
| [`vikram-hive`](crates/vikram-hive) | `BotRegistry`, `HiveOrchestrator`, `TaskGraph`, `PathLeaseRegistry`, `BlackboardReadCache`, prefix forking, Git worktrees |
| [`vikram-gateway-v2`](crates/vikram-gateway-v2) | Gateway v2 HTTP/SSE/JSON-RPC/ACP server, `/web` V3 Web App, `McpPool`, `/mcp` server, messaging webhook adapters |
| [`vikram-tui-v2`](crates/vikram-tui-v2) | Ratatui TUI, onboarding wizards, live sidebar, `/dream`, `/rewind`, `/undo`, viewport renderer |
| [`vikram-os`](crates/vikram-os) | `vikram` CLI binary, `doctor`, `rewind`, `desktop`, `--attach`, `cron`, `serve`, `web`, `skill.compile` |
| Supporting | `vikram-providers`, `vikram-sandbox`, `vikram-policy`, `vikram-contracts`, `vikram-presence`, `vikram-mcp`, `vikram-skills`, `vikram-codeindex`, `vikram-acp`, `vikram-terminals`, `vikram-voice` |

---

## Providers & Configuration

VIKRAM speaks OpenAI `/chat/completions`, Anthropic Messages, and NVIDIA NIM endpoints (plus local Ollama / LM Studio / vLLM). Configuration lives in `~/.vikram/config.json` (mode `0700`) and secrets in environment variables or `~/.vikram/.env`.

```sh
vikram config set confinement sandbox
vikram config set permissions "accept edit"
```

---

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

> Default workspace members build and test all core V3 crates without compiling `vikram-desktop`. To build or test the optional native desktop crate explicitly, pass `-p vikram-desktop`.

---

## Documentation (A to Z)

### V3 Architecture Specification (`docs/v3/`)
| Doc | Contents |
| :--- | :--- |
| [`docs/v3/README.md`](docs/v3/README.md) | V3 Overview, 6-Layer Stack & CLI Quickstart |
| [`docs/v3/01-architecture-and-5-loops.md`](docs/v3/01-architecture-and-5-loops.md) | All 5 Interacting Loops with execution flowcharts |
| [`docs/v3/02-tools-skills-plugins-mcp.md`](docs/v3/02-tools-skills-plugins-mcp.md) | Tools, CAS spill, `code.execute`, `skill.compile`, 27-point hooks, `wasmi` plugins, MCP |
| [`docs/v3/03-board-agents-bots-hives-memory.md`](docs/v3/03-board-agents-bots-hives-memory.md) | Board, Agents vs. Bots vs. Hives, prefix forking, worktrees, 4-Store Memory & Dreamer |
| [`docs/v3/04-gateway-desktop-perception-safety.md`](docs/v3/04-gateway-desktop-perception-safety.md) | Gateway v2, `/web` & `vikram-desktop`, 4 FPS perception, Layer-0 reflex, 4-layer safety, Git snapshots |
| [`docs/v3/05-lifecycle-playbook.md`](docs/v3/05-lifecycle-playbook.md) | 20-item Decision & Lifecycle Playbook (Use / Create / Reuse / Delete / Update / Upgrade) |

### Reference Guides (`docs/`)
| Doc | Contents |
| :--- | :--- |
| [`docs/security.md`](docs/security.md) · [`docs/permissions.md`](docs/permissions.md) | Security model, postures, safety floor, allow-rules |
| [`docs/tui.md`](docs/tui.md) · [`docs/web.md`](docs/web.md) | TUI keybindings, mouse contract & Web App guide |
| [`docs/providers.md`](docs/providers.md) · [`docs/cli.md`](docs/cli.md) | Provider setup & operator CLI reference |
| [`docs/gateway-platforms.md`](docs/gateway-platforms.md) · [`docs/docker.md`](docs/docker.md) | Messaging platform adapters & container deployment |

---

## License

MIT OR Apache-2.0
