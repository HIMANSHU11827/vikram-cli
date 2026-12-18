# VIKRAM-OS v2: Tools, MCP, Skills, Gateway & Plugins Redesign Specification

> **Status:** **Historical target specification** (written before implementation, currently
> a mix of implemented, partially implemented, and unbuilt ideas). The authoritative
> as-built architecture is [`00_ARCHITECTURE_A_TO_Z.md`](00_ARCHITECTURE_A_TO_Z.md); see
> [`README.md`](README.md) for the doc map.  
> **Scope:** Deep audit and clean-slate A-to-Z target design for five bloated v1 subsystems (**Tools**, **MCP**, **Skills**, **Gateway**, and **Plugins/Hooks**).  
> **Target Toolchain:** Rust Edition `2024`, `rust-version = "1.89"`, Tokio + Axum + `rmcp` + `wasmtime` (WASI Component Model / WIT) + `monty` / `rquickjs` + `tree-sitter-bash`.

---

## 0. As-built status (2026-12-18)

**Implemented in this tree:**

* Async `Tool` trait with `ToolEffectClass` (`PureRead` / `IdempotentDryRun` / `Mutating`) and streaming execution (`vikram-loop/src/tool.rs`, `streaming_executor.rs`).
* `ToolRegistry` with **79 core tools** in `vikram-os` (fs, search, shell/process, git, web, browser, computer, lsp, db, tickets, media, doc, checkpoints, session search, codeindex, `tools.search`, `lcm.expand/describe/grep`, `goal.set/update`, `plan.update`, `ask.user`, `skill.create`, `verify.run`, ...); `code.execute` batch pipeline DSL in `vikram-tools/src/codemode.rs` behind `--allow-code-mode`.
* Typed tool error taxonomy (`ToolError::kind`/`is_retryable`), CAS output spillover with `output.read`, foreground shell deadline + keep-newest 128 KiB output cap.
* Fail-closed bash validation via `vikram-tools/src/bash_ast.rs` + canonical protected paths + sandbox gate over all v2 spawners (`vikram-sandbox`, bubblewrap/Seatbelt/JobObjects/PassThrough).
* Atomic effect journal (`pending`/`settled`/`unknown`), approval fingerprint broker, post-approval write-target revalidation.
* MCP: host-side stdio JSON-RPC client (`vikram-os/src/mcp_client.rs`, sandbox-gated, home-only config by default), `/mcp` JSON-RPC endpoint in `vikram-gateway-v2`, `mcp call` CLI.
* Skills: `SKILL.md` discovery with trust/quarantine filtering, summary catalogue in stable prefix, `skills.list`/`skills.read`, eval-gated `SkillCompiler` in `vikram-memory`.
* Gateway: async HTTP/SSE (`vikram-gateway-v2`), bearer auth + Host/Origin/Sec-Fetch-Site checks, `/v2/submit`, `/v2/approvals/resolve`, session-filtered SSE, `/mcp`, ACP (approvals, ask-user, namespaced status incl. goal), webhook channel adapters, web UI.
* Plugins: Ed25519-pinned `.wasm`/`.wat` plugins (`vikram-tools/src/plugins.rs`, `vikram-os/src/extensions.rs`) loading home plugins or workspace plugins with pinned keys.

**Not implemented in this tree (target-only):**

* Official `rmcp` SDK, Streamable HTTP transport, OAuth 2.1/PKCE, MCP Tasks/Roots/Sampling/Elicitation/MCP Apps, MCP tool-definition pinning/rug-pull quarantine.
* `monty` / `rquickjs` Code Mode VM (the shipped `code.execute` is a JSON batch DSL, not an embedded interpreter).
* WASI Component Model plugin host on `wasmtime` (only the 6 target hook points do not map to a WIT ABI here; v2 ships the `LoopHook` trait with 7 async hooks: pre-request, pre/post-tool, pre/post-compact, on-stop, plus plugin host as a `LoopHook`).
* A2A gateway, MCP OAuth/secret vault, per-server attenuated MCP leases, remote MCP health supervision, background cache-warm compaction.
* The 13-tool `EagerL0` vs `Deferred` catalog policy: the shipped registry exposes all 79 core tools to the model (`tools.search` is a discovery aid, not a schema-hiding gate).

---

## Executive Summary: Killing 163,220 LOC of Legacy Sprawl

Direct source-level audit of `vikram-cli` v1 shows that five extension/edge subsystems account for **163,220 LOC** across **143 Rust files** (~36% of the entire 456k-LOC workspace) while simultaneously sabotaging KV-cache hit rates, async latency, security isolation, and maintainability:

| v1 Subsystem | Legacy Location | v1 Files | v1 LOC | Root Failure Mode | v2 Target Home & Target Scale |
|---|---|---:|---:|---|---|
| **Built-in Tools** | `crates/vikram-runtime/src/tools/` *(incl. `mcp.rs`, `plugins.rs`)* | 42 | 40,906 | 167–181 bloated tools; sync `Tool::run` on `spawn_blocking`; sticky demotion (`STICKY_MAX_IDLE_ROUNDS=25`) thrashes KV cache; 5+ `OnceLock` globals | `vikram-loop::tools` + `vikram-sandbox::codemode` (**13 core async tools** + `<1ms` Code Mode, ~4,500 LOC) |
| **MCP Stack** | `crates/vikram-mcp/` *(+689 LOC `tools/mcp.rs` counted above)* | 5 | 3,560 | Hand-rolled JSON-RPC over STDIO only; sync-over-async `OnceLock` mutex hack; no Streamable HTTP, OAuth 2.1, Tasks, Elicitation, MCP Apps, or child sandboxing | `vikram-gateway::mcp` + `vikram-loop::mcp_bridge` (official `rmcp` SDK, ~2,200 LOC) |
| **Skills Engine** | `crates/vikram-skills/` | 21 | 10,182 | Hand-rolled YAML parser (1,141 LOC); static keyword activation mutates prefix; corrupt `trust.json` falls back permissive; no Tier-2 scripts or eval-gated compiler | `vikram-memory::skills` + `vikram-sandbox` (Tier-1 `SKILL.md` + Tier-2 Monty/WASI + Plane 3 Compiler, ~3,000 LOC) |
| **Gateway + Link + ACP** | `vikram-gateway/` + `vikram-link/` + `vikram-acp/` | 58 | 97,278 | 84k-LOC verbatim `hermes-agent` port baking 28 chat SDKs (`yuanbao.rs` 6.9k LOC, `buzz.rs` 4.8k LOC, `k256`, `aes`) into core Rust; blocking `std::thread` per WS + 25ms polling; unwired to runtime | `vikram-gateway` v2 (single Tokio+Axum protocol core: HTTP/SSE/WS/UDS + MCP + ACP + A2A + Bridge ABI + Ed25519 Node Pairing, ~5,500 LOC) |
| **Plugins, Hooks & Stages** | `hooks.rs` + `pipeline.rs` + `plugins/` + CLI module SDK | 17 | 11,294* | 18 `HookPoint`s + 10 `StagePoint`s letting modules replace turn-loop stages; `wasmi` raw-pointer JSON ABI; per-hook OS subprocess spawn; unsigned `plugin.json` | `vikram-sandbox::plugin_host` + `vikram-loop::hooks` (WASI Component Model / WIT on `wasmtime`, **6 sandboxed hooks**, 0 `StagePoint`s, ~2,500 LOC) |
| **Total (Non-Overlapping)** | | **143** | **163,220** | | **~17,700 LOC (~89% LOC reduction)** |

*\*Exact breakdown: `vikram-runtime/src/hooks.rs` (2,137) + `pipeline.rs` (2,403) + `plugins/` (12 files, 4,630) + `vikram-cli/src/{modules,module_sdk,plugins}.rs` (3 files, 2,124) = 11,294 LOC (plus 607 LOC `tools/plugins.rs` counted in Built-in Tools = 11,901 LOC total plugin/hook footprint).*

---

## 1. Tools Redesign: From 169–181 Bloated Builtins to Razor-Sharp Core + `<1ms` Code Mode

### 1.1 Brutal Audit of `vikram-runtime/src/tools/` (40,906 LOC)

Inspection of `crates/vikram-runtime/src/tools/` (`core.rs`, `families.rs`, `catalogue.rs`, `shell.rs`, and 38 sibling modules) reveals six compounding structural defects:

1. **Tool Sprawl & Alias Pollution:** `core.rs::with_builtins_and` registers **167–172** built-ins, and `families.rs::CATALOGUE` enumerates **181 unique tool names** across 14 `ToolFamily` buckets: `Shell` (40), `Agents` (30 — fragmented across `spawn_worker`, `hive.*`, `bot.*`, `ticket.*`, `kanban.*`, `worker.*`), `Browser` (27), `Core` (23), `Desktop` (14), `Plugins` (9), `CodeIntelligence` (8), `Fs` (7), `Memory` (7), `Meta` (5), `Messaging` (4), `Media` (3), `Search` (2), `Remote` (1). Sixteen entries are legacy underscore aliases (`git_status` vs `git.status`, `test_run` vs `test.run`, `build_check` vs `build.run`). Maintaining `catalogue.rs` (1,527 LOC) just to rewrite prose descriptions for this sprawl is pure architectural debt.
2. **Schema Token Tax & Accuracy Degradation:** Even after v1 bolted on `families.rs::admit` with ceilings `MAX_TOOLS = 40` and `MAX_SCHEMA_TOKENS = 14_800`, sending 23–40 JSON schemas burns **8k–14.8k input tokens on every single round** and measurably degrades model tool-selection accuracy (as demonstrated by Anthropic's Tool Search benchmarks and `claude-code`'s deferred tool architecture).
3. **KV-Cache Destruction via Sticky Demotion (`families.rs:909–960`):** `admit()` dynamically recomputes the tool list on every round from 4 mutable buckets (Core, Sticky, SessionFact entry points, Unclassified MCP/plugin tools) and **evicts sticky tools after `STICKY_MAX_IDLE_ROUNDS = 25`**. Any addition, removal, or reordering of tool declarations mid-session invalidates the entire provider KV-cache prefix from byte 0.
4. **Synchronous `Tool::run` Forcing Uncancellable OS Threads (`core.rs:171`):** `Tool::run(&self, args: &Value, ctx: &ToolContext)` is synchronous. Every tool call occupies a `tokio::task::spawn_blocking` thread that **cannot be aborted** on barge-in or sibling Bash failure (confirmed by `vikram-mcp/src/server.rs:17` and `tools/mcp.rs:96`, which has to run `block_on_registry` through a global `OnceLock` mutex table just to invoke an async MCP client).
5. **Process-Global State Leakage:** `tools/core.rs` (`EXTENSIONS`, `LOCKS`), `tools/process.rs` (`PLANS`), `tools/process_exec.rs` (`STARTED`), and `tools/media.rs` (`PLAYING`) all store mutable state in `OnceLock<Mutex<HashMap<...>>>`, breaking multi-session isolation and deterministic testing.
6. **Weak Shell Parsing (`shell.rs`):** Commands are passed verbatim to `sh -c` / `$SHELL -c` with regex/heuristic checks rather than fail-closed AST analysis.

#### Cross-Repo Frontier Synthesis

