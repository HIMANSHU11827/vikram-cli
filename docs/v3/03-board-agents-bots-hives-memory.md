# 03 — Board, Agents, Bots, Hives & 4-Store Memory

VIKRAM v3 eliminates multi-agent merge conflicts, duplicate file reads, and context amnesia by separating **shared coordination state (Board)** from **execution actors (Agents, Bots, Hives)** and **long-term knowledge (4-Store Memory Fabric)**.

---

## 1. The Board (Blackboard)

The **Board** is a SQLite WAL-backed shared tuple space owned by the Rust kernel. Every actor in a session—primary loop, read explorers, worktree writers, and hooks—coordinates through atomic Blackboard transactions rather than ad-hoc message passing.

### Core Blackboard Tables

| Tuple / Table | Purpose | Concurrency & Lifetime |
| :--- | :--- | :--- |
| **Active `Plan`** | Current goal, milestones, DAG dependencies, and acceptance criteria. | Versioned (`plan_rev`); updated on $H=2$ escalation or user edit. |
| **`Progress/Stall Ledger`** | Per-step status, error signatures, retry counts, and token burn velocity. | Append/update per tool turn; read by Loop 2 Stall Monitor. |
| **`Path Leases`** | Exclusive write locks (`path_glob`, `holder_id`, `lease_expiry`) preventing concurrent edit races. | Atomic SQLite `BEGIN IMMEDIATE` acquisition; auto-expires on crash. |
| **`Read Cache`** | Short-TTL (`hash`, `mtime`, `cas_digest`) index of recently read files. | Shared across Lane A readers to avoid redundant disk/context reads. |
| **`Approval Rules`** | Session/workspace-scoped `allow` / `deny` / `ask` fingerprints. | Checked by Layer-1 policy lattice before `PreToolUse` / `bwrap`. |

```mermaid
flowchart TB
    subgraph BOARD["SQLite WAL Blackboard"]
        PLAN["Active Plan (DAG + Acceptance)"]
        LEDGER["Progress / Stall Ledger"]
        LEASE["Path Leases (TTL + Holder)"]
        RCACHE["Short-TTL Read Cache"]
        RULES["Approval Rules"]
    end

    MAIN["Primary Cognitive Loop"] <--> BOARD
    READER["Read Explorer (KV-Fork)"] -->|Read-Only + Cache| RCACHE
    WRITER["Worktree Writer"] -->|Acquire Path Lease| LEASE
    MON["Stall Monitor"] -->|Inspect Errors| LEDGER
```

---

## 2. Agents vs. Bots vs. Hives

VIKRAM v3 draws a strict architectural boundary between short-lived **Agents**, long-lived **Bots**, and coordinated **Hives**:

| Dimension | Ephemeral Agents | Permanent Bots | Collaborative Hives |
| :--- | :--- | :--- | :--- |
| **Lifetime** | Single task / turn-bounded | Persistent across sessions (`vikram serve`) | Multi-agent topology for a bounded mission |
| **State** | Stateless outside session + Board | Own `SessionInbox`, cron triggers, memory namespace | Shared Blackboard `Plan` + typed handoffs |
| **Isolation** | KV-cache prefix fork (readers) or Git worktree (writers) | Dedicated workspace/channel identity | Disjoint path leases + worktrees per writer |
| **Depth Cap** | Strictly bounded recursion depth (`max_depth`) | Invokes ephemeral Agents as needed | Coordinator + specialized workers (fan-out/fan-in) |

### Ephemeral Agents: Read Explorers vs. Writers
- **Read Explorers (KV-Cache Prefix Forking)**: When spawning read-only research/search subagents, the kernel forks from the parent's immutable KV-cache prefix and attaches a narrow trailing task prompt. Explorers share the Blackboard `Read Cache` and cannot acquire write `Path Leases`.
- **Writers (Git Worktrees)**: Any subagent that mutates files receives an isolated Git worktree (`git worktree add`) and explicit Blackboard `Path Leases`. On completion, the writer emits a typed diff/patch receipt; the coordinator verifies and merges cleanly without dirtying the main working tree mid-flight.
- **Depth Caps**: Subagent spawning enforces a hard `max_depth` and fan-out budget to prevent runaway recursive delegation.

### Collaborative Hives & Typed Artifact Handoffs
Hives coordinate multiple specialized agents (e.g., Researcher -> Implementer -> Verifier) using **typed artifact handoffs** stored in CAS and referenced on the Board—never raw prose dumps:

1. **Plan Doc** (`artifact.plan`): Structured steps, target files, invariants, and verification commands.
2. **Diff / Patch Bundle** (`artifact.diff`): Worktree commit range + touched file manifest + CAS diff handle.
3. **Test & Verification Receipt** (`artifact.receipt`): Exact command, exit code, duration, and CAS log handle.

---

## 3. The 4-Store Memory Fabric

VIKRAM v3 organizes memory into four distinct stores with explicit write paths, decay rules, and cache-safety guarantees:

```mermaid
flowchart LR
    TURN["Active Turn"] --> W["1. Working Memory (Immutable Prefix + Trailing Deltas)"]
    TURN -->|Turn End| E["2. Episodic Store (SQLite FTS5 Transcripts & Receipts)"]
    E -->|Loop 5: Dreamer| S["3. Semantic Store (Temporal KG + ACT-R Decay + TTL)"]
    E -->|Loop 5: skill.compile| P["4. Procedural Store (Compiled Skills + Eval Telemetry)"]
    S -->|Trailing Delta Retrieval| W
    P -->|Lazy Trigger / tools.search| W
```

| Store | Backing Engine | Contents | Retention & Cache Behavior |
| :--- | :--- | :--- | :--- |
| **1. Working** | In-memory + Session log | Immutable system/tool prefix + append-only trailing deltas | Preserves provider KV-cache hits; compacted only at explicit thresholds. |
| **2. Episodic** | SQLite FTS5 | Turn transcripts, tool receipts, error signatures, `/undo` markers | Indexed for fast lexical/BM25 retrieval (`session.search`). |
| **3. Semantic** | Temporal Knowledge Graph | Entities, relations, validity intervals (`valid_from`, `valid_to`), user preferences | Consolidated by `Dreamer` (`ADD/UPDATE/DELETE`); ranked by ACT-R activation decay; expired facts purged by TTL. |
| **4. Procedural** | Skill Registry + CAS | `SKILL.md` templates and `skill.compile` verified artifacts | Gated by empirical sandbox evals and live pass-rate canary quarantine. |

### Sleep-Time Consolidation (`Dreamer`)
During idle windows (Loop 5), `Dreamer` processes newly landed Episodic records:
1. Extracts candidate facts, project conventions, and architectural decisions.
2. Executes `Mem0`-style **`ADD` / `UPDATE` / `DELETE`** operations against the Semantic Temporal KG (superseding stale facts with `valid_to` timestamps rather than silently contradicting them).
3. Recomputes ACT-R recency/frequency activation scores and purges expired TTL entries.
