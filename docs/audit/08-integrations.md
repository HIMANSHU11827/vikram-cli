# 08 — Integrations, transports and peripheral surface

Audit date: 2026-11-27. Read-only. Nothing was built, edited or committed.
Baseline for comparison: Claude Code (MCP stdio+SSE/HTTP with OAuth, IDE extensions, `--output-format stream-json`, `doctor`, real self-update).

**Method.** LOC and dependency edges from the workspace manifests; reachability from the `clap` command
tree in `crates/vikram-cli/src/main.rs`; behaviour from source reading. Four things were *run* against the
installed binary (`~/.local/bin/vikram` → `~/.cargo/bin/vikram`, identical sha to
`target/release/vikram`): `doctor`, `voice status`, `gateway list`, and one failing `chat` to read the exit
code. Everything else is labelled read-not-run.

---

## 0. Verdict at a glance

| Component | LOC | Purpose | Reachable? | Tested? | Verdict |
|---|---|---|---|---|---|
| `vikram-mcp` | 2,235 | MCP client + MCP server, both stdio only | **Yes** — MCP tool calls, `vikram mcp *` | Yes (26 tests) | **trim** (no HTTP/SSE, no OAuth, no deferral) |
| `vikram-gateway` | 81,949 | Port of *hermes-agent's* messaging gateway, 27 chat platforms | **Yes** — `vikram gateway` | Yes (1,246 inline tests, 0 integration) | **trim hard** — off-mission surface |
| `vikram-acp` | 2,077 | Agent Client Protocol (JSON-RPC/stdio) for IDE hosts | **No** — zero dependents, no CLI subcommand | Yes (42 tests) | **cut or finish** — dead today |
| `vikram-link` | 4,728 | HTTP + WebSocket remote-device API with tiers/tokens/audit | **Yes** — `vikram link serve/token` | Yes (50 tests, integration) | **keep** |
| `vikram-daemon` | 12,648 | Background supervisor, cron, heartbeat, service install | **Yes** — `vikram daemon *`, systemd unit | Yes (168 tests) | **keep** |
| `vikram-terminals` | 500 | docker/ssh exec backends for the `terminal` tool | Partly — tool-only, per-call args | Thin (5 tests) | **trim** |
| `vikram-bench` | 2,605 | Offline learning + personality benchmarks | **Yes** — `vikram bench *` | Yes (19 tests) | **keep** |
| `vikram-voice` | 10,892 | Capture/VAD/ASR/TTS session, cloud+local engines | **Yes** — `vikram voice *` | Yes (214 tests) | **keep** (ASR off on this box) |
| `vikram-companion` | 4,788 | The sphere state machine (CPU-animated presence) | Via overlay only | Yes (48 tests) | **trim** |
| `vikram-companion-overlay` | 7,997 | wlr-layer-shell desktop surface | **Yes** — `vikram companion` | Yes (164 tests) | **trim** |
| `vikram-gpu` | 1,107 | wgpu preprocessing for vision/audio | **No** — zero dependents, zero call sites | Yes (7 tests) | **cut** |

---

## 1. MCP

### 1.1 What exists