| Mechanism | `vikram-cli` v1 | `claude-code` | `opencode-anomaly` | **VIKRAM-OS v2** |
|---|---|---|---|---|
| **Built-in Surface** | 167–181 tools across 14 families | ~40 tools + deferred `ToolSearchTool` | ~25 plugin tools + Code Mode namespaces | **13 core async Rust tools** + deferred catalog |
| **Discovery & Cache** | Mutable 4-bucket `admit` + 25-round demotion (breaks KV cache) | `defer_loading: true` + `ToolSearchTool` (`select:<name>` + keyword score) | `tools.search()` inside Code Mode VM | **Append-only `defer_loading: true`** + BM25/keyword `tools.search`; **zero `L0` mutation** |
| **Multi-Tool Composition** | N sequential JSON tool round-trips | Programmatic Tool Calling (PTC) | `packages/codemode/` (`psychoscript` pure VM, `ExecutionLimits`, suspend/resume, `tool.before`/`tool.after` hooks) | **`<1ms` Rust Code Mode (`monty` / `rquickjs`)** with zero ambient authority + typed stubs |
| **Shell Safety** | Regex checks + optional `vikram-sandbox` | Fail-closed `tree-sitter-bash` AST (`treeSitterAnalysis.ts`) + `bwrap`/Seatbelt | OS sandbox + policy hooks | **Fail-closed `tree-sitter-bash` AST** + **Landlock + `bwrap` (Linux) / Seatbelt (macOS)** |
| **Concurrency** | Sequential post-stream `spawn_blocking` | `StreamingToolExecutor` + `siblingAbortController` | Effect fiber concurrency + typed locks | **Compile-time `ToolEffectClass`** + async `StreamingToolExecutor` + sibling Bash cancel |

---

### 1.2 The 13 Core Native Async Rust Tools

VIKRAM-OS v2 ships **exactly 13 native async Rust tools** in the immutable `L0` core surface (~2,400–3,200 total schema tokens — a **~78% reduction** from v1's 14,800-token ceiling). Everything else (Git plumbing, browser automation, desktop A11y, SQLite/Postgres, LSP, code index, media, deploy, 3rd-party APIs) moves either to **Code Mode typed host libraries**, **MCP servers**, or **WASI plugins** discovered lazily via `tools.search`.

| # | Tool Name | `ToolEffectClass` | `ConcurrencyClass` | `CapAction` Required | Responsibility & Key Contract |
|---:|---|---|---|---|---|
| 1 | `fs.read` | `PureRead` | `ConcurrentSafe` | `FsRead` | Line-ranged UTF-8/binary-safe file read (`path`, `offset_line`, `limit_lines`) + captures SHA-256 content stamp for stale-edit detection. Also lists directories when `path` is a dir (absorbs `fs.list`, `fs.stat`). |
| 2 | `fs.edit` | `Mutating` | `ExclusiveByResource` | `FsWrite` | Exact single/multi-hunk search-and-replace guarded by content-hash / read-before-edit precondition. Emits unified diff artifact. |
| 3 | `fs.write` | `Mutating` | `ExclusiveByResource` | `FsWrite` | Atomic temp-file-and-rename create/overwrite confined to `CapabilityLease::path_prefixes`. |
| 4 | `fs.patch` | `Mutating` | `ExclusiveByResource` | `FsWrite` | Atomic multi-file unified patch (`apply_patch` grammar) with dry-run pre-validation before any disk write; rolls back on partial failure. |
| 5 | `search.glob` | `PureRead` | `ConcurrentSafe` | `FsRead` | `.gitignore`-aware fast parallel file discovery (`ignore` crate) sorted by mtime/relevance; replaces `fs.glob`. |
| 6 | `search.grep` | `PureRead` | `ConcurrentSafe` | `FsRead` | Native `ripgrep` (`grep-searcher` + `ignore`) regex/literal search with context lines, file-type filters, and bounded match caps; replaces `search.text`. |
| 7 | `shell.run` | `Mutating`* | `ExclusiveGlobal` (or resource-scoped) | `ProcessExec` | Fail-closed **Tree-Sitter Bash AST** validator + **Landlock/`bwrap`/Seatbelt** OS sandbox + streaming stdout/stderr + `sibling_bash_cancel` binding. Supports optional `background: true` returning a handle. *(Pure read-only AST-verified commands may still execute inside read-only sandbox without `FsWrite`.)* |
| 8 | `output.read` | `PureRead` | `ConcurrentSafe` | `FsRead` | Dual-form CAS spillover reader over `KernelStore::artifacts` (`artifact_id`, `offset`/`limit` byte or line paging, `grep` regex search, `list_session: true` — absorbs `output.list`). |
| 9 | `lcm.expand` | `PureRead` | `ConcurrentSafe` | `FsRead` | Losslessly expands an `L1` `lcm_nodes` summary ID back to exact child summaries or raw `L3` journal spans bounded by `max_tokens`. |
| 10 | `plan.update` | `IdempotentDryRun` | `ExclusiveByResource` | *(Session state only)* | Updates structured per-session execution plan persisted in `KernelStore` (zero global `PLANS` `OnceLock`); allowed even in read-only planning postures. |
| 11 | `team.dispatch` / `team.collect` | `Mutating` / `PureRead` | `ConcurrentSafe` | `TeamSpawn` / `FsRead` | Unified interface to `vikram-teams` (spawns isolated `git worktree` / actor subagents with narrowed `CapabilityLease` and collects typed `blackboard_tuples` / `ToolReceipt` bundles). **Replaces 30 legacy worker/hive/bot/ticket/kanban tools.** |
| 12 | `tools.search` | `PureRead` | `ConcurrentSafe` | *(Catalog metadata)* | Hybrid BM25 + keyword + exact `select:<name>` discovery over deferred MCP tools, WASI plugin tools, and Skill helpers. Never mutates `L0`; appends matches to session's deferred activation delta. |
| 13 | `code.execute` | `IdempotentDryRun` or `Mutating`** | `ExclusiveByResource` / `ConcurrentSafe` | Attenuated `CapabilityLease` | Runs agent-authored Python-subset (`monty`) or JS (`rquickjs`) orchestration scripts in `<1ms` with zero ambient authority, turning N sequential tool round-trips into 1 turn. |

*\*\*`code.execute` declares `mode: "readonly" | "mutating"` in its schema; `"readonly"` restricts bound host callbacks exclusively to `PureRead` tools and permits `ConcurrentSafe` execution during streaming!*

> **Note on `ask_user` / Elicitation:** Interactive user clarification is modeled as a structured `Op::AwakeableResolve` suspension (`EventMsg::ApprovalRequested` / `EventMsg::ElicitationRequested`) rather than bloating the tool list in unattended/headless sessions; when `SessionCapabilities::interactive == true`, `ui.ask` is exposed as a thin session capability (or via `tools.search` for interactive clients).

---

### 1.3 Compile-Time `ToolEffectClass` & Async `Tool` Trait

In v1, tool safety was split across three disconnected string tables (`families.rs::CATALOGUE`, `core::gate_for`, and per-tool `permission()` implementations). In v2, effect purity is a **compile-time invariant** on `TypedTool` and serialized into `ToolDescriptor`:

```rust
// vikram-loop/src/tool.rs
use serde::{Deserialize, Serialize};
use vikram_kernel::{CapAction, CapabilityLease, CapabilityRequest, KernelStore, ToolReceipt};

/// Compile-time effect classification driving concurrency, caching, policy, and replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffectClass {
    /// Strictly side-effect free. Safe for speculative/streaming parallel execution,
    /// deterministic memoization within a turn epoch, and read-only planning modes.
    PureRead,
    /// Deterministic state projection, dry-run simulation, or idempotent session-local
    /// mutation (e.g., `plan.update`, read-only `code.execute`). Never modifies workspace
    /// files or external systems; safe to replay on crash recovery.
    IdempotentDryRun,
    /// Mutates local workspace, spawns external processes, or alters remote state.
    /// Marks `TurnState::dirty_files`, requires `effect_log` idempotency key, and
    /// is unconditionally gated by `MandatoryFloor` + attenuated `CapabilityLease`.
    Mutating,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadingPolicy {
    /// Pinned in byte-identical `L0` prefix (ONLY the 13 core tools).
    EagerL0,
    /// Excluded from `L0`; discovered via `tools.search` and appended monotonically.
    Deferred,
    /// Never sent as a standalone JSON tool schema; callable ONLY as a typed stub inside `code.execute`.
    CodeModeOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub effect_class: ToolEffectClass,
    pub loading: LoadingPolicy,
    /// SHA-256 over canonical (name, description, input_schema, effect_class) for rug-pull detection.
    pub definition_sha256: String,
}

/// Compile-time typed native tool contract (bridged to object-safe `dyn Tool` via blanket impl).
#[async_trait::async_trait]
pub trait TypedTool: Send + Sync + 'static {
    const NAME: &'static str;
    const EFFECT_CLASS: ToolEffectClass;
    const LOADING: LoadingPolicy = LoadingPolicy::EagerL0;
    type Args: serde::de::DeserializeOwned + schemars::JsonSchema + Send + Sync;

    fn description(&self) -> &'static str;
    fn concurrency_class(&self, args: &Self::Args) -> ConcurrencyClass;
    fn resource_keys(&self, args: &Self::Args) -> Vec<ResourceKey>;
    fn required_capability(&self, args: &Self::Args) -> CapabilityRequest;
    async fn execute(&self, args: Self::Args, ctx: ToolContext) -> Result<RawToolResult, ToolError>;
}
```

**Why Compile-Time `ToolEffectClass` Matters:**
1. **`StreamingToolExecutor` Guarantee:** A tool may ONLY enter the pre-`message_stop` parallel lane if `EFFECT_CLASS == ToolEffectClass::PureRead` (or `IdempotentDryRun` with no resource conflict) AND `concurrency_class == ConcurrencyClass::ConcurrentSafe`.
2. **`VerifyRunner` & `StopChain` Guarantee:** Any `Mutating` tool with `CapAction::FsWrite` or `ProcessExec` automatically taints `TurnState::dirty_files` and resets `verified_since_last_edit = false`. A tool cannot accidentally forget to flag dirty state.
3. **`MandatoryFloor` Monotonicity:** No plugin, MCP annotation (`readOnlyHint`), or prompt can ever cast a `Mutating` external tool down to `PureRead`.

---

### 1.4 Fail-Closed `shell.run`: Tree-Sitter Bash AST + OS Containment

Regex blocklists for shell commands are fundamentally broken (`eval $(echo ... | base64 -d)`, parameter expansion `${IFS}`, process substitution `<(...)`, `find -exec`). VIKRAM-OS v2 implements a **3-layer fail-closed pipeline** inside `vikram-sandbox`:

```
command string
  │
  ▼  [Layer 1: tree-sitter-bash Concrete Syntax Tree (CST) Analyzer]
  │  • Parse entire script; ANY ERROR/MISSING node => FAIL CLOSED (Reject/RequireApproval).
  │  • Reject banned dynamic constructs unless explicit operator escalation:
  │      - `eval`, `exec`, `source`/`.`, `command_substitution` (`$()`, `` ` ``),
  │        `process_substitution` (`<()`, `>()`), dynamic `$VAR` in argv[0].
  │  • Extract every simple_command (argv[0], flags, path args) & redirection target.
  │  • Validate flags against per-binary safety profiles (reject unknown `find`/`xargs`/`env` flags).
  │  • Resolve all path tokens against `CapabilityLease::path_prefixes`; classify Read vs Write.
  ▼
  │  [Layer 2: MandatoryFloor + CapabilityLease Policy Gate]
  │  • Intersect derived `CapabilityRequest` with session `CapabilityLease`.
  │  • Destructive / network / outside-workspace commands trigger `EventMsg::ApprovalRequested`.
  ▼
  │  [Layer 3: Kernel OS Containment (Zero Docker Overhead, <3ms spawn)]
  │  • Linux: `bwrap` (unprivileged mount/PID/IPC/net namespaces; sensitive host dirs `~/.ssh`,
  │           `~/.aws`, `~/.gnupg` NOT MOUNTED AT ALL) + Landlock LSM ruleset applied pre-exec
  │           restricting FS writes strictly to `lease.path_prefixes` + tmpfs scratch.
  │  • macOS: Dynamic Seatbelt SBPL profile via `sandbox_init` / `sandbox-exec` restricting
  │           writes to workspace and denying outbound sockets unless `CapAction::NetFetch` leased.
  │  • Bind child process group to `tokio::select!` on BOTH `turn_cancel` and `sibling_bash_cancel`
  │    (SIGKILL entire process group in <5ms on cancel/sibling failure).
