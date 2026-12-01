# Delegation graphs and performance-driven routing

> Design for `CONTINUE.md` P0 item 4. Verified against the source tree; line refs are current as of this revision.

## 1. Current state — what delegation actually does today

There are **four disjoint delegation mechanisms**, none of which forms a graph:

### 1.1 Workers (`spawn_worker`) — orchestrator sub-tasks

`crates/vikram-runtime/src/orchestrator.rs`

- `WorkerRecord` (line 257): `id`, typed `WorkerBrief` (objective, output_format, tool_allowlist, file_scope, boundary, optional `model`/`effort`, `acceptance_criteria`, `verify_command`), `scope: CapabilityScope`, `session`, `parent` (session id), `depth`, `status`, `attempts`, `max_turns`, `artifact`, `notes` (worker mailbox), `heartbeat_ms`, `verify_retried`.
- `WorkerStatus` (line 213): `Running | Partial | Done | Degraded | Cancelled`; `settled()` = not Running/Partial.
- `spawn_worker` (line 1321): enforces `depth = parent.depth() + 1 ≤ policy().max_delegation_depth()` (default **3**, `crates/vikram-policy/src/lib.rs:1093`; the policy floor also vetoes `ActionKind::Delegate` past the limit at line 1114). Child gets a fresh session, narrowed capability scope (`CapabilityScope::narrowed`, line 1341), lineage via `store.set_session_lineage` (line 1371), brief rendered as a `Role::System`/`Trust::Host` message — never the parent's transcript. `brief.model` overrides, else inherits the parent's live model (line 1374).
- Retry/verify: one automatic retry on failure, one verify-command resume (`claim_verify_retry`, line 499), then `Degraded` with reassignment-or-forgone.
- Results cross as **artifacts**, not transcripts: `worker.collect` (line 620) reads the artifact row by id.
- Sibling communication: `worker.note`/`worker.notes` (`crates/vikram-runtime/src/tools/worker_note.rs`) — a durable one-shot mailbox on the recipient's worker row; author is the calling session, not an argument.
- Resume: `worker.resume` → `RuntimeHandle::resume_worker` (line 1439) → `resume_partial_turn` — only `Partial` workers resume; the session and transcript are kept.
- Persistence: `workers` table (`crates/vikram-store/src/lib.rs:5262`) — one row per worker id, `record` is the serialized `WorkerRecord` JSON plus indexed `session`/`parent`/`status`/`attempts` columns (`crates/vikram-runtime/src/worker_store.rs`). `load_workers` (orchestrator.rs:712) restores partials at boot.

### 1.2 Bot delegation (`spawn_agent`, `hive.delegate`, `bot.run`)

`crates/vikram-runtime/src/runtime.rs:5589` — `RuntimeHandle::spawn_agent(profile: BotId, task, parent_session)`:

- Same depth floor (line 5598), one run per bot (line 5608), `DelegationStart` hook can refuse (line 5628).
- Creates a child session titled `"<Bot> — <task subject>"`, sets `bot`, `parent`, `depth`, lineage (`set_session_lineage`, line 5662), injects a **delegation brief** via `compaction::delegation_brief` bounded by `context.delegation_budget_tokens` (line 5665) — a summary of decisions/files/open errors, not the transcript.
- Emits `ActivityKind::Delegated` on the parent's transcript (line 5709) and an `agent_lifecycle` pipeline stage (line 5721).

`hive.delegate` (`crates/vikram-runtime/src/tools/hive_roster.rs:166`): records the task on the roster, then fans out to **every roster member** (or one `agent=` target) via `spawn_agent` — capped at `MAX_DELEGATION_TARGETS = 8` (line 164). Every member gets the **same task string**; there is no per-member subtask decomposition and no result collection — fire and forget.

`bot.run` (line 548): same `spawn_agent` path for a single named bot.

### 1.3 Hive group chat (`hive_run`)

`runtime.rs:6402` — participants are `entities` rows; `hive_run(hive, initial, parallel)` appends the prompt to `hive_messages`, then each participant answers from a budgeted transcript tail. `parallel=true` spawns all `collect_one` futures concurrently on a shared snapshot; `false` runs them sequentially seeing prior replies. **One model for all participants** (`model` captured once at line 6447). Outcomes are recorded as `hive_lessons` rows (`task_id` = hive id, `pattern` = `hive_run:parallel|sequential`, lines 6737–6761), which ride into later runs' system prompts.

### 1.4 Tickets / assignments

