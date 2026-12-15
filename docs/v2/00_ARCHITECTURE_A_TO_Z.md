# VIKRAM-OS v2: Architecture A-to-Z

> **Status:** Authoritative v2 Architecture Specification (`v2/agent-loop-redesign`)  
> **Scope:** Cross-system synthesis, v1 root-cause diagnosis, 4-plane cognitive runtime, 8-crate acyclic DAG, and external protocol boundaries.

---

## 1. Ground-Truth 3-Way Architectural Comparison

The v2 architecture is grounded in direct source-level inspection of three production agent harnesses: **`vikram-cli` v1** (current Rust workspace), **`claude-code`** (TypeScript reference snapshot), and **`opencode-anomaly` v2.5.1** (Effect v4 monorepo).

| Dimension | `vikram-cli` v1 (Current Baseline) | `claude-code` (Reference Snapshot) | `opencode-anomaly` v2.5.1 |
|---|---|---|---|
| **Codebase Scale & Shape** | **456,357 LOC** across **24 crates** (`crates/vikram-*`); monolithic `turn/mod.rs` (**8,518 LOC**, `run_turn` **1,418 LOC** at L2197–L3614), `runtime.rs` (**8,230 LOC**), `vikram-store/src/lib.rs` (**9,485 LOC**) | **519,426 LOC** in `src/` (`.ts`/`.tsx`); core loop in `src/query.ts` (**1,730 LOC** async generator) with injectable `deps.ts` | TypeScript + **Effect `4.1.0`** monorepo (`packages/core`, `packages/schema`, `packages/codemode`, `packages/client`, `packages/tui`, `packages/cli-rs`) |
| **Execution & Loop Model** | Imperative `run_turn` async function mutating shared `SessionRuntime` and `Arc<RuntimeInner>` | `AsyncGenerator<StreamEvent \| Message>` in `query.ts` with typed `Terminal`/`Continue` transitions & recovery branches | 4-part Effect pipeline: `SessionRunCoordinator` -> `SessionInbox` -> `SessionRunnerLLM` -> `SessionStep` (typed `Data.TaggedEnum` `Outcome`) |
| **State & Persistence** | `Store` wraps `Arc<Mutex<rusqlite::Connection>>` (`vikram-store/src/lib.rs:714`), blocking caller threads; `journal` + entity tables | JSONL transcript append log (`sessionStorage.ts`) + in-memory `ToolUseContext` + reactive attachments | Event-sourced SQLite `Bus` (`packages/core/src/bus.ts`) with reserved sequence IDs + deterministic `SessionProjector` (`projector.ts`) |
| **Concurrency & Cancellation** | Sequential tool batches post-stream; 50ms `tokio::time::sleep` cancel polls (`turn/mod.rs:6333, 6841`); `std::thread::Builder` per WebSocket (`vikram-gateway/src/socket.rs:51`) | `StreamingToolExecutor` (`src/services/tools/StreamingToolExecutor.ts`) launches concurrency-safe tools *during* SSE streaming; child `siblingAbortController` kills sibling Bash on error | Fiber-per-session `Coordinator` (`run-coordinator.ts`) with doorbell `pendingWake` + structured `Effect` fiber interruption |
| **Prompt Caching & Context** | Stable prefix broken by mid-prefix `UNVERIFIED_TREE_LINE` (`turn/mod.rs:223, 7417`); micro-compact + fold + model summary | Explicit `SYSTEM_PROMPT_DYNAMIC_BOUNDARY` (`src/constants/prompts.ts:114`) + `cache_control: { type: 'ephemeral' }` (`src/utils/api.ts:72`) + post-compact file pinning | Background cache-warm compaction (`compaction.ts` + `compaction-background.ts`) runs within cache TTL and holds summary until threshold |
| **Tooling & Sandboxing** | **167** built-ins in `tools/core.rs::with_builtins_and` (**179** w/ conditional/plugin tools); `tools.search` + sticky promotion (budget rot); `vikram-sandbox` + regex/shell checks | ~40 core tools + deferred `ToolSearchTool`; **fail-closed Tree-Sitter Bash AST** (`src/utils/bash/treeSitterAnalysis.ts`, `ast.ts`, `parser.ts`) | Typed Effect tool schemas + **Code Mode (`psychoscript`)** (`packages/codemode/`) pure VM sandbox exposing only host-bound extensions |
| **Usage & Metering** | Racy `provider.last_usage()` shared mutable slot (`turn/mod.rs:4503`) filtered by output-token heuristic | Direct per-stream API `usage` frames on message events + `queryProfiler` | `SessionUsage` calculated directly from stream result payloads and projected atomically |
| **Multi-Agent & Presence** | 3 disjoint systems (`orchestrator.rs`, `hive_chat.rs` + `hive_roster.rs`, `bots.rs` + `delegation_graph.rs`); `vikram-voice` & `vikram-companion` coupled to runtime | Swarm/forked subagent utilities (`utils/swarm/spawnUtils.ts`) + background Sleep/Voice mode flags | Subagent depth/job tracking (`subagent-depth.ts`, `subagent-job.ts`) + `CodeModeAgents` |