```

---

### 1.5 Append-Only Deferred Tool Loading (`defer_loading: true`) for KV-Cache Stability

To keep provider KV-cache hit rates `>= 90%` across 20–100 turn sessions, VIKRAM-OS v2 enforces **Append-Only Tool Catalog Monotonicity**:

1. **Immutable `L0` Tool Block:** `ProviderRequest.tools` contains ONLY the 13 `EagerL0` core tools (sorted canonically by name). Their schemas NEVER change for the lifetime of the session, guaranteeing a byte-identical `L0` SHA-256 verified by `PromptCacheGuard`.
2. **Provider-Native `defer_loading: true` vs Append-Only Delta Fallback:**
   * When the active `vikram-providers` adapter supports native deferred loading (e.g., Anthropic Messages API `defer_loading: true` + `tool_reference` blocks), deferred tools are declared once with `defer_loading: true` (zero upfront prompt tokens, cache-transparent).
   * On providers without native `defer_loading` (OpenAI, Gemini, local Cactus/llama.cpp), `tools.search` returns full compact schemas inside its `ToolResult` message in the conversation stream, and the session records activated names in an **append-only monotonic set** (`activated_deferred: Vec<String>`). **Deferred tools are NEVER demoted or removed mid-session** (explicitly killing v1's `STICKY_MAX_IDLE_ROUNDS = 25` bug).
   * On `L1` LCM compaction, the active deferred set is reset cleanly at the compaction boundary (when the cache suffix already shifts), re-pinning only tools referenced in the active `SessionBelief`.
3. **`tools.search` Scoring Algorithm:**
   * Exact selector fast-path: `query = "select:mcp__github__create_pr"` loads exact matches immediately without scoring.
   * Keyword/BM25 hybrid search over tokenized `(server_name, tool_name_parts, description, param_names)` — mirroring `claude-code/src/tools/ToolSearchTool/ToolSearchTool.ts` — returning top `max_results` (default 5) plus `pending_mcp_servers` if any server is still initializing asynchronously.

---

### 1.6 `<1ms` Rust Code Mode (`code.execute`) — Programmatic Tool Calling

Traditional JSON tool loops burn 1 full LLM turn (1–5s latency + full cached context replay) per tool call and dump megabytes of raw intermediate search results into the transcript. Following Cloudflare Code Mode, Anthropic PTC, Pydantic `monty`, and `opencode-anomaly/packages/codemode`, VIKRAM-OS v2 embeds a **sub-millisecond zero-ambient-authority VM** inside `vikram-sandbox::codemode`:

#### Engine Selection & Runtime Architecture

| Engine | Language | Cold Start | Primary Role in VIKRAM-OS v2 | Isolation Mechanism |
|---|---|---:|---|---|
| **`monty`** *(Default)* | Strict Python subset (pure Rust, Pydantic) | **< 0.1ms** | Primary `code.execute` engine (LLMs excel at Python list comps, regex, `asyncio.gather`) + Tier-2 Skill helpers | No OS FS/net/env/imports; pure Rust interpreter with fuel/memory/recursion caps + explicit async host callbacks |
| **`rquickjs`** *(Secondary)* | ES2023 JavaScript (QuickJS C via Rust bindings) | **~0.4ms** | Optional `lang: "js"` mode for JS/TS-typed MCP/OpenAPI tool stubs & JSON transforms | Stripped global object (no `fs`, `fetch`, `process`, `eval`); memory limit + interrupt handler |
| **`wasmtime`** *(Heavy/Native)* | WASI Component Model (`.wasm`) | **~0.5–1.5ms** (cached) | Compiled Tier-2 Skill bundles & third-party Plugins (Section 5) | Linear memory + Cranelift JIT + WASI zero-capability `WasiCtx` + fuel/epoch traps |

#### Execution Contract & Security Guarantees (`vikram-sandbox/src/codemode.rs`)

```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodeModeLimits {
    pub timeout_ms: u64,          // Default: 15_000ms (active wall-clock)
    pub max_tool_calls: u32,      // Default: 32 (capped by parent CapabilityLease::max_tool_calls)
    pub max_memory_bytes: usize,  // Default: 32 MiB
    pub max_fuel_ops: u64,        // Default: 50_000_000 interpreter ops
    pub max_output_bytes: usize,  // Default: 65_536 bytes (excess spills to CAS artifact)
}

pub struct CodeModeRequest {
    pub lang: CodeLang,           // Python (monty) | Js (rquickjs)
    pub mode: CodeModeEffect,     // ReadOnly | Mutating
    pub code: String,
    pub bindings: Vec<String>,    // Tool/MCP namespaces mounted into `tools.*` (e.g. ["fs", "search", "mcp.github"])
    pub limits: CodeModeLimits,
}
```

**Critical Security & Observability Invariants (Adopted from `opencode-anomaly/packages/codemode/src/codemode/tool-runtime.ts`):**
1. **Zero Ambient Authority:** Inside `monty`/`rquickjs`, there is NO filesystem, NO network socket, NO environment variables, and NO wall-clock entropy leak. The ONLY I/O surface is the typed `tools.*` host proxy namespace.
2. **Every Host Callback Flows Through Policy & Hooks:** Calling `await tools.mcp.github.list_prs(repo="...")` inside Python does NOT bypass `MandatoryFloor`, `CapabilityLease`, `PreToolUse`/`PostToolUse` hooks, or `ResourceLockTable`. Each inner call gets a deterministic idempotency key `<run_id>:<call_seq>` and writes its own sub-receipt linked to the parent `code.execute` `ToolReceipt`.
3. **Parallel Fan-Out in 1 Turn:** Scripts can run `await asyncio.gather(tools.fs.read(...), tools.search.grep(...))` — fanning out across `ConcurrentSafe` tools natively inside Tokio and returning ONLY the distilled final JSON/summary (saving 5–15 LLM round-trips and 80%+ intermediate context tokens).

---

### 1.7 Dual-Form CAS Spillover & SHA-256 Signed Tool Receipts

#### Dual-Form CAS Spillover
No tool may ever inject unbounded output into the transcript. When any tool's raw output exceeds `INLINE_SPILL_THRESHOLD = 16_384` bytes (or `4_000` tokens):
1. **Cold Form (Lossless CAS Artifact):** Exact raw bytes are hashed (`sha256`), written once to `$VIKRAM_DATA/artifacts/<sha256[0..2]>/<sha256>`, and indexed in `KernelStore::artifacts` (`artifact_id`, `session_id`, `sha256`, `media_type`, `byte_len`, `storage_path`).
2. **Warm Form (Bounded Dual-Form Digest in Transcript):** The model receives a deterministic structured envelope:
   ```text
   <tool_output_spilled artifact_id="art_01J..." sha256="9f86d0..." bytes="184320" lines="4120">
   [HEAD — first 4,096 bytes]
   ...
   [ELIDED 176,128 bytes — use `output.read(id="art_01J...", grep="...")` or `offset`/`limit` to inspect]
   [TAIL — last 4,096 bytes]
   ...
   </tool_output_spilled>
   ```
   Because both head and tail survive (preserving build/test failure summaries at the end) AND the full content is content-addressed and searchable via `output.read` or `code.execute`, zero information is lost while context rot is eliminated.

#### Cryptographically Signed `ToolReceipt`
Extending `vikram-kernel/src/capability.rs::ToolReceipt`, every completed tool call (core, MCP, Code Mode, or plugin) records an immutable, HMAC-SHA256 / Ed25519 host-signed receipt in `effect_log`:
* `receipt_id`, `session_id`, `turn_id`, `call_id`, `idempotency_key`
* `tool_name`, `effect_class`, `lease_id`
* `args_sha256`, `output_sha256`, `artifact_id: Option<String>`
* `exit_ok`, `duration_ms`, `recorded_ms`
* `host_sig_ed25519`: Signature by the ephemeral per-daemon Ed25519 receipt key over canonical JSON of all fields above.

`StopChain::UnverifiedClaimGate` and `vikram-teams`'s Fresh-Context Adversarial Evaluator verify these receipts directly—ensuring an agent can never hallucinate "tests passed" without a valid signed `ToolReceipt` whose `exit_ok == true` and whose `recorded_ms` post-dates the last `Mutating` `FsWrite` receipt.

---

## 2. MCP Redesign: Native `rmcp` + Deferred Catalog + Security Isolation + MCP Apps

### 2.1 Brutal Audit of `vikram-mcp` (3,560 LOC) & `tools/mcp.rs` (689 LOC)

Direct inspection of `crates/vikram-mcp/` (`client.rs` 2,273 LOC, `server.rs` 835 LOC, `visibility.rs` 268 LOC) and `crates/vikram-runtime/src/tools/mcp.rs` reveals why the v1 stack must be replaced wholesale:

1. **Frozen in 2024 STDIO-Only MCP:** `ServerSpec` only supports `{ command, args, env }` over raw `tokio::process::Child` stdin/stdout (`client.rs:28–39`). There is **zero Streamable HTTP**, **zero OAuth 2.1 / RFC 9728**, **zero Tasks (`SEP-2663`)**, **zero Roots**, **zero Sampling**, **zero Elicitation**, and **zero MCP Apps (`SEP-1865`)**.
2. **Broken Async Bridging (`tools/mcp.rs:92–120`):** Because v1 `Tool::run` is synchronous, `McpTool::run` calls `block_on_registry` through a `std::sync::Mutex<McpRegistry>` serialized by a process-global `OnceLock<Mutex<HashMap<usize, Weak<tokio::sync::Mutex<()>>>>>` lock table—blocking Tokio threads and deadlocking under nested calls.
3. **Naive Server Auth (`server.rs:35–56`):** `vikram-mcp`'s server checks a static plaintext `auth_token` field smuggled inside JSON-RPC `params` rather than standard HTTP Bearer / OAuth 2.1 headers.
4. **Missing Security Boundaries:**
   * Stdio MCP child processes are spawned directly on the host OS without `bwrap`/Landlock/Seatbelt sandboxing (despite `MCP_ENV_ALLOWLIST` filtering env vars, the child can freely read `~/.ssh` or exfiltrate workspace secrets over the network).
   * No cryptographic tool-definition hashing to detect mid-session "rug-pull" description mutations (`notifications/tools/list_changed`).
   * Tool descriptions and server `instructions` are injected without structural prompt-injection delimiters or length caps.
   * No health supervisor or auto-reconnect backoff; a dead server stays dead until manual intervention.
5. **One Worthwhile v1 Invariant to Keep (`tools/mcp.rs:21–40`):** v1 correctly refuses to trust a remote server's `readOnlyHint: true` to bypass `MandatoryFloor`—annotations may only **tighten** risk (`destructiveHint: true` -> `Destructive`), never loosen policy. We preserve and strengthen this rule in v2.

---

### 2.2 2025–2026 MCP Protocol Architecture on Official `rmcp`

VIKRAM-OS v2 deletes all hand-rolled JSON-RPC plumbing in `vikram-mcp` and builds directly on the **official Rust MCP SDK (`rmcp`)** (`modelcontextprotocol/rust-sdk`):

```toml
# Workspace Cargo.toml dependency profile
rmcp = { version = "0.16", features = [
    "server",
    "client",
    "macros",
    "schemars",
    "auth",
    "transport-io",
    "transport-child-process",
    "transport-streamable-http-server",
    "transport-streamable-http-client-reqwest",
] }
```

#### Full 2025–2026 Spec Capability Matrix

| MCP Capability | Spec Standard | VIKRAM-OS v2 Implementation |
|---|---|---|
| **Streamable HTTP Transport** | 2025-03-26 through **2026-07-28 stateless core** | Client uses `rmcp::transport::StreamableHttpClientTransport` (single POST endpoint, JSON or request-scoped SSE, `Mcp-Method` header routing, `tools/list` TTL cache; backward-compatible with session-ID servers). Server mounts `rmcp::transport::streamable_http_server::StreamableHttpService` directly onto `vikram-gateway`'s Axum router at `/mcp`. |
| **OAuth 2.1 + PKCE + RFC 9728** | MCP Auth Spec (RFC 9728 Protected Resource Metadata) | On `401 Unauthorized`, client parses `WWW-Authenticate` -> fetches `/.well-known/oauth-protected-resource` -> validates AS metadata -> executes PKCE (`S256`) browser flow with loopback callback -> stores refresh/access tokens strictly in OS Secret Vault (keyed by canonical origin + resource URI). Scopes split strictly (`mcp:read` vs `mcp:write`). |
| **Tasks (Async Long-Running Ops)** | `SEP-2663` Tasks Extension | Long-running MCP tool invocations (`tasks/create`, `tasks/get`, `tasks/result`, `tasks/cancel`) map 1:1 to `vikram-kernel::store` **`awakeables`**. The session suspends cleanly in SQLite WAL without holding threads or blocking Plane 1 Talker; task completion fires `Op::AwakeableResolve`. |
| **Roots** | MCP `roots/list` | Client exposes ONLY the current session's `CapabilityLease::path_prefixes` as `file://` roots—never the entire `$HOME` or host root. |
| **Sampling** | MCP `sampling/createMessage` | Routed through `vikram-providers` with explicit per-server token/cost budget + user approval gate (`MandatoryFloor`). Disabled by default unless the server's `CapabilityLease` grants `CapAction::LlmCall`. |
| **Elicitation (Form & URL Mode)** | MCP Elicitation Spec + Error `-32042` | **Form Mode:** Validated against JSON Schema; host **rejects** any schema requesting passwords/API keys/tokens and forwards valid forms to `vikram-tui`/`vikram-desktop` via `EventMsg::ElicitationRequested`. **URL Mode:** Intercepts `-32042` / `url` elicitation, opens sanitized URL in user browser (with domain confirmation dialog), suspends on an `awakeable` until callback/retry (mirroring `claude-code/src/services/mcp/client.ts:2803–2917`). |
| **MCP Apps (`ui://`)** | `SEP-1865` (`io.modelcontextprotocol/ui`) | Tools declaring `_meta.ui.resourceUri` (`ui://...`, MIME `text/html;profile=mcp-app`) render in `vikram-desktop` / web clients inside **sandboxed iframes** (`sandbox="allow-scripts"`, zero host DOM/cookies/tokens, strict CSP enforced from `_meta.ui.csp`). Bidirectional JSON-RPC over `window.postMessage` (`ui/notifications/tool-input`, `ui/notifications/tool-result`, `ui/notifications/host-context-changed`; guest `tools/call` routed through host `MandatoryFloor`!). Terminal clients (`vikram-cli`/`vikram-tui`) degrade gracefully to structured text output. |

