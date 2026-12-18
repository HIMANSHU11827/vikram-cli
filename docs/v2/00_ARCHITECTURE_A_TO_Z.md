# VIKRAM-OS v2: Architecture A-to-Z (as built)

> **Status:** Authoritative as-built architecture of the v2 implementation on
> `v2/agent-loop-redesign` (verified against the tree on 2026-12-18).
> **Scope:** The ten v2 crates, the reused `vikram-sandbox` crate, the 4-plane runtime as
> actually implemented, protocol boundaries, and the gap between this tree and the earlier
> target design.
> **Index of every v2 design record:** [`README.md`](README.md).

---

## 1. What this branch is

VIKRAM-OS v2 is the clean-slate agent runtime built beside the legacy v1 workspace. It ships
one binary, `vikram-os`, wired entirely through `VikramOsApp`. Legacy `vikram-cli` /
`vikram-runtime` / `vikram-store` / `vikram-gateway` crates still compile in the workspace
until the Phase 3 deletion waves retire them (see [`02_EXECUTION_ROADMAP.md`](02_EXECUTION_ROADMAP.md)).

Toolchain: Rust edition 2024, `rust-version = 1.89`.

The v1 architecture diagnosis, the 3-way comparison against `claude-code` and
`opencode-anomaly`, and the original four-plane target design that seeded this tree are kept
in the git history of this document (pre-2026-12-18 revisions) and summarised in
[`01_AGENT_LOOP_SPEC.md`](01_AGENT_LOOP_SPEC.md) and
[`03_TOOLS_MCP_SKILLS_GATEWAY_SPEC.md`](03_TOOLS_MCP_SKILLS_GATEWAY_SPEC.md), both of which
are now marked **historical target spec**. Where they differ from this document, this
document is what the code does.

---

## 2. Crate map (as built)