### Key Takeaways Adopted into VIKRAM-OS v2

1. **From `claude-code`**: `StreamingToolExecutor` (executing read/concurrency-safe tools before `message_stop`, sibling Bash abort on error), strict immutable prompt prefix with dynamic boundary (`SYSTEM_PROMPT_DYNAMIC_BOUNDARY` discipline), and fail-closed Tree-Sitter Bash AST security validation.
2. **From `opencode-anomaly`**: Event-sourced SQLite `Bus` + `SessionProjector` separation, `SessionCoordinator` doorbell (`wake` during active drain), typed `StepOutcome` tagged transitions, background cache-warm compaction, and zero-ambient-authority Code Mode execution.
3. **Unique to `vikram-cli` (Retained & Hardened)**: Rust performance and single-binary deployment, evidence-gated completion (`VerifyRunner` / `StopChain`), monotonic capability narrowing (`CapabilityScope`), and native local voice/companion/desktop presence decoupled into its own non-blocking cognitive plane.

---

## 2. The 6 Root Architectural Defects of Vikram v1

Inspection of `vikram-cli` v1 reveals six structural failure modes that cannot be patched incrementally inside `vikram-runtime`:

### Defect 1: Imperative Monolith Loop (`run_turn` & `RuntimeInner`)
* **Evidence:** `crates/vikram-runtime/src/turn/mod.rs` is **8,518 LOC** with a single **1,418-LOC** `run_turn` function (L2197–L3614), tightly coupled to **8,230-LOC** `runtime.rs` and **9,485-LOC** `vikram-store/src/lib.rs`.
* **Failure Mode:** Ingestion, prompt assembly, provider streaming, permission prompts, tool dispatch, compaction, verification nudges, and persistence are interleaved via mutable `ts` (`TurnState`) fields and ad-hoc `TurnGuard` drop hooks. Unit-testing a single step transition without spinning up a full `RuntimeInner` + `Store` + `Provider` is impractical.

### Defect 2: Broken Async Execution (Blocking SQLite, 50ms Polling, Thread-per-WS)
* **Evidence:**
  * `vikram-store/src/lib.rs:714`: `pub struct Store { conn: Arc<Mutex<Connection>> }` executes synchronous `rusqlite` queries directly inside `async` functions on Tokio worker threads (also duplicated in `vikram-gateway/src/delivery.rs:305`).
  * `crates/vikram-runtime/src/turn/mod.rs:6333, 6841`: Cancellation is polled in a `loop { if session_cancel.is_cancelled() ... tokio::time::sleep(Duration::from_millis(50)).await }` pattern inside `call_watcher` and `tokio::select!`.
  * `crates/vikram-gateway/src/socket.rs:51`: `WsSocket::connect` spawns an OS thread (`std::thread::Builder::new().name("vikram-ws")`) using blocking `tungstenite` I/O per connection, alongside 18+ `std::thread::spawn` calls across `vikram-runtime` and `vikram-gateway`.
* **Failure Mode:** SQLite lock contention stalls the Tokio executor (blocking voice, presence, and SSE streams); 50ms polling adds wakeups and tail latency to barge-in/abort; OS thread-per-socket scales poorly under concurrent gateway channels.

### Defect 3: No Streaming Tool Execution
* **Evidence:** `run_turn` buffers the entire provider stream until `Finished` before evaluating permissions or spawning tools via `tokio::task::spawn_blocking`.
* **Failure Mode:** When a model emits `fs.read` / `search.text` tool calls early in a multi-tool response followed by reasoning or a final write, Vikram v1 sits idle for the remainder of the LLM generation window (hundreds of ms to seconds per round) and cannot preemptively abort sibling Bash processes when an earlier command fails.