`crates/vikram-runtime/src/tickets.rs` + store tables `tickets`, `ticket_participants`, `ticket_messages`, `ticket_events`, `assignments` (`vikram-store/src/lib.rs:5178–5257`). `TicketRow.parent_ticket` and `AssignmentRow.parent_assignment` already form **implicit trees**; `strategy` is a free-text column on both (store lines 5190, 5239; `create_hive_ticket` accepts `single|parallel|sequential|specialized` per `docs/agents.md:86`). `complete_assignment` posts a `[report]` message back to the parent ticket (tickets.rs:551–582). **Nothing schedules on these edges** — `docs/agents.md:88` states it plainly: "nothing inside the ticket engine decides who works next."

### The gap, stated precisely

Edges exist in four different storage dialects (session lineage columns, `workers.parent`, `tickets.parent_ticket`, `assignments.parent_assignment`, plus JSON-file roster membership) and are never joined into one view. There is no node that "is" an agent across mechanisms — a `BotId`, an `entities` row, a `WorkerId`, and a hive participant key are four different identity spellings for overlapping things.

## 2. Proposed delegation graph model

### 2.1 Nodes

| Node kind | Identity | Where it lives today |
|---|---|---|
| `main` agent | `"main"` literal / entity kind `main` | `entities` table (`lib.rs:5015`) |
| Agent/bot | `BotId` / `EntityId` | `bots` table (`lib.rs:4943`), `entities` table |
| Worker | `WorkerId` | `workers` table (`lib.rs:5262`) |
| Hive | `HiveId` (group chat) / roster name (`HiveRosterId`) | `hive_sessions` (`lib.rs:5045`) / `~/.vikram/hive-roster.json` |

Unification recommendation: **the graph key is the entity/bot id where one exists** (`bot:<id>`, `agent:<name>`, `hive:<id>` — the same key space `ticket_participants.participant_key` already uses, `tools/tickets.rs:35–49`), with `WorkerId` and `SessionId` as secondary node attributes, not primary keys. A worker spawned by a session that has a bot is attributed to that bot.

### 2.2 Edges

Three edge types, matching what the mechanisms already record:

- **`delegates-to`** — created at `spawn_agent` / `spawn_worker` / `hive.delegate` / `bot.run`. Sources: `sessions.parent` + depth (via `set_session_lineage`), `workers.parent`, `ticket_events` (`delegation` kinds), and `ActivityKind::Delegated` journal rows.
- **`depends-on`** — `tickets.parent_ticket`, `assignments.parent_assignment`, and (future) explicit ordering on `strategy=sequential` tickets.
- **`reports-to`** — the inverse of `delegates-to`: worker→parent session, assignment→ticket owner, hive participant→hive coordinator. Already implicit; the graph just names it.
- **`member-of`** — hive roster membership and `hive_participants` rows.

### 2.3 Lifecycle

Edges are born at spawn/delegate and settle when the child settles. Node lifecycle is **already defined per mechanism** and should not be re-invented: `WorkerStatus`, `BotState`, ticket/assignment status, hive state. A graph edge's state is derived: `open` while the child is `Running`/`assigned`/`in_progress`, `settled` on `Done`/`completed`/`closed`, `failed` on `Degraded`/`failed`/`cancelled`.

### 2.4 Persistence — derive first, table second

**Do not create a `delegation_edges` table in phase 1.** Every edge kind already has a durable row; a graph is a *projection*:

- `delegates-to` ← `workers.parent` + `workers.session`, `sessions` lineage (parent/depth columns written by `set_session_lineage`), `ticket_events` payload.
- `depends-on` / `reports-to` ← `tickets.parent_ticket`, `assignments.parent_assignment`, `ticket_participants`.
- `member-of` ← `hive_participants` table **and** `~/.vikram/hive-roster.json` (note: roster JSON is *not* in the store — `hive_roster.rs:69`; legacy `hive_rosters`/`hive_roster_members` tables exist only in an old-DB migration at `lib.rs:5942–5945`).

A single read function — e.g. `Store::delegation_graph(scope)` or a runtime-side assembler — joins these into `Vec<DelegationEdge { from, to, kind, state, created_ms, settled_ms }>`. If a later phase needs edges that aren't derivable (e.g., a declared-but-not-yet-run dependency, or roster membership moved into the store), add one table then:

```sql
CREATE TABLE IF NOT EXISTS delegation_edges (
    id TEXT PRIMARY KEY,
    from_key TEXT NOT NULL,   -- bot:<id> | agent:<name> | worker:<id> | hive:<id> | session:<id>
    to_key   TEXT NOT NULL,
    kind     TEXT NOT NULL,   -- delegates_to | depends_on | reports_to | member_of
    state    TEXT NOT NULL DEFAULT 'open',
    payload  TEXT NOT NULL DEFAULT '{}',
    created_ms INTEGER NOT NULL,
    settled_ms INTEGER
);
```

## 3. Performance-driven routing

### 3.1 What exists

- **`experiences` table** (`vikram-evolution/src/store.rs:1357`): `agent_id`, `task_category`, `outcome` (`success|failure|partial`), `tools_used`, `errors`, `corrections`, `feedback`, `reusable`, `sensitivity`, `metadata` JSON.
- **Producer**: `learning.rs:895–917` (`record_and_reflect`) — `agent_id` = `session.bot()` or `"main"`; `task_category` = leading segment of the first tool name (`task_category()` at `learning.rs:2351`, e.g. `fs.read`→`fs`); `metadata` carries `session`, `model` (`routing::META_MODEL`), `verification`, `context`, `config`.
- **Model routing**: `vikram-evolution/src/routing.rs` — `score_models`/`best_model` rank **models** per `task_category` by success rate with a `min_samples` gate. Consumed by `routed_model` (`turn.rs:5790`): lists the agent's own experiences (`agent_id` = bot id or `"main"`, so **per-agent scoping already exists**), picks the category of the session's most recent experience, and `build_completion_request` (`turn.rs:5661–5691`) uses the winner only when the session has no explicit model, validated against the endpoint's served-model list.
- **Per-agent aggregates**: `metrics.rs` `performance_stats(PerformanceDimension::Agent | Category)` (line 598) already computes per-agent and per-category success/failure/partial counts, `avg_duration_ms`, `top_errors`, `tool_usage`. `agent_trends` (line 723) tracks per-agent improvement over windows.
- **Gaps**: `metadata.duration_ms` and `metadata.tokens_used` are defined constants (`metrics.rs:50,53`) but **`experience_metadata` never writes them** — latency/cost signals are currently unrecorded. Token usage *is* recorded per session in the `usage` table (`vikram-store/src/lib.rs:4983`, keyed by session+model) and can be joined via `metadata.session`.

### 3.2 The routing decision this design adds

Two distinct routing problems, keep them separate:

1. **Model routing** (exists): category → best model, per agent's own experience. No change needed except richer metadata.
2. **Agent routing** (new): task category → best *agent/bot/entity* to delegate to. Implement as a sibling of `score_models` in `vikram-evolution/src/routing.rs`:

```rust
pub fn score_agents(experiences: &[Experience], category: &str) -> Vec<AgentScore>
// AgentScore { agent: String, samples, successes, rate, last_ms, avg_duration_ms? }
```

Same ranking discipline as `score_models` (rate desc → samples desc → recency), same `min_samples` gate (`ROUTED_MODEL_MIN_SAMPLES = 5`, `turn.rs:5780`). Input is `experience.list(None, N)` filtered by category — agent identity is already the `agent_id` column; no schema change.

**Consumers, in order of leverage:**

- `hive.delegate` with `agent` omitted: instead of "every member gets the task," score roster members for the task's category and delegate to the top scorer(s). Needs a category for the task *before* it runs — see §3.3.
- `bot.run` / a future `delegate.choose`: same scorer over `bot.list`.
- `ticket.assign`: when staffing an assignment, pick `assignee_key` by score for the ticket's `kind` (reuse `kind` as the category — it's already a free-form string producers choose).
- Worker spawn: a `WorkerBrief` has no agent identity (workers are anonymous sessions); per-agent routing applies to bot/entity delegation, not workers. Honest scoping note.

### 3.3 The category problem (the hard part)

Today `task_category` is derived **post-hoc from the first tool used** — it describes what the turn *did*, not what was *asked*. For pre-dispatch routing we need a category *before* the agent runs. Options, cheapest first:

1. **Declared category**: add optional `category` to `hive.delegate`/`bot.run`/`ticket.create` args; default `"general"`. Producers that declare get routed; undeclared accumulate under `"general"` (useless for routing but harmless). Small, honest, opt-in.
2. **Request-text classifier**: keyword/embedding match against known categories. Deferred — no classifier infrastructure exists and a bad guess is worse than none.
3. **Write the real category at record time**: when a delegated session's experience is recorded, `agent_id` is already the bot; additionally stamp `metadata.delegation = {parent_session, worker_id?, ticket_id?}` so performance can later be sliced by *who delegated to whom* — this is the join key between the graph and the routing tables, and it costs one metadata field in `experience_metadata`/`record_and_reflect`.