| Capability | Status | Evidence |
|---|---|---|
| Client transport: **stdio** | ✅ | `crates/vikram-mcp/src/client.rs:542` pipes stdin/stdout, `stderr` inherited |
| Client transport: **HTTP / SSE / streamable HTTP** | ❌ absent | `vikram-mcp/Cargo.toml` has no `reqwest`; no URL transport in `ServerSpec` (`name`, `command`, `args`, `env` only) |
| Server transport: **stdio** | ✅ | `server.rs`, JSON-RPC 2.0 over stdin/stdout |
| Server transport: HTTP/SSE | ❌ | same crate, no listener |
| Client auth (OAuth, bearer) | ❌ | nothing to authenticate: no HTTP transport |
| Server auth | ✅ shared-secret only | `McpServerConfig.auth_required` + `auth_token`, constant-time compare, `-32001`; `validate()` refuses `auth_required` with an empty token rather than falling back |
| Tool discovery | ✅ | `tools/list` at connect; annotations (`readOnlyHint`/`destructiveHint`/`idempotentHint`) parsed and mapped to permission classes |
| **Tool-schema deferral / tool search** | ❌ **absent** | no `defer` in `crates/vikram-runtime/src/**`; every connected tool is `tools.register(Box::new(mcp_tool))` (`runtime.rs:3627`) and lands in the model's tool list on every request |
| MCP **prompts** as slash commands | ❌ collected, never surfaced | `all_prompts()` exists (`client.rs:198`); no caller outside the crate and `runtime/src/mcp.rs` re-export |
| MCP **resources** | ❌ collected, never surfaced | `all_resources()`/`read_resource()` (`client.rs:191,205`); runtime grep finds no use — the only `read_resource` call sites are the *plugin* WASM import and skill files |
| Broken server behaviour | ✅ **degrades**, never blocks | connect runs in a spawned task after first frame (`runtime.rs:3582`); `connect_all` returns `Err` naming failures but keeps the servers that connected; per-server `ServerState.error`; each failure is `eprintln!` + a `Notice{Warn}`; 5 s per-request timeout (`client.rs:758`) |
| Tool name collisions | ✅ | `mcp.<server>.<tool>` (`runtime/src/tools/skills.rs:193`) |
| Visibility gate (Private/Public) | ✅ | default `Public`; a `Private` server's tools are not registered *and* re-checked at call time (`tools/mcp.rs:68`) |
| `vikram mcp status` | ⚠️ partial truth | reports config problems and serve pids honestly (`main.rs:2911`), but never probes a **client** server; the "enabled servers: N" line is `registry.configured_count()`, a count of specs, not a connection |
| `vikram doctor` MCP line | ⚠️ counts only | `doctor.rs:136-152`: prints "N configured, M enabled" and, if any, a second count of the same thing. No connection attempt |

### 1.2 Gaps vs Claude Code

1. **No remote MCP at all.** The entire hosted-MCP ecosystem (Linear, Sentry, GitHub, Playwright-over-HTTP, every OAuth-gated vendor server) is unreachable. This is the single largest capability delta in this slice.
2. **No tool-search/deferral.** With N servers connected, all N×tools schemas are in the cache prefix on every turn. Claude Code defers them precisely so MCP does not pollute the prefix; VIKRAM pays that cost on every request.
3. **`prompts` and `resources` are dead weight in the live path** — ~90 LOC of protocol handling and two structs that are counted in `ServerState` and never reach the model or a slash command.
4. **No per-server tool filtering** (allow/deny lists per server), only the whole-server Private toggle.

Good: failure handling is genuinely correct and the crate header's claim ("one failing server never stops the others") is true in code. Auth on the *server* side is stricter than most.

---

## 2. Gateway — 81,949 lines, the largest crate

### 2.1 What it is

A complete Rust port of **hermes-agent's** messaging gateway (a different product by the same author;
`docs/gateway-port-plan.md` states the source measured **~197K lines of Python** for the full port, and
calls the result "implemented — 27 platform adapters ported and wired").

| Layer | LOC | What it does |
|---|---|---|
| `src/platforms/*` (28 files) | 67,039 | One adapter per chat platform: telegram 3,478; slack 4,106; feishu 4,167; buzz 4,775; **yuanbao 6,787**; teams 3,182; qqbot 3,030; matrix 2,848; discord 2,855; … |
| core (`event`, `routing`, `access`, `pairing`, `delivery`, `registry`, `host`, `ingress`, `socket`, `transport`, `jwt`, `media_fetch`, `helpers`, `platform`) | 14,910 | Event model, adapter trait, per-platform authz/pairing, delivery ledger, webhook hub, TLS line socket, JWT verify (RS256/ES256 via `ring`), media fetch |

