# Token Management

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Token accounting in VIKRAM is estimated, calibrated, and persisted. It never hardcodes a model's
window, never replaces a token count with a raw character count, and never records a number the
provider did not report as though it had.

The code lives in [`context_engine.rs`](../crates/vikram-runtime/src/context_engine.rs)
and the durable ledger in [`vikram-store`](../crates/vikram-store/src/lib.rs).

## Counting

`TokenEstimator` is the single structural counter for the whole runtime. Its estimate is
structural — word runs, punctuation runs, digit groups, one token per CJK glyph, per-message
framing — and then *calibrated*: every completed request compares its own estimate against the usage
the provider reported and nudges a learned ratio toward the truth (clamped to `0.4..=2.5`, and
weighted so one outlier cannot flip it).

- `estimate_text` / `estimate_message` / `estimate_messages` — the estimate path.
- `observe(estimated, reported)` — folds one provider report into the ratio.
- `ratio` / `observations` — how far calibration has run (0 observations means pure estimate).

`estimate_message` walks every block rather than `text_body`, because `text_body` drops tool-call
arguments and reasoning — the two largest payloads an agent produces. Images cost a fixed mid-range
estimate; a tool call costs its name plus JSON scaffolding.

There is exactly one counter. No subsystem keeps a second, divergent tally.

## Model limits

`ModelLimits::resolve(model, configured, advertised)` decides the window and output ceiling in
priority order, recording provenance in `LimitsSource`:

1. **Config** — an explicit user override.
2. **Provider** — the window the provider advertised for this model.
3. **Registry** — a built-in table (`REGISTRY`) keyed by model name.
4. **Assumed** — the floor `ASSUMED_CONTEXT_WINDOW` (32,768) / `ASSUMED_MAX_OUTPUT` (4,096), used
   only when nothing else is known.

`is_assumed()` is true only for the last case, and the interface marks assumed figures (`*`) and
estimated ones (`~`) so the operator never reads a guess as a guarantee. The limit is never baked
into a call site; it is resolved per model every time. Registry lookup matches the last `/`
segment, accepts dated suffixes as prefix hits, and never matches inside a longer token.

## The usable-input budget

`ContextBudget::usable_input()` is what a request may actually carry:

```
usable = window − output_reserve − overhead − safety_margin
```

all saturating (it clamps at zero, it never goes negative). `output_reserve` is
`max_output_tokens`; `overhead` is the cost of the tool schemas plus the fixed prefix messages;
`safety_margin_percent` (8 by default) is held back from every model. `fit(tokens)` and
`remaining(used)` answer the two questions the loop asks each turn. `ContextStatus` pairs a budget
with the tokens currently used and whether that figure is measured or estimated.

Once a provider reports usage, that figure becomes the anchor and only messages appended since it
are estimated (`active_context_tokens`); re-estimating a long transcript every step is slower and
less accurate than trusting the number we were given.

## The persisted ledger

Every turn's cost is written to the `usage` table so accounting survives a restart and can be
summed across sessions. One row per turn:

| column | meaning |
| --- | --- |
| `session` | the conversation that spent it |
| `model` | the model charged |
| `prompt_tokens` / `completion_tokens` / `total_tokens` | the figures |
| `measured` | 1 = the provider reported this pair; 0 = estimator fallback |

`record_usage`, `list_usage`, `usage_totals`, `usage_grand_totals`, and `delete_usage_for_session`
back it; deleting a session cascades its usage rows. The runtime writes the row in
[`turn.rs`](../crates/vikram-runtime/src/turn.rs): when the provider reported both input and
output it records them as `measured`, otherwise it records the estimator's numbers with
`measured = false`. An estimate is always labelled an estimate — that is the "no fake token
statistics" rule made structural rather than a convention.