| Crate | Workspace deps | Responsibility as implemented |
|---|---|---|
| `vikram-kernel` | `vikram-contracts` | Durable substrate: `Submission`/`Op`/`Event` protocol, `ArcSwap<BeliefSnapshot>`, `CapabilityLease` + `ToolReceipt`, single-writer SQLite WAL `KernelStore` (7 core tables plus append-only transcript tables and `session_state` snapshots), durable `EventBus`, secret redaction. |
| `vikram-sandbox` | *(none)* | OS containment and policy backends: bubblewrap, Seatbelt, Landlock, Windows Job Objects stub, PassThrough; `SandboxProfile` (`off` / `build` / `strict`), fail-closed `require_enforced`/`wrap_command_enforced`, env scrubbing, sleep/runtime boundary helpers. Not imported by other v2 crates except `vikram-tools`, `vikram-hive`, `vikram-os`. |
| `vikram-loop` | `vikram-kernel` | The agent engine: `CompletionRequest`/`Provider` IR, `Tool` trait + builtins + `ToolRegistry`, `StreamingToolExecutor` with sibling abort, `SessionCoordinator` actor, 6-stage `run_turn` state machine, `policy.rs` (`StuckDetector`, `StopChain`, `VerifyRunner`, `CompletionCritic`, reminders, safety telemetry), `permissions.rs` (7 postures + two-tier floor), `goal.rs` (durable goal contract + tools), `intent.rs` (task-intent classifier), `locks.rs`, `context.rs` (L0 prefix guard, LCM, volatile suffix), `ask_user.rs`, `approval_broker.rs`. |
| `vikram-providers` | `vikram-kernel`, `vikram-loop` | HTTP streaming adapters: OpenAI-compatible (`openai.rs`, incl. NVIDIA/DeepSeek/Kimi/GLM thinking mappings) and Anthropic (`anthropic.rs`, cache markers + thinking budgets), SSE decoder, retry classifier, router/catalog, tool-name normalization. |
| `vikram-tools` | `vikram-kernel`, `vikram-loop`, `vikram-sandbox`, `vikram-codeindex` | Concrete tool implementations: fs, search, shell/process, git, output spillover, checkpoints, session search, codeindex tools, web, browser, computer, lsp, db, tickets, doc, media, plugins, skill create, verify, `bash_ast`, `protected_paths`, `approved_targets` (TOCTOU binding), `codemode` (`code.execute` batch DSL). |
| `vikram-memory` | `vikram-kernel` | Bi-temporal knowledge graph (`graph.rs`), git-backed MemFS (`memfs.rs`), sleep-time `Dreamer`, eval-gated `SkillCompiler`, secret scrubbing. |
| `vikram-hive` | `vikram-kernel`, `vikram-loop`, `vikram-tools`, `vikram-sandbox` | Multi-agent runtime: hives, DAG task graphs, git-worktree runners, serial merge integrator, bot registry/runner, subagent spawning, lease attenuation, `AdversarialVerifier` and the loop `CompletionCritic` adapter `LoopCritic`. |
| `vikram-presence` | `vikram-kernel`, `vikram-memory` | Plane 0/1: reflex router, GUM, interruption gate, talker engine, pet state machine, presence pump. |
| `vikram-gateway-v2` | `vikram-kernel`, `vikram-loop` | Async HTTP/SSE server, `/mcp` JSON-RPC endpoint with lease checks, ACP handler (`acp.rs`, stdio JSON-RPC with approvals/ask-user/answer/approve and namespaced status extensions incl. goal status), channel adapters and webhook verification, web UI shell. |
| `vikram-tui-v2` | `vikram-kernel` | Ratatui TUI state, keymap, render, panels: queue panel, `/doctor` panel, `/permissions` picker, `/thinking` picker, `/inspect` runtime inspector (7 surfaces: Skills, Hooks, MCP servers, Cron jobs, Background tasks, Goals, Memory), bounded 50ms streaming redraw budget, viewport graphics, media stream, clipboard, spinner, theme. |
| `vikram-os` | all ten v2 crates + `vikram-sandbox` | The `vikram-os` binary: clap CLI, `VikramOsApp` wiring all planes, `commands.rs` runners for every subcommand, settings/config resolution (`--confinement`, `--permissions`, `--sandbox`, `--profile`, `--data-dir`), custom commands, MCP stdio client, skills discovery + verification, session reports and export, stream-JSON output and exit policy, `SessionResumeHook`, opt-in critic wiring. |

