# Tool Error Taxonomy

## Conclusion

Vikram now gives tool-call failures a stable, caller-visible taxonomy. `ToolError::kind()`
returns one snake_case identifier per variant, and `ToolError::is_retryable()` marks only a
timeout as retryable. The new `Timeout`, `OutputLimit`, and `SandboxUnavailable` variants let
callers distinguish deadline expiry, output-size overflow, and an unavailable sandbox from a
generic execution failure.

This closes gap-map row A3 without changing any existing variant, error text, or execution
mapping. The comparison document `docs/v2/05_MINIMAX_CODE_COMPARISON.md` is the parent-owned gap
map and was not modified by this increment.

## Source comparison

### MiniMax Code

- `packages/agent-modules/mcp/src/runtime/call-error.ts:1-45` describes MCP call failures as a
  structured raw record containing a stable numeric/string `code` and a message; JSON-RPC
  failures preserve the peer code and data. The cited file does **not** contain a retryable flag.
  The retryable policy in this increment is therefore an explicit Vikram contract, not a copied
  MiniMax field.
- `packages/agent-tools/src/desktop/output-limit.ts:80-180` separates output limiting from
  ordinary results: it returns a bounded preview and structured truncation metadata, including
  original/returned/max byte counts and continuation information. This shows the value of making
  an output-bound condition identifiable rather than treating it as generic execution failure.

### Vikram CLI

- Before this increment, `crates/vikram-loop/src/tool.rs:33-55` defined only `NotFound`,
  `InvalidArguments`, `CapabilityDenied`, `ApprovalRequired`, `ExecutionFailed`, `Cancelled`,
  and `Kernel`. The enum had no stable kind accessor and no retryability signal.
- After this increment, `crates/vikram-loop/src/tool.rs:33-87` keeps all seven existing variants
  with their original semantics and adds `Timeout`, `OutputLimit`, and
  `SandboxUnavailable`. `kind()` maps every variant to one stable snake_case id;
  `is_retryable()` returns `true` only for `Timeout`.
- `crates/vikram-loop/src/streaming_executor.rs:640-760` shows the execution path. Cancellation
  and approval requests retain their special handling, while all other tool errors are converted
  to `ToolOutput::error(err.to_string())`. The new variants therefore become ordinary error tool
  output without changing the existing error-text behavior.
- `crates/vikram-gateway-v2/src/server.rs:1185-1205` keeps the existing JSON-RPC mapping:
  capability denial and invalid arguments retain their error codes, and every other error,
  including the new variants, remains an `isError` tool result containing `err.to_string()`.
  No gateway arm was needed because the match already has a catch-all.

## Final taxonomy

| `ToolError` variant | Stable `kind()` id | `is_retryable()` |
|---|---|---:|
| `NotFound` | `not_found` | false |
| `InvalidArguments` | `invalid_arguments` | false |
| `CapabilityDenied` | `capability_denied` | false |
| `ApprovalRequired` | `approval_required` | false |
| `ExecutionFailed` | `execution_failed` | false |
| `Cancelled` | `cancelled` | false |
| `Kernel` | `kernel` | false |
| `Timeout` | `timeout` | true |
| `OutputLimit` | `output_limit` | false |
| `SandboxUnavailable` | `sandbox_unavailable` | false |

## Compatibility and follow-up

Existing `ToolError` construction and matching remain valid. The two checked exhaustive-match
sites use catch-all arms, so they compile unchanged. Consuming the new variants in foreground
shell and sandbox-enforcement paths is intentionally deferred to later increments.
