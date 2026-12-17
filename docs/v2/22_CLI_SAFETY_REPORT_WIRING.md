# CLI safety report wiring

## Scope

This increment wires the safety telemetry and verification provenance already produced by `vikram-loop` into the `vikram-os` run report and stream-JSON terminal event.

Base: `origin/v2/agent-loop-redesign` at `3d48af57b9adf27e8bc04505b420594d38f19e1a`.

Changed files:

- `crates/vikram-os/src/commands.rs`
- `crates/vikram-os/src/stream_json.rs`
- `docs/v2/22_CLI_SAFETY_REPORT_WIRING.md`

No file under `crates/vikram-loop`, `crates/vikram-kernel`, `crates/vikram-tui-v2`, or `crates/vikram-tools` was changed.

## Implementation

`RunReport` now carries the loop-owned types directly:

- `safety: SafetyTelemetry`
- `verification_provenance: Option<VerificationProvenance>`

The JSON report does not copy either shape by hand. Safety uses `SafetyTelemetry::to_json()`, which supplies `outcome`, `stuck_signal_counts`, and `veto_reasons`. Provenance uses the existing `serde::Serialize` implementation of `VerificationProvenance`, which supplies `checker`, `scope`, and `checked_at_ms`.

The coordinator currently consumes `TurnResult` internally, while the kernel's `TurnFinished` event carries only outcome and usage. Under this increment's strict ownership, the CLI therefore installs a local `LoopHook` collector. Its `on_stop` callback receives the authoritative `TurnPolicyState` used to build `TurnResult`, and projects it through `SafetyTelemetry::from_policy()` plus `TurnPolicyState::verification_provenance.clone()`. Both CLI run paths install the collector and apply its final snapshot to `RunReport`. `StopVetoed` events are also retained so a veto remains visible even when the turn does not reach a later stop-hook capture.

The stream-JSON `run.completed` event exposes `safety` and `verification_provenance` directly and keeps the identical values inside `result`. The `result` object remains byte-for-byte the same report payload printed by `--output-format json`.

## JSON contract

The CLI JSON report is now:

```json
{
  "session_id": "run-abc",
  "outcome": "completed",
  "text": "answer",
  "usage": {},
  "safety": {
    "outcome": "no_safety_signal",
    "stuck_signal_counts": {
      "repeating_action": 0,
      "repeating_error": 0,
      "repeating_result": 0,
      "repeating_error_family": 0,
      "alternating": 0,
      "polling_repeat": 0,
      "unchanged_verified_progress": 0,
      "monologue": 0
    },
    "veto_reasons": []
  },
  "verification_provenance": null
}
```

The terminal stream event adds the same two values at the envelope level and inside `result`:

```json
{
  "type": "run.completed",
  "status": "succeeded",
  "safety": {
    "outcome": "safety_signal_fired",
    "stuck_signal_counts": {},
    "veto_reasons": ["operator denied completion"]
  },
  "verification_provenance": {
    "checker": "cargo-check",
    "scope": ["/workspace/src/main.rs"],
    "checked_at_ms": 1700000000000
  },
  "result": {}
}
```

The abbreviated `stuck_signal_counts` and `result` above are examples only; real reports contain the complete loop-owned safety object and the full report.

## MiniMax comparison

### Adopted

- `packages/agent-modules/runaway-guard/src/contracts.ts:154-218` exposes an explicit turn-level guard summary with per-signal occurrence data and a complete signal record. Vikram adopts the reporting principle: safety signals are a first-class terminal report payload, not only internal steering state.
- `packages/agent-modules/session-report/src/session-report-service.ts:44-107` preserves skipped artifact names and reasons instead of omitting partial diagnostics. Vikram adopts the same explicit-diagnostics principle: absent verification provenance is serialized as `null`, and observed veto reasons are retained.

### Deliberately left out

- MiniMax's episode counts, maximum occurrences, first/last step indexes, reminder-injection flag, and reminder/controller decision are not copied. Vikram already defines the narrower `SafetyTelemetry` contract as one-shot stuck-signal counts plus veto reasons, and this increment wires that existing contract rather than replacing it.
- MiniMax's session artifact manifest, skipped-artifact collection file, and task-agent binding archive are outside a one-shot CLI run report and are not added here.
- No model-facing completion claim is treated as verification evidence. Provenance comes only from the host-owned loop policy state.

## TDD evidence

### RED: report and stream payload dropped the fields

Command:

```text
CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-clisafety \
  cargo test --manifest-path /home/himanshu/Work/vikram-v2-cli-safety/Cargo.toml \
  -p vikram-os includes_safety_and_verification_provenance -- --nocapture
```

Result: exit code `101`, 2 failed, 0 passed, 79 filtered out. Both failures were the intended contract failure:

```text
assertion `left == right` failed
  left: Null
 right: "no_safety_signal"
```

The failures came from:

- `run_report_json_includes_safety_and_verification_provenance`
- `stream_json_terminal_includes_safety_and_verification_provenance`

### RED: no authoritative collector path existed

Command:

```text
CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-clisafety \
  cargo test --manifest-path /home/himanshu/Work/vikram-v2-cli-safety/Cargo.toml \
  -p vikram-os run_telemetry_collector_captures_loop_safety_and_verification_provenance -- --nocapture
```

Result: exit code `101`, with the expected missing contract:

```text
error[E0433]: cannot find type `RunTelemetryCollector` in this scope
error[E0599]: no method named `apply_telemetry` found for struct `commands::RunReport`
```

### GREEN

The focused telemetry filter passed 3 tests, 0 failed. The full `vikram-os` suite passed 121 tests, 0 failed:

- library unit tests: 82 passed
- binary unit tests: 6 passed
- `cli_e2e`: 22 passed
- `end_to_end`: 2 passed
- `spawn_gate_coverage`: 3 passed
- `tools_and_extensions_e2e`: 6 passed
- doc tests: 0

## Final gates

All gates used `CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-target-clisafety`.

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-cli-safety/Cargo.toml -p vikram-os -- --check`: exit 0.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-cli-safety/Cargo.toml -p vikram-os --all-targets -- -D warnings`: exit 0, no warnings.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-cli-safety/Cargo.toml -p vikram-os`: exit 0, 121 passed, 0 failed.

Cargo printed the workspace's pre-existing notice that a profile under `vendor/wavo/Cargo.toml` is ignored because it is not a root package. It did not affect any gate.

## Deliberately not changed

- Stuck detection order, thresholds, shape matching, guidance, and one-shot steering behavior.
- Verification pass/skip semantics, including skipped verification remaining a veto.
- Existing report keys and their meanings.
- The kernel event schema and `vikram-loop` coordinator API.
- `docs/v2/05_MINIMAX_CODE_COMPARISON.md` and `docs/v2/09_CLI_STREAM_JSON.md`.

## Remaining risk

A turn that terminates before the stop hook, such as a provider error, cancellation, or outer timeout, has no final `TurnPolicyState` snapshot. Such a report uses the explicit no-safety baseline plus any `StopVetoed` reasons already observed. Exposing the exact `TurnResult.safety` projection for every abnormal ending requires a coordinator or kernel event channel that carries the completed `TurnResult`; that would require changing crates outside this increment's ownership.
