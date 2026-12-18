# TUI unified runtime inspector

> **Update (2026-12-18):** the inspector now has **seven** surfaces: Skills, Hooks,
> MCP servers, Cron jobs, Background tasks, **Goals** (listed before Memory so the
> last-surface scroll contract holds), and Memory. `TuiRuntimeSurface::all().len()` is 7;
> the `vikram-os` adapter lists persisted session goals from the kernel `goals` space via
> `vikram_loop::goal::list_session_goals`. The historical text below still describes the
> original six-surface increment.

## Scope

This increment closes comparison gap A11: the V2 TUI now has ONE read-only
`/inspect` panel that shows the state of the runtime surfaces that were
previously exposed only as raw metadata: skills, hooks, MCP servers,
cron/scheduled jobs, background tasks, and memory.

The change is limited to `crates/vikram-tui-v2` and this document. It does
not touch `crates/vikram-os`; the adapter that feeds real runtime data into
the TUI is a separate increment.

The increment was first built on `9ed4a10` and was rebased onto
`112cefa` (`feat(v2): replace /mode with /permissions posture picker`) when
`origin/v2/agent-loop-redesign` advanced during the work. The upstream
commit also changed the TUI crate, so the new entry point carries the
upstream `on_permission_switch` parameter through unchanged.

A11 was explicitly deferred by the queue-panel increment
(`docs/v2/12_TUI_QUEUE_AND_RUNTIME_INSPECTOR.md`), which recorded that the
TUI did not expose "a complete, normalized runtime snapshot containing hook
details, background task state, and memory metadata in one place". This
increment supplies exactly that snapshot contract, owned by the TUI crate.

## MiniMax evidence

The reference checkout was inspected read-only at commit
`787f87af8420e55fb7f3c51e254db696e6eb3ab2`.

- The MiniMax background-work panel is described in its own source as a
  "Unified, read-only detail surface for mutable work owned by Runtime":
  `packages/tui/src/tui/background-work/panel.ts:69-70`.
- Its options carry a background-task snapshot getter together with
  navigation callbacks:
  `packages/tui/src/tui/background-work/panel.ts:32-44` (the interface
  continues to line 49).
- The MiniMax queue panel item shape is a small list of entries where each
  entry carries its own optional status (`queued`, `paused`, `failed`) and
  an optional failure reason:
  `packages/tui/src/tui/features/queue/panel.ts:10-16`.
- The queue panel options also carry the mutating callbacks
  (`onUpdate`, `onDelete`, `onRestore`, `onRetry`):
  `packages/tui/src/tui/features/queue/panel.ts:20-31`.

## What was adopted

- One provider trait owned by the TUI crate, `TuiRuntimeInspectorProvider`,
  returns the WHOLE inspector snapshot in one call:
  `crates/vikram-tui-v2/src/inspector.rs:113-117`. The trait has one read
  method and no mutating method, so the TUI structurally cannot start, stop,
  or repair anything.
- A normalized snapshot model:
  - `TuiRuntimeSurface` enumerates the six inspected surfaces and fixes
    their display order: `crates/vikram-tui-v2/src/inspector.rs:8-43`.
  - `TuiRuntimeInspectorStatus` carries the four background-work states
    (active, waiting, failed, idle) with a distinct marker per state:
    `crates/vikram-tui-v2/src/inspector.rs:45-63`.
  - `TuiRuntimeInspectorEntry` pairs a surface, a name, a status, and a
    short detail string: `crates/vikram-tui-v2/src/inspector.rs:66-89`.
  - `TuiRuntimeInspectorSnapshot` is the whole snapshot and can group
    entries per surface: `crates/vikram-tui-v2/src/inspector.rs:91-110`.
- A `/inspect` slash command registered in the TUI command catalog and the
  command palette:
  `crates/vikram-tui-v2/src/state.rs:429-432,5353-5357,6413-6417`. The
  palette entry is `Inspect runtime surfaces` with the `/inspect` shortcut
  (`crates/vikram-tui-v2/src/state.rs:1220,1259,1298`).
- A read-only panel: `DialogState::RuntimeInspector` holds the entries, an
  optional `RuntimeInspectorNote` (loading or unavailable), and a scroll
  offset: `crates/vikram-tui-v2/src/state.rs:974-977,1145-1149`. The panel
  opens immediately and the snapshot is filled in by the event loop
  (`crates/vikram-tui-v2/src/state.rs:4390-4409`,
  `crates/vikram-tui-v2/src/lib.rs:1271-1306`).
- Rendering: every surface is listed, and every entry is drawn with its
  status marker and detail, colored by status
  (`crates/vikram-tui-v2/src/render.rs:5175-5269`).
- Graceful degradation: with no provider wired, or when the provider fails,
  the panel shows `runtime inspector data unavailable` instead of panicking.
