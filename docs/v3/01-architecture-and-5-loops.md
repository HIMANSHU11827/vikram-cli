# 01 — Architecture & Five Interacting Loops

VIKRAM v3 replaces ad-hoc single-loop agent scripts with a **6-layer unified architecture** coordinated by **five interacting loops**. Each loop runs at its own cadence—from sub-15 ms hardware safety reflexes up to asynchronous sleep-time memory consolidation—while sharing one durable Rust kernel and one SQLite WAL state boundary.

---

## 1. The 6-Layer Unified Architecture

```mermaid
flowchart TB
    subgraph L6["Layer 6: Unified Surfaces"]
        TUI["vikram TUI"]
        DT["vikram-desktop (Tauri 2)"]
        WEB["Web UI (/web)"]
        CHAT["Chat / Cron / ACP"]
    end

    subgraph L5["Layer 5: Continuous Perception & Subsumptive Computer Use"]
        CAP["Change-Gated 4 FPS Capture (grim / CDP)"]
        L0["Layer-0 Reflex Probe (<15ms)"]
        PRE["Esc / Mouse Hardware Preempt & Take Control"]
    end

    subgraph L4["Layer 4: Zero-Collision Hive & Board"]
        BRD["SQLite WAL Blackboard (Plan, Ledger, Leases, Read Cache)"]
        EXP["Read Explorers (KV-Cache Prefix Fork)"]
        WRT["Writers (Isolated Git Worktrees)"]
    end

    subgraph L3["Layer 3: Dual-Horizon Cognitive Loop"]
        FAST["Fast Cache-Pinned Inner Loop"]
        STALL["Stall & Impasse Monitor"]
        LOOK["H=2 Lookahead Escalation"]
        STOP["Stop-Hook Verification Gate"]
    end

    subgraph L2["Layer 2: Sleep-Time Memory & Evidence-Gated Skills"]
        MEM["4-Store Memory Fabric (Working, Episodic, Semantic, Procedural)"]
        DRM["Dreamer (Mem0 ADD/UPDATE/DELETE)"]
        SKL["Skills (SKILL.md + skill.compile + Sandbox Eval + Canary)"]
    end

    subgraph L1["Layer 1: Durable Kernel & Safety"]
        WAL["Write-Ahead Claims & SessionInbox"]
        LAT["4-Layer Safety Lattice (Policy -> Bash AST -> bwrap -> Classifier)"]
        GIT["Whole-Turn Git Snapshots (/undo, /rewind)"]
    end

    L6 --> L5
    L6 --> L4
    L5 --> L1
    L4 --> L3
    L3 --> L2
    L2 --> L1
```

### Layer Responsibilities

| Layer | Responsibility | Key Primitives |
| :--- | :--- | :--- |
| **Layer 1: Durable Kernel & Safety** | Crash-safe execution, OS confinement, policy enforcement, and reversible mutations. | Write-ahead claims (`time_suspended`), `SessionInbox`, idempotent receipts, `deny > ask > allow` lattice, Bash AST, `bwrap`, Git snapshots. |
| **Layer 2: Sleep-Time Memory & Evidence-Gated Skills** | Long-horizon knowledge retention, decay, and verified procedural reuse. | Working/Episodic/Semantic/Procedural stores, `Dreamer`, `SKILL.md`, `skill.compile`, sandbox eval gate, canary quarantine. |
| **Layer 3: Dual-Horizon Cognitive Loop** | Token-efficient reasoning that stays fast on routine steps and escalates only on impasse. | Cache-pinned inner loop, stall/impasse monitor, $H=2$ lookahead planner, `Stop`-hook verification gate. |
| **Layer 4: Zero-Collision Hive & Board** | Multi-agent coordination without file races, stale reads, or merge chaos. | SQLite WAL Blackboard, path leases, short-TTL read cache, KV-cache prefix forking, Git worktrees, typed handoffs. |
| **Layer 5: Continuous Perception & Subsumptive Computer Use** | Real-time desktop/browser observation with deterministic sub-15 ms safety overrides. | 4 FPS change-gated capture (`grim -c -l 0` / CDP), Layer-0 reflex probe (`<15ms`), hardware `Esc`/mouse preemption. |
| **Layer 6: Unified Surfaces** | Thin, stateless-logic clients over one Gateway v2 control plane. | `/v2/submit`, `/v2/events` SSE, JSON-RPC, `vikram` TUI, `vikram-desktop` (Tauri 2), `/web`, Chat, Cron, ACP. |

