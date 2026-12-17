# ACP namespaced safety, goal, and queue extensions (gap A28)

Date: 2026-12-17

Scope: `crates/vikram-acp` only. Standard ACP methods are untouched.

## What this adds

Three optional, namespaced JSON-RPC methods let an ACP client read per-session
state that has no standard ACP representation:

| Method | Request | Result | Data source |
| --- | --- | --- | --- |
| `vikram/session/safety/status` | `{sessionId}` | `{sessionId, stuckSignals[], vetoReasons[]}` | `vikram_loop::turn::SafetyTelemetry` |
| `vikram/session/goal/status` | `{sessionId}` | `{sessionId, goalId, completionCondition, status, budget, epoch, verification}` | `vikram_loop::goal::GoalState` |
| `vikram/session/queue/status` | `{sessionId}` | `{sessionId, pending[], pendingCount}` | the ACP crate's own in-flight request table (`ClientLink`) |

All three are routed by `AcpServer` before the host's standard handler, so a
client never has to own the extension logic and a host handler never sees an
extension method by accident.

## MiniMax anchors read

- `packages/code-acp/acp.js:60-85` — `BASE_EXTENSION_METHODS` (`mcode/session/queue/*`,
  `mcode/session/delegation/*`, `mcode/session/steer`) and `GOAL_EXTENSION_METHODS`
  (`mcode/session/goal/get|create|patch|clear`). MiniMax keeps its extra capabilities
  under a vendor-prefixed namespace, separate from the standard ACP method names.
- `packages/code-acp/acp.js:870-923` — `buildBootstrapInitializeResponse` advertises
  those extensions in `result._meta['minimax-code/extensions']` (version, methods,
  notifications) and adds the goal methods only when the goal feature is enabled.
- `packages/tui/src/acp/extensions.ts:146-221` — the request handlers for
  `mcode/session/queue/list` (returns `{items}`), `mcode/session/queue/update|delete|steer`,
  and `mcode/session/goal/get` (returns `{goal}` or `{goal: null}`, gated by
  `requireGoalEnabled()`).

## Adopted

- Vendor-namespaced extension methods, so the standard protocol is unchanged and an
  editor that ignores them is unaffected.
- Read-only status calls for goal and queue state, returning structured items rather
  than free-form text.
- Optional availability: the goal extension is only answerable when a
  `GoalReportProvider` is installed, mirroring MiniMax's goal-enabled gate.
- Typed payloads derived from the canonical loop types, not a second copy of them:
  `SafetyStatusResult::from_telemetry` maps `SafetyTelemetry`, and
  `GoalStatusResult::from_goal` maps `GoalState`. The goal status and verification
  enums on the wire are the loop's own `GoalStatus` / `GoalVerification`.

## Deliberately left out

- **No `_meta` extension advertisement in `initialize`.** MiniMax publishes its
  extension list inside the standard `initialize` result. That would change a standard
  method's response shape, which this increment forbids. A follow-up may advertise the
  extension list only if the standard shape stays byte-compatible.
- **No mutating goal or queue methods** (`goal/create|patch|clear`,
  `queue/enqueue|update|delete|steer`), no delegation methods, no side-question, and no
  `session/update`-style notifications. This increment is read-only state exposure.
- **No runtime wiring.** The ACP crate exposes the provider traits; the process that
  owns the loop must implement `SafetyReportProvider` and `GoalReportProvider` and
  install them with `AcpServer::with_safety_provider` / `with_goal_provider`. That is a
  follow-up in the runtime crate, not in `vikram-acp`.
- **MiniMax's queue semantics differ.** MiniMax queues *user messages* for a session;
  Vikram's ACP queue is the set of agent→client requests this server still waits on
(for example a pending permission/approval prompt). The method name and payload shape
  follow MiniMax, the contents follow what the ACP crate actually owns.

## Failure semantics

- No provider installed, or no data for the requested session: JSON-RPC `-32601` with a
  message that names the missing extension data (for example
  `vikram/session/goal/status is unavailable: no goal provider is installed`).
- Malformed params: `-32602 Invalid params`, the same as the standard methods.
- The queue snapshot is real state, so an empty queue is a successful answer
  (`pendingCount: 0`), not an error and not invented data.
- Standard methods are unaffected: they keep their request and response shapes, and a
  missing extension never makes a standard method fail.

## Tests

In `crates/vikram-acp/src/lib.rs` (`#[cfg(test)] mod tests`):

- `goal_status_is_not_routed_to_the_standard_handler` (RED before the fix: the method
  fell through to the host handler).
- `queue_status_is_not_routed_to_the_standard_handler` (RED before the fix, same reason).
- `standard_methods_are_unaffected_when_extensions_are_unavailable` — a standard
  `session/prompt` keeps its exact response while the extension methods fail cleanly.
- `safety_status_reports_canonical_loop_safety_telemetry` — the safety method returns
  the stuck-signal counts and veto reasons of a `SafetyTelemetry`.
- `goal_status_reports_the_session_goal_state` — the goal method returns the goal id,
  completion condition, status, budget, epoch, and verification of a `GoalState`.
- `goal_status_is_unavailable_without_a_provider` — clean `-32601` when the data is
  missing.
- `queue_status_lists_pending_permission_requests` and
  `queue_status_is_empty_when_nothing_is_pending` — the queue method reports the
  server's real pending-request table.

## Dependency note

`vikram-acp` now depends on `vikram-loop` so the extension payloads are built from the
  canonical loop types (`SafetyTelemetry`, `GoalState`) instead of a duplicated model.
  `vikram-loop` does not depend on `vikram-acp`, so there is no cycle; `Cargo.lock`
  changes by one line for that edge.