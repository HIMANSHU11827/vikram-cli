# TUI doctor panel

## Scope

This increment closes comparison gap A13: the V2 TUI now has a read-only
`/doctor` command that renders runtime health checks in a panel, matching the
shape of the MiniMax Code `/doctor` TUI command. The MiniMax catalog entry
was missing in Vikram, which only had a CLI `doctor` verb.

The change is limited to `crates/vikram-tui-v2` and this document. It does not
touch `crates/vikram-os`; the adapter that feeds real doctor data into the
TUI is a separate increment.

## MiniMax evidence

The reference checkout was inspected read-only at commit
`787f87af8420e55fb7f3c51e254db696e6eb3ab2`.

- The catalog registers `doctor` as a read-only Runtime command with
  `discoverability: 'search-only'` and `readiness: 'immediate'`:
  `packages/tui/src/tui/commands/catalog.ts:343-348`.
- The shared descriptor defines the user-facing label and description:
  `packages/tui/src/application/command-descriptors.ts:27-30`.
- The command dispatcher routes `/doctor` to the configuration inspection
  flow: `packages/tui/src/tui/controller/product/command-flow.ts:1408`, which
  calls `showConfigurationInspection(false)`:
  `packages/tui/src/tui/controller/product/feature-flow.ts:1144`.
- The inspection surface renders repair *guidance* as text only, for example
  `Fix ${path}, restart MCode, then run /doctor again.`:
  `packages/tui/src/tui/features/inspection/product-inspection.ts:460-468`.
- `/doctor` stays available in side mode because it mutates nothing:
  `packages/tui/src/tui/commands/catalog.ts:47-61`.
- The requested anchor `packages/tui/src/cli/contract.ts:307-319` holds
  profile-option plumbing (`applyProfileCliOption`,
  `inheritProfileOption`, `rejectUnsupportedProfileOption`) in the inspected
  checkout and contains no doctor registration. The catalog registration was
  therefore traced through `packages/tui/src/tui/commands/catalog.ts` instead.

## What was adopted

- A small provider trait owned by the TUI crate:
  `TuiDoctorProvider` returns structured checks, and each check carries a
  name, a status, and a short detail string
  (`crates/vikram-tui-v2/src/doctor.rs:8-56`). The trait has one read method
  and no mutating method, so the TUI structurally cannot repair anything.
- A `/doctor` slash command registered in the TUI command catalog and the
  command palette:
  `crates/vikram-tui-v2/src/state.rs:340-343,5159-5162,6168-6171`.
  The palette entry is `Check runtime health` with the `/doctor` shortcut
  (`crates/vikram-tui-v2/src/state.rs:1062,1099,1136,1173`).
- A read-only panel: `DialogState::DoctorPanel` holds the checks, an optional
  `DoctorPanelNote` (loading or unavailable), and a scroll offset
  (`crates/vikram-tui-v2/src/state.rs:872-875,1035-1039`). The panel opens
  immediately and the checks are filled in by the event loop
  (`crates/vikram-tui-v2/src/state.rs:4221-4240`,
  `crates/vikram-tui-v2/src/lib.rs:1154-1192`).
- Rendering: every check is drawn with a status marker (`OK`, `WARN`,
  `FAIL`) and its detail, colored by status
  (`crates/vikram-tui-v2/src/render.rs:5071-5140`).
- Graceful degradation: with no provider wired, or when the provider fails,
  the panel shows `doctor data unavailable` instead of panicking
  (`crates/vikram-tui-v2/src/lib.rs:1157-1192`).
- A new entry point `run_tui_with_full_services` accepts an optional
  `Arc<dyn TuiDoctorProvider>` (`crates/vikram-tui-v2/src/lib.rs:393`).
  `run_tui_with_all_services` keeps its existing signature and passes
  `None`, so current callers are unaffected.

## What was deliberately left out

- No repair action and no `--fix` flag inside the TUI. The panel footer is
  `↑/↓ scroll · Esc close · read-only`, the panel emits no kernel `Op`, and
  keys pressed inside the panel produce no operation. Repairs stay an explicit
  CLI-only operation, consistent with the MiniMax inspection surface, which
  only prints repair guidance as text
  (`packages/tui/src/tui/features/inspection/product-inspection.ts:460-468`).
- No `vikram-os` adapter. The real doctor data source is wired by the parent
  increment, so this change stops at the TUI-owned contract.

## Tests

`crates/vikram-tui-v2/src/lib.rs:6899-7067`

- `doctor_slash_command_opens_read_only_panel`: `/doctor` is registered and
  opens the panel.
- `doctor_panel_renders_failing_check_as_failure`: a failing check renders as
  `[FAIL]` with its detail.
- `doctor_command_offers_no_repair_action`: the command emits no `Op`, no
  key inside the panel emits an `Op`, and neither the palette label nor the
  rendered panel offers a fix or repair action.
- `doctor_panel_degrades_when_provider_unwired`: an unwired provider and a
  failing provider both render `doctor data unavailable`.
- `doctor_command_palette_entry_opens_panel`: the command palette entry opens
  the panel.

`crates/vikram-tui-v2/src/doctor.rs:57-79` covers the check shape and the
status markers.
