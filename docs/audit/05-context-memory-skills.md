# 05 — Context, memory, skills: what the model knows and remembers

Scope: `crates/vikram-runtime/src/{context.rs, context_engine.rs, compaction.rs, memory.rs, memory_files.rs, memory_provider.rs, skills.rs, rules.rs, runtime.rs, turn.rs, anthropic.rs, openai.rs, session.rs}`, `crates/vikram-skills/**`, `crates/vikram-codeindex/**`, `crates/vikram-contracts/src/meter.rs`.

There is no `crates/vikram-store` memory table: `MemoryStore` opens its own SQLite (`memory.rs:164-188`) at `config::database_path()`, the same file the store uses, and owns its own `memory` / `memory_fts` schema (`memory.rs:1133+`). `AGENTS.md:5` describes memory as living in `vikram-store`; that is wrong.

Verdict: **retrieval and compaction are substantively better than the baseline in places** — hybrid BM25+overlap+recency+MMR recall, an anchor-based token meter, a non-destructive journal-backed fold, a merge-aware summarizer, per-block cost attribution. The failures are elsewhere: **the conversation transcript is never cached** (only tools+system carry a breakpoint), **memory is injected twice** (whole file, unconditionally, plus retrieval), **a per-step workspace grep runs on every step of an unindexed repo**, and **the deterministic fold keeps the three *oldest* user messages and drops the newest corrections**.

---

## 1. What enters the request prefix, in order, and what it costs

`assemble_context` (`turn.rs:4024-4205`) builds `prefix: Vec<Message>`, all `Role::System`, one block each, in this exact order. It runs **once per step**, inside the turn's `loop` (`turn.rs:1156`, stage invoked at `1219-1245` and `1288-1305`), not once per turn.

| # | Block | Trust | Ceiling in code | Typical cost (est.) | Changes per step? |
|---|---|---|---|---|---|
| 0 | plugin context (hook *prepend*) | External | none | 0–N | **yes, if a hook prepends** |
| 1 | skill catalogue | External | `catalog_bytes` = 16 000 B (`vikram-skills/src/loader.rs:38`) | ~1 000 tok | no (deterministic order) |
| 2 | project instructions (entity files + `AGENTS.md` ladder) | External | 4 000 tok budget (`config.rs:564`, applied at `runtime.rs:3268`) + 24 000 B hard cap (`context.rs:424`) | 400–2 500 tok | no |
| 3 | memory snapshot (`MEMORY.md` + `USER.md`) | External | 8 000 + 4 000 **chars** (`memory_files.rs:11-12`) | **~3 000 tok** | no (frozen per process) |
| 4 | machine line (CPU/RAM/disk/services) | **Host** | one line | ~40 tok | no (per refresh interval) |
| 5 | turn voice / bot identity | External | `PREAMBLE` 1 351 chars (`turn.rs:764`) | ~300 tok | no |
| 6 | work contract | **Host** | 1 989 chars (`turn.rs:790`) | ~450 tok | no |
| 7 | capability note | **Host** | 780 chars (`turn.rs:823`) | ~180 tok | no |
| 8 | environment (cwd, platform, git, listing) | **Host** | 600 tok / 2 400 B (`context.rs:119-120`) | ~120 tok | no (memoised per turn, `context.rs:153-182`) |
| 9 | unverified-edits line | **Host** | 163 chars (`turn.rs:162`) | ~35 tok | **yes — appears/disappears** |
| 10 | retrieved memory | External | `memory_budget_tokens` = 1 200 (`config.rs:561`) | ≤1 200 tok | per step (content stable within a turn) |
| 11 | dialectic supplement | External | — | small | per step |
| 12 | code-index context / grep fallback | External | 100 hits or 600-char slice (`turn.rs:4159`, `codeindex.rs:112`) | 200–1 500 tok | per step |
| 13 | clock (`Date: … local, HH:MM UTC`) | External | <96 chars (`context.rs:1206`) | ~20 tok | **yes, every step** |
| — | tool schemas (sent separately) | — | family admission + ceiling (`tools/core.rs:712-716`) | **~7 000 tok (est., ~90–104 tools)** | **yes, when `sticky` grows** |
| — | transcript | — | fold at 72 % of usable (`compaction.rs:36`) | unbounded | append-only |

**Fixed cost before a single word of conversation: ~13–15k tokens (est.)**, of which ~3k is the unconditional memory snapshot and ~7k is tool schemas. Every step re-sends all of it.

