# Session export (portable bundle)

## Scope

This increment closes comparison gap A25: `vikram-os` can export one session as a
canonical, secret-free JSON bundle for portable inspection/debugging.

## Behavior

- `vikram-os sessions export <id> --output <path>` writes a deterministic JSON
  bundle (`vikram.session-bundle.v1`) containing: selected report, persisted run
  state (`next_step_seq` + transcript JSON), ordered events, append-only
  transcript path, plan tuples, tool receipts, and diagnostics.
- The command fails closed with config error (exit 3) when the session has no
  known report/state/events/transcript/plans/receipts.
- Bundle content is redacted through kernel secret redaction before write, so
  secrets in text/JSON values are replaced with `[REDACTED]`.
- Duplicate diagnostics are recorded (not silently dropped) for duplicate report
  index tuples, event seqs, transcript entry ids, plan tuple ids, and tool
  receipt ids.
- Export refuses unsafe output targets: existing file/dir/symlink/special file,
  missing or inaccessible parent, or a symlinked parent directory. Output is
  written via a temp file in the destination directory then renamed.

## Implementation

- `crates/vikram-os/src/commands.rs`: `build_session_export_bundle`,
  `write_session_bundle`, `sessions_export`; report selection reuses shared
  report-tuple loading.
- `crates/vikram-os/src/main.rs`: `SessionsCommand::Export { id, output }` and
  dispatch.
- `crates/vikram-os/tests/cli_e2e.rs`: redaction + deterministic bytes + parse
  test, duplicate report-index diagnostic test, Unix symlink refusal test, and
  missing-session CLI error test.