---

## 2. The Five Interacting Loops

### Loop 1: Outer Durable Runtime Loop

The Outer Durable Runtime Loop guarantees that no user turn, cron tick, webhook, or multi-step workflow is lost across process restarts, crashes, or provider outages.

- **Write-Ahead Claims**: Before dispatching work, the kernel writes a claim row with `claim_id`, `session_id`, `time_suspended`, and `lease_expiry` into SQLite WAL.
- **`SessionInbox`**: All external stimuli (TUI prompts, `/v2/submit`, cron schedules, webhooks, chat messages) land in an ordered, persistent `SessionInbox`.
- **Idempotent Receipts**: Every side-effecting action records an idempotency key and receipt so crash recovery replays safely without double-executing external mutations.

```mermaid
flowchart LR
    IN["SessionInbox (TUI, Cron, Webhooks, Chat)"] --> CLAIM["Write-Ahead Claim (time_suspended, lease_expiry)"]
    CLAIM --> DISPATCH["Acquire Session Lease & Snapshot Git HEAD"]
    DISPATCH --> COG["Invoke Loop 2: Dual-Horizon Cognitive Loop"]
    COG -->|Suspended / Yielded| SUSP["Persist Checkpoint & time_suspended"]
    SUSP -->|Resume Signal / Timer| CLAIM
    COG -->|Completed| RCPT["Commit Idempotent Receipt & Release Lease"]
    RCPT --> EMIT["Publish /v2/events SSE & Trigger Loop 5 (if idle)"]
```

---

### Loop 2: Dual-Horizon Cognitive Loop

The Dual-Horizon Cognitive Loop separates **fast, cache-pinned execution** from **deliberate $H=2$ lookahead planning**, preventing unnecessary reasoning-token burn on straightforward steps while catching loops and dead ends early.

- **Fast Cache-Pinned Inner Loop**: Keeps the system prompt, tool definitions, and working prefix immutable; injects new observations only as trailing deltas to preserve KV-cache hits.
- **Stall / Impasse Monitor**: Tracks repeated tool errors, oscillating edits, unchanged diffs, and token-budget velocity on the Blackboard `Progress/Stall Ledger`.
- **$H=2$ Lookahead Escalation**: When the Stall Monitor trips (or task complexity crosses threshold), the loop escalates to a 2-step lookahead planner that evaluates candidate branches before committing tools.
- **Stop-Hook Verification Gate**: Before returning control to the user, `Stop` hooks verify that required checks (tests, lint, diff cleanliness, receipt completeness) actually passed.

```mermaid
flowchart TD
    START["Load Immutable Prefix + Trailing Deltas"] --> INNER["Fast Cache-Pinned Inner Loop (H=0/1)"]
    INNER --> EXEC["Dispatch Tools via Loop 3"]
    EXEC --> MON{"Stall / Impasse Monitor"}
    MON -->|Healthy Progress| DONE{"Model Signals Done?"}
    MON -->|Stall / Error Loop Detected| ESC["Escalate to H=2 Lookahead Planner"]
    ESC --> PLAN["Update Blackboard Plan & Branch"]
    PLAN --> INNER
    DONE -->|No| INNER
    DONE -->|Yes| GATE{"Stop-Hook Verification Gate"}
    GATE -->|Checks Failed| INNER
    GATE -->|Verified| EXIT["Return Turn Result & Receipt"]
```

---

### Loop 3: Streaming Concurrent Execution Loop

The Streaming Concurrent Execution Loop executes tool calls as soon as they stream from the provider, without waiting for the full completion token, while enforcing strict isolation between concurrent readers and writers.

- **3-Lane Tool Dispatch**:
  - **Lane A (Read-Only / Pure)**: Parallelized immediately (`fs.read`, `grep`, `tools.search`, `output.read`).
  - **Lane B (Scoped Mutators)**: Serialized per path lease or isolated into separate Git worktrees (`fs.write`, `fs.edit`, `code.execute`).
  - **Lane C (Exclusive / Destructive / External)**: Serialized globally behind safety lattice + approval broker (`bash` mutating, external MCP writes, GUI actions).
- **Worktree / Conflict Isolation**: Concurrent writer subagents receive dedicated Git worktrees and Blackboard path leases so edits never collide mid-turn.

