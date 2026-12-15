# VIKRAM-OS v2: Phased Execution Roadmap & Cutover Checklist

> **Status:** Active Execution Plan (`v2/agent-loop-redesign`)  
> **Strategy:** Build the 8-crate acyclic v2 spine cleanly beside legacy `vikram-runtime`, prove every invariant via deterministic harness tests and benchmarks, then cut over thin clients (`cli`, `tui`, `pet`, `desktop`) and retire `vikram-runtime`.

---

## Overview & Current State

* **Already Landed on Branch (`v2/agent-loop-redesign`):**
  * Root `Cargo.toml` updated with all 10 clean-slate v2 crates (`vikram-kernel`, `vikram-loop`, `vikram-providers`, `vikram-tools`, `vikram-memory`, `vikram-hive`, `vikram-presence`, `vikram-gateway-v2`, `vikram-tui-v2`, `vikram-os`) and locked workspace dependencies.
  * Complete A-to-Z specs in `docs/v2/`: `00_ARCHITECTURE_A_TO_Z.md`, `01_AGENT_LOOP_SPEC.md`, `02_EXECUTION_ROADMAP.md`, and `03_TOOLS_MCP_SKILLS_GATEWAY_SPEC.md` (covering Tools, MCP, Skills, Gateway, and Plugins).
* **Phases 1–4 Core Architecture & Runnable Binary (`vikram-os`) COMPLETE & VERIFIED:** All 10 v2 crates pass `cargo clippy` scoped to the 10 packages (`--all-targets`, no warnings) and **325 automated tests** — verified by `cargo test -p vikram-kernel -p vikram-loop -p vikram-providers -p vikram-tools -p vikram-memory -p vikram-hive -p vikram-presence -p vikram-gateway-v2 -p vikram-tui-v2 -p vikram-os` (325 passed, 0 failed; including OpenCode-ditto `vikram-tui-v2` `TestBackend` tests and full 4-Plane E2E tests). `cargo fmt --check` still fails in `vikram-tools/src/browser.rs` and three `vikram-tui-v2` files pending a scoped `cargo fmt`. Legacy `vikram-runtime` / `vikram-store` / `vikram-gateway` remain isolated and untouched pending explicit cutover deletion.

---

## Phase 1: `vikram-kernel` + `vikram-loop` (**DONE — VERIFIED**)

### Deliverables & Exact Module Checklist

1. **`crates/vikram-kernel`**:
   * `src/protocol.rs` — `DeliveryMode`, `ApprovalDecision`, `Submission`, `Op`, `TokenUsage`, `TurnOutcome`, `Event`, `EventMsg`
   * `src/belief.rs` — `BeliefSnapshot`, `SessionBelief`, `SessionState`, `SharedBeliefStore` (`ArcSwap`)
   * `src/capability.rs` — `CapabilityLease` (monotonic `narrow()`), `ToolReceipt` (SHA-256)
   * `src/store.rs` — Dedicated SQLite WAL writer thread actor over bounded `mpsc` + 7 tables (`journal_events`, `effect_log`, `inbox_items`, `awakeables`, `lcm_nodes`, `artifacts`, `blackboard_tuples`)
   * `src/bus.rs` — Durable `EventBus` with `publish` + `subscribe_from(after_seq)`
2. **`crates/vikram-loop`**:
   * `src/provider.rs` — Canonical streaming `Provider` trait (`TokenUsage` strictly on `ProviderEvent::Finished`)
   * `src/tool.rs` — `Tool` trait, `ConcurrencyClass`, `ToolContext` with `CapabilityLease`
   * `src/locks.rs` — Per-coordinator `ResourceLockTable` (no global `OnceLock`)
   * `src/streaming_executor.rs` — `StreamingToolExecutor` + sibling Bash abort on error
   * `src/context.rs` — `PromptCacheGuard`, `LcmManager` (`fold_span`, `lcm_expand`), `ContextAssembler`
   * `src/policy.rs` — `StuckDetector`, `StopChain`, `VerifyRunner`
   * `src/step.rs` & `src/turn.rs` — `TurnState`, `StepTransition`, 6-stage `TurnLoop`
   * `src/coordinator.rs` — `SessionCoordinator` with doorbell `wake` & epoch `interrupt`

### Deterministic Integration Test Acceptance Criteria (Phase 1)