### Defect 4: 8+ `OnceLock<Mutex<HashMap<...>>>` Process Globals
* **Evidence:** Process-wide static registries bypass session isolation and dependency injection:
  1. `turn/mod.rs:1223` — `CHECKS: OnceLock<Mutex<HashMap<SessionId, SessionEvidence>>>`
  2. `turn/mod.rs:5649` — `SCOPES: OnceLock<Mutex<HashMap<(SessionId, TurnId), Instant>>>`
  3. `turn/attachments.rs:131` — `SHOTS: OnceLock<Mutex<HashMap<SessionId, PendingScreenshot>>>`
  4. `turn/attachments.rs:219` — `PENDING: OnceLock<Mutex<HashMap<SessionId, PendingInstructions>>>`
  5. `tools/process_exec.rs:27` — `STARTED: OnceLock<Mutex<HashMap<u32, StartedSpec>>>`
  6. `tools/core.rs:401` — `EXTENSIONS: OnceLock<Mutex<Vec<Extension>>>`
  7. `tools/core.rs:465` — `LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<PathLockState>>>>`
  8. `tools/process.rs:424` — `PLANS: OnceLock<Mutex<HashMap<String, Plan>>>`
  *(Plus `browser/cdp.rs:233` `REGISTRY`, `pty.rs:85` `REGISTRY`, `daemon/time.rs:199` `CACHE`, `tools/media.rs:66` `PLAYING`, `vikram-cli/src/settings.rs:1018` `SLOT`.)*
* **Failure Mode:** Cross-test state leakage, memory leaks on session deletion, hidden lock ordering deadlocks, and inability to run isolated multi-tenant or in-memory simulations.

### Defect 5: Prompt-Cache Micro-Invalidation & Racy `provider.last_usage()`
* **Evidence:**
  * `turn/mod.rs:223, 7417`: `UNVERIFIED_TREE_LINE` is conditionally spliced into `prefix` (`if tree_is_unverified(session) { prefix.push(...) }`). The moment an edit occurs, the prefix changes, invalidating the KV prompt cache for the entire subsequent transcript on every provider.
  * `turn/mod.rs:4503`: Usage accounting calls `provider.last_usage().filter(|u| out.is_none() || u.output_tokens == out)`, reading a shared mutable field on `Arc<dyn Provider>` across concurrent sessions/subagents.
* **Failure Mode:** Severe KV-cache miss storms (paying full uncached input token cost after every file edit) and corrupted/misattributed token billing under parallel worker execution.

### Defect 6: Fragmented 3-Way Multi-Agent & 169-Tool Sprawl
* **Evidence:**
  * Three separate orchestration mechanisms share overlapping concepts without a unified tuple/actor substrate: `orchestrator.rs` (workers & artifacts), `hive_chat.rs` + `hive_roster.rs` (group chat hives), and `bots.rs` + `delegation_graph.rs` + `tools/worker_board.rs` (bots, tickets, assignments).
  * `tools/core.rs::with_builtins_and` registers **167** built-in tools (expanding to **179** with conditional/plugin tools across 38 modules in `tools/`). Even with `families.rs` admission capped at 40 tools / 14,800 schema tokens, sticky promotion causes monotonic schema bloat ("budget-rot") and forces a central `catalogue.rs` prose-rewriting layer.
* **Failure Mode:** High schema token tax, high tool selection confusion, duplicated permission/lifecycle logic across workers/hives/bots, and no deterministic merge integrator for parallel edits.

---

## 3. VIKRAM-OS v2: The 4-Plane Durable Cognitive Runtime

VIKRAM-OS v2 separates fast sensory/voice interaction from durable reasoning, OS-level containment, and asynchronous memory consolidation across **four strictly decoupled planes**:

```
+=============================================================================+
| PLANE 0: DETERMINISTIC REFLEX & AMBIENT EVENT BUS (0-5ms, 0 LLM tokens)     |
|  * Semantic VAD + ~125ms barge-in flush                                     |
|  * Event-driven OS A11y / Screenpipe-style probes                           |
|  * General User Model (GUM) + 4-State Proactive Interruption Gate:          |
|    SILENCE | AMBIENT_SURFACE | BATCH_DIGEST | INTERRUPT_NOW                 |
+=============================================================================+
        | (wake / barge-in / reflex signal)            ^ (belief / surface)
        v                                              |
+=============================================================================+
| PLANE 1: SYSTEM 1 "TALKER" (<200ms Full-Duplex Voice / Pet / Companion)     |
|  * Lock-free MVCC ArcSwap<BeliefSnapshot> + monotonic epoch: u64            |
|  * Non-blocking async dispatch (zero SQLite, zero heavy tools on hot path)  |
|  * Turn-epoch cooperative cancel on barge-in                                |
+=============================================================================+
        | (Submission: Enqueue/Steer/Interrupt)        ^ (BeliefSnapshot + Bus)
        v                                              |
+=============================================================================+
| PLANE 2: SYSTEM 2 "REASONER" (Durable Virtual Objects on SQLite WAL)        |
|  * 6-stage TurnLoop + StreamingToolExecutor + PASTE speculation             |
|  * <1ms Rust Code Mode (monty/rquickjs) + Tree-Sitter Bash AST              |
|  * IntentCap cryptographic CapabilityLease + Landlock/bwrap/Seatbelt/WASM   |
|  * Teams: Blackboard + DAG + Actor Teams, git worktree Best-of-N/MCTS,      |
|    Serial Merge Integrator + LSP sweep, Fresh-Context Adversarial Evaluator |
+=============================================================================+
        | (turn settle / idle trigger / journal)       ^ (L1/L2 memory recall)
        v                                              |
+=============================================================================+
| PLANE 3: SLEEP-TIME "DREAMER" (4-Tier Memory & Skill Compiler)              |
|  * L0 Immutable Cache Prefix | L1 LCM Summary DAG (lcm_expand)              |
|  * L2 Bi-Temporal Graphiti KG + Git MemFS | L3 Cold Replay Journal          |
|  * 4-Phase REM Cycle + Eval-Gated Procedural Skill Compiler                 |
+=============================================================================+
```

### 3.1 Plane 0: Deterministic Reflex & Ambient Event Bus (`0–5ms`, 0 LLM Tokens)
* **Responsibility:** High-frequency sensory ingestion, acoustic turn-taking, desktop perception, and proactive interruption gating without touching an LLM or blocking on disk.
* **Semantic VAD + ~125ms Barge-In Flush:** Local audio framing runs energy + semantic end-of-utterance detection. A confirmed user speech onset while TTS is playing triggers an immediate `~125ms` audio ring-buffer flush, bumps the session `epoch: u64`, and fires the `CancellationToken` for the active Talker/Reasoner turn.
* **Event-Driven OS A11y & Screenpipe-Style Probes:** Subscribes to Wayland/X11/macOS accessibility trees, window focus, terminal exit codes, and OCR/screen-change deltas only on state transitions (no blind frame polling).
* **General User Model (GUM) & 4-State Proactive Interruption Gate:** Every ambient signal is scored against user cognitive load (typing cadence, active meeting/mic state, focus mode, urgency) by deterministic policy rules into one of four output states:
  1. `SILENCE` — suppress and log to ambient buffer.
  2. `AMBIENT_SURFACE` — update pet/companion expression or status badge silently.
  3. `BATCH_DIGEST` — queue into next natural turn boundary or summary digest.
  4. `INTERRUPT_NOW` — immediately surface alert / speak via Plane 1.

### 3.2 Plane 1: System 1 "Talker" (`<200ms` Full-Duplex Voice / Pet / Companion)
* **Responsibility:** Sub-200ms conversational backchanneling, voice synthesis streaming, pet mood/animation updates, and instant acknowledgement while System 2 works in the background.
* **Lock-Free MVCC State (`ArcSwap<BeliefSnapshot>`):** Plane 1 *never* acquires a SQLite connection or waits on a System 2 tool mutex. It reads a point-in-time `Arc<BeliefSnapshot>` via `SharedBeliefStore::load()` (`arc_swap::ArcSwap`), giving wait-free `O(1)` reads of active goals, running workers, pending approvals, and recent turn summaries.
* **Monotonic `epoch: u64` & Cooperative Cancel:** Every `BeliefSnapshot` and audio/UI frame carries a monotonic `epoch: u64`. On user barge-in or `Op::Interrupt`, the coordinator increments `epoch` atomically and cancels the active `TurnEpochGuard`. In-flight Talker streams drop any packet whose `epoch < current_epoch`, preventing stale audio from playing after interruption.
* **Non-Blocking Async Dispatch:** Talker submits `Submission { op: Op::UserInput | Op::Steer | Op::Interrupt, mode: DeliveryMode }` into the bounded durable `inbox_items` channel and returns immediately to rendering/audio I/O.

