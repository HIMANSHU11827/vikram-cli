# TUI queue panel and runtime-inspector assessment

## Scope

This increment closes comparison gap A10 in
`docs/v2/05_MINIMAX_CODE_COMPARISON.md:51`: the V2 TUI now has an
editable queue panel that can enqueue a follow-up while a turn is active,
edit or remove queued text, and promote a queued message to the existing
immediate steer path.

The change is limited to `crates/vikram-tui-v2` and this document. It does
not change `vikram-loop` semantics, the kernel protocol, or the shared
runtime implementation.

## MiniMax evidence

The reference checkout was inspected read-only at commit
`787f87af8420e55fb7f3c51e254db696e6eb3ab2`.

- The MiniMax queue model exposes editable item content and distinct list,
  edit, and delete-confirmation modes:
  `packages/tui/src/tui/features/queue/panel.ts:10-30`.
- Its queue controller wires update and delete callbacks to those panel
  operations: `packages/tui/src/tui/controller/run/queue-flow.ts:122-128`.
- Its follow-up composer makes steer and queue explicit in the input UI:
  `packages/tui/src/tui/shell/composer.ts:243-264`. The comparison abbreviates
  this path as `composer.ts:243-258`; the file is present under
  `packages/tui/src/tui/shell/` in the inspected checkout.
- Its `steerNext` flow selects the next pending queue item and calls the
  runtime's steer operation:
  `packages/tui/src/tui/controller/run/queue-flow.ts:528-569`.
- The separate A11 background-work reference supplies active task snapshots
  through `TuiBackgroundWorkPanelOptions`:
  `packages/tui/src/tui/background-work/panel.ts:32-44`.

## What was added

### Queue state and editing

- `QueueDialogMode` and `DialogState::Queue` provide list, add, and edit
  modes in `crates/vikram-tui-v2/src/state.rs:852-920`.
- Queued messages are kept in TUI-local state and synchronized per session
  tab, so a message can still be changed or removed before it is submitted.
- The panel supports adding text, editing the selected message, removing the
  selected message, moving the selection, saving, and cancelling.
- `TuiState::take_ready_queue_ops` drains ready messages in FIFO order and
  emits `Op::UserPrompt { delivery: DeliveryMode::Queue }`:
  `crates/vikram-tui-v2/src/state.rs:5000-5018`.

Keeping the editable copy in the TUI is deliberate. Once an operation is
submitted to `vikram-loop`, the TUI cannot edit or remove it. The existing
coordinator contract queues `Op::UserPrompt` with
`DeliveryMode::Queue` and treats `DeliveryMode::Steer` as an immediate
control path while a turn is active:
`crates/vikram-loop/src/coordinator.rs:225-268,341-359`.

### Steering a queued message

Pressing `p` removes the selected queued message and emits the same
operation shape already used by the composer for immediate steering:
`Op::UserPrompt { text, delivery: DeliveryMode::Steer }`.
The coordinator therefore retains the existing steer semantics rather than
introducing a parallel control operation.

### Event-loop release

The event loop releases queued follow-ups only after it receives a
`TurnFinished` event for the active session. It handles both the first event
and events coalesced in the same read:
`crates/vikram-tui-v2/src/lib.rs:566-611`.

This preserves the existing bounded-redraw behavior. Queue release is an
ordinary event-loop action and marks the view dirty once, rather than adding
a separate render path or forcing a redraw for each queued message.

### Rendering

The queue uses the existing modal renderer and selection helpers:
`crates/vikram-tui-v2/src/render.rs:4090-4096,4602-4695`. It renders an
empty state, the selectable list, the add/edit editor, and context-sensitive
key hints.

## Key bindings

| Binding | Action |
|---|---|
| `Ctrl+X`, then `k` | Open the queue panel |
| `Up` / `Down` | Move the queue selection |
| `a` | Add a queued message |
| `e` or `Enter` in list mode | Edit the selected message |
| `d` | Remove the selected message |
| `p` | Promote the selected message to immediate steer |
| `Enter` in add/edit mode | Save the message |
| `Esc` in add/edit mode | Cancel editing and return to the list |
| `Esc` in list mode | Close the queue panel |