Dependency shape (verified from each crate's `Cargo.toml`):

```
vikram-kernel ──► (leaf; only vikram-contracts)
  ├── vikram-loop ──► vikram-providers
  │                ──► vikram-tools (also sandbox, codeindex)
  │                ──► vikram-hive (also tools, sandbox)
  │                ──► vikram-gateway-v2
  ├── vikram-memory ──► vikram-presence
  ├── vikram-tui-v2
  └── vikram-os ──► everything above + vikram-sandbox
```

`vikram-presence` and `vikram-hive` still never import each other; cross-plane signals go
through kernel `Submission`/`Event` and `SharedBeliefStore`.

---

## 3. The four planes as implemented

The product still follows the four-plane separation, with each plane mapped to real crates:

| Plane | Target role | As-built implementation |
|---|---|---|
| **0 — Reflex / ambient** | Deterministic signals, interruption gate, no LLM | `vikram-presence` (`reflex.rs`, `gum.rs`, `gate.rs`) + bus events; no full-duplex audio or OS A11y probes in this tree yet. |
| **1 — Talker / presence** | Sub-200ms voice/companion reads `BeliefSnapshot`, never blocks on SQLite | `vikram-presence` (`talker.rs`, `pet.rs`, `lib.rs` pump) reading `SharedBeliefStore`; drives TUI pet/overlay state; local STT/TTS lives in legacy `vikram-voice` and is not wired into `vikram-os`. |
| **2 — Reasoner** | 6-stage `TurnLoop`, streaming tool execution, leases, sandbox, teams | `vikram-kernel` + `vikram-loop` + `vikram-tools` + `vikram-hive` + `vikram-providers` + `vikram-sandbox`, wired by `vikram-os`. |
| **3 — Dreamer / memory** | LCM DAG, bi-temporal KG, git MemFS, sleep-time dreamer, skill compiler | `vikram-memory` (`graph.rs`, `memfs.rs`, `dreamer.rs`, `skill_compiler.rs`) + LCM in `vikram-loop/src/context.rs`; the scheduler in `vikram-os/src/app.rs` triggers consolidation on idle. |

---

## 4. The turn loop (`vikram-loop`)

### 4.1 Coordinator

One `SessionCoordinator` per app, one actor task per active session. `wake` persists the
submission through the kernel and rings a `Notify` doorbell when the session is already
running; `interrupt` bumps the belief epoch and cancels the turn token (no polling). The
coordinator owns per-session history, `LcmManager`, `ContextAssembler` (with
`TurnPolicyConfig::model_context_window` applied when set), path locks and file stamps.

### 4.2 `run_turn_with_approvals` state machine (`turn.rs`)

Per turn, in order:

1. Create `TurnState`; set `active_plan`/`plan_incomplete`; classify the last user message
   with `intent::classify_task` into `TurnPolicyState.task_class`; push the open-ticket
   resume note; publish `TurnStarted` and entity activity; sync the persisted goal from the
   kernel `goals` blackboard space.
2. Loop while under `max_steps` and the turn deadline:
   * Run pre-request hooks (`LoopHook::on_pre_request`); `ModifyText` becomes a volatile
     user note capped at 512 chars.
   * Assemble `CompletionRequest`: immutable `L0` prefix, transcript, volatile suffix
     (`[Task Class]`, `[recently_edited_files]`, `[Active Plan]`, `[Active Goal]`,
     completion-veto nudges, loop guidance, bounded extra notes).
   * `run_step` streams the provider, executes tool calls mid-stream via
     `StreamingToolExecutor`, applies hooks and permissions, journals tool receipts, and
     drains the provider stream through one owned `ProviderStreamHandle`.
   * Tool mutations mark unverified edits; goal step budget is consumed per admitted step.
3. On a tool-call-free `EndTurn` reply, `evaluate_step_transition` runs the `StopChain`
   (verification gates, plan/goal incomplete gates, horizon/announcement gates), the
   `on_stop` hooks, and — when applicable — the `CompletionCritic`. A veto publishes
   `StopVetoed` and continues with a nudge; approval ends the turn with `Completed`.

### 4.3 Completion critic and intent gating

`TurnPolicyConfig.critic: Option<Arc<dyn CompletionCritic>>` is an optional seam.
`vikram-os` attaches `vikram_hive::LoopCritic` only when `VIKRAM_CRITIC=1|true|on|yes`; the
critic runs `AdversarialVerifier` over `git diff HEAD` and approves empty-diff turns without
a model call. Since the intent layer landed, a `question`-class turn skips the critic unless
files were edited. See [`33_INTENT_LAYER_AND_CRITIC.md`](33_INTENT_LAYER_AND_CRITIC.md).

### 4.4 Session resume context

On step 1 of each user prompt, `vikram-os`'s `SessionResumeHook` queries the knowledge graph
and skill list for prompt keywords and appends one compact `[Session Resume]` volatile note.
See [`34_SESSION_RESUME_RETRIEVAL.md`](34_SESSION_RESUME_RETRIEVAL.md).

---

## 5. Tools and permissions

* **Builtins (`ToolRegistry::with_builtins`, 79 core specs):** `tools.search`, `lcm.expand`,
  `lcm.describe`, `lcm.grep`, `goal.set`, `goal.update`; fs (`fs.read/write/edit/patch/list/
  delete/move/copy/stat`), search (`search.glob/grep`), `shell.run`, `output.read`,
  `plan.update`, six git tools, `time.now`, `web.fetch/web.search`, checkpoints, session
  search, codeindex tools, system info, process manager tools, browser/computer tools, lsp,
  db (SQLite authorizer guarded), tickets, doc read, media, `skill.create`, `verify.run`.
  `code.execute` (batch DSL in `vikram-tools/src/codemode.rs`) is registered only when
  `--allow-code-mode` is on.
* **Effect classes:** `PureRead`, `IdempotentDryRun`, `Mutating` drive streaming
  concurrency, approval behavior, checkpoints, and verification stakes.
* **Permissions (`vikram-loop/src/permissions.rs`):** seven postures (`ask`, `accept edit`,
  `plan`, `auto`, `unattended`, `bypass`, `allow list`) with a two-tier floor (`Hardline`
  always refused; `Destructive` requires an exact-action approval keyed by
  `sha256(tool, canonical args)`). Approval requests are fingerprinted and deduplicated by
  the in-memory approval broker.
* **Sandbox gate:** every spawner in the v2 crates routes through `vikram-sandbox`
  (`require_enforced` + `wrap_command_enforced` + env scrub), enforced by the syn-parsed
  function-level coverage test `crates/vikram-os/tests/spawn_gate_coverage.rs` (the only
  remaining `PENDING_GATE` entry is the v1-only `vikram-mcp/src/client.rs::establish`).
* **Tool outputs:** bounded output with CAS spillover (`output.read`), typed errors
  (`ToolError::kind()`, `is_retryable()`), foreground shell deadline + keep-newest output cap.

---

## 6. Confinement and approval axes

`vikram-os` exposes two independent axes (full design in
[`04_CONFINEMENT_MODES.md`](04_CONFINEMENT_MODES.md)):

* **Execution:** `--confinement none|sandbox|docker` (default `sandbox`), with
  `--sandbox strict|build|off` as the profile inside `sandbox` mode. `none` forces `off`
  with a warning and still enforces the permission floor; `sandbox` fails closed when the
  OS mechanism is missing; **`docker` is designed but not implemented in this build and fails
  closed with an explicit message**.
* **Approval:** the seven postures above, resolved from CLI flag → `VIKRAM_PERMISSIONS` →
  `config.json` → first-run prompt → default `accept edit`.

---

## 7. Memory and skills

* **Knowledge graph:** bi-temporal facts (`valid_from/valid_to`, `tx_from/tx_to`) with
  FTS5 + LIKE hybrid retrieval (`query_at`), shared by `memory.search/assert` tools, the
  resume hook, and the dreamer.
* **MemFS:** git-backed markdown memory (`MEMORY.md`, notes) loaded into the stable prefix
  (bounded) and used by the `memory` CLI group.
* **Dreamer / skill compiler:** sleep-time consolidation and eval-gated skill promotion,
  scheduled by `VikramOsApp`.
* **Skills:** `SKILL.md` discovery with trust/quarantine filtering, summary catalogue in the
  stable prefix, `skills.list`/`skills.read`, and keyword/name matching in the resume hook.

---

## 8. Multi-agent (`vikram-hive`)

Hives, bot registry, subagents, DAG task graph, git-worktree isolation, serial merge
integrator with verification gate, lease attenuation (`leases.rs`), and the fresh-context
`AdversarialVerifier` (also used by `LoopCritic`). Hive/bot/subagent turns run on the new
`vikram-loop` engine. Headless worker turns run the `bypass` posture internally because the
spawn was already judged by the caller; the hardline floor and confinement still apply.

---

## 9. Gateway, TUI and CLI

* **`vikram-gateway-v2`:** HTTP/SSE server with Host/Origin/Sec-Fetch-Site and bearer-token
  auth, `/mcp` JSON-RPC with optional network/lease gate, webhook channel adapters,
  `/v2/submit` + `/v2/approvals/resolve` + session-filtered SSE, and ACP over stdio
  (`session/prompt`, `session/cancel`, approvals, ask-user, plus namespaced status methods;
  `vikram/session/goal/status` reports the persisted session goal when the handler is wired
  with a kernel store).
* **`vikram-tui-v2`:** queue panel, runtime inspector (7 surfaces incl. Goals),
  `/doctor`, `/permissions`, `/thinking`, approvals, session tabs, bounded redraws.
* **`vikram-os` CLI (`vikram-os <command>`):** `tui`, `doctor`, `run`, `chat`, `subagent`,
  `bot`, `hive`, `presence`, `dream`, `serve`, `web`, `acp`, `cron`, `init`, `completions`,
  `setup`, `config`, `provider`, `memory`, `approvals`, `skills`, `plugins`, `mcp`, `usage`,
  `undo`, `sessions` (`list`, `report`, `export`); global `--workspace`, `--data-dir`,
  `--profile`, `--sandbox`, `--confinement`, `--permissions`, `--thinking`,
  `--allow-code-mode`. Every command runs on `VikramOsApp`; CRUD/doctor open kernel-only
  without provider credentials.

---

## 10. External protocol boundaries (as built vs target)

| Boundary | As built | Target design (not built yet) |
|---|---|---|
| **MCP** | Host-side stdio JSON-RPC client (`vikram-os/src/mcp_client.rs`, sandbox-gated, home-only config by default), `/mcp` JSON-RPC endpoint in `vikram-gateway-v2`, `mcp call` CLI. | Official `rmcp` SDK, Streamable HTTP, OAuth 2.1, Tasks, Elicitation, MCP Apps, deferred Code-Mode-only catalog collapse. |
| **ACP** | `vikram-acp` crate + `vikram-gateway-v2/src/acp.rs` (approvals, ask-user, namespaced safety/goal/queue status; goal status wired to `KernelStore` in `vikram-os acp`). | Full editor permission correlation and `_meta` extension advertisement. |
| **A2A** | Not implemented. | Agent Card, delegated tasks with attenuated leases. |

---

## 11. Aspirational target features not present in this tree

Kept explicit so docs are not mistaken for code:

* `vikram-teams` as a separate crate (the implemented analogue is `vikram-hive`).
* `monty`/`rquickjs` Code Mode VM (the implemented `code.execute` is a bounded JSON batch
  DSL over registered tools, not an embedded Python/JS interpreter).
* `tree-sitter-bash` AST and Landlock application inside `vikram-sandbox` (the implemented
  bash check is `vikram-tools/src/bash_ast.rs`; sandbox mechanisms are bubblewrap/Seatbelt/
  JobObjects/PassThrough; Landlock is a detected enum variant).
* WASI Component Model plugin host on `wasmtime` (implemented plugins are Ed25519-pinned
  `.wasm`/`.wat` modules hosted by `vikram-tools/src/plugins.rs`).
* Docker confinement backend (`--confinement docker` parses and fails closed).
* Voice, desktop/companion overlays and outbound gateway platforms inside `vikram-os`
  (legacy crates exist in the workspace, unwired).
* Full append-only transcript wiring (kernel tables and APIs exist; the loop/CLI still use
  the `session_state` snapshot).
* Multi-tier LCM compaction with model-summarised background folds (implemented LCM is
  deterministic excerpt folding with expand/describe/grep).

---

## 12. Ground rules for loop changes

The loop was redesigned deliberately (6-stage turn state machine, actor coordinator,
sibling-abort streaming executor, cache prefix guard, evidence-gated stop chain). Treat old
vs new loop differences as intended until a failing test proves otherwise; loop changes need
a failing-test-first reproduction, the full `vikram-loop` suite green, and a small
single-purpose commit. See `AGENTS.md` for the standing rules and current verification
commands.
