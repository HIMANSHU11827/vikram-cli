# Context Loader

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Centralized `ContextLoader` resolves and loads only relevant, authorized Markdown files
per request.

## Features

- Caching with mtime-based invalidation.
- Token budgeting.
- Duplicate prevention.
- Permission-aware (only authorized files).
- Scaffold entity context directories.

## File kinds

Identity first: `SOUL.md`, `INSTRUCTIONS.md`, `MEMORY.md`, `TOOLS.md`, `USER.md`,
`PREFERENCES.md`, `HIVE.md`, `TEAM.md` (hive roster), `AGENTS.md`, `HARNESS.md`, `SKILL.md`.

`HIVE.md` is the hive charter: `hive_run` injects it (from `$VIKRAM_HOME` or the
workspace, first match wins) into every participant's system context, alongside
`TEAM.md` — the per-hive roster notes at
`$VIKRAM_HOME/users/<owner>/hives/<hive-id>/TEAM.md` (shared hives use
`$VIKRAM_HOME/hives/<hive-id>/`). Only those two sections are added; the entity
bundle already carries the `AGENTS.md` ladder.

Project instructions are read in every directory of a ladder, in order: `AGENTS.md`,
`CLAUDE.md`, `.vikram/AGENTS.md`, `.opencode/AGENTS.md` — an `AGENTS.md` above the workspace still
applies, and the nearest one wins. The assembled ladder is capped at
`MAX_INSTRUCTION_BYTES` (24 000); a file that does not fit is dropped whole and the block names
how much went missing.

## Files

- `crates/vikram-runtime/src/context.rs`

## Notes

`ContextLoader::new` starts with a 128k-token budget; the runtime passes
`context.project_budget_tokens` (4 000 by default) so instructions cannot crowd out the transcript.
The assembly cache holds at most `MAX_CACHE_ENTRIES = 256` files and is cleared wholesale past
that. `with_budget`, `with_instruction_root` and `invalidate_all` exist but have few external
callers.
