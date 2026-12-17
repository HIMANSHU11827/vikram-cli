# Provider Stream Ownership

## Scope

This increment gives each provider stream one explicit owner in `vikram-loop`. The owner
closes the stream exactly once on cancellation, timeout, provider failure, normal completion,
or an unexpected return. A closed stream cannot deliver late events.

The `Provider` trait, `ProviderStream` alias, `ProviderError` variants, and public
`run_step` behavior remain unchanged.

## Previous lifecycle

Before this increment:

1. `Provider::stream` returned a raw `ProviderStream`.
2. `run_step` consumed it with `stream.next()`.
3. Cancellation, turn deadline, and stream silence selected an error return.
4. The raw stream was only dropped when the call frame unwound.

The concrete SSE provider has a background task that owns the HTTP response and sends events
through a channel to the returned receiver. Dropping only that receiver does not stop a task
blocked on the response. Evidence:
`crates/vikram-providers/src/sse.rs:220-296`.

## MiniMax evidence

Reference read:
`packages/agent-core/src/pi-turn-runner/llm-call-lifecycle.ts:114-198`.

The MiniMax `withLLMStreamCleanup` helper establishes these invariants:

- The owner retains the provider stream and its explicit `close()` operation.
- `finish()` memoizes the closing promise, so owner close runs at most once.
- Abort marks the stream cancelled and starts cleanup immediately.
- Async iteration checks cancellation before and after awaiting the next item.
- Iterator `return()` and `throw()`, result-only completion, and errors all settle cleanup.

## Adopted

- `ProviderStreamHandle` in `crates/vikram-loop/src/provider.rs` is the exclusive owner of
  one raw provider stream and one per-stream child cancellation token.
- `run_step` creates the child token, passes it to `Provider::stream`, and gives the same
  token to the handle.
- `ProviderStreamHandle::close()` cancels the child token and takes the raw stream out of the
  handle. The raw stream is therefore released exactly once; repeated close calls are no-ops.
- `Drop` uses the same close path, covering returns that do not take an explicit branch.
- A closed handle polls as ended, so queued or late events are ignored.
- `run_step` explicitly closes before aborting tools on cancellation, turn deadline, stream
  silence, and provider error, and closes after normal stream completion.

The existing cancellation token remains the provider-abort seam, so the SSE background task
observes the close signal and releases its HTTP response without changing the provider trait
or any provider implementation.

## Deliberately left out

- MiniMax's asynchronous provider-specific `close()` callback and promise memoization were
  not copied. Vikram's existing provider contract exposes a stream plus a cancellation token,
  not an owned close callback. Using a per-stream child token keeps this increment within the
  `vikram-loop` provider contract and preserves all existing provider implementations.
- MiniMax's result-only observer and JavaScript iterator `return()`/`throw()` wrappers were
  not copied because Vikram exposes and consumes only the Rust `Stream` interface.
- MiniMax's abort-error race was not copied. Vikram retains its existing
  `LoopError::Cancelled`, `LoopError::Timeout`, and `LoopError::Provider` behavior.

## RED evidence

The invariant test is
`provider::tests::closing_provider_stream_handle_closes_source_once_and_ignores_late_events`.

1. With only the test present, the first run exited 101 with `E0432` because
   `ProviderStreamHandle` did not exist.
2. With an API-only scaffold whose `close()` was a no-op, the behavioral RED run selected
   one test and failed it: `0 passed; 1 failed`. The expected exactly-once release assertion
   reported `left: 0, right: 1`, proving the source remained open.
3. After the SSE ownership review, the test was strengthened to require cancellation of the
   per-stream token and release after handle drop. Before that API was implemented, the run
   exited 101 with `E0061` because the constructor did not yet accept the token.

The focused GREEN run passed one selected test with `1 passed; 0 failed`.

## GREEN results

The required final commands all exited 0:

- `cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-providerstream/Cargo.toml -p vikram-loop -- --check`
  — success with no output.
- `cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-providerstream/Cargo.toml -p vikram-loop --all-targets -- -D warnings`
  — success with no warnings.
- `cargo test --manifest-path /home/himanshu/Work/vikram-v2-providerstream/Cargo.toml -p vikram-loop`
  — 70 unit tests passed, 26 integration tests passed, 0 doc tests, 0 failures (96 total).

Cargo also printed the workspace's pre-existing warning that a profile under
`vendor/wavo/Cargo.toml` is ignored because it is not a root package. It did not affect
the format, clippy, or test result.

## Files changed

- `crates/vikram-loop/src/provider.rs` — owned provider-stream handle and unit test.
- `crates/vikram-loop/src/step.rs` — explicit close ownership on provider stream exits.
- `docs/v2/20_PROVIDER_STREAM_OWNERSHIP.md` — this design and verification record.

No dependency was added. `crates/vikram-loop/src/lib.rs` was not changed.
