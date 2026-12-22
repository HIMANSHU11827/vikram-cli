# 02 — Tools, Skills, Plugins, Hooks & MCP

VIKRAM v3 separates capability surfaces into four distinct, composable layers—**Tools**, **Skills**, **Plugins & Hooks**, and **MCP**—so context windows stay lean, KV caches stay warm, and untrusted extensions remain strictly confined.

---

## 1. Tools: Windowed ACI & Streaming Dispatch

### Windowed / Bounded Agent-Computer Interface (ACI)
Every built-in tool enforces strict output budgets and deterministic pagination so a single `grep` or `bash` invocation can never blow out the working context:

- **Bounded inline window**: Tool responses return at most a configured byte/line window (e.g., head + tail summary + line count).
- **CAS Artifact Spill (`output.read`)**: Any output exceeding the inline window is hashed (SHA-256) and written to the Content-Addressable Store (CAS). The model receives the `cas://<digest>` handle, total byte/line bounds, and calls `output.read(handle, offset, limit)` to page through relevant slices on demand.

### 3-Lane Streaming Dispatch
As the provider streams tool-use blocks, the Streaming Concurrent Execution Loop classifies each call before completion finishes:

| Lane | Concurrency | Examples | Synchronization |
| :--- | :--- | :--- | :--- |
| **Lane A — Read-Only** | Fully parallel | `fs.read`, `grep`, `glob`, `tools.search`, `output.read` | Lock-free; checks Blackboard `Read Cache` |
| **Lane B — Scoped Mutator** | Parallel across disjoint paths/worktrees | `fs.write`, `fs.edit`, `code.execute` (scoped) | Requires Blackboard `Path Lease` or isolated Git worktree |
| **Lane C — Exclusive / External** | Strictly serial | Mutating `bash`, `git`, external MCP writes, GUI/browser actions | 4-layer safety lattice + approval broker |

### `code.execute` (Code Mode)
When a task requires multi-step data transformation, batch file inspection, or structured filtering across many results, VIKRAM exposes `code.execute`—a sandboxed (`bwrap` / `wasmi`) execution environment with typed bindings to read/filter tools. Instead of burning 10 LLM round-trips piping intermediate JSON through context, the model emits one compact script and receives only the final distilled output.

### Lazy Schema Loading (`tools.search`)
Loading dozens of tool and MCP JSON schemas into the system prompt destroys KV-cache capacity and inflates every turn. VIKRAM v3 pins only **core kernel tools** (`fs.*`, `bash`, `output.read`, `tools.search`, `code.execute`) in the immutable prefix. All extended tools and MCP capabilities are indexed in a local schema catalog and discovered dynamically via `tools.search(query)`, injected as **trailing deltas** only when needed.

```mermaid
flowchart LR
    CALL["Tool Call Streamed"] --> LANE{"Lane A / B / C?"}
    LANE --> EXEC["Execute in Sandbox / Worktree"]
    EXEC --> SIZE{"Output <= Inline Window?"}
    SIZE -->|Yes| RET["Return Inline Result"]
    SIZE -->|No| CAS["Spill Full Output to CAS"]
    CAS --> HANDLE["Return Summary + cas://digest"]
    HANDLE --> READ["Model Pages via output.read(offset, limit)"]
```

---

## 2. Skills: Declarative `SKILL.md` vs. Compiled `skill.compile`

| Dimension | Declarative (`SKILL.md`) | Compiled (`skill.compile`) |
| :--- | :--- | :--- |
| **Representation** | Structured Markdown instructions, triggers, and examples | Deterministic workflow/script artifact + schema |
| **Execution** | Model-guided reasoning over instructions | Direct, repeatable execution with minimal token overhead |
| **Creation** | Authored by humans or agents | Synthesized by `Dreamer` (Loop 5) from recurring trajectories |
| **Verification** | Trigger accuracy & usage telemetry | Mandatory empirical sandbox eval gate before activation |

### Cache-Safe Trailing-Delta Injection
Skills are **never** spliced into the immutable system prompt mid-session. When a skill trigger matches, its `SKILL.md` body or compiled signature is appended as a **trailing user/system-delta message** at the end of the transcript, leaving the KV-cache prefix 100% intact.

