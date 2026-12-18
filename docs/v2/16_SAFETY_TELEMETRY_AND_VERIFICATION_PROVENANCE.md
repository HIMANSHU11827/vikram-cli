# Safety telemetry and verification provenance

## Scope

This increment adds loop-side safety telemetry for A22 and host-owned verification provenance for A23 in:

- `crates/vikram-loop/src/policy.rs`
- `crates/vikram-loop/src/turn.rs`

The current checkout differs from the original gap-row briefing in two ownership-sensitive ways:

1. The CLI JSON `RunReport` is defined in `crates/vikram-os/src/commands.rs:721-752`, not in `vikram-loop/src/turn.rs`. Its stream-json terminal payload is assembled in `crates/vikram-os/src/stream_json.rs:120-137`.
2. `VerifyResult` is constructed by out-of-scope code in `crates/vikram-os/src/verify.rs` and `crates/vikram-loop/tests/loop_integration.rs`. Adding a required struct field would break those existing literals.

Those files were not modified because this increment owns only `policy.rs`, `turn.rs`, and this document. The loop now produces the complete additive telemetry/provenance payload for the downstream report owner to consume.

## Fields and behavior added

### Stuck-signal counts

- `StuckShape::ALL`: the complete eight-shape registry, including `RepeatingResult`, `RepeatingErrorFamily`, `PollingRepeat`, and `UnchangedVerifiedProgress`.
- `StuckShape::as_str()`: stable JSON-safe names for every shape.
- `StuckDetector::signal_counts()`: a `BTreeMap<String, u32>` containing every shape, including explicit zero counts. The existing one-shot `fired` set is the source of truth, so each shape is reported as `0` or `1` without changing detection or steering semantics.
- `TurnPolicyState::veto_reasons`: persistent veto reasons, separate from `veto_nudges`, which remain step-scoped and are cleared by `clear_step_nudges()`.
- `SafetyTelemetry`: turn-level report data with `stuck_signal_counts` and `veto_reasons`.
- `SafetyTelemetry::to_json()`: emits `outcome`, `stuck_signal_counts`, and `veto_reasons`. When nothing fired, `outcome` is explicitly `"no_safety_signal"`; every shape count is still present as zero.
- `TurnResult::safety`: carries the completed telemetry projection.

Every stop veto now remains visible after the step-local nudge is cleared. A skipped-verification veto is recorded in `veto_reasons` without incrementing `veto_count`, preserving the existing rule that a configuration skip does not burn the normal veto budget.

### Verification provenance

- `VerificationProvenance::checker`: checker identity.
- `VerificationProvenance::scope`: edited paths checked by the host.
- `VerificationProvenance::checked_at_ms`: Unix-millisecond completion time.
- `VerifyRunner::checker_identity()`: backward-compatible trait method; the default is the honest value `"unknown"`, and existing runners may override it.
- `TurnPolicyState::verification_provenance`: the latest host-owned provenance record.
- `TurnResult::verification_provenance`: the provenance record exposed with the turn result.

Provenance is recorded adjacent to the `VerifyResult`, rather than as a new required `VerifyResult` field, because the existing out-of-scope struct literals would stop compiling. This preserves source compatibility while separating checker facts from the model-facing proposal/summary.

## MiniMax evidence

- Guard summaries include per-signal episode/occurrence data and a complete signal record: `packages/agent-modules/runaway-guard/src/contracts.ts:154-176`.
- The guard exposes reminder/signal kinds while retaining one observation path: `packages/agent-modules/runaway-guard/src/contracts.ts:178-218`.
- Session-report collection retains skipped-artifact names and reasons instead of omitting partial diagnostics: `packages/agent-modules/session-report/src/session-report-service.ts:44-107`.
- Verification mode is derived from the route actually used, independent of the worker's completion proposal: `packages/agent-modules/goal/src/verification/verification-policy.ts:18-26`.
- Goal terminal state is host-owned and distinct from model proposals: `packages/agent-modules/goal/src/types.ts:272-300`.
- The host-side final-reply gate observes accepted completion separately from the worker turn: `packages/agent-modules/goal/src/final-reply.ts:129-145`.

The cited MiniMax verification-policy file establishes route-derived verifier ownership but does not itself contain the three requested provenance fields; Vikram's `VerificationProvenance` makes those fields explicit.

