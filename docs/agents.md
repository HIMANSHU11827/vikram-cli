# Agents, Bots & Hive

**Partial** — the delegation machinery (entities, bots, hive rosters, tickets, `spawn_agent`, `hive_run`, hive messaging) is real and wired to the runtime; the "personal assistant, virtually present, like family" description is intent, not a shipped capability.
> Verified against `101895d` on 2026-11-27.

## What exists

### Main agent

One per profile, addressed as `main`. It runs the normal turn loop with the full tool registry
under the policy gate. Its persona comes from context files on disk.

*Intent, not behaviour:* the main agent is meant to be a personal assistant with a real
personality — a friend and family member, private to the user while supporting a small circle,
honest and direct. The architecture supports that; no test or feature in this tree measures
"friend and family member", and none should be described as achieved.

### Agent (sub-agent)

Delegated worker under a parent agent. Owns identity, title, role, specialization,
description, status and its own context files/memory. Works in its own execution context
and reports back to the parent. Does not automatically collaborate with other sub-agents.

Created with `RuntimeHandle::spawn_agent(profile: BotId, task, session: SessionId)`
(`crates/vikram-runtime/src/runtime.rs:4904`) — the third argument is the **parent** session; the
child session is created inside. Depth is checked against the policy's delegation limit, and a bot
with a run already in flight is refused rather than silently replaced.

### Bot

Dedicated-purpose AI assistant (e.g. coding bot). Owns its own context files. Works
independently by default; manages its own Tickets. No automatic bot-to-bot access.
Stored in the `bots` tables and the `bots.rs` module.

### Hive

Group chat of agents/bots/mixed. Not an entity. Members share an authorized team
conversation; supports parallel, sequential and specialized collaboration. Persisted
through `HiveManager` (`hive_sessions`, `hive_participants`, `hive_messages`).

### Team

Reusable group configuration — a roster of member entity ids (`HiveRosterManager`, JSON at
`~/.vikram/hive-roster.json`).

### Assignment

A unit of work assigned to an agent/bot within a Ticket. Linked to the parent Ticket.
Status: pending/assigned/in_progress/completed/failed/cancelled/blocked.

### Ticket

See `docs/tickets.md`. One persistent unit of work shared by all three participant
types through one engine.

## Lifecycle and the methods that drive it

- Main agent receives request → responds directly / delegates (sub-agent) / invokes bot /
  runs Hive.
- Sub-agent: `RuntimeHandle::spawn_agent(parent_session, bot, task)` creates a dedicated
  session and runs a turn.
- Hive: `RuntimeHandle::hive_create` + `hive_add_participant`, then `RuntimeHandle::hive_run`
  (`crates/vikram-runtime/src/runtime.rs:6245`) runs the roster — it is what `vikram hive run
  <id> <message> [--parallel]` calls (`crates/vikram-cli/src/main.rs`). Each participant's system
  context carries the hive's `HIVE.md` charter and `TEAM.md` roster notes
  (`$VIKRAM_HOME/users/<owner>/hives/<hive-id>/TEAM.md`; see `docs/context.md`). For a roster-based
  fan-out from a session use `hive_roster_delegate`.
- Bot: invoked via entity; owns its own Tickets.

## What works end to end

- `vikram entities`, `vikram bots`, `vikram hive`, `vikram tickets` all reach the same store.
- `hive.delegate`, `hive.add_member`, `hive.remove_member`, `bot.create`, `bot.run`, `bot.list`,
  `bot.show` and the rest are registered agent tools
  (`crates/vikram-runtime/src/tools/hive_roster.rs`) and call the same handle methods the CLI does;
  `hive.delegate` and `bot.run` really call `spawn_agent`. There is no `agent.*` tool family —
  `agent` is a reserved prefix, not a surface.
- Worker bookkeeping tools (`worker.note`, `worker.notes`, `worker.resume`) exist for spawned
  workers; `worker.resume` refuses a finished worker and lists the ones that can be resumed.
- `ticket.create`/`ticket.list`/`ticket.show`/`ticket.message` plus admin-gated staffing
  (`ticket.add_participant`, `ticket.remove_participant`, `ticket.assign`, `ticket.assignments`)
  give the model the ticket surface.

## What is partial

- **Autonomous orchestration.** `strategy` (`single`/`parallel`/`sequential`/`specialized`) is
  recorded metadata on a ticket. The daemon can fan a workflow job out to a team
  (`--job-mode workflow`, capped at 8 members), but nothing inside the ticket engine decides who
  works next.
- **Delegation graphs and performance-based routing** — Phase 1 built: `vikram graph` projects
  delegates-to/reports-to/depends-on/member-of edges from workers, session lineage, tickets,
  assignments and hive participants (`crates/vikram-runtime/src/delegation_graph.rs`); and
  `score_agents`/`best_agent` in `vikram-evolution::routing` ranks agents per declared
  `task_category`, which `hive.delegate` consults when `agent` is omitted (advisory — fan-out
  remains the fallback). Design + phases 2–3: `docs/delegation-graphs.md`.
- **Per-ticket retry state machine** does not exist beyond journal idempotency.

## Files

- `crates/vikram-runtime/src/orchestrator.rs` (workers, delegation, resume)
- `crates/vikram-runtime/src/hive_roster.rs` and `crates/vikram-runtime/src/tools/hive_roster.rs`
  (roster storage; hive/bot/agent tools)
- `crates/vikram-runtime/src/hive_chat.rs`
- `crates/vikram-runtime/src/bots.rs`
- `crates/vikram-runtime/src/tickets.rs`
- `crates/vikram-store/src/lib.rs` (bots, hives, tickets tables)

## Behaviour principles (every agent)

- **Compose before refusing.** The tool list is the capability list. If no direct tool fits,
  chain the ones that exist (search → open → read → act; fs → shell → verify;
  media → playback). A refusal without a named attempt is a behaviour bug, not a
  missing feature.
- **Answer in the shape of the ask.** "Play music" gets music, not a lecture about music.
  "Open X" opens X. Ask a question only when a required detail is genuinely ambiguous.
- **Never invent a capability or a result.** A tool exists only if it is in the registry;
  an action succeeded only if the tool result says so. When something fails at runtime,
  quote the command and the error line.
- **Persona lives in the agent's context files** (`SOUL.md`, `INSTRUCTIONS.md`,
  `TOOLS.md` under `~/.vikram/agents/<id>/`). An empty template produces generic,
  unhelpful behaviour — every agent gets a real identity, operating rules, and a tool map.
- **Every action goes through the policy gate** (`vikram-policy`, driven by the turn loop).
  No agent bypasses it; destructive actions ask first.