### 3.3 Plane 2: System 2 "Reasoner" (Durable Virtual Objects on SQLite WAL)
* **Responsibility:** Deterministic, crash-recoverable, multi-step engineering execution.
* **Durable Virtual Objects (SQLite WAL Actor):** Each `SessionId` executes inside a single-writer actor pattern (`SessionCoordinator` keyed by `SessionId` with doorbell `wake`). All writes go through a single dedicated SQLite WAL writer thread over a bounded `tokio::sync::mpsc` channel across **7 core tables** (`journal_events`, `effect_log`, `inbox_items`, `awakeables`, `lcm_nodes`, `artifacts`, `blackboard_tuples`). Tokio worker threads never perform blocking SQLite I/O.
* **6-Stage `TurnLoop`:**
  1. **Ingest & Claim:** Drain `inbox_items` (`Enqueue` / `Steer` / `FollowUp` / `Interrupt`), acquire session coordinator doorbell, hydrate `BeliefSnapshot`.
  2. **Assemble Context:** `ContextAssembler` guarantees byte-identical `L0` immutable prefix, appends `L1` LCM active nodes + transcript, injects volatile cues (`UNVERIFIED_TREE_LINE`, timestamps, GUM cues) strictly in the post-transcript suffix via `PromptCacheGuard`.
  3. **Stream + `StreamingToolExecutor` + PASTE Speculation:** Stream provider IR deltas while `StreamingToolExecutor` validates capabilities and launches concurrency-safe read tools on the parallel lane *before* `message_stop`. On Bash failure, `sibling_abort` immediately kills sibling subprocesses. PASTE speculation pre-warms likely file reads / AST parses while the model finishes emitting arguments.
  4. **Sandboxed Tool / `<1ms` Code Mode Execution:** Multi-step data transforms, batch searches, and tool pipelines execute inside `<1ms` Rust Code Mode (`monty` / `rquickjs`) with zero ambient authority. Shell commands pass fail-closed **Tree-Sitter Bash AST** inspection and execute inside OS containment (**Landlock** + `bwrap` on Linux, **Seatbelt** on macOS, **WASM** for plugins). Every call requires an attenuated **IntentCap `CapabilityLease`** (`narrow()`) and produces a **SHA-256 `ToolReceipt`**.
  5. **Verify & Policy Gate (`StopChain`):** `StuckDetector` catches tool repeat loops; `VerifyRunner` enforces evidence-gated completion (unverified edits trigger `StepTransition::ContinueWithNudge`, never silently claiming success).
  6. **Commit & Project:** Atomically journal `TurnFinished` (with exact `TokenUsage` attached to the `Finished` event — never `last_usage()`), publish `BeliefSnapshot` to `ArcSwap`, and emit durable `EventBus` notifications.
* **Multi-Agent Teams (`vikram-teams`):** Replaces the fragmented v1 `orchestrator` + `hive` + `worker_board` trio with one unified substrate:
  * **Blackboard + DAG + Actor Teams:** Agents coordinate via typed `blackboard_tuples` + dependency DAGs (`awakeables`) + isolated actor mailboxes.
  * **Parallel `git worktree` Best-of-N / MCTS:** Competing or sharded branches execute in isolated `git worktree` sandboxes.
  * **Serial Merge Integrator + LSP Sweep:** A single serialized integrator merges verified worktree patches, resolves conflicts, and runs a workspace-wide LSP diagnostic + test sweep.
  * **Fresh-Context Adversarial Evaluator:** An evaluator agent with zero shared scratchpad/history reviews the final diff + `ToolReceipt` chain against the original spec before marking the ticket complete.