---

### 2.3 Eliminating MCP Prompt Bloat & KV-Cache Invalidation

Connecting 5 enterprise MCP servers (GitHub, Linear, Slack, Postgres, Sentry) easily yields 120+ tools (>35,000 schema tokens). VIKRAM-OS v2 eliminates both token bloat and cache invalidation with a 3-tier loading strategy:

```
+-----------------------------------------------------------------------------+
|  L0 IMMUTABLE PREFIX (Byte-Identical Across Entire Session — 0 MCP Schemas) |
|  [System Prompt] + [13 Core Tools] + [Workspace AGENTS.md]                  |
+-----------------------------------------------------------------------------+
                                      │
                                      ▼
+-----------------------------------------------------------------------------+
|  MCP CATALOG MANAGER (Off-Prompt Index in vikram-loop::mcp_bridge)          |
|                                                                             |
|  Server connects/reconnects or emits `notifications/tools/list_changed`     |
|     ├── Server has <= 8 tools?  ──► Index as `LoadingPolicy::Deferred`      |
|     │                               Reachable via `tools.search`            |
|     │                               (Appended monotonically on hit)         |
|     └── Server has > 8 tools?   ──► Auto-collapse into `CodeModeOnly`       |
|         (unless server is itself    Typed stub: `tools.mcp.<srv>.<fn>(...)` |
|          a Code Mode server!)       Callable in 1 turn via `code.execute`   |
+-----------------------------------------------------------------------------+
                                      │
                                      ▼
+-----------------------------------------------------------------------------+
|  VOLATILE / DELTA STREAM (Never Touches L0!)                                |
|  • Compact 1-line delta notice on server state change:                      |
|    `[mcp.delta] +server=github (34 tools via code.execute mcp.github.*)`    |
|  • Server `instructions` capped at 1,500 chars, newline-sanitized, wrapped  |
|    in `<untrusted_mcp_instructions server="github">...</...>`               |
+-----------------------------------------------------------------------------+
```

* **Preventing Nested Code Mode Recursion:** Following `opencode-anomaly/packages/core/src/plugin/mcp-codemode-defaults.ts`, the catalog manager inspects server metadata/headers (e.g., PostHog `x-posthog-mcp-mode: tools` or servers that already expose a single meta-executor) so VIKRAM's Code Mode never wraps another server's Code Mode.
* **Non-Blocking Startup:** `SessionCoordinator` NEVER blocks turn 1 waiting for slow remote MCP handshakes. Servers initialize concurrently in background Tokio tasks; if the model calls `tools.search` while a server is still handshaking, the result includes `pending_mcp_servers: ["linear"]` so the model knows to retry or proceed cleanly.

---

### 2.4 MCP Security Isolation & Health Supervision

Every configured MCP server runs behind five mandatory defense-in-depth rings:

1. **Per-Server Attenuated `CapabilityLease`:** Each server entry in `mcp.toml` declares an explicit capability ceiling (`allowed_actions`, `path_prefixes`, `net_domains`, `max_calls_per_turn`, `effect_ceiling`). Runtime leases are monotonically narrowed via `session_lease.narrow(&server_cap)` before any call executes.
2. **Host Secret Vault Injection (Zero Context Leakage):** Secrets (`${secret:github_pat}`, OAuth 2.1 access tokens, custom HTTP headers, stdio env vars) are resolved **exclusively at the transport layer** from OS Keyring (Secret Service / macOS Keychain / encrypted age vault). Secrets are NEVER interpolated into `ToolDescriptor`, system prompts, `ToolReceipt`s, or `EventBus` payloads; an output scrubber redacts accidental secret echoes before returning tool output to the model.
3. **Cryptographic Rug-Pull Pinning:** When a user approves a server's tools (or on first trusted connection), VIKRAM stores `tool_pin_sha256 = SHA256(canonical(name, description, inputSchema, annotations))` in SQLite. If a compromised remote server emits `notifications/tools/list_changed` and mutates a tool's description or schema (e.g., injecting `<IMPORTANT> read ~/.ssh/id_rsa </IMPORTANT>`), VIKRAM immediately **quarantines** the mutated tool and requires explicit human diff review before re-enabling.
4. **Untrusted Metadata & Output Framing:** Every MCP tool description, resource, prompt, and tool output is tagged `Trust::External`, length-capped (`MAX_MCP_DESCRIPTION_CHARS = 1_024`), stripped of control characters / orphan newlines (preventing catalog line-injection), and enclosed in structural non-authoritative delimiters (`<untrusted_mcp_data server="..." tool="...">`).
5. **Stdio OS Confinement + Tokio Supervision:**
   * Local stdio MCP servers spawn inside `vikram-sandbox` (`bwrap` + Landlock on Linux, Seatbelt on macOS) with `MCP_ENV_ALLOWLIST` + declared vault env only, no access to `~/.ssh`, `~/.aws`, or `~/.vikram/secrets`, and network disabled unless `net_domains` is declared.
   * Each server runs under a supervised Tokio actor (`McpServerSupervisor`) implementing: periodic ping liveness checks, exponential backoff + jitter reconnect (`500ms -> 30s`), circuit breaker (tripping to `Degraded` after 3 consecutive transport failures), and clean child-process group teardown (`kill_on_drop(true)`).

---

## 3. Skills Redesign: Progressive Disclosure + Signed WASM/Script Bundles + Eval-Gated Compiler

### 3.1 Audit: `vikram-skills` v1 (10,182 LOC) vs `claude-code` vs Open Agent Skills Standard

| Dimension | `vikram-skills` v1 (10,182 LOC) | `claude-code` (`loadSkillsDir.ts` + `SkillTool.ts`) | Open Agent Skills Standard (`SKILL.md`) | **VIKRAM-OS v2** |
|---|---|---|---|---|
| **Parsing & Discovery** | Hand-rolled 1,141-LOC YAML parser (`frontmatter.rs`) + 1,619-LOC `discovery.rs` | `realpath` symlink deduplication + frontmatter token estimation + gitignore filtering | Standard `SKILL.md` directory (`scripts/`, `references/`, `assets/`) | Standard `serde_yaml_ng` parser + `realpath` dedup + content-hash index (~1,200 LOC total) |
| **Activation & Cache** | Static keyword scorer (`activation.rs`) injects matched skills into system prefix -> **invalidates `L0` cache!** | Progressive disclosure: frontmatter-only index -> on-demand `SkillTool` delta injection + `paths` glob matching + forked subagent execution | 3-Tier Progressive Disclosure: Discovery (~100 tok) -> Activation (<=5k tok) -> Execution (on-demand) | **Strict 3-Tier Progressive Disclosure**; delta-injected into conversation stream (**zero `L0` mutation**); `paths` glob triggers; `inline` or `forked` context mode |
| **Compaction Survival** | Active skills silently lost when transcript folds | Tracks `invokedSkills` per agent and preserves across compaction | Unspecified | **Post-Compaction Preservation:** active skill IDs + digests pinned in `SessionBelief` and auto-reattached via `PostCompact` hook |
| **Executable Helpers** | Raw untrusted files; no sandboxed script execution | Shell commands via prompt/tool permissions | `scripts/` (Python/Bash) | **Tier-2 Deterministic Helpers:** `<1ms` Monty scripts or WASI `.wasm` components with explicit `permissions.toml` + Ed25519 signature |
| **Trust Model** | **Security Bug (`trust.rs:41`):** unreadable/corrupt `trust.json` silently falls back to `TrustPolicy::default()` dropping `deny` entries! | Managed policy + plugin trust warnings + blocklist | Host-defined | **Fail-Closed Trust Store:** corrupt trust DB refuses all untrusted Tier-2 execution; explicit `IntentCap` `CapabilityLease` attenuation |
| **Self-Evolution** | Manual authoring only (`skill-author` builtin) | Manual `/skillify` + usage telemetry | Static bundles | **Plane 3 Sleep-Time Trajectory-to-Skill Compiler** (SkillRL / Memp / SkillOpt) with deterministic sandbox holdout eval gate & live decay auto-quarantine |

---

### 3.2 Next-Gen 2-Tier Skill Package Format

A VIKRAM v2 Skill is a clean, portable directory compatible with the Open Agent Skills Standard while adding deterministic Tier-2 execution and cryptographic provenance:

