# Core Concepts

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

VIKRAM is multi-user and multi-entity. These definitions are the vocabulary used across
the codebase, CLI, TUI and documentation.

## User

A human account (`users` table). Users never share private data. Sessions carry `user_id` and
`profile_id` columns, entities carry `owner_user`/`profile_id`, and `active_identity` records the
last selected user/profile. The runtime memory table is the exception: it has no user column and is
separated only by a free-form `scope` string (see [memory.md](memory.md)).

## Profile

One working context of a user (`profiles` table). Preferences and conversations belong to the
profile, never the account as a whole. A user may have multiple profiles.

## Main Agent (Vikram)

The primary orchestrator and a personal AI assistant with a personality. Owns its own context files
(SOUL/INSTRUCTIONS/MEMORY/TOOLS.md). Receives user requests and decides: respond directly,
delegate to a sub-agent, invoke a bot, or run a Hive team.

**Target class: the companion.** A voice-first AI that knows the user as a person and acts on
their behalf without being briefed. This is not a chatbot with tools, and not an Alexa-class skill
router; the distinction, the acceptance criteria and the remaining gap are in
[`companion-class.md`](companion-class.md). Vikram is aiming at the class, not claiming it.

## Agent (sub-agent)

A delegated worker. Owns its own context files. Works under a parent agent on a specific task, in
its own execution context and under a capability scope computed at spawn as the intersection of the
parent's envelope and the brief's asks — a child can never hold more than its parent. Reports back
to its parent.

## Bot

A dedicated-purpose AI assistant (e.g. a coding bot). Owns its own context files and tickets. Works
independently by default; it does not automatically join hives or read other bots' Tickets.

## Hive

A group chat of agents/bots/mixed. Hive is **not** an entity itself; it is a collaborative team.
Members share an authorized team conversation and can discuss, delegate, share findings and
coordinate. Supports parallel and sequential execution.

## Team (roster)

A reusable roster of member entity ids (JSON at `~/.vikram/hive-roster.json`, managed by
`HiveRosterManager`; the store also mirrors it in `hive_rosters` / `hive_roster_members`). A Hive
may reference a roster; rosters are saved and reused.

## Ticket

One persistent unit of work. Carries the original request, owner, participants, permissions,
conversation (messages), assignments, progress, execution history, reports, follow-ups and
final result. Shared by Hive teams, independent bots and sub-agents through one engine.

## Session

A live conversation. Owns messages (journaled), turn state, tokens, cwd, model, agent binding,
project association, title provenance, and status (active/archived).

## Entity

A stored AI identity: main agent, agent or bot. Keeps `name` (identity), `title` (responsibility),
`role` (type baseline), `specialization`, `description`, `status` as separate fields. Titles are
descriptive metadata, never permissions.

## Permission / Posture

Deny-first policy with a non-widenable mandatory floor. Postures (ask, edit-ok, plan, smart,
unattended, yolo, allow-list) decide what to do with a prompt; the floor is never overridden. In the
default `ask` posture, reads, in-workspace writes, and ordinary in-workspace commands run without a
prompt; the command denylist and network writes still ask (and are denied in `unattended`).

## Memory

SQLite-backed, with hybrid recall — BM25 over FTS5, token overlap, recency, importance, and
local-embedding cosine when an embedder is available — fused per turn under a token budget. The
runtime store is one shared table separated by a free-form `scope`; per-turn recall is confined to
host-controlled scopes (`global` plus the current session id).

## Journal

Append-only, per-session sequence of records (messages, tool calls/results, policy
decisions, approvals, status, compaction, cancellation, activity, hook decisions, verify
evidence). Records with an outside effect carry an idempotency key, which is what makes crash
recovery safe.