```mermaid
flowchart LR
    STREAM["Provider Token Stream"] --> PARSE["Incremental Tool-Call Parser"]
    PARSE --> CLASS{"Classify Tool Lane"}
    CLASS -->|Lane A: Read-Only| LA["Parallel Read Pool (Read Cache + CAS)"]
    CLASS -->|Lane B: Scoped Mutator| LB["Path Lease / Git Worktree Queue"]
    CLASS -->|Lane C: Exclusive / External| LC["Safety Lattice + Approval Gate -> Serial Exec"]
    LA --> SPILL["Windowed ACI + CAS Spill (output.read)"]
    LB --> SPILL
    LC --> SPILL
    SPILL --> DELTA["Append Trailing Delta to Loop 2"]
```

---

### Loop 4: Continuous Perception & Subsumptive Safety Loop

For desktop and browser automation, VIKRAM v3 runs a continuous perception loop paired with a **subsumptive Layer-0 reflex probe** that operates faster than any LLM round-trip.

- **4 FPS / Change-Gated Stream**: Captures Wayland frames via `grim -c -l 0` or browser DOM/viewport frames via CDP, forwarding deltas only when perceptual hash / damage regions change.
- **`<15ms` Layer-0 Reflex Probe**: Evaluates cursor targets, active window titles, protected URLs/fields (password managers, banking, terminals with sudo prompts), and kill-switch bounds in under 15 ms before any synthetic input event is emitted.
- **`Esc` / Mouse Preemption**: Any physical keyboard (`Esc`) or mouse movement immediately preempts synthetic control and transitions the session into **"Take Control"** human handoff mode.

```mermaid
flowchart TD
    CAP["4 FPS / Change-Gated Frame Stream (grim -c -l 0 / CDP)"] --> DIFF{"Damage / Change Gate"}
    DIFF -->|Unchanged| CAP
    DIFF -->|Changed| OBS["Emit Compact Observation to Cognitive Loop"]
    ACT["Pending Synthetic GUI / Browser Action"] --> PROBE{"Layer-0 Reflex Probe (<15ms)"}
    PROBE -->|Blocked: Protected Surface / Bounds| VETO["Hard Veto & Emit Safety Event"]
    PROBE -->|Human Input Detected: Esc / Mouse| PREEMPT["Preempt Agent -> Take Control Handoff"]
    PROBE -->|Clear| EMIT["Dispatch Input Event"]
```

---

### Loop 5: Sleep-Time Consolidation & Evolution Loop

When active sessions go idle (or on scheduled maintenance windows), the Sleep-Time Consolidation & Evolution Loop (`Dreamer`) distills raw episodic traces into durable semantic knowledge and compiles repeated workflows into verified skills.

- **`Dreamer` Memory Consolidation**: Scans recent episodic FTS5 logs and applies `Mem0`-style `ADD / UPDATE / DELETE` mutations to the Semantic Temporal Knowledge Graph while applying ACT-R decay and TTL purges.
- **`skill.compile` + Sandbox Eval**: Identifies recurring multi-step tool trajectories, compiles them into deterministic scripts/templates, and runs them against an empirical sandbox evaluation suite.
- **Canary Quarantine**: Newly compiled or updated skills enter a canary tier; live pass-rate telemetry monitors real-world invocations and automatically quarantines any skill whose pass rate regresses below threshold.

```mermaid
flowchart LR
    IDLE["Session Idle / Cron Window"] --> DRM["Dreamer: Scan Episodic FTS5 Logs"]
    DRM --> MEM0["Mem0 Operations: ADD / UPDATE / DELETE Semantic KG"]
    MEM0 --> DECAY["ACT-R Decay & TTL Purge"]
    DRM --> TRAJ["Detect Recurring Tool Trajectories"]
    TRAJ --> COMP["skill.compile -> Candidate Skill"]
    COMP --> EVAL{"Empirical Sandbox Eval Gate"}
    EVAL -->|Fail| REJECT["Discard / Log Failure"]
    EVAL -->|Pass| CANARY["Deploy to Canary Tier"]
    CANARY --> TELEM{"Live Pass-Rate Telemetry"}
    TELEM -->|Healthy| PROMOTE["Promote to Active Skill Registry"]
    TELEM -->|Regression| QUAR["Automatic Quarantine & Fallback to SKILL.md"]
```