### Empirical Sandbox Eval Gate & Canary Quarantine
1. **Synthesis**: Loop 5 (`Dreamer`) detects a repeated multi-step trajectory and emits a candidate via `skill.compile`.
2. **Sandbox Eval Gate**: The candidate must pass deterministic assertions in an isolated `bwrap` + temporary Git worktree harness against historical replay cases.
3. **Canary Tier**: Passing skills enter a canary state with live pass-rate telemetry.
4. **Automatic Quarantine**: If real-world pass rate drops below the configured threshold (e.g., repeated `PostToolUse` errors or user `/undo` rollbacks), the kernel automatically quarantines the compiled skill and falls back to declarative `SKILL.md` or standard reasoning.

```mermaid
flowchart TD
    TRAJ["Recurring Trajectory"] --> COMP["skill.compile"]
    COMP --> EVAL{"Empirical Sandbox Eval Gate"}
    EVAL -->|Fail| DROP["Reject Candidate"]
    EVAL -->|Pass| CAN["Canary Deployment"]
    CAN --> MON{"Live Pass-Rate Telemetry"}
    MON -->|Pass Rate >= Threshold| ACT["Active Skill"]
    MON -->|Regression / Undo Spike| QUAR["Quarantine + Fallback to SKILL.md"]
```

---

## 3. Plugins & Hooks

### 27-Point Lifecycle Hooks
Hooks provide deterministic, synchronous or async interception across the entire kernel lifecycle without modifying core Rust crates. Key hook points span all 5 loops:

| Phase | Representative Hook Points |
| :--- | :--- |
| **Session & Runtime** | `SessionStart`, `SessionResume`, `SessionSuspend`, `SessionEnd`, `InboxEnqueue`, `CheckpointSaved` |
| **Cognitive & Context** | `TurnStart`, `PromptAssemble`, `ContextCompact`, `StallDetected`, `LookaheadEscalate`, `Stop` |
| **Tool Execution** | `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PermissionRequest`, `ApprovalResolved`, `OutputSpilled` |
| **Hive & Memory** | `SubagentSpawn`, `SubagentComplete`, `BoardLeaseAcquire`, `BoardLeaseRelease`, `MemoryConsolidate` |
| **Perception & Safety** | `FrameCaptured`, `ReflexProbeVeto`, `HumanPreempt`, `GitSnapshotCreated` |

`PreToolUse` can rewrite arguments, short-circuit with a cached result, or deny execution; `Stop` acts as the final verification gate (Loop 2) that blocks completion until required checks pass.

### `wasmi` Plugins (Signed, Fuel-Capped, Capability-Leased)
Third-party extensions run inside an embedded `wasmi` WebAssembly runtime rather than in-process native dynamic libraries:

- **`Ed25519`-Signed**: Every plugin bundle carries a detached `Ed25519` signature verified against trusted local/org keys before instantiation.
- **Fuel-Capped**: Deterministic instruction metering (`fuel`) prevents infinite loops and CPU exhaustion.
- **Capability-Leased**: Plugins declare requested capabilities (specific FS paths, read-only Blackboard access, specific HTTP hosts); the kernel issues time-bounded, attenuated capability leases enforced at the host-function boundary.

---

## 4. MCP: Gateway-Pooled & Capability-Attenuated

In v3, individual CLI/desktop/subagent processes never spawn duplicate MCP server trees. **Gateway v2** owns a single pooled MCP registry:

- **Transports**: Supports both local `stdio` child processes (supervised and restarted on crash) and remote **Streamable HTTP** endpoints.
- **Attenuated Capability Leases**: A subagent or plugin granted MCP access receives a scoped lease (e.g., read-only tools on server `github`, no `delete_*` or `push_*` tools), enforced by the Gateway proxy before forwarding JSON-RPC calls.
- **Dynamic `tools.search` Discovery**: MCP tool descriptors are indexed into the Gateway catalog and fetched lazily via `tools.search`, keeping the base prompt constant regardless of how many MCP servers are configured.
