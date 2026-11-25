# Context Loader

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

Project instructions are read in every directory of a ladder, in order: `AGENTS.md`,
`CLAUDE.md`, `.vikram/AGENTS.md`, `.opencode/AGENTS.md` — an `AGENTS.md` above the workspace still
applies, and the nearest one wins. The assembled ladder is capped at
`MAX_INSTRUCTION_BYTES` (24 000); a file that does not fit is dropped whole and the block names
how much went missing.

## Files

- `crates/vikram-runtime/src/context.rs`

## Notes

Budget defaults to 128k tokens; the runtime passes `context.project_budget_tokens` (4 000 by
default) so instructions can never crowd out the transcript. `with_budget` and `invalidate_all`
exist but have few external callers.
