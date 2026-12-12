# Context Compaction

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Compaction keeps a long conversation inside the model window without losing the thread. It is a
*projection over the journal*, not a destructive edit: the append-only journal always holds every
message, and the working transcript is a folded view. Code:
[`compaction.rs`](../crates/vikram-runtime/src/compaction.rs).

## When it fires

`should_compact` folds when the transcript exceeds the trigger, computed from the
[`ContextBudget`](CONTEXT_MANAGEMENT.md) usable window. The trigger is
`context.trigger_percent` (default 72) of usable input, unless `context.auto_compact_limit` is set
(a fixed-cost ceiling clamped to the usable window, which wins over the percentage). Guards:

- A transcript shorter than `keep_recent + min_fold` (12 + 6 by default) is left alone — folding
  would not shrink it.
- **Zero usable budget is not a trigger.** When the prompt and tool set alone fill the window,
  nothing — folded or not — fits, so `should_compact` returns false rather than thrashing the
  journal.

`auto_compact` gates the automatic path; a manual `/compact` always works.

## Microcompaction

Before any summarizer is spent, `prepare_context` clears old tool results in place. At
`MICROCOMPACT_TRIGGER` (50% of the usable window) every tool result longer than
`MICROCOMPACT_MIN_CHARS` (400 characters) except the newest `MICROCOMPACT_KEEP_RESULTS` (8) is
replaced with `MICROCOMPACT_MARKER`, keeping its call id and `ok` flag so every call still has an
answer. The newest results — what the model is working from — are untouched, and a result already
carrying the marker is left alone, so a second pass is a no-op.

This costs no provider call and usually holds a session under the fold trigger outright; only a
transcript that microcompaction cannot shrink enough goes on to `should_compact`. The rewrite is
durable through `session.replace_messages`, but like a fold it is a projection: the journal keeps
every original tool result. It is gated on `context.auto_compact` with the fold.

## Folding safely

`compact(messages, policy, estimator, through_seq)` folds the older span into one summary message
and keeps the `keep_recent` tail verbatim. The fold boundary is chosen by `safe_split` /
`drop_oldest_consistent` so it never separates a `Block::ToolCall` from its `Block::ToolResult`;
`pairing_is_consistent` asserts the result stays coherent. The summary carries
`COMPACTION_SUMMARY_KEY`, `COMPACTION_THROUGH_KEY` (highest folded seq) and
`COMPACTION_FOLDED_KEY`, and is recognized by `is_compaction_summary` (host trust plus the exact
fold header — a message that merely quotes the header is content, not a marker).

**A repeat fold merges the previous checkpoint.** If the front of the transcript is already a
summary, `previous_checkpoint` extracts its body (dropping the old fold header and any degradation
note) and the summarizer is instructed with `SUMMARY_MERGE_INSTRUCTION` to update and extend it:
still-true entries are kept, resolved ones marked done, and the newer instruction wins where the
newly folded span corrects an older plan. A fresh summary would silently discard everything the
previous fold established.

The digest is structured, not a truncated blob: it buckets the folded span into Latest
instructions, Decisions, Work completed, Relevant files, Errors and blocked, Next steps, plus a
tool-call tally. When it must shrink, `trim_least_important` drops the lowest-priority buckets
first — so a decision or an open blocker survives longer than incidental file lists. If the model
summarizer is unavailable, the deterministic keyword fold renders with a `SUMMARY DEGRADED` note.

A fold is only accepted if it makes real progress: `make_progress` requires the result to be at
most `before − 15%` (a fold that frees less than 15% is refused, and a model summary that frees too
little is replaced by the deterministic fold).

## Summary size

`summary_ceiling` is one eighth of the usable window, clamped to `800..=12_000` tokens. The
clamp keeps a summary from being trivial on a million-token model and from dominating a small
local one.

`prune_transcript` and `active_context_tokens` support the lighter, non-summary trimming and the
"what does the live view actually cost" measurement used for metering.

## Speculative folds

The model-written fold is the one step that costs a full provider round-trip inside the turn.
`maybe_speculate_fold` runs at the end of every turn (`finish` in `turn.rs`): when the transcript
already crosses the trigger, it spawns `speculate_fold` on the runtime executor, which performs
only the summarizer half — plan, instruction, provider call — and stores a `WarmFold` (covered
prefix length, a hash of the rendered span, the raw summary body) per session in
`RuntimeInner::warm_folds`.

The next `prepare_context_with_model` collects it through `take_warm_fold` and hands it to
`apply_warm_fold`, which re-derives everything against the transcript *as it stands then*: the
covered span is a prefix, so messages appended since speculation stay verbatim behind the summary
— the fold is just less aggressive than a fresh plan, never less correct. A rewritten prefix, a
shifted body offset (an intervening fold), or a summary that no longer fits the ceiling returns
`None`, the entry is consumed, and the inline `compact_with_summarizer` path runs exactly as
before. The speculation respects `context.auto_compact` — no call is spent on a fold that can
never apply.

## Rebuilding after a restart

`project_from_journal(records)` replays the durable journal back into the same folded view,
honoring the compaction markers so a reopened session shows what the model last saw — not a raw
re-read of every line. The runtime hydrates sessions through this on boot
([`runtime.rs`](../crates/vikram-runtime/src/runtime.rs)).

## Boundaries that cross compaction

`digest_tool_output(content, ceiling)` is how an oversized tool result is folded in place, and
`delegation_brief` / `delegation_answer` reuse the same structured-digest machinery to bound what
crosses a delegation boundary. See [CONTEXT_MANAGEMENT.md](CONTEXT_MANAGEMENT.md).