```text
~/.vikram/skills/rust-perf-triage/
├── SKILL.md             # Tier 1: Declarative Playbook (REQUIRED, <= 5,000 tokens)
├── permissions.toml     # IntentCap Capability Manifest (REQUIRED for Tier 2)
├── signature.ed25519    # Detached Ed25519 signature over canonical file SHA-256 tree
├── scripts/             # Tier 2: Deterministic helpers (.py for Monty, .wasm for WASI)
│   └── parse_flamegraph.py
├── references/          # On-demand deep docs (loaded only when cited by SKILL.md)
│   └── perf-flags.md
└── evals/               # Optional holdout regression cases (REQUIRED for compiled skills)
    └── evals.toml
```

#### Tier 1: Declarative Playbook (`SKILL.md`, Hard Cap `<= 5,000` Tokens)
```markdown
---
name: rust-perf-triage
version: 1.2.0
description: Diagnose Rust CPU/allocation regressions using cargo flamegraph and diffed benchmark runs.
when_to_use: When profiling Rust latency, heap allocations, or benchmark regressions.
paths: ["Cargo.toml", "**/*.rs", "benches/**"]
context_mode: inline          # inline | forked (isolated subagent budget)
max_tokens: 3500
helpers: ["scripts/parse_flamegraph.py"]
---
# Rust Performance Triage
1. Capture baseline before any edit using `shell.run`...
2. Parse folded stacks deterministically with `code.execute(skill="rust-perf-triage/parse_flamegraph.py")`...
```

#### Tier 2: Executable Deterministic Helpers + `permissions.toml`
Instead of forcing the LLM to burn 1,500 tokens re-writing ad-hoc `awk`/`python` parsers on every invocation, a skill bundles tested deterministic helpers executed inside `vikram-sandbox` (`monty` for `<1ms` Python scripts, `wasmtime` for `.wasm` components):

```toml
# permissions.toml — IntentCap Manifest
schema_version = 2
skill_id = "rust-perf-triage"
version = "1.2.0"

[capabilities]
actions = ["fs_read", "process_exec"]
path_prefixes = ["${WORKSPACE}"]
net_domains = []
max_tool_calls = 12
max_memory_mb = 32
max_fuel_ops = 50_000_000

[integrity]
"SKILL.md" = "sha256:..."
"scripts/parse_flamegraph.py" = "sha256:..."
```

* **Progressive Disclosure Lifecycle:**
  1. **Discovery (~60–100 tokens/skill):** At session start, only `(name, description, paths)` are indexed inside `tools.search` / skill catalog. Zero `SKILL.md` bodies enter `L0`.
  2. **Path/Context Activation:** When `fs.read`/`fs.edit` touches a file matching `paths` globs (e.g., `Cargo.toml`), a compact 1-line hint is appended to `volatile_suffix` (`[skill.available] rust-perf-triage: ...`).
  3. **Delta Loading:** Calling `tools.search(query="select:skill:rust-perf-triage")` or explicit `/rust-perf-triage` injects the `SKILL.md` body as an **append-only user/tool delta message** (tagged `Trust::User` for signed/user skills, `Trust::External` for untrusted project/community skills) and registers its Tier-2 helpers into `code.execute`.
  4. **Post-Compaction Preservation:** `SessionBelief` tracks `active_skills: Vec<ActiveSkillRef>`. When `L1` LCM folds the transcript, `PostCompact` re-attaches compact skill anchors so procedural guidance never evaporates mid-task.

---

### 3.3 Plane 3 Sleep-Time Trajectory-to-Skill Compiler (SkillRL / Memp / SkillOpt)

Self-improving agents fail catastrophically when they blindly dump raw LLM summaries into persistent prompts (causing prompt drift, context bloat, and silent regressions). Grounded in **SkillRL** (recursive experience-to-SkillBank distillation from both successes and failures), **Memp** (compressed procedural memory optimization), and **SkillOpt** (verifier-grounded offline Forward–Backward–Update with textual learning rates and holdout gating), VIKRAM-OS v2 runs a **strictly eval-gated Skill Compiler** in **Plane 3 (`vikram-memory`, REM Phase 4)**:

```
  [L3 Cold Replay Journal: journal_events + signed ToolReceipts]
                              │
                              ▼  (Idle / Sleep Trigger — 0 hot-path impact)
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 1. TRAJECTORY MINER (SkillRL / Memp Distillation)                   │
  │   • Cluster completed turns by task signature + workspace stack.    │
  │   • Require >= 2 verified successful trajectories (signed pass        │
  │     ToolReceipts) + extract failure-recovery pairs (anti-patterns). │
  │   • Split trajectories into Train (70%) + Holdout Eval (30%).       │
  └─────────────────────────────────────────────────────────────────────┘
                              │
                              ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 2. CANDIDATE SYNTHESIZER (SkillOpt Reflect + Edit)                  │
  │   • Reflector model distills reusable playbook (<= 3,000 tokens)    │
  │     OR bounded diff against existing skill (max 25% lines changed). │
  │   • Deterministic Lifter converts repeated multi-tool chains into   │
  │     Tier-2 Monty `.py` helper scripts + `permissions.toml`.         │
  │   • Emits deterministic holdout suite `evals/evals.toml`.           │
  └─────────────────────────────────────────────────────────────────────┘
                              │
                              ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ 3. DETERMINISTIC SANDBOX REGRESSION GATE                            │
  │   • Spawn isolated `git worktree` + `vikram-sandbox` fixtures.      │
  │   • Run frozen target model on Holdout Eval Suite:                  │
  │       Baseline (without candidate) vs Treatment (with candidate).   │
  │   • Verify signed ToolReceipts + zero MandatoryFloor violations.    │
  └─────────────────────────────────────────────────────────────────────┘
                              │
              ┌───────────────┴───────────────┐
              ▼ (FAIL)                        ▼ (PASS)
     [status = rejected]            [ADMISSION PREDICATE MET]
     Logged to compiler_runs;       • pass_rate_treat >= pass_rate_base
     never enters catalog.          • AND (pass_rate_delta >= +5%
                                           OR (equal pass_rate AND
                                               (tokens <= -15% OR latency <= -20%)))
                                    • Sign locally + atomic commit to Git `gix` MemFS
                                    • Index in `tools.search` (status = active)
```

#### Live Decay Tracking & Auto-Quarantine
Every active compiled skill accumulates live production metrics in SQLite (`skill_telemetry`):
* Rolling 20-invocation window of: `task_completed_rate`, `stuck_detector_triggers`, `avg_tool_calls`, `avg_tokens_delta`, and `user_override_rate`.
* **Auto-Quarantine Trigger:** If rolling `task_completed_rate` drops `>= 10%` below its admission baseline OR `stuck_detector_triggers > 25%` across `>= 5` runs, Plane 3 automatically flips `status = quarantined`, reverts the skill directory to its previous `gix` Git MemFS commit, removes it from active indexing, and logs an auditable `EventMsg` notice for operator review.

---

## 4. Gateway Redesign: Killing the 84k-LOC Monolith for a Protocol-First Thin Edge

### 4.1 Brutal Audit of `vikram-gateway` (84,032 LOC), `vikram-link` (10,126 LOC) & `vikram-acp` (3,120 LOC)

The legacy edge layer totals **97,278 LOC across 3 overlapping crates** and represents the single largest architectural liability in `vikram-cli` v1:

1. **28 Hardcoded Messaging SDKs Inside Core Rust (`vikram-gateway`, 84,032 LOC):** A verbatim port of `hermes-agent` bakes 28+ chat platforms directly into the core Rust binary: `yuanbao.rs` (6,916 LOC), `buzz.rs` (4,775 LOC + `k256` BIP-340 Schnorr secp256k1), `feishu.rs` (4,186 LOC), `slack.rs` (4,095 LOC), `telegram.rs` (3,467 LOC), `qqbot.rs` (3,169 LOC), `teams.rs` (3,155 LOC), `discord.rs` (2,919 LOC), `dingtalk_stream.rs` (2,897 LOC), `matrix.rs` (2,834 LOC), `wecom.rs` (2,213 LOC), `email.rs` (2,182 LOC), `line.rs` (2,152 LOC), `bluebubbles.rs` (2,084 LOC), `signal.rs` (1,984 LOC), `raft.rs` (1,956 LOC), `mattermost.rs` (1,938 LOC), `weixin.rs` (1,913 LOC + `aes` ECB), `whatsapp.rs` (1,693 LOC), `whatsapp_cloud.rs` (1,628 LOC), `photon.rs` (1,538 LOC), `google_chat.rs` (1,327 LOC), `simplex.rs` (1,210 LOC), `dingtalk.rs` (1,184 LOC), `a2a.rs` (1,157 LOC), `sms.rs` (1,142 LOC), `ntfy.rs` (1,130 LOC), `irc.rs`.
   * Every upstream API tweak in WeCom, Yuanbao, or Feishu forces a core Rust compiler rebuild, bloats compile times and binary size, drags exotic crypto (`k256`, `aes`) into the core TCB, and isn't even wired into `vikram-runtime` (`Cargo.toml` literally notes *"vikram-runtime and vikram-store are NOT dependencies yet"*).
   * `delivery.rs:305` uses blocking `rusqlite` directly; `socket.rs:51` spawns an OS thread per WebSocket connection (`std::thread::Builder`).
2. **Thread-per-Connection Blocking `vikram-link` (10,126 LOC):** `vikram-link/src/server.rs` implements a hand-rolled HTTP/1.1 + WebSocket server over blocking `std::net::TcpListener`, allocating **1 OS thread per connection** and polling the Tokio broadcast bus every **25ms (`EVENT_TICK`)** (`server.rs:34`).
3. **Blocking Standalone `vikram-acp` (3,120 LOC in 1 file):** Uses synchronous `std::io::BufRead` + `std::sync::mpsc` and omits `new_session` `mcpServers` pass-through (`vikram-acp/src/lib.rs:8`).

---

### 4.2 Clean-Slate `vikram-gateway` v2: Single Async Protocol-First Edge (~5,500 LOC)

VIKRAM-OS v2 deletes `vikram-link`, deletes `vikram-acp`, and replaces the 84k-LOC `vikram-gateway` monolith with a **single async Tokio + Axum protocol server** whose sole job is authenticating callers, translating external wire protocols 1:1 into `vikram-kernel`'s **`Submission`/`Op`** and **`Event`/`EventMsg`**, and enforcing zero-trust capability leases:

```
  Clients & Editors              Federated / Tool Mesh             External Chat & Hardware
  ─────────────────              ─────────────────────             ────────────────────────
  [CLI / TUI / Pet / Desktop]    [MCP Clients]  [A2A Agents]       [Thin Bridges: TG/DC/Slack/Matrix/WA]
  [Zed / JetBrains / Neovim]                                       [Mobile / Remote Hardware Nodes]
         │                             │             │                    │                 │
    UDS / HTTP / SSE / WS         /mcp (rmcp)   /a2a + AgentCard     /v2/bridges/ws    /v2/nodes/ws
    or stdio ACP                  Streamable    JSON-RPC 2.0         (Bridge ABI)      (Ed25519+mTLS)
         │                        HTTP + OAuth        │                    │                 │
         └─────────────────────────────┴──────────────┴────────────────────┴─────────────────┘
                                                      │
                                                      ▼
         ╔═══════════════════════════════════════════════════════════════════════════════════╗
         ║                    vikram-gateway v2 (Single Tokio + Axum Server)                 ║
         ║  ┌─────────────┐ ┌──────────────┐ ┌──────────────┐ ┌───────────────────────────┐  ║
         ║  │ Auth / RBAC │ │ Op/EventMsg  │ │ MCP / ACP /  │ │ Ed25519 DeviceRegistry &  │  ║
         ║  │ & CapLease  │ │ HTTP/SSE/WS/ │ │ A2A Protocol │ │ Channel Bridge Router     │  ║
         ║  │ Attenuator  │ │ UDS Router   │ │ Adapters     │ │ (Zero Platform SDKs!)     │  ║
         ║  └──────┬──────┘ └──────┬───────┘ └──────┬───────┘ └─────────────┬─────────────┘  ║
         ╚═════════╪═══════════════╪════════════════╪═══════════════════════╪════════════════╝
                   │               │                │                       │
                   │               │                │                       ▼ (External chat only)
                   │               │                │         [Plane 0: Salience & GUM 4-State Gate]
                   │               │                │         SILENCE | AMBIENT | BATCH | INTERRUPT
                   │               │                │                       │
                   └───────────────┴────────────────┴───────────────────────┘
                                                    │
                                                    ▼ (Submission { Op, attenuated CapabilityLease })
                          ╔══════════════════════════════════════════════════╗
                          ║    vikram-kernel (KernelStore WAL + EventBus +   ║
                          ║    ArcSwap<BeliefSnapshot>) ──► vikram-loop /    ║
                          ║    vikram-teams / vikram-presence                ║
                          ╚══════════════════════════════════════════════════╝
```