### 3.4 Signal enrichment (small, independent increment)

In `experience_metadata` (`learning.rs:1080`) add:

- `metadata.duration_ms` — turn wall time (producer has it; `TurnGrowth`/turn timing exists).
- `metadata.tokens_used` — from the `usage` row the turn already writes.
- `metadata.worker` / `metadata.parent_session` / `metadata.ticket` — graph join keys.
- `metadata.model` — already written (line 1112).

Then `performance_stats`'s `avg_duration_ms` and `avg_tokens` stop being `None`, and a composite score (success rate penalized by duration/cost) becomes possible without new tables.

## 4. Phased rollout

**Phase 1 — see the graph, score the agents (small):**
- Graph projection read path (SQL joins over `workers`, `sessions` lineage, `tickets`, `assignments`, `hive_participants`) exposed as a `vikram graph`/`graph.show` read — no writes, no behavior change.
- `score_agents`/`best_agent` in `vikram-evolution::routing` + tests mirroring `routing.rs` tests.
- `experience_metadata` writes `duration_ms`, `tokens_used`, `session` (exists), `delegation` edge keys.
- `hive.delegate`/`bot.run` accept optional `category`; when `agent` omitted on `hive.delegate`, pick top-scoring member if any member clears `min_samples`, else current all-members fan-out. Falls back cleanly — routing is advisory, never a refusal.

**Phase 2 — routing consumes tickets:**
- `ticket.assign` (and the daemon's workflow fan-out) chooses assignee by `score_agents` for `ticket.kind`.
- `strategy=sequential` tickets actually order `parent_assignment` chains: an assignment becomes `pending`→`assigned` only when its parent completes (a real `depends-on` edge with a gate).
- `reports-to` rollup: parent ticket/worker sees child outcomes in `ticket_events` (partially exists via `[report]` messages).

**Phase 3 — the full vision:**
- Migrate `hive-roster.json` membership into store tables (`hive_rosters`/`hive_roster_members` already exist as legacy schema) so roster edges share the store's transactional guarantees.
- Composite scoring (success × latency × cost) once `duration_ms`/`tokens_used` have real producers.
- Declared `depends-on` edges on tickets (DAG tickets), graph-aware scheduling in the daemon.
- Cross-agent model routing: pick `(agent, model)` jointly — the routed model today is chosen per agent's own category record, which already approximates this; a joint table is only justified if per-agent model preferences diverge observably.

## 5. Honest limits

- **No executor.** The graph is a record and a router, not a scheduler. `depends-on` edges in phase 1–2 gate *ticket assignments* only; nothing makes a worker wait on a sibling's artifact except what the model chooses to do with `worker.collect`.
- **Category granularity is the ceiling.** `task_category` is a tool-family string (`fs`, `verify`, `conversation`) or a declared label — coarse. "Which agent is best at refactors" is not expressible; routing quality is bounded by how well categories discriminate.
- **Per-agent ≠ per-model.** A bot's experience conflates persona (soul, role, tool access, context files) with the model it ran on. Score_agents measures "this agent, as configured," not "this model." That may be the right unit — a bot *is* its configuration — but don't claim model-level conclusions from it.
- **Sample starvation.** `min_samples = 5` per (agent, category) means the long tail never routes; cold-start behavior must stay "delegate as today."
- **Star-shaped hive fan-out.** `hive.delegate` gives every target the identical task; there is no subtask decomposition, so `delegates-to` edges from one call are parallel siblings, never a tree. Building real trees requires the model (or a planner) to emit per-member briefs — a prompt/tool-surface change, not just plumbing.
- **Roster JSON is not transactional.** `hive-roster.json` writes are atomic-rename but live outside the store; roster edges won't join cleanly with store-backed edges until phase 3 migration.
- **Security boundary unchanged.** Routing selects *who runs*; it must never widen capability. `CapabilityScope::narrowed` (orchestrator.rs:1341) and the `max_delegation_depth` floor remain the enforcement — performance data is advisory input to a decision the policy machine still gates (`ActionKind::Delegate`, `SideEffect::LocalMutation`, `Trust::Model` on every delegation tool).
- **Worker anonymity.** `WorkerRecord` has no agent/bot identity — a spawned worker's experiences record under the *parent session's* bot or `"main"`, so worker-level performance is currently invisible to `score_agents`. If worker attribution matters, `agent_id` on the worker's experiences needs the worker id or a declared persona — a producer change, flagged for phase 2.
