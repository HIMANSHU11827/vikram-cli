# CLI stream-JSON output (`vikram-os run`)

Status: implemented in `crates/vikram-os` (v2 increment).
Applies to: `vikram-os run` only.

## 1. `--output-format` contract

```bash
vikram-os run "<prompt>" [--output-format text|json|stream-json]
```

| value | stdout | notes |
|---|---|---|
| `text` (default) | the historical streamed text | unchanged, byte-for-byte |
| `json` | one pretty-printed JSON object, printed only when the turn ends | unchanged, byte-for-byte |
| `stream-json` | one typed JSON object per line (JSONL) | new in this increment |

* The default is `text`.
* `--json` is kept as a **compatibility alias** for `--output-format json`. It is
  accepted alone or together with an explicit `--output-format json`.
* `--json` combined with a *different* `--output-format` is an invalid
  invocation and exits `2`.
* An unknown `--output-format` value is rejected by the argument parser and
  exits `2`.
* In `json` and `stream-json` modes stdout carries **only** machine-readable
  output. Human diagnostics (tool progress, step markers, warnings) stay on
  stderr.
* The `json` payload and the `result` payload of the terminal stream event
  are the same object: `session_id`, `outcome`, `text`, `usage`.

## 2. Stream envelope

Every line is one self-contained JSON object:

| field | type | meaning |
|---|---|---|
| `schemaVersion` | number | always `1`; bumped on incompatible changes |
| `sequence` | number | monotonically increasing, starts at `1` |
| `timestampMs` | number | kernel event time (epoch milliseconds) |
| `session_id` | string | the run session id |
| `type` | string | stable dotted event name |
| `data` | object | event payload (`kind` + fields of the kernel event) |

The last line is always the terminal event:

| field | type | meaning |
|---|---|---|
| `type` | string | always `run.completed` |
| `status` | string | `succeeded` | `failed` | `cancelled` | `timed_out` | `limit_exceeded` | `refused` |
| `result` | object | the final report (same payload as `--output-format json`) |

Literal example (scripted provider, one answer):

```json
{"data":{"kind":"turn_started"},"schemaVersion":1,"sequence":1,"session_id":"run-72d79495","timestampMs":1797488850222,"type":"turn.started"}
{"data":{"kind":"step_started","step":1},"schemaVersion":1,"sequence":3,"session_id":"run-72d79495","timestampMs":1797488850223,"type":"step.started"}
{"data":{"kind":"text_delta","text":"streamed answer"},"schemaVersion":1,"sequence":4,"session_id":"run-72d79495","timestampMs":1797488850228,"type":"text.delta"}
{"data":{"kind":"turn_finished","outcome":{"outcome":"completed"},"usage":{"cache_read_tokens":0,"cache_write_tokens":0,"input_tokens":0,"output_tokens":0}},"schemaVersion":1,"sequence":5,"session_id":"run-72d79495","timestampMs":1797488850230,"type":"turn.finished"}
{"result":{"outcome":"completed","session_id":"run-72d79495","text":"streamed answer","usage":{"cache_read_tokens":0,"cache_write_tokens":0,"input_tokens":0,"output_tokens":0}},"schemaVersion":1,"sequence":6,"session_id":"run-72d79495","status":"succeeded","timestampMs":1797488850232,"type":"run.completed"}
```

(Sequence `2` in the real run was an `entity.activity` event; it is omitted
above only to keep the example short.)

## 3. Event mapping

| kernel `EventMsg` | stream `type` |
|---|---|
| `TurnStarted` | `turn.started` |
| `StepStarted` | `step.started` |
| `TextDelta` | `text.delta` |
| `ThinkingDelta` | `thinking.delta` |
| `ToolCallStarted` | `tool.started` |
| `ToolCallCompleted` | `tool.completed` |
| `ToolCallAborted` | `tool.aborted` |
| `ApprovalRequested` | `approval.requested` |
| `AskUserRequested` | `ask_user.requested` |
| `AwakeableSuspended` | `awakeable.suspended` |
| `AwakeableResolved` | `awakeable.resolved` |
| `ContextCompacted` | `context.compacted` |
| `CacheBreakDetected` | `cache.break_detected` |
| `StopVetoed` | `stop.vetoed` |
| `TurnFinished` | `turn.finished` |
| `BeliefUpdated` | `belief.updated` |
| `EntityActivity` | `entity.activity` |
| `RegistryChanged` | `registry.changed` |
| `LiveViewportUpdated` | `live_viewport.updated` |
| `LiveViewportClosed` | `live_viewport.closed` |
| `Error` | `error` |
| (terminal event, emitted by the CLI) | `run.completed` |

## 4. Exit codes

| code | name | when |
|---|---|---|
| `0` | success | the turn completed |
| `2` | invalid invocation | argument error, unknown `--output-format`, or `--json` conflicting with another format |
| `3` | config error | configuration or provider setup failed |
| `4` | runtime failure | the turn failed or was refused by provider policy |
| `6` | timeout | the 30-minute outer run timeout fired, or the provider/loop reported a timeout |
| `7` | limit exceeded | a configured limit was exhausted (for example `--max-steps`) |
| `70` | internal error | unexpected internal failure |
| `130` | cancelled | the turn was cancelled (for example Ctrl-C) |
| `141` | broken pipe | stdout was closed before the output was written |

Notes:

* **30-minute timeout.** `RUN_TIMEOUT` is 30 minutes and covers the whole
  one-shot run, including tool round-trips. When it fires the CLI interrupts
  the turn, emits the terminal event with `status: "timed_out"` and exits
  `6`. A provider-side timeout surfaces as `6` as well.
* **Broken pipe.** The `json` and `stream-json` stdout writers check for
  `EPIPE` and exit `141` instead of reporting a generic failure. The legacy
  `text` renderer still writes through the standard `print!` macros, so a
  closed stdout in `text` mode surfaces as a Rust panic instead of `141`.
* **Refusal** is a failed result: `TurnOutcome::Refused` exits `4`.
* **Budget exhaustion** (the kernel's limit outcome) exits `7`.
* A run that ends without any outcome and without a timeout exits `70`.

## 5. Delivery guarantees

* Events are emitted in kernel order and the `sequence` field is strictly
  increasing, so a consumer can detect gaps.
* The event bus is a broadcast channel: if the consumer lags behind, the CLI
  prints `warning: event stream lagged, dropped N event(s)` on stderr. The
  stream is therefore ordered but **not guaranteed lossless**.
* Events of other sessions are filtered out; only the run's own session is
  streamed.

## 6. Implementation map

| file | role |
|---|---|
| `crates/vikram-os/src/stream_json.rs` | envelope, event-name mapping, terminal status, JSONL emitter |
| `crates/vikram-os/src/exit_policy.rs` | exit-code taxonomy and outcome/error mapping |
| `crates/vikram-os/src/commands.rs` | `RunOutputFormat`, alias resolution, format-aware run loops |
| `crates/vikram-os/src/main.rs` | `--output-format`/`--json` parsing and process exit codes |
