# 05 — Complete 20-Item Decision & Lifecycle Playbook

This playbook is the canonical operational reference for deciding **when to invoke, create, reuse, update, upgrade, or delete** every primitive in VIKRAM v3.

---

## Part A: The 20-Item Decision Playbook

### 1. Planning
- **What it is**: Maintaining a structured `Plan` DAG and acceptance criteria on the SQLite WAL Blackboard.
- **Rule**: Keep plans lightweight and living; update `plan_rev` only when scope, dependencies, or assumptions change.

### 2. Thinking
- **What it is**: Dual-horizon reasoning—fast cache-pinned execution ($H=0/1$) vs. $H=2$ lookahead escalation.
- **Rule**: Default to fast cache-pinned inner loop; reserve deep lookahead tokens for ambiguity, multi-file invariants, or impasse recovery.

### 3. When to Plan
- **Trigger**: Multi-file changes (>2 files), architectural/schema shifts, hive fan-out, or ambiguous acceptance criteria.
- **Skip**: Single-file typos, direct read-only queries, or deterministic one-command checks.

### 4. When to Think ($H=2$ Escalation)
- **Trigger**: Stall Monitor trips (2+ identical errors or oscillating diffs), high blast-radius mutations, or conflicting requirements.
- **Skip**: Routine tool chaining where the next deterministic step is unambiguous.

### 5. Hive
- **Use when**: Work cleanly decomposes into parallel read exploration or disjoint worktree edits with typed artifact handoffs (`plan`, `diff`, `receipt`).
- **Avoid when**: Tasks are tightly coupled on the same file or take fewer than 3 sequential turns.

### 6. Board (Blackboard)
- **Use when**: Any multi-step plan, subagent handoff, `Path Lease` acquisition, or stall tracking is active.
- **Rule**: Never coordinate subagents via unstructured prose when a Blackboard tuple (`Plan`, `Path Lease`, `Read Cache`) exists.

### 7. Agents (Ephemeral)
- **Use when**: Bounded exploration (KV-cache prefix fork, read-only) or isolated implementation (Git worktree writer).
- **Rule**: Enforce `max_depth` and tear down worktrees immediately after diff receipt merge.

### 8. Bots (Permanent)
- **Use when**: Long-lived, identity-bearing responsibilities (PR triage, scheduled repo health, chat channel assistant) running on `vikram serve`.
- **Rule**: Bots own their own `SessionInbox` and cron/webhook bindings; they delegate heavy coding bursts to ephemeral Agents.

### 9. Tool Calling
- **Use when**: Direct interaction with files, shell, or indexed APIs is required.
- **Rule**: Prefer Lane A parallel reads; rely on CAS `output.read` paging rather than re-running commands with wider greps.

### 10. Code Mode (`code.execute`)
- **Use when**: Filtering, aggregating, or transforming large multi-file outputs that would otherwise require >3 LLM tool round-trips.
- **Avoid when**: A single `fs.read` or `grep` suffices.

### 11. Skills (`SKILL.md` vs. `skill.compile`)
- **Use `SKILL.md`**: Playbooks requiring judgement, context adaptation, and human-readable guidance.
- **Use `skill.compile`**: High-frequency, deterministic multi-step workflows that pass the empirical sandbox eval gate.

### 12. Plugins (`wasmi`)
- **Use when**: Extending VIKRAM with third-party/custom deterministic capabilities requiring `Ed25519` trust, fuel caps, and capability leases.
- **Avoid when**: A declarative `SKILL.md` or local MCP server already covers the need.

### 13. Hooks (27-Point Lifecycle)
- **Use when**: Enforcing deterministic invariants (`PreToolUse` argument guards, `Stop` test/lint verification gates, audit logging).
- **Avoid when**: Probabilistic reasoning is required (use Cognitive Loop instead).

### 14. MCP
- **Use when**: Connecting to external tools/services (GitHub, Linear, databases, browsers) via Gateway-pooled `stdio` or Streamable HTTP.
- **Rule**: Always discover lazily via `tools.search` and grant attenuated capability leases to subagents.

### 15. Memory (4-Store Fabric)
- **Working**: Keep prefix immutable; append trailing deltas only.
- **Episodic (FTS5)**: Query past turns/receipts via `session.search`.
- **Semantic (Temporal KG)**: Let `Dreamer` consolidate facts (`ADD/UPDATE/DELETE`) with ACT-R decay.
- **Procedural**: Store verified skills with telemetry.

### 16. Perception & Computer Use
- **Use when**: Interacting with GUI apps or live browser flows where no CLI/API exists.
- **Rule**: Rely on 4 FPS change-gated capture, `<15ms` Layer-0 reflex probe, and immediate `Esc`/mouse "Take Control" handoff.

### 17. Core (Kernel / Runtime / Safety)
- **Rule**: All durability (`SessionInbox`, write-ahead claims), 4-layer safety (`deny > ask > allow` -> Bash AST -> `bwrap` -> classifier), and Git snapshots live exclusively in the Rust kernel. Never bypass them in surfaces or scripts.

