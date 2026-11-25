# Memory

Isolated per user/profile/entity in SQLite. Controlled creation, retrieval, update and
deletion with ownership. The `scope` column is a free-form string: the runtime's conventions are
`global`, `user:<id>`, `project:<slug>`, `hive:<id>` and a bare session id
(`crates/vikram-runtime/src/memory.rs`).

## API (MemoryStore)

- `save(key, value, scope)`, `get(key, scope)`, `search(query, scope)`, `list(scope)`,
  `list_all()`, `delete(key, scope)`, `count(scope)`, `total_count()`, `consolidate()`.
- `save_with_embedding(key, value, scope, importance, embedding)` stores an importance weight and
  an f32 embedding (computed locally when none is passed).

## Retrieval into context

Retrieval is hybrid, not a single string match. `recall_terms(terms, scopes, limit)` and
`hybrid_recall(query, scopes, options)` fuse four signals
(`crates/vikram-runtime/src/memory.rs`, weights in `RecallWeights`):

1. BM25 over FTS5 (`memory_fts`, porter tokenizer); the raw negative-BM25 rank is mapped onto a
   positive scale, with a token-overlap fallback when FTS5 cannot run.
2. Recency, banded so a fresh note outranks an old one on a tie.
3. Importance, stored per entry.
4. Cosine similarity against a local embedding (`crates/vikram-runtime/src/embed.rs`), no cloud
   API; `cosine` is `None` when no query or stored embedding is available.

The runtime `MemoryStore` is one shared table separated only by that free-form `scope` string the model
chooses (default `global`), so scope alone is not a trusted identity binding. Per-turn recall is
therefore deny-first: `retrieved_memory` confines `recall_terms` to the host-controlled scopes
(`global` plus the current session id) and returns nothing when none are granted. See
[MEMORY_INTEGRATION.md](file:///home/himanshu/Desktop/VIKRAM-CLI/docs/MEMORY_INTEGRATION.md) for the
budget and isolation detail. The user/profile/entity guarantee in the tables above is the
stronger, store-enforced isolation (see [store.md](file:///home/himanshu/Desktop/VIKRAM-CLI/docs/store.md)).

## Learning

`LearningManager` proposes memory/skill/policy changes from a conversation;
approval-gated (auto / approval-required / suggest-only / disabled). Dedup via
`dedup_memory`. Audit log recorded.

## Evolution

`EvolutionEngine` (SQLite at `~/.vikram/evolution.db`) records experiences, reflects
into proposals, auto-applies low-risk memory additions, and tracks skill-evolution and
optimization candidates; hive runs record collaboration lessons. Model routing
(`crates/vikram-evolution/src/routing.rs`) ranks models per task category from recorded
experiences — a model earns its place by succeeding, not by its name. The MAPE-K self-check can
also hash operator-listed files (`evolution.integrity_watch`) and report a change once.

## Files

- `crates/vikram-runtime/src/memory.rs`
- `crates/vikram-runtime/src/embed.rs`
- `crates/vikram-runtime/src/learning.rs`
- `crates/vikram-evolution/src/*`

## Tests

Evolution lifecycle tests (15 scenarios) in `crates/vikram-evolution/tests/lifecycle.rs`.
