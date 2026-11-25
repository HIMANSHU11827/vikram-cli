# Runtime — Host Integration

`vikram-runtime` supplies the turn loop (the kernel is no longer used; the turn loop is the
execution path) and everything else: where sessions live, which model answers, which tools
exist, MCP, plugins, skills, memory, context, learning, hive, tickets, workspace, sandbox.

## Core

- `Runtime` / `RuntimeHandle` / `RuntimeInner` (process-wide state).
- `SessionRuntime`: live session (messages, turn state, tokens, cancel, queue, agent, project, status).
- `BotManager` / `ManagedBot` / `TaskManager` (agents and bots are entities; the manager keeps the
  live handles).
- `HiveRosterManager` (JSON roster, `~/.vikram/hive-roster.json`) and `HiveManager`
  (SQLite-backed group chat).
- `TicketManager` (unified ticket engine).
- `WorkspaceManager`, `ContextLoader`, `MemoryStore`, `LearningManager`, `McpRegistry`,
  `PluginRegistry`, `SkillRegistry`, `RuleBook`.
- `Orchestrator` / `WorkerStore`: delegated workers, their briefs/artifacts and resume.
- `verification` and `cross_check`: a turn that claims success can be checked, and one question
  can be put to two models with a judge on the model in force.

## Boot

`Runtime::start(config)` opens store + memory, loads agents, provider, MCP, plugins,
skills, evolution, workspace; rehydrates sessions from journal; bootstraps default
user/profile; creates a default session if none.

## Handle API

Observations and explicit controls only. Sessions, agents, teams, hive, tickets, memory,
skills, MCP visibility, modes, models, approvals, questions, workspace, evolution.

## Turn loop

`turn::run_turn` / `spawn_turn`: inject skill catalog + identity + preamble, stream
provider, commit text/thinking, run tools under policy gate, append results, repeat;
record usage, emit TurnFinished, dequeue next.

## Model routing and failover

`config.provider` selects the backend (`openai` or native `anthropic`). `config.fallback_model`
is a second model on the same endpoint/key/kind, retried when the primary fails before producing
output. `crates/vikram-evolution/src/routing.rs` scores models per task category from recorded
experiences; `cross_check` compares two models on one question. Memory recall may use its own
backend (`config.memory_provider`).

## Sandbox

OS-level isolation from the `vikram-sandbox` crate (bubblewrap on Linux, sandbox-exec on macOS,
pass-through where neither exists) applied to spawned commands. Three named profiles — `Off`,
`Build`, `Strict` (default) — chosen by the caller; policy still gates. Configured via
`security.sandbox` (`enabled`, `profile`, `allow_network`, `read_only_paths`).

## Files

- `crates/vikram-runtime/src/runtime.rs`, `session.rs`, `turn.rs`, `bots.rs`,
  `hive_chat.rs`, `hive_roster.rs`, `tickets.rs`, `memory.rs`, `embed.rs`, `context.rs`,
  `learning.rs`, `workspace.rs`, `orchestrator.rs`, `worker_store.rs`, `verification.rs`,
  `titling.rs`, `redact.rs`, `rules.rs`, `provider.rs`, `openai.rs`, `anthropic.rs`, `bus.rs`,
  `config.rs`, and the `tools/`, `plugins/` and `browser/` directories.
- `crates/vikram-sandbox/src/lib.rs` — the isolation itself.

## Tests

Unit tests across the crate plus `tests/tickets.rs` (ticket workflow tests). Numbers move; run
`cargo test -p vikram-runtime` rather than trusting a count in prose.
