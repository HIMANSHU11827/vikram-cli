# TUI render budget

## Conclusion

Gap-map row **A14** is addressed in Vikram V2 by bounding streaming-delta
presentations to one frame per 50ms budget window. A burst can still update the
complete in-memory transcript, but repeated drained bursts no longer each cause
an immediate terminal draw.

This is a whole-frame, fixed-cadence bound. It does not claim to reproduce
MiniMax Code's cost-aware, per-streaming-unit pacing in full.

## Comparison evidence

### MiniMax Code

Reference (read-only):

- `packages/tui/src/tui/transcript/streaming-presentation.ts:47-92`

MiniMax holds the last rendered lines of an active streaming unit, derives its
presentation interval from measured render cost (bounded to 16-250ms), and
schedules a trailing render so the newest text reaches the screen. A unit that
stops streaming or changes width is rendered immediately.

### Vikram V2 baseline anchors

- `crates/vikram-tui-v2/src/lib.rs:51` — the bus may coalesce up to 256 events.
- `crates/vikram-tui-v2/src/lib.rs:283-591` — the TUI loop and draw path.
- `crates/vikram-tui-v2/src/lib.rs:500-527` — the previous burst drain applied
  one received event plus up to 256 queued events, then marked the frame dirty.
- `crates/vikram-tui-v2/src/lib.rs:418-420` — the dirty flag directly caused a
  terminal draw after each drained burst.
- `crates/vikram-tui-v2/src/state.rs:2517` — the existing 40ms animation and
  timeout tick already reports when animation state needs a redraw.

## Budget and event classification

The implementation is in:

- `crates/vikram-tui-v2/src/lib.rs:54` — 50ms streaming render budget.
- `crates/vikram-tui-v2/src/lib.rs:76` — event classification.
- `crates/vikram-tui-v2/src/lib.rs:89` — pure draw-decision helper.
- `crates/vikram-tui-v2/src/lib.rs:471-479` — budgeted and final-flush draw.
- `crates/vikram-tui-v2/src/lib.rs:563-621` — classified bus-burst drain.
- `crates/vikram-tui-v2/src/lib.rs:625-633` — trailing deadline wake-up.

### Budget value

The streaming budget is **50ms**. A fixed cadence is appropriate here because
the current TUI does not measure per-unit streaming render cost. Fifty
milliseconds coalesces provider chunk bursts while bounding streaming-only
presentations to at most 20 per second, and remains short enough for responsive
text feedback. The existing 40ms tick is retained for animation and timeout
semantics; it is not reused as the streaming budget.

The budget governs streaming-delta presentations. Urgent input/state changes
and unrelated existing animation redraw reasons remain immediate.

### Urgent events

Only append-only incremental output is budgeted:

- `EventMsg::TextDelta`
- `EventMsg::ThinkingDelta`

Every other kernel event is urgent and forces a draw immediately. This includes
tool start/completion/abort, errors, turn lifecycle events, approval and
question dialogs, belief/registry changes, and live-viewport changes. Pending
store or task operations that change dialog state are also urgent. Terminal
key, paste, mouse, and resize events retain their existing immediate draw
path.

## Flush guarantee

A suppressed streaming frame is never discarded:

1. The kernel event is applied to state immediately, even when its
   presentation is suppressed.
2. The pending streaming state remains marked dirty until a draw occurs.
3. The loop arms a deadline wake-up at the last draw plus 50ms, so the pending
   frame is presented even when no further event arrives.
4. On normal exit, pending streaming state is flushed before the loop exits,
   even when the budget window is still open. Terminal EOF uses this same exit
   path.

The final exit flush is the deliberate exception to the minimum interval: a
final frame must not be lost merely to preserve spacing.
