# Foreground Shell Deadline and Output Cap

## Conclusion

MiniMax Code validates and caps foreground Bash timeouts and bounds the output returned to the caller. Vikram V2 now applies the same two safety properties to `shell.run`: every foreground wait has a validated deadline, and each foreground output stream is retained in a bounded keep-newest buffer with explicit truncation metadata.

The implementation intentionally differs from MiniMax's head-and-tail preview: Vikram keeps the newest bytes of each stream, matching its existing background-process ring-buffer behavior. As a result, the head of a very large stream is lost.

## Sources

### MiniMax Code

Reference commit: `787f87a`.

- `packages/agent-tools/src/core-tools/bash-tool.ts:180-270` — validates and resolves the foreground Bash timeout, including the host limit.
- `packages/agent-tools/src/core-tools/pi-bash.ts:34-51` — configures the foreground Bash output accumulator with byte limits and a head-and-tail preview.
- `packages/agent-tools/src/desktop/output-limit.ts:80-180` — applies byte-bounded head-and-tail output limiting and records truncation metadata.
- `packages/agent-tools/src/desktop/local-bash-timing.ts:1-4,16-43` — defines the direct-foreground default of 120 seconds and cap of 300 seconds used as the comparison basis for this increment.

### Vikram V2

Baseline before this increment:

- `crates/vikram-tools/src/shell.rs:20` — existing foreground auto-background threshold.
- `crates/vikram-tools/src/shell.rs:88-106` — existing `shell.run` input schema.
- `crates/vikram-tools/src/shell.rs:123-269` — existing foreground execution and manager-backed wait.
- `crates/vikram-tools/src/shell.rs:221-264` — manager-backed cancellation, completion, auto-background, and manual-background wait.
- `crates/vikram-tools/src/shell.rs:265-268` — standalone foreground wait.
- `crates/vikram-tools/src/shell.rs:300-336` — existing completed-output formatting.
- `crates/vikram-tools/src/shell.rs:338-395` — existing standalone unbounded readers and cancellation path.
- `crates/vikram-tools/src/process.rs:29,32` — existing managed-process and per-stream buffer limits.
- `crates/vikram-tools/src/process.rs:41-120` — existing keep-newest ring-buffer implementation and snapshot metadata.
- `crates/vikram-tools/src/process.rs:182-185` — manager stream snapshot path that previously discarded truncation metadata.
- `crates/vikram-tools/src/process.rs:462-480` — existing bounded per-stream reader pattern.
- `crates/vikram-tools/src/process.rs:519-527` — existing JSON truncation metadata fields.

## `timeout_ms` contract

- `timeout_ms` is an optional integer input to `shell.run`.
- When omitted, the foreground deadline is `DEFAULT_FOREGROUND_TIMEOUT_MS = 120000` (120 seconds).
- The maximum accepted deadline is `MAX_FOREGROUND_TIMEOUT_MS = 300000` (300 seconds).
- A supplied value must be an integer greater than zero and no greater than 300000. Zero, negative values, non-integers, and values above the cap are rejected with `ToolError::InvalidArguments`.
- `ShellRunTool::with_default_timeout_ms` overrides the default deadline used when the input omits `timeout_ms`.
- The deadline applies to both foreground execution paths: the process-manager-backed wait and the standalone `run_with_cancel` wait.
- A command that auto-backgrounds before the deadline continues in the background and is not reported as a timeout. Explicit `run_in_background` calls return immediately as before.
- On a deadline breach, Vikram kills and reaps the child, stops the foreground readers, and returns `ToolError::Timeout { context: "shell.run", limit_ms }`.

## Output-cap behavior

- Foreground `stdout` and `stderr` are capped independently at `RING_BUFFER_BYTES = 131072` bytes (128 KiB), matching the background-process buffer limit.
- The buffer keeps the newest bytes. If a stream exceeds 131072 bytes, the returned text contains this exact marker format:

  `[truncated: stdout exceeded 131072 bytes; kept newest 131072 of 250000 bytes]`

  The stderr marker uses the same format with `stderr` in place of `stdout`. The final count is the total number of bytes read from that stream.
- The manager-backed path now carries the ring snapshot's truncation flag and byte counts instead of discarding them.
- Truncation does not change the command's success or failure status. A command that exits with code 0 remains `is_error == false` even when its output was truncated.
- The combined returned text stays bounded by the retained stream bytes plus the small truncation-marker overhead.

## Known limitation

A timeout kills the foreground command; it does not pause, checkpoint, or resume it. Work that was not complete at the deadline is lost and must be rerun. A background command is not governed by the foreground deadline.
