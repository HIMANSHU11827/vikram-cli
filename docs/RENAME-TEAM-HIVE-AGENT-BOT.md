# Rename: agent profile → bot, team → hive — DONE

> **Implemented** — the rename is in the code and the migrations exist (`agents`→`bots`, `teams`→`hive_rosters`); the tables and the `bot.*`/`hive.*` tool names were checked directly.
> Verified against `101895d` on 2026-11-27.

Model (`docs/agents.md` + user): **agent** = sub-agent (delegated work, keeps
`AgentId`/`agent-*`/`agents/` entity dir), **bot** = profile with SOUL.md etc.
(`BotId`/`bot-*`/`bots/` table), **hive** = group (roster + chat).

## Completed

- `AgentId`→`BotId` (`bot-` prefix); `AgentId` re-added for sub-agents
- `AgentRow`→`BotRow`, `AgentProfile`→`BotProfile`, `AgentState`→`BotState`,
  `AgentManager`→`BotManager` (`bots.rs` module), `ManagedAgent`→`ManagedBot`,
  `AgentSnapshot`→`BotSnapshot`, `agent_snapshots`→`bot_snapshots`,
  `AgentControl`/`AgentAction`→`BotControl`/`BotAction`
- Store: `save_bot`/`list_bots`/`delete_bot` against the `bots` table; the old `agents` table is
  left in place after the copy
- TUI/CLI: `/bot`(+bots/agents/agent), `/hive`(+hives/team/teams),
  `vikram bots`, `app.bots`, `selected_bot`, `AddBot`, all strings say
  bot(s)/hive; `PickerKind::Agent`/`AgentAction` deleted
- Roster (was "team"): `Team`→`HiveRoster`, `TeamManager`→`HiveRosterManager`
  (`hive_roster.rs`), `TeamId`→`HiveRosterId` (`hrost-` prefix),
  `teams.json`→`hive-roster.json`, `team_*`→`hive_roster_*` methods,
  `TeamRequest`→`HiveRosterRequest`, `TeamOrder`→`HiveRosterOrder`, daemon
  messages say hive. **No `teams.json` fallback exists** — the file is read
  only as `hive-roster.json`, so an old `teams.json` is simply ignored.
- Store roster API: `TeamRow`→`HiveRosterRow`, `teams`→`hive_rosters`,
  `team_members`→`hive_roster_members` (+ `team` col→`roster`) —
  **migrations added in `migrate()`**
- Tools: removed duplicate `team.create/list/delegate` (no `team.*` tool name
  remains); `hive.*` tools take `{hive, task}`; `bot.*` tools exist for profiles
- Job mode: the `"team"` alias is **gone**. `JobMode` now has `agent`, `script`,
  `workflow`, `delegate`, `maintenance` (`crates/vikram-daemon/src/store.rs`), and
  cron's `--agent` flag selects the roster/hive a workflow job runs for. There is no
  `worker.rs` in the tree.

## Kept intentionally

- `AgentId`/`agent-*`/`agents/` entity dir/`spawn_agent`/sub-agent delegation
- `EntityKind::Agent` vs `EntityKind::Bot` (distinct entity kinds)
- `JobMode`/ticket/daemon "agent" job concepts; `--agent`/`--bot` cron flags
- `agent.*` tools = entity (sub-agent) tools — correct per model
- Microsoft Teams gateway, A2A `agent.json`, `team.delegate` payload alias

## Verified

- `cargo check -p vikram-gateway -p vikram-mcp -p vikram-evolution --all-targets` clean, and
  `cargo test` for those three crates green (1,246 + 26 + 193 tests). The workspace-wide check was
  not re-run for this pass.
- Live `~/.vikram/vikram.db` contains `bots`, `hive_rosters` and `hive_roster_members`. It also
  still contains the legacy `agents` and `teams` tables — the migration adds and copies, it does
  not drop, so "renamed" means "the code reads and writes the new tables", not "the old ones are
  gone".
- `vikram bots` and `vikram tools list` show `bot.*`/`hive.*` only — no `team.*` tool name remains
  anywhere in `crates/`.