### 3.4 Plane 3: Sleep-Time "Dreamer" (4-Tier Memory & Skill Compiler)
* **Responsibility:** Zero-blocking background memory consolidation, hierarchical compression, and verified skill extraction during idle/sleep windows.
* **4-Tier Memory Hierarchy:**
  * **`L0` — Immutable Cache Prefix:** Static system prompt, core tool contracts, and workspace `AGENTS.md` invariants. Byte-identical across turns to maximize provider KV-cache hits (90%+ target).
  * **`L1` — Lossless Context Management (LCM) Summary DAG:** Transcript spans are folded into immutable `lcm_nodes` (`SummaryNode` / `LeafSpan`) with parent-child links stored in SQLite. Nothing is truly destroyed: `lcm_expand` deterministically rehydrates exact underlying spans on demand when referenced. Background warm compaction prepares summaries within provider cache TTL and swaps only at budget threshold.
  * **`L2` — Bi-Temporal Graphiti KG + Git MemFS:** Structured entities and facts carry both `valid_at` (world truth interval) and `tx_at` (ingestion interval) in a Graphiti-style knowledge graph backed by a versioned Git `gix` MemFS repository for human-inspectable, diffable long-term memory.
  * **`L3` — Cold Replay Journal:** Append-only `journal_events`, `effect_log`, and content-addressed `artifacts` enabling full deterministic replay and audit.
* **4-Phase REM Cycle:**
  1. **Capture & Prune:** Ingest completed turn journals, deduplicate redundant tool outputs, tombstone expired transient observations.
  2. **Consolidate (`L1` -> `L2`):** Extract bi-temporal entities/relations into Graphiti KG + commit structured markdown snapshots to Git MemFS.
  3. **Reflect & Cross-Link:** Resolve contradictions (superseding old `valid_at` edges without deleting history) and update GUM preference weights.
  4. **Eval-Gated Procedural Skill Compiler:** Candidate reusable workflows observed across >=2 successful trajectories are synthesized into typed `SKILL.md` / Code Mode macros and **only promoted** after passing sandboxed deterministic replay + eval assertions.

---

## 4. Target Acyclic 8-Crate Workspace DAG

VIKRAM-OS v2 collapses the sprawling 24-crate v1 graph into **8 clean core crates** plus **4 thin client crates**, enforcing strict acyclic layering.

```
                      +-------------------+
                      |   vikram-kernel   |  (Zero IO except SQLite writer actor;
                      +-------------------+   protocol, belief, capability, store, bus)
                       /    |       |    \
                      /     |       |     \
                     v      v       v      v
        +------------+ +--------+ +------+ +--------------+
        |vikram-     | |vikram- | |vikram| |vikram-       |
        |sandbox     | |provider| |-loop | |memory        |
        +------------+ |s       | +------+ +--------------+
              \        +--------+   |  |      /
               \           |       /    \    /
                +----------+------+      \  /
                           |              \/
                           v              v
                  +--------------+   +---------------+
                  | vikram-teams |   |vikram-presence|  <-- NEVER import each other!
                  +--------------+   +---------------+
                           \             /
                            \           /
                             v         v
                          +---------------+
                          |vikram-gateway |  (MCP rmcp, ACP, A2A, HTTP/SSE/WS)
                          +---------------+
                         /    |       |    \
                        v     v       v     v
                     [cli]  [tui]   [pet] [desktop]   (Thin presentation clients)
```

### Strict Dependency Matrix & Isolation Rules

| Crate | Allowed Dependencies (Workspace) | Primary Responsibility |
|---|---|---|
| `vikram-kernel` | *(Leaf — none)* | `Submission`/`Op`/`Event` protocol, `ArcSwap<BeliefSnapshot>`, `CapabilityLease` & `ToolReceipt`, SQLite WAL writer actor (7 tables), durable `EventBus` |
| `vikram-sandbox` | `vikram-kernel` | Tree-Sitter Bash AST fail-closed validator, Landlock + `bwrap` (Linux), Seatbelt (macOS), WASM plugin host, `<1ms` Code Mode (`monty`/`rquickjs`) |
| `vikram-providers` | `vikram-kernel` | Canonical IR streaming adapters (Anthropic, OpenAI, Gemini, local Cactus/llama.cpp), prompt-cache markers, exact usage attached to `Finished` |
| `vikram-memory` | `vikram-kernel` | `L1` LCM DAG expansion/indexing, `L2` Bi-Temporal Graphiti KG + `gix` Git MemFS, Plane 3 4-phase Dreamer & Eval-Gated Skill Compiler |
| `vikram-loop` | `vikram-kernel`, `vikram-sandbox`, `vikram-providers`, `vikram-memory` | `SessionCoordinator`, 6-stage `TurnLoop`, `StreamingToolExecutor`, path/resource conflict `locks`, `ContextAssembler`, `PromptCacheGuard`, `StopChain`, `VerifyRunner` |
| `vikram-teams` | `vikram-kernel`, `vikram-loop`, `vikram-sandbox`, `vikram-memory` | Blackboard tuple space, DAG `awakeables`, actor mailboxes, `git worktree` Best-of-N/MCTS runner, Serial Merge Integrator + LSP sweep, Fresh-Context Adversarial Evaluator |
| `vikram-presence` | `vikram-kernel`, `vikram-memory` *(optionally `vikram-providers` for local/cloud STT/TTS)* | Plane 0 Reflex bus (Semantic VAD, ~125ms barge-in, OS A11y/Screenpipe probes, GUM 4-state gate) + Plane 1 `<200ms` Talker (duplex voice + companion sphere/pet) |
| `vikram-gateway` | `vikram-kernel`, `vikram-loop`, `vikram-teams`, `vikram-presence` | Unified async HTTP/SSE/WS server + native **MCP (`rmcp`)**, **ACP**, and **A2A** protocol servers/bridges |
| Thin Clients (`vikram-cli`, `vikram-tui`, `vikram-pet`, `vikram-desktop`) | `vikram-kernel`, `vikram-gateway` (or in-process `vikram-loop` / `vikram-presence` handle) | Pure rendering & input forwarding; zero business logic or SQLite access |