| Test ID | Verification Scenario | Pass Condition |
|---|---|---|
| `P1-T1` | **Concurrent WAL Writer & Non-Blocking Tokio** | 32 concurrent sessions issuing 1,000 journal writes while a simulated audio tick task checks `tokio::time::sleep(5ms)` jitter; p99 tick jitter `< 2ms`, zero SQLite `SQLITE_BUSY` errors |
| `P1-T2` | **Zero-Poll Instant Interrupt / Barge-In** | Mid-stream `Op::Interrupt` cancels active provider stream and child process; elapsed time from `interrupt()` call to `TurnFinished { outcome: Interrupted }` `< 5ms` |
| `P1-T3` | **Streaming Tool Overlap & Sibling Bash Abort** | Scripted provider streams `fs.read` + `shell.run(sleep 10)` + `shell.run(exit 1)` before `Finished`; `fs.read` completes pre-`Finished`, failing shell aborts sibling `sleep 10` in `< 50ms` while parent turn continues |
| `P1-T4` | **Immutable `L0` Prefix & Suffix Isolation** | Turn 1 edits a file (`unverified_edits = true`); Turn 2 `ProviderRequest.stable_prefix` SHA-256 equals Turn 1 SHA-256 (`PromptCacheGuard` passes); `UNVERIFIED_TREE_LINE` appears only in `volatile_suffix` |
| `P1-T5` | **Evidence-Gated `StopChain`** | Model edits file and tries to stop without verification -> `StopChain` injects `VerificationNudge`; only finishes after `VerifyRunner` records passing `ToolReceipt` |
| `P1-T6` | **LCM Fold & Lossless `lcm_expand` + Crash Replay** | Fold 100 journal messages into `lcm_nodes`, drop in-memory `SessionCoordinator`, rehydrate from SQLite WAL, call `lcm_expand` -> exact byte-for-byte recovery |
| `P1-T7` | **Monotonic `CapabilityLease::narrow()`** | Attempting to widen `CapAction` or add a path outside parent prefix fails deterministically with `CapabilityError` |
| `P1-T8` | **Static Hygiene Gate** | `rg "OnceLock" crates/vikram-kernel crates/vikram-loop` returns 0 matches; `rg "last_usage" crates/vikram-kernel crates/vikram-loop` returns 0 matches; `rg "from_millis\(50\)"` returns 0 matches |

---

## Phase 2: `vikram-hive`, `vikram-tools` (Code Mode + Bash AST + Wasm Plugins) & `vikram-providers` (**DONE — VERIFIED**)

### Deliverables

1. **`crates/vikram-providers`**:
   * Canonical IR adapters for **Anthropic** (`cache_control: { type: "ephemeral" }`), **OpenAI** (Responses/Chat Completions), **Gemini**, and **Local** (`vikram-cactus` / `llama.cpp`).
   * Strict per-stream `TokenUsage` extraction on terminal stream frames; normalized retry/rate-limit classifier.
2. **`crates/vikram-sandbox` v2**:
   * **Tree-Sitter Bash AST** (`tree-sitter-bash`) fail-closed parser: rejects unrecognized flags, subshell escapes, obfuscated command substitutions, and writes outside `CapabilityLease::path_prefixes`.
   * OS containment backends: **Linux Landlock + `bwrap`**, **macOS Seatbelt (`sandbox-exec`)**, and **WASM** (`wasmtime` capability-bound plugins).
   * **`<1ms` Rust Code Mode (`monty` / `rquickjs`)**: Embedded JS/Python-subset VM exposing typed host tool bindings with zero ambient filesystem/network/timer globals; replaces multi-round JSON tool ping-pong for batch search/filtering.
3. **`crates/vikram-teams`**:
   * Unified multi-agent runtime backed by `blackboard_tuples`, DAG `awakeables`, and isolated actor `SessionCoordinator` instances (replacing legacy `orchestrator.rs`, `hive_chat.rs`, and `bots.rs`).
   * Parallel **`git worktree`** runner supporting Best-of-N & MCTS search.
   * **Serial Merge Integrator + LSP Sweep**: Serialized patch integration with automated conflict resolution and workspace-wide LSP + test verification.
   * **Fresh-Context Adversarial Evaluator**: Clean-context reviewer verifying final diff and `ToolReceipt` chain against acceptance criteria.

### Acceptance Benchmarks (Phase 2)

* **Code Mode Startup & Dispatch:** Cold-start + execution of a 10-call tool pipeline in `monty`/`rquickjs` `< 1.0ms` overhead (excluding tool I/O).
* **Bash AST Security Suite:** 100% pass rate on fail-closed command injection corpus (unknown `env`/`find`/`xargs` flags, command substitution, unquoted variable expansion).
* **Landlock Enforcement:** Child process inside `vikram-sandbox` receives `EACCES`/`EPERM` on unauthorized filesystem write and unauthorized socket `connect` even when invoked via `sh -c`.
* **Best-of-N Worktree Isolation:** 4 parallel `git worktree` agents run concurrently without `GitIndex` lock contention; Serial Merge Integrator produces a clean single commit passing `cargo check` + LSP diagnostics.

