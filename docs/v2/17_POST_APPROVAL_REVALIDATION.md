# A5 — Post-approval re-validation (TOCTOU)

One isolated increment in `vikram-tools`: an approved filesystem write is bound to the
canonical target it was judged against, and that binding is re-checked immediately before
the write effect. If the target changed, escaped the workspace, or became protected after
approval, the write is refused and nothing is written.

## Binding definition

`ApprovedWriteTarget` (`crates/vikram-tools/src/approved_targets.rs:6`) stores three values:

- the raw requested path string, used verbatim when re-resolving,
- the canonical workspace root the decision was made against,
- the canonical resolved target path the decision was made against.

`ApprovedWriteTarget::bind` (`crates/vikram-tools/src/approved_targets.rs:13`) canonicalizes the
workspace root and resolves the raw path through `resolve_workspace_path`
(`crates/vikram-tools/src/fs.rs:15`). That resolver is the existing policy gate: it resolves
symlinks down to the deepest existing ancestor (`crates/vikram-tools/src/fs.rs:35`,
`crates/vikram-tools/src/fs.rs:48`), rejects paths that resolve outside the canonical workspace
root (`crates/vikram-tools/src/fs.rs:61`), and rejects protected paths
(`crates/vikram-tools/src/fs.rs:69`).

`ApprovedWriteTarget::revalidate` (`crates/vikram-tools/src/approved_targets.rs:31`) performs the
post-approval check:

1. canonicalize the current workspace root and compare it with the bound root;
2. re-resolve the raw path against the current root through the same resolver;
3. compare the freshly resolved target with the bound canonical target.

## Re-check order relative to the effect

`FsWriteTool::execute_with_target` (`crates/vikram-tools/src/fs.rs:353`) runs in this order:

1. cancellation check and argument validation,
2. target selection — the approved canonical target when a binding is supplied, otherwise a
   binding created at entry,
3. write-capability check (`crates/vikram-tools/src/fs.rs:369`),
4. sorted lock acquisition on the target (`crates/vikram-tools/src/fs.rs:371`),
5. stale-read (`FileStamp`) freshness check,
6. checkpoint snapshot (`crates/vikram-tools/src/fs.rs:386`),
7. **re-resolution** — `approved.revalidate(&ctx.workspace_root)?`
   (`crates/vikram-tools/src/fs.rs:388`),
8. the write effect — `atomic_write_bytes(&path, content.as_bytes()).await?`
   (`crates/vikram-tools/src/fs.rs:390`).

The re-resolution is the statement immediately preceding the write; no effect is performed
between the check and the write. Because the approved canonical target is what is written to,
a swapped symlink cannot redirect the bytes — the write would land on the originally approved
file, so the refusal is what prevents the stale approval from being honoured.

## Refusal behavior

- Changed target, changed workspace root, or any failed re-resolution (including escape from
  the workspace or becoming a protected path) returns the existing taxonomy variant
  `ToolError::InvalidArguments` with the message
  `approved write target changed after approval: ...` and performs no write.
- A request whose `path` differs from the bound path returns `ToolError::InvalidArguments`
  with the message `approved write target changed after approval: request path does not match
  the bound path`.
- `FsWriteTool::execute_approved` (`crates/vikram-tools/src/fs.rs:332`) still fails closed without
  approval: when `ctx.pre_approved` is false it returns `ToolError::ApprovalRequired` with the
  preview `fs.write: {raw_path}` and writes nothing. No approval bypass was added, and the
  existing error taxonomy is unchanged.

## MiniMax evidence

Reference clone `/home/himanshu/Work/minimax-code` at commit `787f87a`,
`packages/agent-tools/src/desktop/permission-execution.ts`:

- lines 22-25 — `PermissionWriteTarget` stores `canonicalPath` and a `resolveCurrent` function,
  the same binding shape implemented here;
- lines 72-83 — `withPermissionWriteTarget` attaches the binding to the invocation being approved;
- lines 85-98 — `assertPermissionWriteTargetUnchanged` re-resolves the path and throws when the
  current resolution differs from the approved canonical path, with the comment that a symlink
  swap after the permission decision must be refused and nothing was written.