> **Architectural Hard Rule:** `vikram-presence` and `vikram-teams` **MUST NEVER** import each other. All cross-plane coordination between Plane 1 (Talker/Presence) and Plane 2 (Reasoner/Teams) flows exclusively through `vikram-kernel` (`Submission`/`Op` inbox, `ArcSwap<BeliefSnapshot>`, and `EventBus`). This guarantees that heavy multi-agent worktree merges or compiler sweeps can never introduce lock contention or compile-time coupling into the `<200ms` real-time presence plane.

---

## 5. External Protocol Boundaries

VIKRAM-OS v2 exposes and consumes three standardized machine boundaries inside `vikram-gateway` (with contract types anchored in `vikram-kernel`):

### 5.1 MCP (`rmcp`) — Tool & Resource Substrate
* **Role:** Standardized bidirectional connection to external tool servers, databases, and IDE/environment resources using the official Rust `rmcp` SDK.
* **Boundary Rules:**
  * External MCP tool definitions are wrapped into `vikram-loop`'s `Tool` trait and gated by `IntentCap` `CapabilityLease` before invocation.
  * Instead of dumping 50+ MCP JSON schemas into `L0` and blowing the prompt cache, MCP tool catalogs are exposed via deferred search and **Code Mode (`psychoscript`/JS/Python) namespace bindings**, allowing the model to invoke chained MCP calls in `<1ms` inside the sandbox.
  * Every MCP response enters the transcript tagged `Trust::External` and writes a SHA-256 `ToolReceipt`.

### 5.2 ACP (`agent-client-protocol`) — Editor & Host IDE Integration
* **Role:** Connects VIKRAM-OS v2 to Zed, Neovim, VS Code, and terminal/desktop host shells as a first-class coding agent over stdio/WebSocket JSON-RPC.
* **Boundary Rules:**
  * Maps ACP `session/prompt`, `session/cancel`, and permission prompts 1:1 onto `vikram-kernel`'s `Submission` (`Op::UserInput`, `Op::Interrupt`, `Op::Approval`) and `Event` (`EventMsg`) stream.
  * Eliminates custom IDE-specific shims in `vikram-runtime`; the existing `crates/vikram-acp` surface is absorbed cleanly into `vikram-gateway::acp`.

### 5.3 A2A (Agent2Agent) — Cross-Runtime & Federated Agent Interop
* **Role:** Enables VIKRAM-OS v2 to publish an Agent Card, accept delegated tasks from remote/heterogeneous agents, and delegate external tasks across organizational or machine boundaries.
* **Boundary Rules:**
  * Incoming A2A tasks enter via `vikram-gateway::a2a`, are assigned an explicit attenuated `CapabilityLease` (never inheriting local host ambient privileges), and run inside `vikram-teams` / `vikram-loop` as isolated durable sessions.
  * Task progress, artifacts, and final `TurnOutcome` map deterministically to A2A task states (`submitted`, `working`, `input-required`, `completed`, `failed`, `canceled`) driven directly from `vikram-kernel::EventBus`.
