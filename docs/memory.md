# Memory

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

The runtime memory store is one SQLite table (`memory`, plus the `memory_fts` FTS5 index and a
`memory_scopes` binding table). The `scope` column is a free-form string: the conventions are
`global`, `user:<id>`, `project:<slug>`, `hive:<id>` and a bare session id
(`crates/vikram-runtime/src/memory.rs`).

**Scope is not an identity binding.** It is chosen by the model, defaults to `global`, and the table
has no user or profile column. The stronger, store-enforced isolation in this codebase lives in the
owned tables (users, profiles, entities, sessions, relations) — see [store.md](store.md) — not in
the memory table.

## API (MemoryStore)

- `save(key, value, scope)`, `get(key, scope)`, `search(query, scope)`, `list(scope)`,
  `list_all()`, `delete(key, scope)`, `count(scope)`, `total_count()`, `consolidate()`.
- `save_with_embedding(key, value, scope, importance, embedding)` stores an importance weight and
  an f32 embedding (computed locally when none is passed).

## Retrieval into context

Retrieval is hybrid, not a single string match. `hybrid_recall(terms, scopes, limit, options)`
fuses four signals (`crates/vikram-runtime/src/memory.rs`, weights in `RecallWeights`):

1. BM25 over FTS5 (`memory_fts`, porter tokenizer); the raw negative-BM25 rank is mapped onto a
   positive scale, with a per-term `LIKE` token-overlap fallback when FTS5 cannot run.
2. Recency, banded so a fresh note outranks an old one on a tie.
3. Importance, stored per entry.
4. Cosine similarity against a local embedding (`crates/vikram-runtime/src/embed.rs`), no cloud
   API; the signal is skipped when no query or stored embedding is available.

`recall_terms(terms, scopes, limit)` is the older term-hit ranking, used where MMR reranking is not
wanted.

Per-turn recall is permission-based: `retrieved_memory` calls `hybrid_recall` confined to the
host-controlled scopes (`global` plus the current session id) and returns nothing when none are
granted. See [MEMORY_INTEGRATION.md](MEMORY_INTEGRATION.md) for the budget and isolation detail.

## Providers

`config.memory_provider` selects the memory backend (`crates/vikram-runtime/src/memory_provider.rs`):

- `builtin` (default) — the SQLite store above plus `memory.md`/`USER.md` snapshots.
- `mem0` — the [mem0 Platform](https://docs.mem0.ai) REST API. Requires `MEM0_API_KEY` in the
  environment (boot fails without it — an explicitly named backend never silently falls back);
  `MEM0_API_URL` overrides the base (default `https://api.mem0.ai`). Every call is scoped to the
  live session id as mem0's `user_id`. Per turn it warms a search at turn start
  (`queue_prefetch`), injects hits into recall as `provider:external`, and syncs each completed
  turn via `POST /v3/memories/add/`. It also advertises two tools: `mem0_search` (read) and
  `mem0_remember` (verbatim store, `infer: false`). All calls are best-effort — a mem0 outage
  degrades recall to empty and never fails a turn.

External providers can also be registered programmatically with
`MemoryProviderManager::add_external` (one external slot; `builtin` sorts ahead of externals
when both are registered). Provider-declared tool schemas become callable through
`MemoryProviderTool`, which guesses `Read` for lookup-shaped names and `Write`/`LocalMutation`
otherwise.

## Learning

`LearningManager` proposes memory/skill/policy changes from a conversation;
approval-gated (auto / approval-required / suggest-only / disabled). Dedup via
`dedup_memory`. Audit log recorded.

## Evolution

`EvolutionEngine` (SQLite at `~/.vikram/evolution.db`) records experiences, reflects
into proposals, auto-applies low-risk memory additions, and tracks skill-evolution and
optimization candidates; hive runs record collaboration lessons. Model routing
(`crates/vikram-evolution/src/routing.rs`) ranks models per task category from recorded
experiences. The MAPE-K self-check can also hash operator-listed files
(`evolution.integrity_watch`) and report a change once.

## Files

- `crates/vikram-runtime/src/memory.rs`
- `crates/vikram-runtime/src/embed.rs`
- `crates/vikram-runtime/src/learning.rs`
- `crates/vikram-evolution/src/*`

## Tests

The evolution lifecycle suite has 15 tests in `crates/vikram-evolution/tests/lifecycle.rs`; the
crate also ships `autonomous_evolution.rs` (27), `store_backed_metrics.rs` (14) and
`self_trial.rs` (7).