Stable vs. cache-hostile, precisely:

| Block | Cache effect |
|---|---|
| 1–8 | stable within a turn; the cache breakpoint closes at the last Host block, so these are the cached prefix |
| **0** (plugin prepend) | inserted at **index 0**, i.e. the earliest byte of `system[]` → **a prepending hook invalidates the entire system cache** (`turn.rs:4187`) |
| **4** (machine line) | a *measurement* (disk free to 0.1 GiB, failed-service count) inside the cached region; busts when it moves |
| **9** (unverified edits) | moves `host_end` and changes the cached prefix length when it toggles |
| 10–13 | deliberately after the breakpoint; correctly uncached |
| tool schemas | stable within a process, but a newly "sticky" deferred tool changes the array → busts tools *and* everything after it |
| transcript | **never cached at all — see §2** |

---

## 2. Prompt caching: two breakpoints, and the one that matters is missing

| Capability | Status | Evidence |
|---|---|---|
| `cache_control` emitted | ✅ yes, Anthropic only | `anthropic.rs:629-631`, applied at `816` and `833` |
| Breakpoint on last tool definition | ✅ | `anthropic.rs:832-834` |
| Breakpoint on last **Host** system block | ✅ | `anthropic.rs:814-819`, `host_end` tracked at `685-690` |
| Breakpoint on the **transcript** | ❌ **none** | `build_request_body` never touches `messages[]` (`anthropic.rs:681-794`) |
| Breakpoints used / allowed | 2 / 4 | comment at `anthropic.rs:809-813` claims "two is what this request shape can use" — false |
| `prompt_cache_key` (OpenAI routing) | ❌ absent | `openai.rs:868-903` has no such field |
| Any non-Anthropic cache control | ❌ none | grep finds `cache_control` only in `anthropic.rs` |

Anthropic caches the prefix **up to each breakpoint**. With the system breakpoint at the last host block, the cache covers `tools + system[0..host_end]` — roughly 13k tokens. Everything after it, including **the entire conversation**, is re-billed at the full input price on **every step of every turn**.

Concretely: a session that grows to 120k tokens of transcript and runs 30 steps bills ≈ 30 × (120k/2 avg) ≈ **1.8M input tokens at 1×**, where a third breakpoint on the last message block would bill the same volume at 0.1×. This is the single largest cost gap in the slice and it is a **one-line-class fix** (set `cache_control` on the last content block of the last message, and reuse the previous breakpoint position by keeping the array shape stable).

For OpenAI-compatible providers the prefix is *implicitly* cacheable (≥1 024 token prefix), and Vikram's layout happens to be friendlier than most: all volatile material sits at the tail of the system array, so the automatic prefix match extends through block 9. But without `prompt_cache_key` there is no routing stickiness, and a prepending plugin (§1 block 0) breaks it at byte zero.

---

## 3. The instruction ladder

| Capability | Status | Evidence |
|---|---|---|
| Levels read | **filesystem ancestor walk, not a fixed ladder** | `context.rs:739-746` |
| Bound | filesystem root by default, `instruction_root` in tests | `context.rs:444-446` |
| Per-directory filenames | `AGENTS.md`, `CLAUDE.md`, `.vikram/AGENTS.md`, `.opencode/AGENTS.md` | `context.rs:414-419` |
| Managed `/etc` level | ❌ absent | not in `INSTRUCTION_FILES` |
| Dedicated `~/.claude` / `~/.config/opencode` level | ❌ absent as a *level*; picked up only incidentally because it is an ancestor of a workspace under `$HOME` | `context.rs:739-746` |
| Order | outermost → nearest; nearest stated as winner | `context.rs:779-782`, `795` |
| Conflict resolution | **prose only** — all files concatenated, precedence asserted in the header, not enforced | `context.rs:779-782` |
| Size handling | file **dropped whole**, with a note naming count + bytes | `context.rs:786-802` |
| Duplicate content | skipped when byte-identical | `context.rs:559-562` |
| Second cap | `MAX_INSTRUCTION_BYTES` = 24 000 B | `context.rs:424` |
| Cache | mtime-keyed, cleared wholesale past 256 entries | `context.rs:428`, `499-531` |

