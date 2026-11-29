# Context Management

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

How VIKRAM assembles the prompt it actually sends, keeps it inside the window, and makes the
process visible on the existing interface. This is the umbrella; the deep dives are
[TOKEN_MANAGEMENT.md](TOKEN_MANAGEMENT.md), [CONTEXT_COMPACTION.md](CONTEXT_COMPACTION.md),
[MEMORY_INTEGRATION.md](MEMORY_INTEGRATION.md), [CHECKPOINT_AND_RECOVERY.md](CHECKPOINT_AND_RECOVERY.md),
and the narrower instruction-file loader in [context.md](context.md).

## Per-request assembly

A turn builds its system prefix in a fixed order in
[`turn.rs`](../crates/vikram-runtime/src/turn.rs) (`assemble_context`), each part labelled so the
meter prices what is actually sent. Stable, host-authored blocks come first so a provider's prompt
cache can keep them; per-turn material follows.

1. **Skill catalogue** — skill metadata only (`Trust::External`); bodies load on demand through
   `skill.load`/`skill.read`.
2. **Project and entity instructions** — `AGENTS.md`, `SOUL.md` and the rest, via `ContextLoader`,
   bounded by `context.project_budget_tokens`.
3. **Memory snapshot** — the operator's `MEMORY.md`/`USER.md`, frozen for the process.
4. **Machine line** — one line of host facts (disk, memory, services) so plans argue from real
   numbers.
5. **Voice** — the bot identity or the standard preamble.
6. **Work contract** and **capability note** — `Trust::Host` rules for what counts as work and what
   the tool surface can do.
7. **Environment** — `[environment]` block with the working directory, platform, git state and a
   top-of-tree listing, computed once per turn and byte-identical across steps.
8. **Unverified edits** — a host line when the tree was edited with no passing check.
9. **Retrieved memory** — durable notes, capped by `context.memory_budget_tokens`, confined to
   host-controlled scopes (see MEMORY_INTEGRATION).
10. **Dialectic supplement** — the heuristic user model (preferences, habits, goals).
11. **Code index** — definitions/references for the request, or a labelled grep fallback.
12. **Plugin context** — `context_build` hook `prepend`/`append` text.
13. **Clock** — a separate trailing `[clock]` message (`Trust::External`), last on purpose: it is
    the one environment fact that moves, so putting it before the cache breakpoint would invalidate
    the prefix every step.

The working transcript follows the prefix and is kept within the usable window by compaction. Tool
schemas are counted as overhead so the budget reflects their real cost, and the request is only
sent once it fits. A `ContextMetered` event publishes what went in and whether the "used" figure is
measured or estimated, and `ContextMetered.meter.parts` prices each block (`ContextPart`).

## What the transcript never loses

- **Tool results that are too big.** An oversized result is digested in place (head + tail + a
  pointer) and the full text is spooled to a per-session store. The digest names the handle; the
  model reads any slice back with the `output.read` tool, which can only address the spool of the
  session making the call. See [`spill.rs`](../crates/vikram-runtime/src/spill.rs).
- **The journal.** Every message is appended durably; compaction folds a *view*, never deletes the
  record, so re-reads and restart recovery always have the originals.
- **Code changes.** Files the agent writes, edits, or deletes are checkpointed so the pre-change
  bytes survive. See CHECKPOINT_AND_RECOVERY.

## Isolation

Context is confined to the identity that owns it. Each session has its own spool directory, so
`output.read` cannot reach another session's captured output. Delegation passes a *bounded brief*
down and a *bounded answer* back (`context.delegation_budget_tokens`) — a child never inherits the
parent's whole transcript, and a chain deeper than the policy's max delegation depth is refused at
the live gate. Hive participants are given only the most recent shared exchange that fits
`context.hive_budget_tokens`, not the entire hive log.

## The knobs

All of the above are configured under `context.*` and are settable with `vikram config set`
([`settings.rs`](../crates/vikram-cli/src/settings.rs)):
`auto_compact`, `trigger_percent`, `keep_recent`, `auto_compact_limit`, `safety_margin_percent`,
`tool_output_ceiling`, `memory_retrieval`, `memory_budget_tokens`, `project_budget_tokens`,
`delegation_budget_tokens`, `hive_budget_tokens`.

Defaults: `auto_compact` true, `trigger_percent` 72, `keep_recent` 12, `safety_margin_percent` 8,
`tool_output_ceiling` 6000, `memory_retrieval` true, `memory_budget_tokens` 1200,
`project_budget_tokens` 4000, `delegation_budget_tokens` 1200, `hive_budget_tokens` 2000.

## The inspector

Token and context state is surfaced on the existing TUI status surface — the used/usable figure,
with an estimated reading marked `~` and an assumed model window marked `*` so a guess is never read
as a guarantee — rather than a separate dashboard. See [tui.md](tui.md).
