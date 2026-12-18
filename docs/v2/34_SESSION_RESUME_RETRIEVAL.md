# Session-resume retrieval hook

> **Status:** Implemented and wired in `vikram-os` (`928fee9` on
> `v2/agent-loop-redesign`).
> **Scope:** `crates/vikram-os/src/app.rs` (`SessionResumeHook`).

---

## 1. Problem

The stable prefix carries static memory (`MEMORY.md` and up to two MemFS notes, bounded) and
the skill catalogue. Relevant facts in the bi-temporal knowledge graph and skills matching
the *current* request were not retrieved unless the model called `memory.search` /
`skills.read` itself.

## 2. Design (unified block, Wave B)

`SessionResumeHook` implements `vikram_loop::LoopHook::session_resume_sections`. It is
attached to both coordinator construction paths in `VikramOsApp` (`open` and
`coordinator_with`), alongside the Wasm plugin host.

On step 1 the hook provides two sections (no header, no `ModifyText` note):

1. Returns `None` when `step_num > 1`.
2. Extracts up to 6 keywords from the last user message: split on non-alphanumeric (keeping
   `_` and `-`), discard words shorter than 4 chars and a small English stopword list,
   lowercase, sort, dedupe, truncate.
3. Queries the knowledge graph (`BiTemporalStore::query_at`, top 3 facts at `now_ms`),
   scrubs secrets from each rendered fact line, and returns a `Relevant memory:\n- ...`
   section capped at 320 chars.
4. Matches skills from `VikramOsApp::skills`: skill name (len ≥ 3) appearing in the prompt,
   or name/description containing any prompt keyword, up to 3 names, returned as
   `Matching skills (load with skills.read): <name>, <name>`.
5. Empty results return `None`; a failed memory query silently omits only the memory section.

The loop (`turn.rs::build_session_resume_note`) owns the single bounded block, built right
after plan/goal sync on step 1:

* hook sections (memory/skills) first,
* open workspace tickets (up to 3 newest non-`done`, newest first),
* `[Active Goal]` summary when a goal exists,
* `[Active Plan]` checklist when a plan exists.

All sections are joined under one `[Session Resume]\n...` header and capped at 1400 chars
(`MAX_RESUME_CHARS`, truncation marker appended). The text is stored on
`TurnPolicyState.resume_note`, rendered first in the volatile suffix, and separate
`[Active Goal]`/`[Active Plan]` volatile lines are suppressed while it is present (they are
already inside the block). `clear_step_nudges` clears the note, so it is step-1-only.
Skills/memory are placed before tickets/plan/goal so truncation trims the plan tail first.

The note lands in `volatile_suffix` as a user-role message, so it never invalidates the
immutable `L0` prefix.

### Helpers and invariants

* `resume_keywords(text)` — deterministic keyword extraction.
* `matching_skill_names(skills, keywords, lower_prompt)` — pure matching helper.
* If the memory query fails, the hook silently omits the memory section (fail-open for
  context enrichment; no turn failure).
* No new subprocess, no network, no permission bypass.

## 3. Tests

* `crates/vikram-os/src/app.rs`:
  * `resume_keywords_drop_stopwords_and_deduplicate`
  * `matching_skill_names_match_names_and_keywords`
  * `session_resume_hook_injects_matching_memory_and_skill_on_first_step` — temp
    `MemoryFabric`, asserts sections contain the fact + skill name and stay ≤ 500 chars;
    step 2 returns `None`.
* `crates/vikram-loop/src/turn.rs`:
  * `open_tickets_become_a_bounded_turn_start_reminder` (now builds the unified note;
    asserts `[Session Resume]`, ticket present, `done` excluded, `[Active Plan]` included).
* `crates/vikram-loop/tests/loop_integration.rs`: existing plan/goal tests keep passing
  because `[Active Plan]` / `[Active Goal]` headings remain inside the block.

## 4. Limits

* Keyword retrieval is lexical (FTS5/LIKE via `query_at`), not semantic.
* Only knowledge-graph facts are queried; MemFS note content matching still relies on the
  static prefix.
* Budget is fixed at 3 facts / 3 skills / 3 tickets / 320-char memory section / 1400-char
  note.
* Worker turns (subagents/bots/verifier) get the loop-owned tickets/goal/plan sections but
  no memory/skills hook (hive has no memory store/skill catalogue wiring yet).