Two real problems. **First**, because the ladder is an ancestor walk, `~/.config/opencode/AGENTS.md` and `~/Work/AGENTS.md` are injected into every session under `$HOME` — that is how this machine's global rules reach the model — but a managed `/etc` policy file can never be enforced, and there is no way to express "this level always wins" except by hoping the model reads the header. **Second**, the drop-whole policy is silent about *which* file went: it reports `[N instruction files dropped: M bytes over the 24000-byte cap]` and nothing else (`context.rs:797-802`). An operator whose project `AGENTS.md` was dropped because a parent directory holds a 30 KB file has no way to know from the prompt. The header also asserts "the nearest file wins" while the block is ordered outermost-first, so the *last* thing the model reads is the nearest rule — correct by accident of ordering, not by construction.

---

## 4. Memory

| Capability | Status | Evidence |
|---|---|---|
| Store | dedicated `memory` + `memory_fts` SQLite at `config::database_path()` | `memory.rs:164-188`, `1133+` |
| Retrieval | hybrid: FTS5 BM25 (.40) + token overlap (.25) + recency/importance (.20) + cosine (.15) | `memory.rs:83-103`, `416-548` |
| Embedding | **feature hashing into 256 dims** (FNV-1a, tokens + char 3-grams), L2-normalised | `embed.rs:1-54` |
| Rerank | MMR, λ=0.7, candidate pool 32 | `memory.rs:1095-1131` |
| Query formed from | **last user message only**, `text_body()`, stopword-filtered, top **8 longest** words | `runtime.rs:1447-1454`, `retrieval_terms` |
| Re-runs per step? | **yes — `memory_recall` is inside the step loop** | `turn.rs:1156`, `1219-1245` |
| Result limit | 8 entries, 1 200-token budget, hard `break` on overflow | `runtime.rs:1462`, `1519-1530` |
| Scope guard | `global` + own session id, widened only by host-bound shelves | `runtime.rs:1457`, `memory.rs:428-433` |
| Writes deduplicated | ✅ upsert on `(key, scope)`, FTS row replaced | `memory.rs:222-256` |
| Writes scored | ✅ `importance` 0..1 (default 0.5), `updated_ms`, cosine | `memory.rs:199-257` |
| Consolidation | supersede on contradiction, expire <0.05 score past 90 d, half-life 30 d | `memory.rs:673-700`, `994-1030` |
| Human can see | ✅ `vikram memory list/search/count/snapshot` | `vikram-cli/src/memory_cmd.rs:16-24` |
| Human can correct | ✅ TUI picker Remove, `/memory` prompt, `UiCommand::ForgetMemory` | `vikram-cli/src/terminal.rs:1231`, `2680-2695` |

This is **materially ahead of the baseline** on retrieval quality: an LLM scanning headers and picking five cannot outrank BM25+MMR for the cost of zero tokens. Three defects nonetheless:

- **The whole memory file is injected unconditionally, and then retrieval adds more.** `memory_snapshot` pushes `MEMORY.md` (8 000 chars) + `USER.md` (4 000 chars) as a stable block on *every* request (`memory_provider.rs:92-107`, `memory_files.rs:11-12`), and `retrieved_memory` then adds up to 1 200 tokens of *selected* entries in the same prompt (`turn.rs:4063-4066` vs `4133-4136`). Every memory line up to 12 000 chars costs ~3k tokens per step whether or not it is relevant. Retrieval exists and is good; the unconditional file makes it largely redundant.
- **The query is the last user message, so a correction that arrives mid-turn is invisible.** `retrieval_terms` takes the 8 *longest* words ≥4 chars, which is a poor relevance proxy: "can you fix the authentication middleware in the gateway service" yields `authentication` and drops `gateway`, because length sorts first (`runtime.rs:retrieval_terms`). Sorting by length and truncating afterwards is the wrong order.
- **Stale code comment contradicts live behaviour.** `runtime.rs:1459-1460` says "No local query embedding is available… so the cosine signal is skipped", but `hybrid_recall` computes one when `query_embedding` is `None` (`memory.rs:499-502`). The cosine weight is live; the comment says it is dead. Anyone tuning weights from that comment will be wrong.

---

## 5. Skills

