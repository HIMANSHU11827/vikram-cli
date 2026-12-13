# Runtime — Host Integration

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

`vikram-runtime` supplies the turn loop (the execution path) and everything around it: where
sessions live, which model answers, which tools exist, MCP, plugins, skills, memory, context,
learning, hive, tickets, workspace, sandbox.

## Core

- `Runtime` / `RuntimeHandle` / `RuntimeInner` (process-wide state).
- `SessionRuntime`: live session (messages, turn state, tokens, cancel, queue, agent, project, status).
- `BotManager` / `ManagedBot` / `TaskManager` (agents and bots are entities; the manager keeps the
  live handles).
- `HiveRosterManager` (JSON roster, `~/.vikram/hive-roster.json`, with mirror tables in the store)
  and `HiveManager` (SQLite-backed group chat).
- `TicketManager` (unified ticket engine).
- `WorkspaceManager`, `ContextLoader`, `MemoryStore`, `LearningManager`, `McpRegistry`,
  `PluginRegistry`, `SkillRegistry`, `RuleBook`, `HookRegistry`.
- `Orchestrator` / `WorkerStore`: delegated workers, their briefs/artifacts and resume.
- `verification` and `cross_check`: a turn that claims success can be checked, and one question
  can be put to two models with a judge on the model in force.

## Boot

`Runtime::start(config)` opens store + memory, loads agents, provider, MCP, plugins, skills,
evolution, workspace; rehydrates sessions from the journal; bootstraps the default user/profile;
creates a default session if none; restores delegated workers and re-launches the ones left
mid-turn.

## Handle API

Observations and explicit controls only: sessions, agents, hives and rosters, tickets, memory,
skills, MCP visibility, modes, models, approvals, questions, workspace, evolution, kanban.

## Turn loop

`turn::run_turn` / `spawn_turn`: inject the skill catalogue + identity + instructions, stream from
the provider, commit text/thinking, run tools under the policy gate, append results, repeat; record
usage, emit `TurnFinished`, dequeue the next turn.

`max_steps` (default 24) counts provider rounds, not tool calls.
It is **advisory** for interactive turns: reaching it emits a warning notice and the turn keeps
going until the operator stops it. Only a worker's `max_turns` is a hard wall — a worker that hits
it is marked `partial` and can be continued with `worker.resume`.

A round may carry several tool calls at once. `dispatch_tool_calls` fans them across conflict
lanes: reads and calls on different paths or tools run side by side (at most 8 in flight), while
calls that could observe or overwrite the same path keep their order inside one lane. `Execute`
calls are read the same way: a command naming a path shares that path's lane, every build or test
in one tree shares a build lane (they contend for the target directory and the lockfile), and
every `git`/`hg` command shares a VCS lane (the index and refs are one mutable resource). A command
with no shared resource, such as `sleep 3`, runs beside its siblings. Every call still produces its
own result message in call order, and the whole round counts as one step.

## Tool surface

180 built-ins are registered; `specs_for_mode` decides what the model is told exists. The gate is
a posture filter (plan keeps reads plus `update_plan`; unattended drops interactive and destructive
tools), then family admission (`tools/families.rs`): `Core` is always sent; `CodeIntelligence`,
`Desktop`, `Plugins`, `Messaging`+`Remote` and `Media` are opened by detected facts; `Fs`, `Search`,
`Shell`, `Memory`, `Agents` and `Meta` are never in the default request. The ceiling
`MAX_TOOLS = 40` / `MAX_SCHEMA_TOKENS = 14_800` then drops whole optional families. `Core` is 23
tools; everything else is reachable through `tools.search`, and a tool that is searched for or
called becomes sticky and rides the next request. Nothing is unregistered by any of this — every
call still passes policy.

## Verification

Before a text-only answer ends the turn, the loop checks whether the turn edited files and whether
evidence (a passing check) exists *after* the last edit. If it edited without evidence, the answer
is held and the model is nudged to verify, bounded by `config.verification_nudge_limit` (default 3;
1 when the workspace says no check exists). A separate one-shot nudge answers a reply that claims a
check it never ran. The held answer is delivered when the budget runs out, so a turn never ends with
nothing.

## Prompt shape

The system prefix is assembled in a fixed order — skill catalogue, project instructions, memory
snapshot, machine line, voice, work contract, capability note, `[environment]` (cwd, platform, git
state, top-level listing), unverified-edit line, retrieved memory, dialectic supplement, code index,
plugin context — and a separate trailing `[clock]` message, deliberately last so it cannot
invalidate a provider's cached prefix. Details: [`docs/CONTEXT_MANAGEMENT.md`](CONTEXT_MANAGEMENT.md).

## Model routing and failover

`config.provider` selects the backend (`openai` for OpenAI-compatible endpoints, or native
`anthropic`). `config.fallback_model` is a second model on the same endpoint/key/kind, retried when
the primary fails before producing output. `config.fallback_endpoints` is an ordered list of
complete alternative endpoints (different kind, gateway or key allowed). `crates/vikram-evolution/src/routing.rs`
scores models per task category from recorded experiences; `cross_check` compares two answers with a
judge. Memory recall may use its own backend (`config.memory_provider`).

## Thinking

`config.thinking` enables reasoning. For Anthropic, the budget (`thinking_budget_tokens`, defaulting
to `ThinkingConfig::DEFAULT_BUDGET_TOKENS`) is sent as `thinking.budget_tokens`, and reasoning blocks
are replayed with their signatures. For OpenAI-compatible endpoints, `reasoning_effort` is sent only
for models that take a level (`o1`/`o3`/`o4`/`gpt-5` lines); other models get no reasoning field.

## Sandbox

OS-level isolation from the `vikram-sandbox` crate (bubblewrap on Linux, Seatbelt on macOS,
pass-through where neither exists — Windows has a Job-Objects stub only; Landlock is detected and
reported but not applied), applied to spawned commands. Three named profiles — `Off`, `Build`,
`Strict`. The enum's own `Default` is `Strict`, but the runtime's config default is **`Build`**
(`SandboxSettings::default`), because a sandbox that cannot run `cargo build` gets turned off.
Policy still gates every call. Configured via `security.sandbox` (`enabled`, `profile`,
`allow_network`, `read_only_paths`).

## Files

- `crates/vikram-runtime/src/runtime.rs`, `session.rs`, `turn.rs`, `bots.rs`,
  `hive_chat.rs`, `hive_roster.rs`, `tickets.rs`, `memory.rs`, `embed.rs`, `context.rs`,
  `context_engine.rs`, `compaction.rs`, `spill.rs`, `learning.rs`, `workspace.rs`,
  `orchestrator.rs`, `worker_store.rs`, `verification.rs`, `hooks.rs`, `titling.rs`, `redact.rs`,
  `rules.rs`, `provider.rs`, `providers.rs`, `openai.rs`, `anthropic.rs`, `bus.rs`, `config.rs`,
  and the `tools/`, `plugins/` and `browser/` directories.
- `crates/vikram-sandbox/src/lib.rs` — the isolation itself.

## Tests

Unit tests across the crate plus `tests/tickets.rs` (ticket workflow tests) and the live/limit
suites under `crates/vikram-runtime/tests/`. Numbers move; run `cargo test -p vikram-runtime`
rather than trusting a count in prose.