Gap row: `docs/v2/05_MINIMAX_CODE_COMPARISON.md:46` (A5).

## Files changed

- `crates/vikram-tools/src/approved_targets.rs` (new) — `ApprovedWriteTarget` binding and
  re-validation.
- `crates/vikram-tools/src/fs.rs` — `FsWriteTool::execute_approved`, shared write path with the
  pre-write re-validation, and three tests.
- `crates/vikram-tools/src/lib.rs` — module registration and re-export
  (`crates/vikram-tools/src/lib.rs:4`, `crates/vikram-tools/src/lib.rs:32`).
- `docs/v2/17_POST_APPROVAL_REVALIDATION.md` — this document.

No new dependencies were added, and no file outside the assigned ownership list was modified.

## RED evidence

The failing test was written first, before the implementation:

```text
$ cargo test --manifest-path /home/himanshu/Work/vikram-v2-toctou/Cargo.toml -p vikram-tools fs_write_refuses_symlink_swap_after_approval_binding --no-fail-fast
error[E0433]: cannot find type `ApprovedWriteTarget` in this scope
error[E0599]: no method named `execute_approved` found for struct `fs::FsWriteTool`
error: could not compile `vikram-tools` (lib test) due to 2 previous errors
Command exited with code 101
```

The test `fs_write_refuses_symlink_swap_after_approval_binding` binds a symlink target, swaps
the symlink after binding, expects `ToolError::InvalidArguments` containing "changed after
approval", and asserts the swapped file is byte-for-byte unchanged.

## GREEN results

All commands used `CARGO_TARGET_DIR=/home/himanshu/Work/vikram-v2-toctou-target`.

- Focused: `cargo test -p vikram-tools fs_write_ -- --nocapture` — 3 passed, 0 failed,
  98 filtered out (`fs_write_refuses_symlink_swap_after_approval_binding`,
  `fs_write_approved_target_succeeds_when_unchanged`,
  `fs_write_approved_target_still_requires_approval`).
- `cargo fmt --manifest-path .../Cargo.toml -p vikram-tools` — clean, no diff.
- `cargo clippy --manifest-path .../Cargo.toml -p vikram-tools --all-targets -- -D warnings` —
  passed with no warnings.
- `cargo test --manifest-path .../Cargo.toml -p vikram-tools` — 101 unit tests passed, 0 failed;
  17 integration tests passed, 0 failed; 0 doc tests. Total 118 passed, 0 failed.
- `cargo check --manifest-path .../Cargo.toml -p vikram-loop -p vikram-os` — succeeded.
- `git diff --check` — clean.

## Remaining loop-side work

End-to-end approval binding still requires support in `vikram-loop`, outside the files owned by
this increment:

- `vikram_loop::ToolContext` currently carries only the boolean `pre_approved`, so the
  canonical target bound at approval time cannot travel to the approved invocation.
- The approval handshake must capture the canonical target before asking for approval, then
  carry it into the approved call so that `FsWriteTool::execute_approved` receives the
  `ApprovedWriteTarget` it revalidates.

The crate-local API is in place for that handoff: `ApprovedWriteTarget::bind`,
`ApprovedWriteTarget::revalidate`, and `FsWriteTool::execute_approved`.

## Limitations

- The increment covers `fs.write`. Other mutating filesystem tools (`fs.edit`, `fs.delete`,
  `fs.move`, `fs.copy`) and writes performed through shell commands are not yet bound to an
  approved canonical target.
- Revalidation is point-in-time and immediately precedes the write; a race strictly between
  the check and the write syscall remains possible, matching the residual window in the
  reference implementation.
- If the workspace root cannot be canonicalized, binding falls back to lexical normalization;
  containment and protected-path checks still apply.
- The binding is in-memory and scoped to a single approval decision; it is not serialized or
  persisted across sessions.
- Ordinary (non-approved) writes also bind and revalidate at the crate level, so the protection
  is already active for direct tool invocation before the loop integration lands.

No secrets, credentials, tokens, or environment values are involved in this increment.
