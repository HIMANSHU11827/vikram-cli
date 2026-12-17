# V2 Approval Fingerprint Broker

> **Status:** Implemented for comparison gap A4
> **Branch:** `v2/agent-loop-redesign`
> **Scope:** `crates/vikram-loop/**`

## 1. Problem

Vikram created a separate approval request and kernel awakeable for every tool call. Two
identical calls waiting on the same human decision therefore produced two approval cards,
and answering one card left the other card pending.

MiniMax Code defines a pending-permission lookup keyed by session, tool, rule content, and
optional agent identity at
`packages/agent-modules/permission/src/permission-request-store.ts:35-48`. The concrete
contract method is `findPendingByFingerprint(sessionId, toolName, ruleContents, agentName)`
at `packages/agent-modules/permission/src/permission-request-store.ts:42-47`.

## 2. What changed

- `crates/vikram-loop/src/approval_broker.rs` adds the in-memory pending-approval broker.
- `crates/vikram-loop/src/permissions.rs` adds the session-scoped fingerprint identity while
  leaving the existing canonical JSON and `action_key` hash inputs unchanged.
- `crates/vikram-loop/src/tool.rs` stores the broker in the cloned per-session
  `SessionApprovals`, so concurrent executors in one session share pending asks.
- `crates/vikram-loop/src/streaming_executor.rs` creates one kernel awakeable and publishes one
  `ApprovalRequested` event for the first waiter. Identical waiters attach to that awakeable.
- `crates/vikram-loop/src/tool.rs` and `crates/vikram-loop/src/permissions.rs` contain the
  regression and byte-stability tests.

The broker applies only while an ask is pending and unanswered:

1. The first waiter for a fingerprint creates the durable awakeable and publishes the ask.
2. A concurrent identical waiter attaches to that request instead of opening another ask.
3. The shared answer reaches every attached waiter. A deny becomes an error for every waiter.
4. An answered request is removed from the broker, so a later identical call starts a new ask.
5. Cancellation releases each waiter. When the last waiter leaves, the broker resolves the
   durable awakeable and removes its pending entry, leaving no pending ask in the kernel store.

## 3. Exact fingerprint inputs

The broker key is the exact tuple:

```text
(session_id, tool_name, action_key(tool_name, arguments))
```

The `action_key` component is Vikram's existing identity from
`crates/vikram-loop/src/permissions.rs`. Its SHA-256 input bytes are:

```text
tool_name UTF-8 bytes
0x1f separator
canonical_json(arguments) UTF-8 bytes
```

No call id, request id, timestamp, preview text, or random UUID enters the fingerprint.
The session id prevents cross-session sharing; the explicit tool component prevents
cross-tool sharing; the action key distinguishes different arguments for the same tool.

### Byte stability

`canonical_json` recursively sorts object keys lexicographically, preserves array order, and
uses `serde_json::to_string` for scalar values. Its implementation, including
`entries.sort_by_key(|(key, _)| *key)`, was not changed. The comparator implementation does
not affect the resulting bytes: unique object keys have one lexicographic order, whether the
sort is stable or unstable.

The test `action_key_hash_bytes_are_stable_for_known_canonical_input` uses the known
canonical bytes:

```text
{"alpha":1,"nested":{"x":true,"y":[1,2]}}
```

and asserts the literal SHA-256 result
`6dc5cc6ff2f7ac3db41a42c94e130c294c5ec62a667ac28b679b3e5f80498d41`. It also checks that
the same logical JSON with a different object-key insertion order produces the same key.
No second, process-local hash is applied to the broker tuple.

## 4. RED evidence

The saved RED patch was applied before implementation.

### Duplicate ask

```text
cargo test --manifest-path /home/himanshu/Work/vikram-v2-fingerprint/Cargo.toml \
  -p vikram-loop --lib identical_concurrent_approvals_share_one_pending_ask_and_one_answer \
  -- --nocapture
```

Result before implementation: failed with
`identical concurrent requests must not publish a second pending ask`.

### Cancelled pending ask

After strengthening the cancellation test to inspect the kernel record:

```text
cargo test --manifest-path /home/himanshu/Work/vikram-v2-fingerprint/Cargo.toml \
  -p vikram-loop --lib cancellation_resolves_a_pending_approval_waiter -- --nocapture
```

Result before implementation: failed because the durable awakeable status was `pending`
instead of `resolved`.

## 5. GREEN evidence

The final required gates were run with the dedicated target directory
`/home/himanshu/Work/vikram-v2-fingerprint-target`.

```text
cargo fmt --manifest-path /home/himanshu/Work/vikram-v2-fingerprint/Cargo.toml -p vikram-loop
PASS

cargo clippy --manifest-path /home/himanshu/Work/vikram-v2-fingerprint/Cargo.toml \
  -p vikram-loop --all-targets -- -D warnings
PASS

cargo test --manifest-path /home/himanshu/Work/vikram-v2-fingerprint/Cargo.toml -p vikram-loop
PASS: 45 unit tests, 26 integration tests, 0 doc tests; 71 passed, 0 failed
```

The concurrency tests assert observable behavior rather than broker internals:

- two identical pending calls publish one `ApprovalRequested` event;
- one answer releases both waiters and both tools execute;
- one deny produces an approval-denied error for both waiters and neither tool executes;
- different arguments and different sessions retain independent request ids;
- a later identical call after an answer receives a new request id;
- cancellation returns all results within the timeout, and the kernel awakeable is `resolved`
  rather than `pending`.

The timeout-bounded `finish_all` assertions prove that no local waiter is left hanging, and the
kernel status assertion proves that cancellation does not leave a pending durable ask.

## 6. Limitation

The pending broker is in memory and is shared through `SessionApprovals`. A process restart
can restore a durable pending awakeable, but it cannot reconstruct the in-memory broker entry,
so that restored ask is not attached to a pre-restart waiter. The fingerprint itself remains
byte-stable across processes and is ready for a future durable broker.
