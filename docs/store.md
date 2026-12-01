# Store — Durable SQLite State

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

`vikram-store` is the single durable substrate. SQLite (bundled, WAL, `PRAGMA foreign_keys = ON`).

## Tables

Created by `migrate()` in `crates/vikram-store/src/lib.rs`:

`sessions`, `bots`, `journal`, `session_compaction`,
`usage`, `users`, `profiles`, `entities`, `active_identity`, `hive_sessions`, `hive_participants`,
`hive_messages`, `projects`, `relations`, `relation_facts`, `session_workspaces`, `artifacts`,
`file_changes`, `tickets`, `ticket_participants`, `ticket_messages`, `assignments`, `ticket_events`,
`workers`, `kanban_cards`.

There is no `agents`, `teams`, `team_members`, `hive_rosters` or `hive_roster_members` table:
agents/bots are rows in `bots` plus `entities`, hive rosters live in the JSON
`HiveRosterManager` (`~/.vikram/hive-roster.json`), and the virtual `session_fts` index is
created alongside them. The runtime memory tables (`memory`, `memory_fts`, `memory_scopes`) are
created by `vikram-runtime/src/memory.rs`, not here.

## Key rows

`SessionRow`, `BotRow`, `HiveRow`, `HiveParticipantRow`, `HiveMessageRow`,
`UserRow`, `ProfileRow`, `EntityRow`, `ActiveIdentity`, `ProjectRow`, `SessionWorkspaceRow`,
`ArtifactRow`, `FileChangeRow`, `RelationRow`, `RelationFactRow`, `TicketRow`,
`TicketParticipantRow`, `TicketMessageRow`, `AssignmentRow`, `TicketEventRow`, `WorkerRow`,
`KanbanCardRow`, `UsageRow`, `UsageTotals`.

## Journal

Append-only per session: seq, ts_ms, kind, effect (idempotency key), payload.
`SqliteJournal` implements `JournalSink`. `replay_messages` rehydrates a session.

## Concurrency

One process, one `Arc<Mutex<Connection>>`. Transactions for multi-table writes. Keyed mutators
return `StoreError::NotFound` when an `UPDATE`/`DELETE` affects zero rows (45 call sites at this
commit); the sweep is broad but not provably complete for every helper.

## Lifecycle

`Store::open(path)`, `open_in_memory()`. Migrations in `migrate()` (`CREATE TABLE IF NOT EXISTS`
plus `ensure_column` for additive columns, and the `PRAGMA user_version`-gated title
classification). Delete cascades are transactional.

## Files

- `crates/vikram-store/src/lib.rs`

## Tests

`crates/vikram-store/tests/sessions.rs` (19 tests) and `crates/vikram-store/tests/tickets.rs`
(6 tests), plus in-crate unit tests.