| Capability | Status | Evidence |
|---|---|---|
| Discovery | `Catalog::discover` over user + project + persona dirs | `skills.rs:105-114` |
| Rebuilt | **every step**, from disk | `turn.rs:4036-4046` |
| Deterministic order | ✅ `BTreeMap` keyed by id, `sort_by_key(precedence)`, sorted dir entries | `skills/discovery.rs:167`, `258`, `282-283`, `paths::sorted_entries` |
| Catalogue sizing | `catalog_bytes` = 16 000 B, per-line `- name: description [scope]` | `skills/loader.rs:38`, `229-251` |
| Truncation | line-aligned, with `… (catalog truncated at N bytes)` | `skills/loader.rs:245-249` |
| Body loaded lazily | ✅ `skill.load` / `skill.read` only | `skills.rs:3-5`, `tools/skills.rs:80-93` |
| Body truncation | `instruction_bytes` 24 000, line-aligned + marker | `skills/loader.rs:39`, `314-331` |
| Catalogue in prompt | ✅ as block #1, `Trust::External` | `turn.rs:4051-4054` |
| **Can a skill inject tool definitions?** | ❌ **no** | `allowed-tools` is parsed and stored (`skills/metadata.rs:112`, `203-229`) but never read by `specs_for_mode` (`tools/core.rs:712-716`) |
| Skill tool gating | none — `allowed-tools` is inert metadata | same |

The catalogue is 16 KB of budget for metadata. With the ~200 skills a loaded config carries, that is close to the cap and truncation is likely; the marker tells the model but not the operator. And the 16 KB cap is *larger* than the 4 000-token project-instructions budget — the description list of skills outranks the rules the human wrote.

`allowed-tools` being dead metadata is the notable gap: a skill can state which tools it needs, nothing enforces or admits it, and no skill can add a tool to the request. A skill is therefore *only* a text file, which is defensible — but then the frontmatter field is a lie to skill authors.

---

## 6. Compaction

| Capability | Status | Evidence |
|---|---|---|
| Trigger | 72 % of usable, or `auto_compact_limit` | `compaction.rs:36`, `140-161`; `config.rs:586` |
| Target after fold | trigger × 0.6 = 43 % | `compaction.rs:57-58` |
| Min relief to accept a fold | ≥15 % of before-tokens | `compaction.rs:245-247` |
| Stages | (1) fold old span → (2) prune tail tool results | `runtime.rs:1744-1783` |
| Stage 1 tool-result budget | 6 000 chars per result, digested in place | `compaction.rs:40`, `696-715` |
| Stage 2 prune | largest oversized result first, loop until it fits or nothing shrinks | `compaction.rs:606-654` |
| Summarizer | model, with `SUMMARY_INSTRUCTION`; falls back to deterministic | `compaction.rs:410-433`, `525-560` |
| Summary of a summary | **merged, not restacked** — previous checkpoint quoted into a merge instruction | `compaction.rs:425-469` |
| Ceiling | `summary_ceiling(budget)`, sections trimmed least-important-first | `compaction.rs:342-351`, `936-957` |
| Tool-call/result pairing | cut snapped back; refuse the fold if the result is inconsistent | `compaction.rs:198-242`, `313-315` |
| Circuit breaker at 3 failures | ❌ absent — one summarizer failure falls back immediately, no counter | `compaction.rs:554-556` |
| Thrash detector | partial: refuse an identical fold length twice | `session.rs:566-583` |
| Non-destructive | ✅ journal keeps originals; summary names `through_seq` | `compaction.rs:1-6`, `252-257` |
| Recap survives into memory | ✅ one line per session, `RECAP_CHARS` = 600 | `runtime.rs:2010-2035` |
| **User corrections preserved** | ⚠️ **structurally able to lose them** | see below |
| Files touched | ✅ 12, parsed out of tool-call JSON | `compaction.rs:885-903`, `918` |
| Errors | ✅ 8, kept whole at 600 chars each | `compaction.rs:869-872`, `919` |

**What survives:** live objective, decisions, completed work, 12 file paths, 8 unresolved errors, next steps, tool-call count.

**What is silently lost:** reasoning blocks are dropped (`compaction.rs:852`), images become `(image)` (`490`), and every non-matching assistant text is only counted.

**The correction bug.** `FoldNote::collect` pushes *every* user message into `objectives` (`compaction.rs:827-832`), and `sections` renders `objectives` with `take(3)` (`915`, `960-967`). That keeps the **three oldest** user messages in the folded span and prints `- (N more in the journal)` for the rest. A user correction — the highest-value thing in any transcript — is by construction the *newest* user message, so it is exactly what falls off. Claude Code's summary explicitly preserves user corrections; Vikram's deterministic fold preserves the opening request and discards the steer. `trim_least_important` makes it worse by removing `objectives[0]` first (`952-955`), so under pressure it keeps the middle and drops the start too.

