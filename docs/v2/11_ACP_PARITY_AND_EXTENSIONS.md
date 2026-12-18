# ACP parity and namespaced extensions

## Scope

This increment closes the bounded ACP gaps A19 and A28 from
`docs/v2/05_MINIMAX_CODE_COMPARISON.md:60` and
`docs/v2/05_MINIMAX_CODE_COMPARISON.md:69`. It changes only
`crates/vikram-acp/src/lib.rs` and this document.

Standard ACP method names, parameter shapes, result shapes, and dispatch
behavior are unchanged. The `terminal/*` methods remain disabled by default
and continue to return `-32601 Method not found` unless the host explicitly
enables terminal support.

## Source anchors

- MiniMax permission handling and fail-closed mapping:
  `packages/tui/src/acp/interactions.ts:564-599`.
- MiniMax questionnaire/elicitation path and permission fallback:
  `packages/tui/src/acp/interactions.ts:601-756`.
- MiniMax steering and queue extension methods:
  `packages/tui/src/acp/extensions.ts:146-221`.
- MiniMax namespaced method lists:
  `packages/code-acp/acp.js:59-85`.
- MiniMax initialize-time extension advertisement:
  `packages/code-acp/acp.js:857-928`.
- MiniMax side-question methods and cancellation behavior:
  `packages/tui/src/acp/side-question.ts:9-10,66-150`.
- Vikram permission/FS/terminal handler contract:
  `crates/vikram-acp/src/lib.rs` (`AgentRequestHandler` and
  `WorkspaceAgentRequestHandler`).
- Vikram client/server link and notification dispatch:
  `crates/vikram-acp/src/lib.rs` (`ClientLink` and `AcpServer`).

## Parity table

| Concern | MiniMax reference | Vikram before | Vikram after | Evidence |
|---|---|---|---|---|
| Permission allow | Host selects an offered allow option. | Standard `session/request_permission` already round-tripped a selected result; CLI mapping already allowed only `allow_once` and `allow_always`. | No standard-method rewrite. | `workspace_handler_permission_uses_installed_decider` and `permission_outcome_maps_only_offered_allows`. |
| Permission deny | Anything not explicitly allowed is denied. | Standard denial already round-tripped as a result rather than an RPC failure. | No standard-method rewrite. | `workspace_handler_permission_denial_round_trips_as_a_result`. |
| Cancel during permission | Cancellation resolves the pending interaction instead of leaving it blocked. | The CLI runtime turn was cancelled by the notification tap, but a pending `ClientLink` waiter could still time out. | A `session/cancel` notification cancels matching pending link requests and wakes them with `ClientLinkError::Cancelled` (displayed as `request cancelled`). The CLI maps that error to denial. | `session_cancel_resolves_a_pending_permission_waiter`. |
| Ask user | MiniMax prefers standard `elicitation/create` and falls back to `session/request_permission`. | No ACP elicitation implementation; the internal loop question path is not exposed by this crate. | Unchanged and explicitly documented as a limitation. | `crates/vikram-loop/src/ask_user.rs` is outside this increment. |
| Queue / FIFO | MiniMax exposes steer and queue operations and dispatches queued prompts predictably. | ACP request dispatch was already serialized, but parity was unverified. | No dispatch rewrite. Incoming ACP requests remain FIFO; notification/response lines bypass the blocked dispatch queue. | `incoming_prompts_are_dispatched_in_fifo_order`. |
| Namespaced reporting | MiniMax advertises namespaced goal/queue/delegation methods. | No Vikram namespaced safety method. | Optional `vikram/session/safety/status` backed by a provider; unavailable data returns `-32601`. | `safety_status_reports_provider_snapshot` and `safety_status_is_method_not_found_without_a_provider`. |

## Permission and cancellation semantics

`session/request_permission` remains a standard ACP method. Vikram keeps its
existing selected/cancelled result contract and its permission-based host mapping.
The increment does not rename the method, alter its parameters, or reinterpret
its result.

The ACP reader thread now associates every pending agent-to-client request with
its `sessionId` when present. When the standard `session/cancel` notification
arrives, `AcpServer` cancels only pending requests for that session and wakes
their waiters before forwarding the notification to the runtime tap. The
notification is still delivered without a JSON-RPC response, as ACP requires.

## Namespaced safety extension

### Method list

This increment defines exactly one method:

- `vikram/session/safety/status`

The method is a client-to-agent request. It is not an ACP standard method and
does not alter `initialize`, `session/new`, `session/prompt`,
`session/cancel`, `session/update`, `session/request_permission`, `fs/*`,
or `terminal/*`.

### Request

    {
      "sessionId": "session-123"
    }

### Successful response

    {
      "sessionId": "session-123",
      "stuckSignals": [
        {
          "shape": "repeating_action",
          "count": 2,
          "guidance": "change the action"
        }
      ],
      "vetoReasons": [
        "unverified_edits"
      ]
    }

`stuckSignals` and `vetoReasons` are independently optional. An unavailable
subset is omitted. `guidance` is optional within each stuck-signal summary.

### Provider contract

`SafetyReportProvider` supplies one optional snapshot for a requested session.
`AcpServer::with_safety_provider` installs it. The provider returns `None`
when it has no snapshot for that session.

### Errors

- No provider installed: `-32601 Method not found`.
- Provider installed but no snapshot for the session: `-32601 Method not found`.
- Provider installed and malformed/missing `sessionId`: `-32602 Invalid params`.

The default ACP server has no safety provider, so the method remains optional
and does not imply that runtime safety state is available.

## Known limitations and deviations

- MiniMax uses standard `elicitation/create` for questionnaires and falls back
  to permission requests. Vikram does not implement ACP elicitation because the
  internal loop/runtime question path is not exposed through `vikram-acp` and
  `crates/vikram-loop/**` is outside this increment. Standard ACP behavior was
  therefore left unchanged.
- MiniMax exposes separate steer and follow-up queue operations. This increment
  verifies FIFO dispatch for incoming ACP requests only; it does not add a
  namespaced steer/queue API or change the runtime queue implementation.
- The safety provider contract is implemented in `vikram-acp`, but this bounded
  increment does not wire a `vikram-loop` snapshot into the CLI. Consequently,
  the default CLI reports the safety method as unavailable (`-32601`) instead
  of inventing safety data.
- Standard `terminal/*` methods remain disabled by default.
- The initialize response is not changed to advertise the optional extension;
  standard ACP initialization behavior remains untouched.

## Deterministic verification

All asynchronous coverage uses bounded deadlines and explicit joins:

- `workspace_handler_permission_denial_round_trips_as_a_result`
- `session_cancel_resolves_a_pending_permission_waiter`
- `incoming_prompts_are_dispatched_in_fifo_order`
- `safety_status_reports_provider_snapshot`
- `safety_status_is_method_not_found_without_a_provider`