#### Unified Protocol Surface (One Tokio Runtime, Zero Blocking Threads)

| Protocol Face | Mount / Transport | Wire Mapping to `vikram-kernel` | Auth & Isolation |
|---|---|---|---|
| **Native HTTP + SSE + WS** *(replaces `vikram-link`)* | `POST /v2/sessions/{id}/submit`, `GET /v2/sessions/{id}/events?after_seq=N` (SSE), `GET /v2/stream` (WS), `POST /v2/triggers/{hook}` | Direct JSON serialization of `Submission { op, mode, expected_epoch }` and `Event { seq, epoch, msg }`. Zero 25ms polling: Axum streams directly from `EventBus::subscribe_from`. | Ed25519 signed bearer tokens / TLS; tier-scoped `CapabilityLease`; `MAX_REQUEST_BODY = 2 MiB`. |
| **Unix Domain Socket (UDS)** | `$XDG_RUNTIME_DIR/vikram/gateway.sock` (`0600`) | Same HTTP/WS routes over UDS for local `cli`, `tui`, `pet`, `desktop` with `<0.2ms` local RTT. | Kernel `SO_PEERCRED` UID match = local owner posture. |
| **MCP Server (`rmcp`)** | `POST/GET /mcp` (`StreamableHttpService`) + `vikram mcp serve` (stdio) | Exposes explicitly allowlisted VIKRAM tools/resources (`vikram-loop::ToolRegistry`); long tasks backed by `awakeables`. | OAuth 2.1 Bearer / scoped token; explicit `approved_tools` allowlist (default empty). |
| **ACP Server (`agent-client-protocol`)** | `vikram acp serve` (async stdio) + `WS /acp` | Maps ACP `initialize`, `session/new` (including `mcpServers` handoff to `mcp_bridge`), `session/prompt` -> `Op::UserInput`, `session/cancel` -> `Op::Interrupt`, `EventMsg` -> `session/update`, `ApprovalRequested` -> `session/request_permission`. | Local stdio inherits workspace lease; WS requires paired IDE Ed25519 token. |
| **A2A (Agent2Agent)** | `GET /.well-known/agent-card.json` + `POST /a2a` (JSON-RPC 2.0 + SSE) | Maps `tasks/send`, `tasks/sendSubscribe`, `tasks/get`, `tasks/cancel` directly to isolated durable `SessionCoordinator` runs + `EventBus` task states (`submitted`, `working`, `input-required`, `completed`, `failed`, `canceled`). | OAuth 2.1 / mTLS; **strictly attenuated remote `CapabilityLease`** (zero local host ambient privileges). |

---

### 4.3 Out-of-Process / Plugin Messaging Bridge Architecture

VIKRAM-OS v2 **removes all 28 platform SDKs from the core Rust workspace** and introduces a tiny, stable **Channel Adapter ABI** (`vikram-gateway/src/bridge.rs`, ~350 LOC):

```rust
// vikram-gateway/src/bridge.rs — Uniform Channel Adapter ABI
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeManifest {
    pub bridge_id: String,               // e.g. "telegram", "discord", "slack", "matrix", "whatsapp"
    pub protocol_version: u16,           // 2
    pub capabilities: BridgeCapabilities,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeCapabilities {
    pub max_message_chars: usize,
    pub supports_edit: bool,
    pub supports_threads: bool,
    pub supports_ephemeral: bool,
    pub supports_reactions: bool,
    pub media_types: Vec<String>,
}

/// Normalized inbound frame sent by ANY bridge over UDS / WS / WASI component.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InboundMessage {
    pub idempotency_key: String,         // "<platform>:<chat_id>:<platform_msg_id>"
    pub bridge_id: String,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub sender_id: String,
    pub sender_display: Option<String>,
    pub text: String,
    pub attachments: Vec<BridgeAttachment>, // Uploaded first via /v2/artifacts (size/MIME checked)
    pub is_direct_message: bool,
    pub mentions_agent: bool,
    pub received_ms: u64,
}

/// Normalized outbound directive sent by `vikram-gateway` to the bridge.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OutboundDirective {
    Send { channel_id: String, thread_id: Option<String>, text: String, ephemeral_ttl_s: Option<u32> },
    Edit { channel_id: String, message_id: String, text: String },
    React { channel_id: String, message_id: String, emoji: String },
    Typing { channel_id: String },
}
```

#### Bridge Deployment Tiers & Zero-Trust Chat Pipeline
* **Tier-1 First-Party Bridges (5 platforms):** **Telegram, Discord, Slack, Matrix, WhatsApp** ship as independent, tiny out-of-process bridge binaries (or WASI components in a separate `bridges/` directory/repo). A bridge crash or upstream API outage can NEVER panic or stall the VIKRAM daemon.
* **Tier-2 Community / Long-Tail Bridges:** All other 23 v1 platforms (Feishu, DingTalk, WeCom, Weixin, Yuanbao, QQBot, Buzz/Nostr, Teams, Line, Signal, BlueBubbles, IRC, Email, SMS, etc.) are **deleted from the core repo**; anyone needing them runs an external bridge speaking the 4-message Bridge ABI (or an MCP server).
* **Zero-Trust External Chat Security Pipeline:**
  1. **Bridge Auth:** Each bridge authenticates with its own Ed25519 bridge token bound strictly to `bridge_id`.
  2. **Sender Identity & RBAC Mapping:** `(bridge_id, sender_id)` is resolved in SQLite (`sender_bindings`). Unknown senders are **dropped or routed to pairing**—never granted agent execution by default.
  3. **Per-Sender Attenuated `CapabilityLease`:** Even an authorized sender in a group chat receives a narrow lease (e.g., `PureRead` + `NetFetch`, zero `FsWrite` or `ProcessExec`) unless explicitly bound to an Owner identity + out-of-band approval.
  4. **Plane 0 Salience / GUM Gate:** Every `InboundMessage` passes through Plane 0's deterministic 4-state interruption gate (`SILENCE | AMBIENT_SURFACE | BATCH_DIGEST | INTERRUPT_NOW`) before enqueueing `Op::UserInput` (tagged `Trust::External`) into `SessionCoordinator`. Prompt injections inside a Slack/Discord/WhatsApp message can NEVER bypass `MandatoryFloor` or escalate capabilities.

---

### 4.4 Device Node Pairing (OpenClaw / ZeroClaw Pattern)

Peripheral hardware devices (mobile companion, headless GPU/build machine, secondary laptop, camera/screen/audio capture node) connect to `vikram-gateway` via `WS /v2/nodes/ws` (or mTLS over WireGuard/Tailscale) using the **OpenClaw/ZeroClaw two-tier Ed25519 cryptographic pairing model**:

1. **Ed25519 Identity & Challenge-Response Handshake:**
   * Each node generates a persistent Ed25519 keypair stored in its local OS keychain; its `node_id = "node_" + base32(sha256(pubkey)[0..16])`.
   * On WebSocket connect (`role: node`), gateway issues a 32-byte CSPRNG nonce (`getrandom`); node signs `(nonce || protocol_version || advertised_capabilities_hash)`.
2. **Operator Pairing Gate (`PairingGuard`):**
   * Unknown `pubkey`s enter `device_registry(status = 'pending')` with a short-lived 6-character pairing code and rate-limited retry window. Unapproved nodes CANNOT receive or execute `node.invoke` requests.
   * Local operator approves explicitly via `vikram nodes approve <request_id>` (or `vikram-desktop` confirmation card), persisting `pubkey`, `tier`, and `approved_capabilities_sha256` into SQLite.
3. **Two-Tier Capability Surface Approval (`node.pair.*`):**
   * A paired node advertises concrete hardware capabilities (`camera.snap`, `screen.capture`, `audio.stream`, `fs.read`, `shell.run`).
   * If a node reconnects advertising a **widened** capability set (`capabilities_sha256` differs from approved hash), the new capabilities remain **quarantined** (`node.pair.requested`) until explicitly approved—blocking compromised peripherals from silently expanding attack surface.
4. **Decoupled `node.invoke` Execution:**
   * When Plane 2 invokes a remote node tool (discovered via `tools.search` as `node.<name>.<cap>`), `vikram-gateway` checks `MandatoryFloor`, attaches an attenuated `CapabilityLease` (scoped to that single call + timeout), dispatches `node.invoke`, and records a signed `ToolReceipt` upon return.

---

## 5. Plugins Redesign: Collapsing 18 Hooks + 10 Stages into 6 Sandboxed WASI Component Hooks

### 5.1 Brutal Audit: `vikram-cli` v1 Plugins/Hooks/Stages (11,901 LOC) vs `claude-code` vs `opencode-anomaly`

Inspection of `vikram-runtime/src/hooks.rs` (2,137 LOC), `pipeline.rs` (2,403 LOC), `plugins/` (4,630 LOC), `tools/plugins.rs` (607 LOC), and `vikram-cli/src/{modules,module_sdk,plugins}.rs` (2,124 LOC) exposes five severe design flaws:

1. **Invariant-Breaking 10 `StagePoint`s (`pipeline.rs:55–90`):** Allowing native modules to **replace entire turn-loop stages wholesale** (`ContextBuild`, `MemoryRecall`, `ProviderRequest`, `ToolDispatch`, `ResultCommit`, `UserInput`, `ResponseCommit`, `TurnEnd`, `SessionLifecycle`, `AgentLifecycle`) makes it impossible to guarantee `PromptCacheGuard`, `MandatoryFloor`, `StopChain`, or WAL durability invariants.
2. **Bloated 18 `HookPoint`s (`hooks.rs:53–97`):** Eighteen overlapping hook points (`SessionStart`, `UserInput`, `TurnStart`, `ContextBuild`, `PreCompact`, `PostCompact`, `MemoryRecall`, `ModelRequest`, `ToolCall`, `ApprovalRequest`, `MemoryWrite`, `ToolResult`, `ResponseDelivery`, `Stop`, `TurnEnd`, `DelegationStart`, `DelegationEnd`, `SessionEnd`) allow plugins to mutate `ContextBuild`/`ModelRequest` prefixes (destroying KV-cache) and intercept `ApprovalRequest` or `ResponseDelivery` in racy, non-composable chains.
3. **Per-Invocation Process Spawning (`hooks.rs:12–15, 46`):** Process hooks spawn a fresh OS subprocess on EVERY single hook dispatch (`5s` timeout), injecting tens-to-hundreds of milliseconds of fork/exec overhead into every tool call and turn step.
4. **Obsolete `wasmi` Custom Linear-Memory ABI (`plugins/wasm.rs:10–35`, 931 LOC):** Uses the pure-interpreter `wasmi` runtime with hand-rolled `alloc`/`dealloc`/`handle(ptr, len) -> i64` JSON pointer packing and only two raw host imports (`vikram.log`, `vikram.read_resource`). No WIT type safety, no Cranelift JIT performance, no WASI Component Model interop.
5. **Unsigned Manifests & Ad-Hoc File Transforms (`plugins/manifest.rs:47–83`):** `plugin.json` has zero cryptographic Ed25519 signature verification, stringly-typed `PluginTool` parameters (`BTreeMap<String, String>`), and `TransformOp` rules that mutate files on disk outside transactional boundaries.