### 2.2 Who calls it

- `crates/vikram-cli/src/gateway.rs` (3,441 LOC) — the real host loop: one `GatewayPlatform` per configured
  platform, `MessageHandler` → runtime turn → `deliver_verb` back out; webhook ingress hub for the
  webhook-only platforms.
- `crates/vikram-cli/src/gateway_config.rs` (1,768 LOC) — `vikram gateway list|enable|disable|add|check`,
  plus live credential probes.
- `vikram-bench` also depends on it (benchmarks).

### 2.3 Is it reachable from a normal user path?

Yes, but only behind credentials nobody has. **Verified** on this machine:

```
$ vikram gateway list
PLATFORM    STATE  CONFIGURED  MISSING
telegram    auto   no          TELEGRAM_BOT_TOKEN
... 27 rows, every one CONFIGURED=no ...
```

Zero platforms are configured. Nothing in the TUI, `chat`, `daemon` or `doctor` starts the gateway; it is a
separate foreground process or the `vikram-gateway.service` unit. So on a default install **81,949 lines —
25% of the workspace — never execute.** They still compile into `vikram-cli`'s dependency graph, so every build
pays for them.

### 2.4 Is it tested?

1,246 `#[test]` attributes, all inline. **No `tests/` directory** — no end-to-end test that a real HTTP
round-trip reaches an adapter. The tests are unit-level against hand-built payloads. For 67K lines of
per-vendor wire formats that is thin where it matters: nothing proves the Telegram/Slack/Teams serializers
still match the live APIs (the `vikram gateway check` command probes credentials, but that is a manual,
credentialed action, not CI).

### 2.5 Verdict: **trim hard**

A terminal coding agent competing with Claude Code does not need 27 chat-platform adapters. Claude Code ships
zero. The port is competent — the access/pairing/delivery model is the best-designed code in this slice — but
it is someone else's product surface carried at 25% of the repo.

Concrete recommendation:

- **Keep** the 3 platforms that plausibly serve a solo developer in 2026: `telegram`, `slack`, `discord`
  (~10.9K lines), plus the core `event`/`routing`/`access`/`delivery`/`platform` modules (~5K).
- **Cut to an optional crate** everything else: matrix, feishu, yuanbao, buzz, qqbot, teams, wecom, weixin,
  line, dingtalk(_stream), whatsapp(_cloud), signal, simplex, irc, ntfy, email, sms, mattermost, raft, a2a,
  photon, bluebubbles, google_chat — **~56K lines** moved behind a non-default feature so the default build
  stops paying for them.
- `yuanbao.rs` alone is 6,787 lines for a single Tencent-ecosystem chat app. That is larger than the entire
  MCP crate.

---

## 3. ACP / link / daemon / terminals

| Crate | What it does | Wired into the CLI? | Works? | Verdict |
|---|---|---|---|---|
| `vikram-acp` (2,077) | Agent Client Protocol client+server, JSON-RPC 2.0 on stdio; implements `session/request_permission`, `fs/read_text_file`, `fs/write_text_file` confined to a workspace root; real PTYs for `terminal/*` | **No.** No `acp` subcommand (`grep -i acp crates/vikram-cli/src/` → 0 hits). No crate in the workspace depends on it. Its own header: *"EXPERIMENTAL — no crate in the workspace depends on this yet."* | Compiles with 42 tests; unreachable | **finish or cut.** This is the natural foundation for Zed/JetBrains/VS Code support and it already exists — but today it is 2K lines nothing can call |
| `vikram-link` (4,728) | HTTP for questions + WebSocket carrying the same `RuntimeEvent` stream as the TUI; one `policy::authorize` boundary; tiers (`admin`/`main`/`bots`/`bot:<n>`/`team`/`team:<n>`/`read`); secrets shown once, SHA-256 stored; `link/audit.jsonl` per action | **Yes** — `vikram link serve`, `vikram link token add/rm/list` with `--for 30m`/`--permanent` | Yes; integration tests in `tests/server.rs` (650 lines) | **keep.** Best-executed remote story here |
| `vikram-daemon` (12,648) | Supervisor, cron, heartbeat, job/worker reclamation, user-unit install | **Yes** — `vikram daemon start/stop/status/health/install/enable/reload`, tool family installed at CLI start (`main.rs:992`) | Yes; 168 tests; the systemd unit is genuinely careful (no caps, `ProtectSystem=strict`, documented reasons for every *unset* hardening knob) | **keep** |
| `vikram-terminals` (500) | `local`/`docker`/`ssh` exec backends returning `ExecResult` | **Partly.** `runtime/src/tools/terminal.rs` uses `DockerBackend`/`SshBackend`, but the backend is passed **per call** (`backend: "docker", image: …`), not from `terminal.backend` config | 5 tests; the crate header still says *"EXPERIMENTAL — not wired into the runtime"* (stale: the tool does call it) | **trim** — collapse into the runtime's terminal tool, or finish config wiring. Either way it does not justify its own crate at 500 lines |