### 18. Gateway (v2 Control Plane)
- **Rule**: All surfaces (`vikram` TUI, `vikram-desktop`, `/web`, Cron, Chat, ACP) connect exclusively via `/v2/submit`, `/v2/events` SSE, and JSON-RPC.

### 19. Time-Travel & Recovery
- **Use `/undo`**: Immediate single-turn rollback after an unwanted edit.
- **Use `/rewind`**: Multi-turn restoration to a clean Git snapshot + Blackboard state.
- **Use Write-Ahead Claims**: Automatic crash recovery on `vikram` / `vikram serve` restart.

### 20. Others (Cron, Webhooks, Chat Channels, ACP)
- **Cron / Heartbeats**: Periodic maintenance, `Dreamer` sleep-time runs, and monitoring bots.
- **Webhooks**: Event-driven triggers into `SessionInbox` with idempotency keys.
- **Chat Channels & ACP**: Remote/IDE frontends over Gateway v2—never separate agent runtimes.

---

## Part B: Primitive Lifecycle Matrices

### Matrix 1: Cognition, Coordination & Execution

| Primitive | When to Use | When to Create | When to Reuse | When to Update | When to Upgrade | When to Delete |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Plan (Board)** | >2 files, multi-step, or hive work | Start of complex task | Same goal across turns/resumes | Scope shifts or $H=2$ escalates | Add DAG dependencies / receipts | Task verified & closed |
| **Thinking ($H=2$)** | Impasse, high risk, ambiguity | Stall Monitor trips | N/A (ephemeral per impasse) | Re-plan on new error evidence | Escalate to Hive/Plan | Resolved; return to fast inner loop |
| **Agent (Explorer)** | Broad codebase/doc search | Need parallel read fan-out | Share Board `Read Cache` | Narrow query via trailing delta | Split into Hive if write needed | Immediately on receipt return |
| **Agent (Writer)** | Isolated code/file edits | Disjoint module implementation | Keep worktree for follow-up fix | Rebase on main `HEAD` | Merge into Hive workflow | After diff merged & verified |
| **Bot** | Always-on / scheduled role | Recurring external/repo workflow | Across all matching events | Tune prompt / cron / leases | Migrate v1 bot -> Gateway v2 | Channel/workflow decommissioned |
| **Hive** | Multi-role parallel mission | 2+ independent workstreams | Standardize topology template | Reassign Blackboard leases | Add typed artifact gates | Mission receipt committed |
| **Board** | Any active session | Auto-created per session | Shared across all actors | Atomic SQLite WAL transactions | Schema migration (`vikram doctor`) | Session archived & purged |

### Matrix 2: Capabilities, Extensions & Memory

| Primitive | When to Use | When to Create | When to Reuse | When to Update | When to Upgrade | When to Delete |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Tool (`ACI`)** | Atomic FS/shell/search op | New core kernel capability | Via `tools.search` & `Read Cache` | Tighten bounds / CAS spill | Add Lane A/B/C classification | Deprecated by safer/faster tool |
| **Code Mode** | Multi-step batch data ops | Ad-hoc per complex query | Save as `skill.compile` if repeated | Refine script inline | Promote to compiled skill | Single-turn; auto-disposed |
| **`SKILL.md`** | Repeatable guided workflow | New domain convention/SOP | Trailing-delta trigger match | Edit instructions on edge case | Compile via `skill.compile` | Obsolete or superseded |
| **`skill.compile`** | High-freq deterministic flow | `Dreamer` detects >=3 repeats | Direct invocation on match | Re-compile + re-run sandbox eval | Promote Canary -> Active | Quarantined & unrecoverable |
| **`wasmi` Plugin** | Untrusted/3P deterministic ext | Need sandboxed binary logic | Across workspaces via Gateway | Bump version + re-sign `Ed25519` | Tighten fuel/capability lease | Unmaintained or security-revoked |
| **Hook (27-pt)** | Mandatory lifecycle invariant | Policy/verification gap found | Workspace/global hook config | Adjust matcher / exit behavior | Move heavy logic to `wasmi` | Rule absorbed by core lattice |
| **MCP Server** | External API / SaaS / CDP | New external integration needed | Gateway-pooled across all clients | Refresh schema index (`tools.search`) | `stdio` -> Streamable HTTP + lease | Unused or replaced by native tool |
| **Memory (4-Store)** | Cross-turn/session recall | `Dreamer` `ADD` / turn log | FTS5 + Semantic KG retrieval | `Dreamer` `UPDATE` (`valid_to`) | Tune ACT-R decay / TTL | `Dreamer` `DELETE` / TTL purge |
| **Gateway v2** | Every surface & integration | Single daemon (`vikram serve`) | Shared by TUI, Desktop, Web, ACP | Rolling protocol versioned `/v2/*` | Migrate legacy v1 crates | Never (canonical control plane) |