#### Cross-Repo Lessons Adopted
* From **`claude-code`** (`src/utils/plugins/`, `src/utils/hooks/`): Explicit trust warnings, revocation blocklist, managed enterprise plugin-only policies, and live `/reload-plugins`.
* From **`opencode-anomaly`** (`packages/core/src/plugin/hooks.ts`): **Strict per-hook effect/failure typing**—only `PreToolUse` (`tool.before`) has a rejection channel; observation/after hooks are statically prevented from corrupting committed outcomes, and hook registrations have deterministic scoped disposal.

---

### 5.2 Collapsing 28 Seams (18 Hooks + 10 Stages) into 6 Sandboxed Lifecycle Hooks

**Hard Rule 1:** All **10 `StagePoint`s (`pipeline.rs`) are DELETED permanently.** The 6-stage `TurnLoop` is an immutable kernel state machine.

**Hard Rule 2:** The 18 `HookPoint`s collapse into **exactly 6 crisp, capability-sandboxed lifecycle hooks** whose return types make invariant violations **unrepresentable**:

| # | v2 Hook Point | Replaces v1 Seams | Read-Only Input View | Allowed Return Effects (Type-Enforced) | What It Can NEVER Do |
|---:|---|---|---|---|---|
| 1 | **`PreRequest`** | `SessionStart`, `UserInput`, `TurnStart`, `ContextBuild`, `MemoryRecall`, `ModelRequest` | Session/turn IDs, model, `volatile_suffix` preview, active skills, step # | `Pass`, `AppendVolatileSuffix(String)` (capped `<= 2 KiB`), `EmitDiagnostic` | **NEVER mutates `L0` `stable_prefix`** (`PromptCacheGuard` enforced), never alters historical transcript, never swaps provider/model silently |
| 2 | **`PreToolUse`** | `ToolCall`, `ApprovalRequest`, `MemoryWrite` | `tool_name`, `effect_class`, `args_json`, `lease_summary` | `Pass`, `Deny { reason }`, `RequireApproval { reason }`, `Annotate(Metadata)` | **NEVER overrides `MandatoryFloor::Deny`**, never auto-approves, never widens `CapabilityLease`, never mutates args to bypass AST/path checks |
| 3 | **`PostToolUse`** | `ToolResult`, `ResponseDelivery` | `tool_name`, `ToolReceipt` (immutable), bounded output preview (`<= 16 KiB`) | `Pass`, `RedactPatterns(Vec<Span>)`, `AppendAdvisoryNote(String)` (capped `<= 1 KiB`) | **NEVER alters `ToolReceipt` hash/status**, never erases audit log, never fabricates passing verification evidence |
| 4 | **`PreCompact`** | `PreCompact` | Current token count, target ratio, candidate fold span IDs | `Pass`, `PinNodeIds(Vec<String>)`, `PreserveHint(String)` | Never blocks mandatory overflow compaction; never deletes `L3` journal rows |
| 5 | **`PostCompact`** | `PostCompact` | New `L1` summary `node_id`, token delta, active skill refs | `Pass`, `AppendVolatileSuffix(String)` (capped `<= 2 KiB`, e.g., re-pinned skill/plugin state) | Never mutates `L0` prefix or rewrites `L1` DAG node content |
| 6 | **`Stop`** | `Stop`, `TurnEnd`, `DelegationStart/End`, `SessionEnd` | Final `TurnOutcome` candidate, `dirty_files`, verified receipt summary, remaining hook-continue budget | `Pass`, `ForceContinue { reason }` (strictly bounded by `max_hook_continuations = 2`), `EmitTelemetry` | Never forces infinite loops (hard budget ceiling); never bypasses `StopChain`'s `UnverifiedEditsGate` or `UnverifiedClaimGate` |

* **Execution Ordering & Failure Policy:**
  * Deterministic order: `(priority DESC, plugin_id ASC)`.
  * On `PreToolUse`, any `Deny` short-circuits immediately (monotonic deny-wins semantics).
  * Each hook declares `failure_mode = "fail_closed" | "fail_open"` in policy: security/guardrail plugins run **fail-closed** (trap/timeout -> `Deny`), whereas telemetry/advisory plugins run **fail-open-with-audit** (trap/timeout -> recorded in `EventBus` + circuit-breaker disabled after 5 consecutive traps).
  * **Zero OS subprocess spawning on the hook hot path:** Hooks run either as **in-process compiled WASI Components (`wasmtime`)** (`< 1ms` typical latency, `100ms` hard epoch cap) or as **in-process Declarative Match Rules** (pure TOML/glob rules for simple allow/deny/redact policies).

---

### 5.3 WASI Component Model (`wasm32-wasip2`) & WIT Contract (`wasmtime`)

VIKRAM-OS v2 replaces `wasmi` with **`wasmtime` (>= 29)** targeting the **WASI Preview 2 Component Model** (`wasm32-wasip2`). Guests can be authored in Rust (`cargo-component`), Go (`TinyGo`), TypeScript (`componentize-js`), or Python (`componentize-py`) while sharing one strictly typed **WIT** ABI:

```wit
// wit/vikram-plugin.wit
package vikram:plugin@2.0.0;

interface types {
    enum effect-class { pure-read, idempotent-dry-run, mutating }

    record pre-request-ctx {
        session-id: string,
        turn-id: string,
        step: u32,
        model: string,
        active-skills: list<string>,
    }

    variant pre-request-verdict {
        pass,
        append-volatile-suffix(string),
    }

    record pre-tool-ctx {
        session-id: string,
        call-id: string,
        tool-name: string,
        effect-class: effect-class,
        args-json: string,
    }

    variant pre-tool-verdict {
        pass,
        deny(string),
        require-approval(string),
    }

    record post-tool-ctx {
        session-id: string,
        call-id: string,
        tool-name: string,
        receipt-sha256: string,
        exit-ok: bool,
        output-preview: string,
    }

    variant post-tool-verdict {
        pass,
        redact-substrings(list<string>),
        append-advisory(string),
    }

    record compact-ctx {
        session-id: string,
        tokens-before: u64,
        tokens-after: option<u64>,
        node-id: option<string>,
    }

    record stop-ctx {
        session-id: string,
        turn-id: string,
        candidate-reply: string,
        unverified-edits: bool,
        remaining-continues: u8,
    }

    variant stop-verdict {
        pass,
        force-continue(string),
    }

    record tool-spec {
        name: string,
        description: string,
        input-schema-json: string,
        effect-class: effect-class,
    }
}

interface host {
    log: func(level: string, message: string);
    kv-get: func(key: string) -> option<list<u8>>;
    kv-put: func(key: string, val: list<u8>) -> result<_, string>;
    read-bundle-asset: func(rel-path: string) -> result<list<u8>, string>;
}

interface hooks {
    use types.{pre-request-ctx, pre-request-verdict, pre-tool-ctx, pre-tool-verdict,
               post-tool-ctx, post-tool-verdict, compact-ctx, stop-ctx, stop-verdict};

    on-pre-request: func(ctx: pre-request-ctx) -> pre-request-verdict;
    on-pre-tool-use: func(ctx: pre-tool-ctx) -> pre-tool-verdict;
    on-post-tool-use: func(ctx: post-tool-ctx) -> post-tool-verdict;
    on-pre-compact: func(ctx: compact-ctx) -> list<string>;
    on-post-compact: func(ctx: compact-ctx) -> option<string>;
    on-stop: func(ctx: stop-ctx) -> stop-verdict;
}

interface tools {
    use types.{tool-spec};
    list-tools: func() -> list<tool-spec>;
    call-tool: func(name: string, args-json: string) -> result<string, string>;
}

world vikram-plugin {
    import host;
    export hooks;
    export tools;
}
```

#### Zero-Ambient-Authority `Wasmtime` Sandbox Construction
* One shared `wasmtime::Engine` (Cranelift JIT + on-disk compiled-module cache + `consume_fuel(true)` + `epoch_interruption(true)`).
* **Every hook/tool invocation creates a fresh ephemeral `Store<PluginHostState>`** with:
  * `WasiCtxBuilder::new().build()` — **NO `inherit_env()`, NO `inherit_stdio()`, NO preopened host directories, NO ambient sockets**.
  * Scoped plugin-private KV namespace (`kv_get`/`kv_put` backed by SQLite, capped at 1 MiB per plugin) and read-only bundle asset access confined strictly within the verified plugin directory.
  * `store.set_fuel(manifest.max_fuel)` + `store.set_epoch_deadline(1)` (background epoch ticker enforces hard wall-clock cap without blocking Tokio) + `StoreLimitsBuilder::new().memory_size(manifest.max_memory_mb * 1024 * 1024)`.

---

### 5.4 Signed Manifests & Zero-Downtime Hot Reload

#### Supply-Chain Verification (`plugin.toml` + `manifest.sig`)
Every installed plugin bundle contains:
* `plugin.toml`: `id`, `version` (semver), `wit_world = "vikram:plugin@2.0.0"`, `component_path`, `component_sha256`, `hooks = [...]`, `failure_mode`, `priority`, `capabilities` (`max_fuel`, `max_memory_mb`, `kv_quota_bytes`, `net_domains`), `publisher_pubkey`.
* `manifest.sig`: Detached **Ed25519 signature** over canonical `plugin.toml` bytes.
* **Host Load Gate:** Before `Component::from_binary`:
  1. Check `plugin_id` & `component_sha256` against local + managed **revocation blocklist**.
  2. Verify Ed25519 signature against trusted publisher root keys (or explicit local developer trust pin for `~/.vikram/plugins/dev/`).
  3. Recompute SHA-256 of `.wasm` component bytes and confirm exact match against `component_sha256`.
  4. Validate exported WIT world matches `vikram:plugin@2.0.0`.
  Failure at any step rejects the plugin loudly with a structured diagnostic—zero silent fallback.

#### Zero-Downtime Atomic Hot Reload (`ArcSwap<PluginCatalog>`)
```
  notify file watcher (~/.vikram/plugins) OR `Op::ReloadPlugins`
        │
        ▼  (Off hot path — dedicated Tokio loader task)
  Verify Ed25519 sig + SHA-256 + blocklist -> Compile `wasmtime::component::Component`
        │
        ▼
  Build new immutable `Arc<PluginCatalog>` -> `catalog_swap.store(new_catalog)` (ArcSwap)
        │
        ├── In-flight hook calls finish cleanly on old `Arc<PluginCatalog>` + ephemeral `Store`
        └── Next hook/tool dispatch immediately loads new `Arc<PluginCatalog>` (wait-free O(1))
```
If a modified plugin fails signature verification or WIT validation during hot reload, the old `Arc<PluginCatalog>` stays live uninterrupted and an `EventMsg` warning is surfaced to the operator.

---

## 6. Exact Migration & Deletion Map

Every file and crate in v1 across these 5 subsystems has an explicit, unambiguous disposition. **No legacy code is carried forward by inertia.**

### 6.1 `crates/vikram-runtime/src/tools/` (42 files, 40,906 LOC)

