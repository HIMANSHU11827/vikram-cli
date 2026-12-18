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

## 2. Design

`SessionResumeHook` implements `vikram_loop::LoopHook::on_pre_request`. It is attached to
both coordinator construction paths in `VikramOsApp` (`open` and `coordinator_with`),
alongside the Wasm plugin host.

On every provider request it:

1. Returns `Continue` when `step_num > 1` (runs only on the first step of a user prompt).
2. Reads the most recent user-role message in `request.transcript`.
3. Extracts up to 6 keywords: split on non-alphanumeric (keeping `_` and `-`), discard words
   shorter than 4 chars and a small English stopword list, lowercase, sort, dedupe, truncate.
4. Queries the knowledge graph (`BiTemporalStore::query_at`, top 3 facts at `now_ms`) and
   scrubs secrets from each rendered fact line.
5. Matches skills from `VikramOsApp::skills`: skill name (len ≥ 3) appearing in the prompt,
   or name/description containing any prompt keyword, up to 3 names.
6. Builds one note:

```
[Session Resume] Relevant memory:
- <subject> <predicate> <object>
- ... | Matching skills (load with skills.read): <name>, <name>
```

7. Returns `HookDecision::ModifyText(note)`; the loop caps hook notes at 512 chars and we
   cap at 500. Empty results return `Continue`.

The note lands in `volatile_suffix` as a user-role message, so it never invalidates the
immutable `L0` prefix.

### Helpers and invariants

* `resume_keywords(text)` — deterministic keyword extraction.
* `matching_skill_names(skills, keywords, lower_prompt)` — pure matching helper.
* If the memory query fails, the hook silently omits the memory section (fail-open for
  context enrichment; no turn failure).
* No new subprocess, no network, no permission bypass.

## 3. Tests (in `crates/vikram-os/src/app.rs`)

* `resume_keywords_drop_stopwords_and_deduplicate`
* `matching_skill_names_match_names_and_keywords`
* `session_resume_hook_injects_matching_memory_and_skill_on_first_step` — temp
  `MemoryFabric`, asserts `[Session Resume]` note contains the fact, the skill name, and
  stays ≤ 500 chars; step 2 returns `Continue`.

## 4. Limits

* Keyword retrieval is lexical (FTS5/LIKE via `query_at`), not semantic.
* Only knowledge-graph facts are queried; MemFS note content matching still relies on the
  static prefix.
* Budget is fixed at 3 facts / 3 skills / 500 chars.
