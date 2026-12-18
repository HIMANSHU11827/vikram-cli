# Per-session reports

## Scope

This increment closes comparison gap A20: successful and failed
`vikram-os run` invocations now emit a durable per-session report artifact that
can be read back later, matching MiniMax Code's per-session report artifact.

## Behavior

- After a `run` turn settles (including timeout/interrupt and verification
  telemetry), the final `RunReport` JSON is stored as a kernel CAS artifact via
  `put_artifact`, which applies kernel secret redaction to JSON string values.
- A permanent blackboard tuple in space `session_reports`, kind `report`, id
  `session-report:<session_id>` records `session_id`, `artifact_uri`, and
  `saved_ms`. Re-running the same session replaces the tuple, so the index
  always points at the latest report.
- `vikram-os sessions report <id>` loads that tuple, fetches the artifact,
  and prints pretty JSON. A missing report exits with code 3 (`Config`) and
  names the session.
- Malformed index payloads or missing artifacts fail closed with a config
  error instead of printing partial data.

## Implementation

- `crates/vikram-os/src/commands.rs`: `persist_session_report` called from
  `run_app_prompt_into`; `load_session_report` and `sessions_report` helpers;
  space/kind constants.
- `crates/vikram-os/src/main.rs`: `SessionsCommand::Report { id }` plus
  subcommand dispatch and parse test.
- Tests: `cli_e2e.rs::run_persists_redacted_session_report_artifact` runs a
  scripted turn whose text contains a GitHub token, asserts the indexed
  artifact has redacted text and completed outcome, and reloads the report
  through `load_session_report`; `sessions_report_missing_is_a_config_error`
  asserts exit 3 from the binary.