## JSON shape

### Existing CLI report keys (unchanged in this increment)

```json
{
  "session_id": "run-abc",
  "outcome": "completed",
  "text": "answer",
  "usage": {}
}
```

The existing keys and meanings remain unchanged.

### New loop-side safety payload

```json
{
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
}
```

When a stuck signal or veto occurs, `outcome` is `"safety_signal_fired"`, the relevant count is nonzero, and/or `veto_reasons` contains the reason.

### New verification provenance payload

```json
{
  "checker": "cargo-check",
  "scope": ["/workspace/src/main.rs"],
  "checked_at_ms": 1765993200000
}
```

### Intended additive CLI report shape after downstream integration

```json
{
  "session_id": "run-abc",
  "outcome": "completed",
  "text": "answer",
  "usage": {},
  "safety": {
    "outcome": "no_safety_signal",
    "stuck_signal_counts": {},
    "veto_reasons": []
  },
  "verification_provenance": null
}
```

Only `safety` and `verification_provenance` are new; all existing keys retain their meaning. The actual CLI report cannot be updated in this worktree without changing the out-of-scope `vikram-os` files described above.

## RED evidence

Tests were added before production implementation. The first RED compile failed for the expected missing contract:

```text
error[E0407]: method `checker_identity` is not a member of trait `VerifyRunner`
error[E0599]: no method named `signal_counts` found for struct `policy::StuckDetector`
error[E0609]: no field `verification_provenance` on type `policy::TurnPolicyState`
error[E0433]: cannot find type `SafetyTelemetry` in this scope
error[E0425]: cannot find function `max_steps_reached` in this scope
error: could not compile `vikram-loop` (lib test) due to 8 previous errors
```

Command:

```text
CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-safety-target \
  cargo test --manifest-path /home/himanshu/Work/vikram-v2-safety/Cargo.toml -p vikram-loop --lib
```

Exit code: `101`.

## GREEN evidence

All commands used the dedicated target directory `/home/himanshu/Work/vikram-v2-safety-target`.

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-safety/Cargo.toml -p vikram-loop`: passed.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-safety/Cargo.toml -p vikram-loop --all-targets -- -D warnings`: passed with no warnings.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-safety/Cargo.toml -p vikram-loop`: passed.
  - Unit tests: 54 passed, 0 failed.
  - Integration tests: 26 passed, 0 failed.
  - Doc tests: 0 passed, 0 failed.
  - Total: 80 passed, 0 failed.

Invariant coverage includes:

- every stuck shape has an explicit count;
- a stuck shape still fires only once;
- skipped verification remains a veto, does not clear unverified edits, does not set `has_verified_pass`, and does not burn `veto_count`;
- the hard `max_steps` predicate remains a wall at the configured limit;
- existing permission-based permission and approval integration tests remain green.

## Deliberately not changed

- Stuck detection order, thresholds, shape matching, guidance, and one-shot steering behavior.
- The permission-based permission floor and approval path.
- The hard `max_steps` outcome/reason semantics.
- The skip-is-a-veto rule and its non-veto-budget behavior.
- `crates/vikram-loop/src/tool.rs`, `permissions.rs`, `coordinator.rs`, `ask_user.rs`, `streaming_executor.rs`, and `lib.rs`.
- `crates/vikram-os`, other crates, install scripts, CI, and the comparison matrix.
- Dependencies.

## Limitations and remaining integration

1. ~~The actual CLI JSON report still needs additive `safety` and `verification_provenance` keys~~ — **resolved** by `22_CLI_SAFETY_REPORT_WIRING.md` (`RunReport` carries `safety` and `verification_provenance`; stream-JSON terminal event exposes both).
2. `VerifyResult` still has its original `passed`, `skipped`, and `summary` fields. Exact provenance fields on that struct require updating the out-of-scope literals in `crates/vikram-os/src/verify.rs` and `crates/vikram-loop/tests/loop_integration.rs`.
3. Existing checker implementations report `"unknown"` until they override `VerifyRunner::checker_identity()`.
4. The scope contains absolute edited paths. A future report-layer projection should decide whether workspace-relative paths are required before exposing the payload outside the local report.