- A new entry point `run_tui_with_runtime_inspector_services` accepts an
  optional `Arc<dyn TuiRuntimeInspectorProvider>`
  (`crates/vikram-tui-v2/src/lib.rs:439-471`). `run_tui_with_full_services`
  keeps its existing signature and passes `None`, so current callers are
  unaffected.

## What was deliberately left out

- No mutating action inside the inspector. The panel footer is
  `↑/↓ scroll · Esc close · read-only`, the panel emits no kernel `Op`, and
  keys pressed inside the panel produce no operation. MiniMax's queue panel
  `onUpdate`/`onDelete`/`onRestore`/`onRetry` callbacks
  (`packages/tui/src/tui/features/queue/panel.ts:20-31`) and the
  background-work panel's `onOpenAgent`/`onEnterSession` navigation
  (`packages/tui/src/tui/background-work/panel.ts:32-44`) were deliberately
  not adopted.
- ONE unified snapshot instead of MiniMax's separate panels. MiniMax keeps
  background work and the queue in two separate panels; Vikram uses one
  snapshot and one panel so skills, hooks, MCP servers, cron jobs,
  background tasks, and memory can be read together.
- Background tasks are listed with their status only. Task controls
  (`/kill`, `/tasks`) stay where they already are, and the inspector
  offers no kill action.
- No `vikram-os` adapter. The real runtime data source is wired by the
  parent increment, so this change stops at the TUI-owned contract.

## Tests

`crates/vikram-tui-v2/src/lib.rs:7219-7484`

- `runtime_inspector_slash_command_opens_unified_panel`: `/inspect` is
  registered and opens the panel.
- `runtime_inspector_panel_lists_every_runtime_surface`: the panel lists
  all six runtime surfaces.
- `runtime_inspector_panel_scrolls_to_the_last_surface`: the panel scrolls
  far enough to reveal the last surface's entry.
- `runtime_inspector_marks_failed_background_task_as_failed`: a failing
  background task renders as `[FAILED]` with its detail.
- `runtime_inspector_emits_no_mutating_ops`: the command emits no `Op`, no
  key inside the panel emits an `Op`, and neither the palette label nor the
  rendered panel offers a kill, fix, or repair action.
- `runtime_inspector_degrades_when_provider_unwired`: an unwired provider
  and a failing provider both render `runtime inspector data unavailable`.
- `runtime_inspector_palette_entry_opens_panel`: the command palette entry
  opens the panel.

`crates/vikram-tui-v2/src/inspector.rs:120-178` covers the entry shape, the
status markers, snapshot grouping, and surface labels.

## TDD evidence

The RED phase was observed before implementation, against base
`9ed4a10`.

1. The panel-opening test failed at runtime because `/inspect` was not a
   registered command:

   ```text
   thread 'tests::runtime_inspector_slash_command_opens_unified_panel' panicked at crates/vikram-tui-v2/src/lib.rs:7084:9:
   expected the runtime inspector panel to open:
   ...
   test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 74 filtered out
   ```

2. The remaining inspector tests were then added against the base tree and
   failed to compile, because the capability did not exist yet:

   ```text
   error[E0432]: unresolved import `crate::state::PendingRuntimeInspectorOp`
   error[E0609]: no field `pending_runtime_inspector_op` on type `state::TuiState`
   error[E0425]: cannot find function `process_pending_runtime_inspector_op` in this scope
   error[E0599]: no variant named `RuntimeInspector` found for enum `DialogState`
   ```

## Validation

All commands used a dedicated build target and the isolated worktree:

```text
export CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-inspector
cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-inspector/Cargo.toml -p vikram-tui-v2 -- --check
cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-inspector/Cargo.toml -p vikram-tui-v2 --all-targets -- -D warnings
cargo test --manifest-path /home/himanshu/Work/vikram-v2-inspector/Cargo.toml -p vikram-tui-v2
cargo check --manifest-path /home/himanshu/Work/vikram-v2-inspector/Cargo.toml -p vikram-os
```

Results:

- `cargo fmt --check`: exit 0.
- `cargo clippy --all-targets -- -D warnings`: exit 0, no warnings.
- Full crate tests: 85 passed, 0 failed, 0 ignored, 0 measured.
- Doc tests: 0 passed, 0 failed.
- `cargo check -p vikram-os`: exit 0.

## Known limitations

- The inspector is only as complete as the provider that feeds it. Until the
  `vikram-os` adapter lands, the panel always shows
  `runtime inspector data unavailable`.
- The snapshot is a point-in-time read. The panel does not poll; it is
  refreshed by re-running `/inspect`.
- The provider is deliberately separate from `TuiRuntimeInfo`. That struct
  already carries skills, plugins, MCP servers, and cron metadata, but it has
  no background-task or memory state, and background tasks are owned by the
  asynchronous `TuiTaskProvider` bridge. Reusing it would have required
  inventing a second, inconsistent view of the same runtime.