Note the doc/code disagreement: the `vikram-terminals` header and the `vikram-gateway` manifest comment
(*"vikram-runtime and vikram-store are NOT dependencies yet… does not compile"*) are both stale relative to
the code. That is a maintenance smell in the two files a new contributor reads first.

---

## 4. Editor integration

**There is none.** Verified: no `extension/`, no `package.json` for an editor host, no `.vsix`, no
`vscode`/`jetbrains`/`intellij` string anywhere in `crates/` or `docs/`. `vikram` is a terminal binary and
nothing else.

What exists that is adjacent, and should not be mistaken for it:

- **LSP *client* tools** in the runtime (`crates/vikram-runtime/src/lsp/`, `src/tools/lsp.rs`): the agent can
  query a language server for diagnostics and positions. That is the agent consuming an editor's backend — the
  reverse of Claude Code's extension showing diffs *in* the editor.
- `vikram-acp` (above): the protocol an editor would speak. Written, confined, tested, connected to nothing.

What it would take (rough, from the code that is already here):

1. A `vikram acp serve` subcommand wrapping `vikram_acp::WorkspaceAgentRequestHandler` — the handler already
   implements permission round-trips and confined `fs/read_*`/`fs/write_*`. Days, not weeks.
2. An editor client. Zed speaks ACP natively, so Zed-first is nearly free; VS Code needs an extension that
   hosts the ACP client (thin TypeScript, the diff UI is `vscode.diff` on the two URIs the agent writes).
3. `terminal/*` methods need the handler built `with_terminal_support()`; ACP has no terminal-stdin method, so a
   running program cannot be fed input — a real limit for test-runner workflows.

Until (1) lands, the honest statement is: **no IDE integration, and the 2K lines that would be its foundation
are unreachable.**

---

## 5. Headless / automation

| Property | Status | Evidence |
|---|---|---|
| One-shot headless turn | ✅ | `vikram chat "…"` (or stdin), `vikram chat -i` for multi-turn |
| stdout = answer, stderr = diagnostics | ✅ **clean contract** | `StreamDelta` → `print!` on stdout (`chat.rs:280`); `[tool]`/`[notice]`/`plan:` → `eprintln!` |
| **Structured JSON output** | ❌ **absent** | no `--json`, no `--output-format`, no `json_output` anywhere in `crates/vikram-cli/src/` |
| **stream-json / NDJSON event protocol** | ❌ absent | events are consumed by `stream_turn` and rendered to prose; the `RuntimeEvent` enum is never serialized to the caller |
| Exit code on failure | ✅ **verified 0/1** | ran `vikram --base-url http://127.0.0.1:1/v1 chat "say hi"` → `vikram: turn did not complete`, `EXIT=1` |
| Distinct exit codes | ❌ | `exit()` returns `SUCCESS`/`FAILURE` only (`main.rs:3533`). Approval-denied, provider-down, tool-error and bad-config are indistinguishable to a script |
| Failure reason on stderr | ⚠️ | the real cause is printed, then a second, redundant `vikram: turn did not complete` line. Machine-readable reason: none |
| Session id discoverable by a script | ❌ | printed to stderr in interactive mode only; never emitted on the one-shot path |
| Turn state vocabulary | ✅ internal | `TurnState::{Idle, Cancelled, …}`; any non-Idle/non-Cancelled state sets failure (`chat.rs:334`) |
| Hooks / SDK for CI | ✅ partially | hook modules (`modules/`, 101 catalog entries) and `vikram modules/registry/module` authoring commands exist; there is no published SDK package |
| CI-friendly nondeterminism | ⚠️ | headless silently switches `Ask` → `Unattended` (`chat.rs:265`), printing a note to stderr. Correct, but it means an `ask`-mode script's answers are never consulted |