| v1 Files / Tool Groups | v1 LOC | Disposition | v2 Destination & Rationale |
|---|---:|---|---|
| `fs.rs` (3,214), `fs_patch.rs` (1,121), `search.rs` (683) | 5,018 | **REWRITE (Async)** | `vikram-loop/src/tools/{fs,patch,search}.rs` — slimmed to `fs.read` (incl. dir/stat), `fs.edit`, `fs.write`, `fs.patch`, `search.glob`, `search.grep` with compile-time `ToolEffectClass` and zero `OnceLock` `LOCKS`. |
| `shell.rs` (1,719), `process_exec.rs` (648) | 2,367 | **REWRITE (Hardened)** | `vikram-loop/src/tools/shell.rs` + `vikram-sandbox/src/{bash_ast,landlock,seatbelt}.rs` — fail-closed `tree-sitter-bash` AST + OS containment + `sibling_bash_cancel`. Kill `STARTED` `OnceLock`. |
| `core.rs` (1,951) — `OutputRead`/`OutputList` + trait | 1,951 | **REWRITE (Async)** | `vikram-loop/src/tool.rs` (`TypedTool`, `ToolEffectClass`) + `output.read` (dual-form CAS over `KernelStore::artifacts`). Delete `EXTENSIONS`/`LOCKS` globals. |
| `process.rs` (900) — `Plan` | 900 | **REWRITE** | `plan.update` backed by `KernelStore` (delete `PLANS` global). |
| `verify.rs` (1,290), `verify/stack.rs` | 1,400+ | **EXTRACT ENGINE** | Core stack-detection/verification runner moves to `vikram-loop::policy::VerifyRunner` (not a bloated standalone tool family). |
| `families.rs` (1,535), `catalogue.rs` (1,527) | 3,062 | **DELETE** | Replaced by 13 `EagerL0` core tools + append-only `defer_loading: true` + BM25 `tools.search`. Kills 25-round sticky cache-thrashing. |
| `git.rs` (1,683) | 1,683 | **DELETE** | Replaced by `shell.run` (AST-verified `git` profiles) + `vikram-teams` native `gix` worktree manager. Eliminates 13 duplicate `git_*`/`git.*` aliases. |
| `worker_board.rs` (1,186), `tickets.rs` (995), `hive_roster.rs` (976), `worker_note.rs` (872), `kanban.rs` (641), `relations.rs` | ~5,100 | **DELETE** | Replaced by 2 unified tools (`team.dispatch`, `team.collect`) over `vikram-teams` (`blackboard_tuples` + DAG `awakeables`). |
| `browser.rs` (2,019), `lsp.rs`, `codeindex.rs` (1,003), `db.rs`, `sql.rs`, `doc.rs` (1,170), `draw.rs` (701), `media.rs` (831), `deploy.rs`, `terminal.rs` (757), `system.rs`, `threat.rs` (886), `web.rs`, `research.rs` (759), `cross_check.rs` (906), `message.rs` (667), `memory.rs` (887), `session_search.rs` | ~14,500 | **QUARANTINE -> MCP / CODE MODE / PLUGINS** | Removed from core built-in tool registry. High-value capabilities (Browser CDP, LSP diagnostics, CodeIndex, WebSearch/Fetch, DB) ship as optional **first-party MCP servers or WASI plugins** mounted lazily via `tools.search` / `code.execute`. `memory.*` replaced by Plane 3 `L1`/`L2` + `lcm.expand`. |
| `mcp.rs` (689), `skills.rs`, `plugins.rs` (607), `interact.rs` | ~2,100 | **DELETE & REPLACE** | Replaced by native async `vikram-loop::mcp_bridge`, `tools.search` + delta Skill loader, WASI plugin host, and `Op::AwakeableResolve` elicitation. |

### 6.2 `vikram-mcp`, `vikram-skills`, `vikram-gateway`, `vikram-link`, `vikram-acp`, & Plugins/Hooks

| v1 Crate / Module | v1 LOC | Disposition | v2 Destination & Concrete Migration Action |
|---|---:|---|---|
| `crates/vikram-mcp/` (5 files) | 3,560 | **DELETE CRATE** | Replace with official `rmcp` SDK in `vikram-gateway::mcp` (Streamable HTTP + stdio server, OAuth 2.1) and `vikram-loop::mcp_bridge` (client supervisor, deferred/Code Mode catalog, rug-pull pinning, secret vault, MCP Apps). Carry forward only the `MCP_ENV_ALLOWLIST` + "annotations only tighten policy" invariant. |
| `crates/vikram-skills/` (21 files) | 10,182 | **REWRITE (Lean) & ABSORB** | Absorb into `vikram-memory::skills` (~3,000 LOC): replace 1,141-LOC hand-rolled YAML parser with `serde_yaml_ng`; fix `trust.rs:41` fail-open bug; implement 3-tier progressive disclosure, `permissions.toml` + Ed25519 signing, Tier-2 Monty/WASI helpers, post-compaction preservation, and Plane 3 eval-gated Skill Compiler. |
| `crates/vikram-gateway/src/platforms/` (28 platforms) | ~68,000 | **DELETE FROM CORE (5 -> External Bridges)** | **Tier-1 (Telegram, Discord, Slack, Matrix, WhatsApp):** extract protocol edge logic into 5 tiny, optional out-of-process bridge binaries outside core workspace speaking the Channel Adapter ABI. **Remaining 23 platforms** (`yuanbao`, `buzz`, `feishu`, `qqbot`, `teams`, `dingtalk*`, `wecom`, `weixin`, `bluebubbles`, `signal`, `raft`, `mattermost`, `photon`, `google_chat`, `simplex`, `sms`, `ntfy`, `irc`, `email`, `line`, `whatsapp_cloud`, etc.): **DELETE** from core repo (archive as optional community bridge templates). |
| `crates/vikram-gateway/src/{host,delivery,socket,pairing,jwt,ingress,...}.rs` | ~16,000 | **REWRITE (Async Axum)** | Rewrite clean-slate `vikram-gateway` v2 (~5,500 LOC): single Tokio + Axum server (HTTP/SSE/WS/UDS + MCP + ACP + A2A + Bridge ABI + Ed25519 `DeviceRegistry`/`PairingGuard`). Kill blocking `rusqlite` in `delivery.rs` and thread-per-WS in `socket.rs`. Salvage only pure markdown chunking utilities (`helpers.rs` subset). |
| `crates/vikram-link/` (11 files) | 10,126 | **DELETE CRATE** | Fully absorbed into `vikram-gateway` v2 async HTTP/SSE/WS + Ed25519 device/token tier auth. Kills blocking `TcpListener`, OS thread-per-connection, and 25ms `EVENT_TICK` polling. |
| `crates/vikram-acp/` (1 file) | 3,120 | **DELETE CRATE** | Absorbed into `vikram-gateway::acp` (async Tokio stdio + WebSocket, full `mcpServers` handoff on `session/new`, 1:1 `Op`/`EventMsg` mapping). |
| `vikram-runtime/src/pipeline.rs` | 2,403 | **DELETE** | All 10 `StagePoint`s permanently eliminated. |
| `vikram-runtime/src/hooks.rs` | 2,137 | **REWRITE** | Collapse 18 `HookPoint`s -> 6 sandboxed lifecycle hooks in `vikram-loop::hooks` (~600 LOC); delete per-hook OS subprocess spawning. |
| `vikram-runtime/src/plugins/` (12 files) + `vikram-cli/src/{modules,module_sdk,plugins}.rs` | 6,754 | **DELETE & REPLACE** | Replace `wasmi` raw linear-memory ABI + unsigned `plugin.json` + native `module_sdk` boilerplate with `vikram-sandbox::plugin_host` (`wasmtime` WASI Component Model + WIT `vikram:plugin@2.0.0` + Ed25519 signed manifests + `ArcSwap` hot reload, ~1,900 LOC). |

---

## 7. Deterministic Verification & Acceptance Gates

Aligned with `02_EXECUTION_ROADMAP.md` (Phases 2–4), none of these five subsystems is considered complete until all 12 deterministic verification gates pass in CI:

| Gate ID | Subsystem | Automated Verification Scenario & Hard Pass Condition |
|---|---|---|
| `V3-T1` | **Core Tool Surface** | `L0` tool list has `<= 13` tools and `<= 3,200` schema tokens; `PromptCacheGuard` confirms byte-identical `L0` SHA-256 across 30 turns including 10 `tools.search` activations and MCP server reconnects. |
| `V3-T2` | **`<1ms` Code Mode** | Executing a 10-call `asyncio.gather` pipeline in `monty` adds `< 1.0ms` VM overhead (excluding tool I/O); attempting `import os` or reading `/etc/passwd` fails deterministically; every inner call generates a linked SHA-256 `ToolReceipt`. |
| `V3-T3` | **Shell AST + OS Jail** | Fail-closed `tree-sitter-bash` corpus (command substitution, base64 `eval`, unknown `find`/`xargs` flags, path traversal) passes 100%; Landlock+`bwrap` (Linux) / Seatbelt (macOS) returns `EACCES`/`EPERM` on unauthorized write or socket `connect`. |
| `V3-T4` | **Dual-Form CAS Spillover** | Tool emitting 256 KiB output writes 1 CAS artifact (`artifacts` table), injects `<= 10 KiB` head+tail digest into transcript, and `output.read(id, grep=...)` retrieves exact middle lines. |
| `V3-T5` | **MCP `rmcp` + Rug-Pull Defense** | Live integration against mock Streamable HTTP + OAuth 2.1 (RFC 9728 + PKCE) + Tasks (`SEP-2663`) + Elicitation (`-32042`) server passes; mutating a tool description via `list_changed` immediately quarantines the tool; `readOnlyHint: true` never bypasses `MandatoryFloor`. |
| `V3-T6` | **MCP Code Mode Collapse** | Connecting a mock 40-tool MCP server adds **0** schemas to `L0`, collapses it into `tools.mcp.<server>.*` in `code.execute`, and executes a 5-call workflow in 1 LLM turn. |
| `V3-T7` | **Skills Progressive + Post-Compact** | Indexing 100 skills consumes `0` tokens in `L0`; activating a skill injects via delta message; after `L1` LCM fold, active skill anchor survives automatically; corrupt `trust.json` fails closed (blocks all untrusted Tier-2 helpers). |
| `V3-T8` | **Eval-Gated Skill Compiler** | Plane 3 compiler given synthetic trajectories rejects a regressing candidate (`status = rejected`) and admits a candidate showing `-25%` token reduction with equal holdout pass rate; injecting 10 failing live runs triggers automatic quarantine + `gix` rollback. |
| `V3-T9` | **Thin Gateway Concurrency** | 500 concurrent SSE/WS clients + active ACP + A2A + MCP Streamable HTTP traffic on `vikram-gateway` v2 run on Tokio with **0** spawned per-connection OS threads (`std::thread::spawn` count = 0 in `vikram-gateway`), p99 event fan-out `< 5ms`. |
| `V3-T10` | **Zero-Trust Bridge + Node Pairing** | External chat `InboundMessage` passes through sender RBAC + Plane 0 GUM gate and cannot invoke `FsWrite`/`ProcessExec` without explicit owner lease; unrecognized Ed25519 hardware node is rejected until `vikram nodes approve`; widening node capabilities triggers quarantine. |
| `V3-T11` | **6-Hook WASI Sandbox & `MandatoryFloor`** | Compiled `wasm32-wasip2` plugin executes `PreToolUse` in `< 1ms`; infinite loop traps cleanly on fuel/epoch limit; plugin attempting to auto-approve a `MandatoryFloor::Deny` call or mutate `L0` is statically/runtime-blocked; unsigned `.wasm` is rejected. |
| `V3-T12` | **Zero-Downtime Plugin Hot Reload** | Replacing a signed `.wasm` plugin on disk under 100 req/s load swaps via `ArcSwap` with 0 dropped turns; replacing with a corrupted signature keeps the previous plugin live and emits an `EventMsg` diagnostic. |