**Would the model know what it was doing after a fold?** With the **model** summarizer: usually yes — the retention instruction names files, decisions, open problems and the next step, and the merge path means a second fold extends rather than replaces. With the **deterministic** fold: it knows the original objective and the last 12 messages verbatim, and it has a file list and an error list; but if the operator redirected mid-task, it will confidently continue the abandoned plan. The degraded summary carries `SUMMARY DEGRADED … verify file contents before relying on this` (`compaction.rs:437`), which is honest but is not a substitute for keeping the correction.

**Other defects here.** The model fold blocks the turn inline — there is an explicit `TODO(compaction-async)` at `compaction.rs:537-542` naming the call site. `render_span` clips each block to 1 500 chars (`compaction.rs:474`), so a long assistant plan is summarized from its first 1 500 characters. And `keep_recent`=12 is a **message** count, not a turn count: one step with 6 parallel tool calls consumes 6 of the 12 slots, so the "recent" window can be two steps deep.

---

## 7. Token accounting

| Capability | Status | Evidence |
|---|---|---|
| One estimator? | ✅ one algorithm, `TokenMeter::estimate` | `contracts/meter.rs:58-130` |
| Structural, not BPE | word runs / punct runs / digit groups / one tok per CJK glyph | `meter.rs:48-100` |
| Per-model framing constants | `MESSAGE_FRAMING` 4, `IMAGE_TOKEN_ESTIMATE` 850, `TOOL_CALL_FRAMING` 8 | `context_engine.rs:253-258` |
| Calibration | EMA on `reported/estimated`, clamped 0.4–2.5, weight ≤0.5 | `context_engine.rs:294-304` |
| Anchor | provider-reported `input_total` + estimated tail | `context_engine.rs:176-181` |
| Provenance surfaced | `LimitsSource::{Config,Provider,Registry,Assumed}` | `context_engine.rs:12-23` |
| Model limit table | 29 prefix rows | `context_engine.rs:41-72` |
| Anchor cleared on transcript rewrite | ✅ in `replace_messages` | `session.rs:444-470` |
| Overhead = schemas + prefix | ✅ | `runtime.rs:request_overhead` |
| **TUI meter passes an empty prefix** | ❌ **under-reports by the whole system prompt** | `runtime.rs:2055` |

This is the best-designed part of the slice: one counter, one calibration, provenance carried to the UI, an anchor that prefers measurement over estimate, and a `ContextPart` breakdown that prices each labelled block (`turn.rs:1312-1340`) — which Claude Code does not show at all.