**Verdict:** a script *can* tell success from failure (exit code) and *can* capture the answer (stdout), so
`if vikram chat "…" > out.txt` works. It **cannot** tell *why* it failed, cannot stream tokens as JSON, and
cannot correlate the run to a session. That is a gap for anything beyond a shell one-liner — CI dashboards,
retry logic, and agent frameworks all want `stream-json`.

---

## 6. Install and upgrade

### 6.1 `install.sh` (442 lines, POSIX sh)

| Behaviour | Verdict |
|---|---|
| Finds a binary: `--bin`, `--from <tar.gz>`, `./target/release/vikram`, `./vikram`, `./bin/vikram` | ✅ |
| Installs to `<prefix>/bin/vikram` (default `/usr/local`) | ✅ |
| Never calls sudo; prints the exact commands it could not run | ✅ good practice |
| Idempotent: `cmp` before replacing the binary; units compared before rewrite; `daemon-reload` skipped when unchanged | ✅ |
| `--version` smoke test of the installed binary, `die` if it fails | ✅ |
| Creates `vikram` system user, installs `vikram.service` + `vikram-gateway.service` + tmpfiles, **does not enable/start** | ✅ |
| `--dry-run` | ✅ |
| **Version pinning** | ❌ none — no version argument, no checksum of the tarball, no signature |
| **Stale-binary detection** | ❌ none — it compares bytes of *the binary it was handed* against the destination. If you point it at an old local build it installs it happily |
| **Update path** | ❌ none — no `--update`, no "installed 0.2.0, latest 0.3.1", no release feed |
| **Rollback** | ❌ none — no `.prev` copy kept |
| **Self-update in the CLI** | ❌ `grep -n "upgrade\|self-update" crates/vikram-cli/src/main.rs` → 0 hits |

### 6.2 Is the installed binary stale, and does `doctor` say so?

**Yes to stale, no to saying so.** Measured on this machine:

```
target/release/vikram     2026-11-26 08:57   sha 91a4b0ab…  (also ~/.cargo/bin, ~/.local/bin)
crates/vikram-cli/src/doctor.rs  2026-11-27 10:00
42 source files newer than the binary
strings target/release/vikram | grep -c "not needed on a Wayland session"  → 0
```

### 6.3 Does `vikram doctor` tell the truth here? (Wayland, ydotool, sandbox)

Run on this box — Hyprland, `XDG_SESSION_TYPE=wayland`, `WAYLAND_DISPLAY=wayland-1`, `/usr/bin/ydotool`
present, `/usr/bin/bwrap` present:

```
✅ xdotool: /usr/bin/xdotool
```

That is the **stale binary** speaking. The current source (`doctor.rs:290-305`) branches on `WAYLAND_DISPLAY`
and would check `ydotool`, `wtype`, `grim` instead. So on this machine `doctor` reports a working
Wayland desktop as broken-by-omission and an X11-only tool as ready: `xdotool` cannot synthesize input on
Wayland at all.

Other truth gaps, independent of staleness:

| Should report | Actually reports |
|---|---|
| Sandbox on/off and which layer (Landlock vs bwrap) | **nothing** — only `✅ bwrap: /usr/bin/bwrap` (binary presence ≠ sandbox enabled) |
| Whether a provider answers | nothing — `✅ api key present` only |
| Whether MCP servers actually connect | "N configured, M enabled" — two counts of the same list |
| Voice readiness (no ASR engine on this box) | nothing (`doctor` never touches voice; you must know to run `vikram voice status`) |
| Whether the binary matches the source tree | nothing |
| Terminal size | `? columns` when not a TTY |

`└ doctor: no blocking problems`, exit 0 — correct as far as it goes, but it is a *prerequisite* check, not a
*health* check. It never opens a socket.

---

## 7. Voice / companion / GPU

| Subsystem | Real or prototype | Evidence |
|---|---|---|
| **Voice** (10,892) | **Real, working, degraded on this box** | `vikram voice status` ran and reported true state: `capture: ready (cpal)`, `tts: ready piper models/piper/en_GB-jarvis-medium.onnx`, `playback: ready`, **`asr: missing`** — cactus models switched off, `asr engine: none`. `webspeech` available (Chrome engine). 214 tests. Subcommands: `status/transcribe/listen/say/chat/config/model`. This is a functioning feature, not scaffolding |
| **Companion** (4,788) + **overlay** (7,997) | **Real** | `vikram companion` is a first-class subcommand with a documented placement/entrance model; the overlay is a genuine wlr-layer-shell client (smithay-client-toolkit + calloop, `unsafe_code = "forbid"`), 60 fps, fed from either the in-process event bus or `vikram link serve`. 212 tests across the two crates. Reachable on this Hyprland box. It is a *delight* feature, not core |
| **GPU** (1,107) | **Prototype, unreachable** | `grep -rn "vikram_gpu\|vikram-gpu"` across the workspace (excluding `target/`) returns **only** the crate's own files. Zero dependencies, zero call sites, no CLI subcommand, no config key. It pulls `wgpu 30` (vulkan + naga) into `Cargo.lock` for a box-filter and a downscale that nothing calls |

Voice is the one peripheral here that earns its lines. GPU does not — it is a hand-written shader pipeline
with 7 tests and no consumer.

---

## 8. Dead weight (the part that matters at 725K lines)

| Item | LOC / size | Evidence of unreachability | Recommendation |
|---|---|---|---|
| `vikram-gpu` | 1,107 LOC + wgpu/naga/vulkan dep tree | zero references outside itself | **delete** |
| `vikram-acp` | 2,077 LOC | zero dependents, zero CLI surface, self-declared experimental | **finish (1 command) or delete** — it is the only path to IDE support |
| `vikram-gateway` long tail (24 adapters) | **~56,000 LOC** | reachable only with credentials for platforms a solo dev does not run; 0 configured here | **feature-gate or delete** |
| MCP `prompts` + `resources` handling | ~90 LOC + 2 structs | collected at connect, counted in state, never surfaced | **wire up or drop** |
| `vikram-terminals` as a crate | 500 LOC | one consumer, args-not-config wiring, stale header | **fold into runtime** |
| `vikram-companion` + overlay split | 12,785 LOC | only reachable via `vikram companion`; overlay is linux-only | **keep, but it is the 2nd largest discretionary spend after the gateway** |
| Repo-root vendored trees | **codex 141M, inspect_ai 81M, gitui 71M, openhands2 57M, harbor 40M, models 460M, research 9.5M** ≈ **860 MB** | not workspace members; `models/` holds the piper ONNX that voice needs | **move to submodules or release artifacts.** ~850 MB of third-party source sits beside 10 MB of own docs |

Sanity check on proportion: MCP (the actual integration protocol) is 2,235 lines. The chat gateway is 81,949.
For a *terminal coding runtime*, that ratio is inverted.

---