The leader binding is implemented in
`crates/vikram-tui-v2/src/keymap.rs:45,109`.

## TDD evidence

Three focused tests were added to the existing
`#[cfg(test)] mod tests` block in
`crates/vikram-tui-v2/src/lib.rs`:

- `editable_queue_panel_enqueues_edits_and_removes_messages`
- `queue_panel_promotes_message_to_immediate_steer`
- `queued_message_is_released_after_turn_finishes`

The required RED phase was observed before implementation:

1. The editable-panel test failed because the panel could not be opened:

   ```text
   thread 'tests::editable_queue_panel_enqueues_edits_and_removes_messages' panicked at crates/vikram-tui-v2/src/lib.rs:1865:9:
   queue panel should open
   test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 64 filtered out
   ```

2. The promotion test failed because no steer operation was emitted:

   ```text
   assertion `left == right` failed
     left: []
    right: [UserPrompt { text: "urgent", delivery: Steer }]
   test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 64 filtered out
   ```

3. The release test initially failed to compile because the state API did
   not yet exist:

   ```text
   error[E0599]: no method named `take_ready_queue_ops` found for struct `state::TuiState` in the current scope
     --> crates/vikram-tui-v2/src/lib.rs:1935:19
   error: could not compile `vikram-tui-v2` (lib test) due to 1 previous error
   ```

## Validation

All commands used the shared build target without changing the shared
checkout:

```text
export CARGO_TARGET_DIR=/home/himanshu/Work/vikram-cli/target
cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-tui/Cargo.toml -p vikram-tui-v2
cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-tui/Cargo.toml -p vikram-tui-v2 --all-targets -- -D warnings
cargo test --manifest-path /home/himanshu/Work/vikram-v2-tui/Cargo.toml -p vikram-tui-v2
```

Results:

- `cargo fmt`: exit 0.
- `cargo clippy --all-targets -- -D warnings`: exit 0.
- Full crate tests: 66 passed, 0 failed, 0 ignored, 0 measured.
- Doc tests: 0 passed, 0 failed.
- `git diff --check`: exit 0.

## Known limitations

- Queue contents are TUI-local and per session tab. They are not persisted
  across TUI restarts.
- Automatic release currently applies to the active session's queue. A queue
  belonging to a background or inactive tab remains editable in the TUI but
  is not automatically submitted as a session-specific operation by this
  increment.
- A queued message becomes immutable to the panel once it is submitted. This
  is inherent in the existing operation boundary: the runtime owns submitted
  work.
- The panel does not yet implement MiniMax's paused/failed states, restore or
  retry actions, or queued attachments. These are additional queue-management
  features rather than prerequisites for the A10 enqueue/edit/remove/promote
  flow.

## A11 assessment (superseded: implemented in a later increment)

A unified runtime inspector over skills, hooks, MCP, cron, tasks, and memory
was intentionally skipped in *this* bounded increment. It is now implemented:
see `docs/v2/29_TUI_RUNTIME_INSPECTOR.md` for the as-built inspector (7 surfaces,
including a Goals surface added later) and the `vikram-os` adapter. The text
below records why it was deferred here.

The existing `TuiRuntimeInfo` already carries skills, plugins, MCP servers,
and cron metadata
(`crates/vikram-tui-v2/src/lib.rs:178-190`), while task inspection is behind
the asynchronous `TuiTaskProvider` bridge
(`crates/vikram-tui-v2/src/lib.rs:198-207`) and memory inspection currently
has a separate slash-command path. However, the TUI does not expose a
complete, normalized runtime snapshot containing hook details, background
task state, and memory metadata in one place. Building that inspector would
therefore require broader runtime/provider and state-ownership changes beyond
the editable queue increment.

The MiniMax background-work panel demonstrates a unified, read-only view over
runtime-owned background work at
`packages/tui/src/tui/background-work/panel.ts:32-44`. Vikram should follow
that model in a later increment after its runtime can supply the required
snapshot without inventing or duplicating state.