---

## Phase 3: `vikram-memory` (Bi-Temporal KG, Git MemFS & Sleep-Time Dreamer) (**DONE — VERIFIED**)

### Deliverables

1. **`crates/vikram-memory`**:
   * **`L1` LCM Engine:** Background cache-warm compaction triggered within provider cache TTL window; swapped cleanly at token budget threshold.
   * **`L2` Bi-Temporal Graphiti KG:** Entity/edge store tracking `(valid_from, valid_to)` and `(tx_from, tx_to)` in SQLite + vector/BM25 hybrid retrieval, enabling point-in-time historical queries and non-destructive fact supersession.
   * **`L2` Git `gix` MemFS:** Pure-Rust `gix` repository storing human-readable memory sheets, project decisions, and entity notes with atomic commits and diffs.
   * **4-Phase Sleep-Time Dreamer:** Idle/low-load background task executing (1) Capture & Prune, (2) Consolidate `L1` -> `L2`, (3) Reflect & Cross-Link, (4) **Eval-Gated Procedural Skill Compiler** (promoting skills only after passing deterministic sandbox replay evals).

### Acceptance Benchmarks (Phase 3)

* **Bi-Temporal Accuracy:** Querying state as of timestamp `T1` returns superseded fact `A`, while querying `T2` returns updated fact `B` without losing `A`'s provenance.
* **Prompt Cache Hit Rate:** `>= 90%` cached input token ratio across 20-turn coding sessions with active background `L1` warm compaction.
* **Skill Compiler Gate:** Candidate skill failing regression replay is rejected (`status = rejected`); passing skill is committed to MemFS and indexed in `tools.search`.

---

## Phase 4: `vikram-presence`, `vikram-gateway-v2`, `vikram-tui-v2` & `vikram-os` (**DONE — VERIFIED; Legacy Cutover Pending**)

### Deliverables

1. **`crates/vikram-presence`** *(enforcing zero dependency edge with `vikram-teams`)*:
   * **Plane 0 Reflex Bus:** Semantic VAD + `~125ms` barge-in ring-buffer flush; event-driven OS A11y / Screenpipe-style probes; **GUM + 4-State Interruption Gate** (`SILENCE | AMBIENT_SURFACE | BATCH_DIGEST | INTERRUPT_NOW`).
   * **Plane 1 System 1 "Talker":** `< 200ms` full-duplex voice & companion pet loop reading strictly from `SharedBeliefStore` (`ArcSwap<BeliefSnapshot>`), cancelling cleanly on monotonic `epoch` increments.
2. **`crates/vikram-gateway`**:
   * Async HTTP / SSE / WebSocket ingress (fully eliminating `std::thread` per WS in `socket.rs`).
   * Native **MCP (`rmcp`)** client/server bridge, **ACP (`agent-client-protocol`)** host integration, and **A2A** external agent card & task gateway.
3. **Thin Client Cutover & Legacy Retirement:**
   * Wire `vikram-cli`, `vikram-tui`, `vikram-pet`, and `vikram-desktop` exclusively to `vikram-kernel` + `vikram-gateway` / `vikram-loop` / `vikram-presence`.
   * Deprecate and delete `crates/vikram-runtime` (8,230-LOC `runtime.rs` + 8,518-LOC `turn/mod.rs`) and legacy `crates/vikram-store` (9,485-LOC `lib.rs`).

### Final Cutover Checklist (Phase 4)

- [ ] `cargo xtask check-dag` (or `cargo tree`) verifies **strict acyclic 8-crate DAG** and confirms zero dependency path between `vikram-presence` and `vikram-teams`.
- [ ] **Voice Duplex Latency:** Speech-onset barge-in stops TTS playback in `<= 125ms`; System 1 Talker first-audio latency `< 200ms` p95 even while System 2 runs a heavy `cargo build` or Best-of-N worktree swarm.
- [ ] **Zero Legacy Coupling:** `vikram-cli`, `vikram-tui`, `vikram-pet`, and `vikram-desktop` compile with `vikram-runtime` removed from `Cargo.toml`.
- [ ] **Protocol Interop:** End-to-end smoke suites pass for MCP (`rmcp` tool call + Code Mode binding), ACP (Zed/stdio prompt + cancel), and A2A (delegated task with attenuated `CapabilityLease`).
- [ ] **Zero Legacy Defects:** Workspace-wide check confirms 0 `OnceLock<Mutex<HashMap>>` session globals, 0 blocking `rusqlite` calls on async executors, and 0 `sleep(50ms)` cancel polls.