## 9. Ten gaps that matter for a Claude-level experience

Ranked by user-visible impact ÷ effort.

1. **No remote MCP (HTTP/SSE + OAuth).** Every hosted MCP server is unreachable. Without it, VIKRAM's MCP
   story is "wrap a local process". Highest-value item in this whole slice; needs `reqwest` in
   `vikram-mcp`, a `url` variant on `ServerSpec`, and an OAuth device/PKCE flow.
2. **No MCP tool-schema deferral.** All connected schemas ride in the cache prefix every turn. Add a
   `mcp.search_tools` + `mcp.call` pair and announce only the search tool, as Claude Code does — this is
   mostly a prompt-assembly change, no protocol work.
3. **No structured headless output.** No `--output-format json|stream-json`, no distinct exit codes, no
   session id on stdout. Agent frameworks and CI cannot consume VIKRAM. `chat.rs` already has the event
   stream in hand; serializing `RuntimeEvent` is a contained change.
4. **No editor integration** — and the 2,077-line ACP crate that would enable it is wired to nothing. One
   `vikram acp serve` subcommand gets Zed working; a VS Code extension is the follow-on.
5. **No update path.** No version pinning, no update check, no rollback, no signature. A user who installs
   0.2.0 has no supported way to learn 0.3.0 exists. This is how installs rot, and the stale binary on
   *this* machine is the proof.
6. **`doctor` does not probe anything.** It checks that binaries exist, not that the agent can work: no
   provider reachability, no MCP connection, no sandbox-enabled state, no voice readiness, no
   binary-vs-source staleness. It currently reports a Wayland box as having a working input tool.
7. **Chat gateway consumes 25% of the repo for a surface no default user touches.** 27 platforms, 0
   configured, 67K adapter lines, no integration test against a live API. Cut to 3, feature-gate the rest.
8. **MCP `prompts`/`resources` are collected and thrown away.** Cheap to fix (a slash-command table from
   `all_prompts()`, a `ReadMcpResource` tool) and each is a visible feature vs Claude Code.
9. **`vikram-gpu` (1,107 lines + wgpu) ships in the lockfile and runs nowhere.** Delete, or wire it to
   vision preprocessing and measure the win before keeping the dependency.
10. **Stale self-descriptions in the files newcomers read first.** `vikram-terminals` says "not wired into
    the runtime" (it is), `vikram-gateway/Cargo.toml` says "the runtime does not compile" (it does, and the
    gateway is in the CLI's graph). Small, but it is exactly the signal a contributor uses to decide whether
    to trust the rest of the docs.

---

## 10. One-line summary per component

- **MCP** — *trim*: correct, degrades gracefully, stdio-only, no deferral, prompts/resources dead.
- **Gateway** — *cut hard*: competent port of another product's surface at 25% of the repo, unreachable by default.
- **ACP** — *dead*: complete and tested, connected to nothing; the cheapest path to IDE support if finished.
- **Link** — *keep*: tiers, one-time secrets, audit log, WebSocket event stream; the best-designed crate here.
- **Daemon** — *keep*: real supervisor, careful systemd hardening, 168 tests.
- **Terminals** — *fold in*: 500 lines, one consumer, args-not-config, stale header.
- **Bench** — *keep*: small, offline, deterministic.
- **Voice** — *keep*: genuinely works; degraded only because ASR is switched off.
- **Companion** — *trim*: 12,785 lines of delight, reachable, second-largest discretionary spend.
- **Editor integration** — *absent*: no extension exists; LSP tools are the agent consuming an editor, not the reverse.
- **Headless** — *half-there*: clean stdout/stderr split and honest 0/1 exit codes, no JSON, no reason codes.
- **Install/upgrade** — *install yes, upgrade no*: 442 careful lines, no pinning, no rollback, no self-update; the installed binary here is a day stale and `doctor` cannot tell.
- **GPU** — *dead*: no consumer, no call site, drags wgpu in.