The one accounting bug that changes a decision: `context_status` calls `context_budget(&session, &[])` (`runtime.rs:2055`). With an anchor present that is harmless (the anchor's total already contains the prefix). But the anchor is cleared on every transcript rewrite — every fold, every prune, every first turn of a session (`session.rs:452-470`) — and in exactly those states `used = estimate(transcript) + overhead` where `overhead` has an **empty prefix**. The meter then under-reports the prompt by ~13–15k tokens, which is precisely when the user is watching the meter to decide whether to compact. `prepare_context_with_model` uses the real prefix (`runtime.rs:1751`), so the *decision* path is right and only the *display* path is wrong — but the display is what the human acts on.

Secondary: `HybridOptions::default()` gives `cosine` weight 0.15 while `estimate_message` charges a flat 850 tokens per image regardless of size — an image-heavy turn on a 200k window can be off by thousands in either direction, and `observe()` clamps the correction to 2.5×.

---

## 8. Ranked gaps

### Correctness bugs (wrong behaviour, not missing polish)

| # | Gap | Evidence | Effort |
|---|---|---|---|
| 1 | **No cache breakpoint on the transcript** — the whole conversation is billed at 1× on every step | `anthropic.rs:681-794`, `809-836` | S |
| 2 | **Deterministic fold keeps the 3 *oldest* user messages and drops the newest** — a mid-task correction is the first thing lost | `compaction.rs:827-832`, `915`, `952-955` | S |
| 3 | **A prepending hook injects at system index 0** — invalidates the entire cached prefix on every step it fires | `turn.rs:4187` | S |
| 4 | **TUI context meter passes an empty prefix** — under-reports by ~13–15k tokens whenever the anchor is absent (first turn, after every fold/prune) | `runtime.rs:2055` vs `1751` | XS |
| 5 | **Unverified-edits line moves `host_end`** — the cache breakpoint relocates when it toggles, changing the cached prefix length | `turn.rs:4115-4122`, `anthropic.rs:685-690` | S |
| 6 | **Code-index grep fallback runs every step on an unindexed repo** — up to 2 s of blocking I/O and up to 100 injected hits per step, keyed on the longest word in the request | `turn.rs:4149-4168`, `codeindex.rs:21-22`, `112` | M |
| 7 | **`retrieval_terms` sorts by length then truncates** — the 8 longest words, not the 8 best; short salient terms are dropped | `runtime.rs:retrieval_terms` | S |
| 8 | **Stale comment claims cosine is skipped** while `hybrid_recall` computes it — wrong guidance for anyone tuning weights | `runtime.rs:1459-1460` vs `memory.rs:499-502` | XS |

### Quality gaps (works, but leaks tokens, information or trust)

| # | Gap | Evidence | Effort |
|---|---|---|---|
| 9 | **Memory is injected twice**: whole file (~3k tok, always) *plus* retrieval (1.2k tok, selected). Retrieval should replace the file, not accompany it | `turn.rs:4063-4066` + `4133-4136`, `memory_files.rs:11-12` | M |
| 10 | **The instruction ladder's drop-whole policy names neither the file nor the reason**, and precedence is asserted in prose rather than enforced | `context.rs:786-802`, `779-782` | S |
| 11 | **`allowed-tools` in skill frontmatter is inert** — parsed, stored, never used to gate or admit tools | `skills/metadata.rs:203-229` vs `tools/core.rs:712-716` | M |
| 12 | **Skill catalogue may exceed the project-instructions budget** (16 KB vs 4 000 tok) and truncates silently to the operator | `skills/loader.rs:38`, `245-249` | S |

### Also worth fixing
- `keep_recent`=12 is a message count, so six parallel tool calls consume half the "recent" window (`compaction.rs:38`).
- No circuit breaker on summarizer failure — one failure falls straight to the deterministic fold, which is the path with the correction bug (`compaction.rs:554-556`).
- Model fold blocks the step inline; the `TODO(compaction-async)` is already written (`compaction.rs:537-542`).
- `render_span` clips each block to 1 500 chars, so a long plan is summarized from its opening (`compaction.rs:474`).
- The `machine_line` block puts a moving measurement (free disk, failed services) inside the cached region (`runtime.rs:1391-1399`).
- The relations block checks the budget but never adds to `spent` (`runtime.rs:1554-1563`).
- `MemoryFile::load` swallows read/decode errors (documented as deliberate, `memory_files.rs:34-39`), so a corrupt memory file reads as "no memories".
- No `/etc` instruction level, so a managed policy file can never be enforced (`context.rs:414-419`).
- `crates/vikram-codeindex` has no index on this checkout (`.vikram/codeindex.db` absent), so every session here runs the grep fallback.

### What is already better than the baseline
- **Hybrid recall beats LLM header-picking on cost and probably on quality**: BM25 + overlap + recency/importance + cosine, MMR-reranked, 0 tokens, 8-entry cap (`memory.rs:416-548`).
- **The token meter is one calibrated estimator with provenance**, not a `len()/4` guess, and the anchor prefers measurement (`context_engine.rs:231-320`, `168-181`).
- **Per-block cost attribution** in the inspector (`turn.rs:1312-1340`) — the operator can see which block is expensive, which the baseline does not offer.
- **Compaction is a journal-backed projection, not a destruction**: originals stay addressable by `through_seq` (`compaction.rs:1-6`, `252-257`).
- **The fold merges a previous checkpoint instead of re-deriving it** — the failure mode where summary #2 forgets everything summary #1 established is explicitly handled (`compaction.rs:418-469`).
- **The tool-call/result pairing guard** refuses a fold that would produce a transcript the provider rejects (`compaction.rs:198-242`, `313-315`).
- **Memory is visible and editable** through a CLI and a TUI picker (`memory_cmd.rs:16-24`, `terminal.rs:1231`).
- **The environment block is memoised per turn and the clock is quarantined last**, so midnight and mid-turn file writes do not bust the cache (`context.rs:153-182`, `turn.rs:4194-4203`) — the same insight as the baseline's date-in-a-reminder.
