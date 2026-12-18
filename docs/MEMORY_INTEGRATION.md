# Memory Integration

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Relevant durable memory is pulled into the prompt each turn — within a token budget, ranked for the
current question, and confined to what this conversation is allowed to see. The retrieval path is
[`memory.rs`](../crates/vikram-runtime/src/memory.rs) and
[`runtime.rs`](../crates/vikram-runtime/src/runtime.rs); the broader memory subsystem (learning,
evolution) is described in [memory.md](memory.md).

## Retrieval into the context builder

`retrieved_memory(session)` runs once per step, before the transcript is assembled, and only when
`context.memory_retrieval` is on:

1. Take the most recent user message as the query.
2. Derive overlap terms from it (`retrieval_terms`).
3. Rank stored entries with `hybrid_recall(terms, scopes, 8, HybridOptions::default())` — BM25 over
   FTS5, token overlap, recency, importance, and MMR reranking. (No local query embedding is
   available to the runtime, so the cosine signal is skipped unless a future embedder supplies
   one.)
4. Lay the results into a block under `context.memory_budget_tokens`, stopping at entries that would
   not fit. Entries already carried by the frozen `MEMORY.md`/`USER.md` snapshot are not repeated,
   because the block is in every prompt and a keyword match on it would spend the budget twice.

## Ranking

`hybrid_recall` scores each candidate on the fused signals and reranks for diversity. The stored
`search` only answers a whole-phrase question; recall answers "what does this turn overlap with".
When FTS5 cannot run, a per-term parameterized `LIKE` sweep produces the token-overlap score, so
retrieval degrades but never breaks.

## Isolation — the security rule

The runtime `MemoryStore` is a single shared table; every conversation writes into it, separated only
by a `scope` column. **`scope` is free-form text chosen by the model** (it defaults to `global`), so
it is not itself a trusted identity binding.

Because of that, recall is permission-based: `retrieved_memory` passes only the scopes the *host* controls
— `global` plus the current session's own id — and `hybrid_recall` confines results to exactly the
scopes named, returning nothing when none are given. The model can influence which *terms* are
matched; it cannot widen the *scopes* recalled. This closes the cross-conversation leak where an
unscoped sweep would surface another session's notes into this one's context.

`learning::bind_session_memory_scopes` is what writes the session's `user:`/`project:` shelf
bindings, and it runs before retrieval so a note written in a previous session is reachable where
the host decided it should be.

A deliberate consequence: an entity- or profile-wide shared memory that should be recalled across
sessions is not, until those scopes are assigned by the host rather than typed by the model. The
user/profile/entity isolation that the higher-level store enforces through its owned tables is a
separate, stronger guarantee — see [store.md](store.md) and [security.md](security.md).

## Where it is metered

The memory block is part of the request's accounting; it competes for the same usable window as the
transcript and instructions and is capped before the request is sent
([CONTEXT_MANAGEMENT.md](CONTEXT_MANAGEMENT.md)).
