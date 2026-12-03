# Checkpoint and Recovery

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Long-running agent work has to survive a crash, a restart, or a wrong turn, without silently
discarding a user instruction, a code change, or the task state. Three layers make that true.

## 1. The transcript — journal replay

Every message, tool call, and result is appended to the per-session journal
([`vikram-store`](../crates/vikram-store/src/lib.rs)) before any model work depends on it.
Compaction folds a *view*, never the record, so the originals are always durable. On boot the
runtime hydrates each session by replaying its journal through `project_from_journal`, rebuilding
exactly the folded transcript the model last saw
([`runtime.rs`](../crates/vikram-runtime/src/runtime.rs)). A restart does not lose the
conversation, and it does not re-inflate it past the window either.

A journal that ends mid-call is recoverable: `sessions recover` and `sessions interrupted
--recover` append a synthetic result for every pending call so the transcript is complete again.

## 2. File edits — checkpoints

A workspace mutation is checkpointed so the agent's edit is never the only copy. The mechanism is
[`WorkspaceManager`](../crates/vikram-runtime/src/workspace.rs):

- `record_file_change(session, agent, path, operation, before)` writes a `file_changes` row and,
  when there is prior content within `CHECKPOINT_MAX_BYTES` (5 MB), spools the original bytes to
  `home/sessions/<session>/checkpoints/`.
- `restore_file(session, path)` brings back the most recent checkpointed content for that path, or
  errors if there was never one.

This is wired into the live edit path. The `fs.write`, `fs.edit`, and `fs.delete` tools
([`tools/fs.rs`](../crates/vikram-runtime/src/tools/fs.rs)) capture the pre-change bytes and
record the change after a successful mutation, tagging it `create`, `modify`, or `delete`. A create
has nothing earlier to recover (no checkpoint copy), but is still recorded for audit; an overwrite
or a delete keeps the bytes it replaced, so recovery returns the pre-edit content rather than the
discarded work. Recording is best-effort and scoped to the session — outside a session (a direct
CLI tool call) there is no conversation to recover into, so it is a no-op — and it never fails the
tool that already succeeded.

## 3. Whole-workspace snapshots — shadow git

Per-file checkpoints cover one path; a wrong *turn* can touch many. For that there is a second,
coarser layer in [`checkpoint.rs`](../crates/vikram-runtime/src/checkpoint.rs): a bare git
repository per workspace at `$VIKRAM_HOME/checkpoints/<project_hash>/repo.git`, used as a shadow
of the worktree via `git --git-dir … --work-tree …`.

- Before the first tool call of a turn whose permission request carries a side effect
  (`LocalMutation`, `ExternalChange`, `Destructive` — never `None`), the turn loop commits the
  whole non-ignored worktree once. The attempt is claimed on the session before the git work
  runs, so parallel tool lanes cannot double it, and a failure downgrades to a warning — the
  approved tool still runs.
- `git add -A` semantics apply, so the workspace's own `.gitignore` files decide what is
  captured; a nested repository is stored as a gitlink and its contents are not snapshotted.
  Every git call runs with hooks and gpg disabled and no terminal prompt.
- `vikram checkpoints list|snapshot|restore <id> [--yes]` is the operator surface. Restore
  resolves the commit, previews the affected paths, asks for confirmation (or `--yes`), then
  `read-tree --reset -u` plus `git clean -fd` returns tracked files to the snapshot and removes
  untracked non-ignored files — paths the checkpoint's own ignore rules cover are left alone.

## 4. Cost and state — durable accounting

Each turn's token cost lands in the `usage` table (see
[TOKEN_MANAGEMENT.md](TOKEN_MANAGEMENT.md)), and task state that outlives a single conversation
lives in the tickets/assignments tables and the workers table. A restart resumes with the ledger and
the task graph intact, not a blank slate. Delegated workers left mid-turn are restored and
re-launched on boot with their narrowed scope and turn budget.

## Guarantees

- Recovery is scoped per session: one conversation restores only its own checkpoints and reads only
  its own spooled output.
- Nothing on the recovery path overwrites current work implicitly — `restore_file` is an explicit
  operation, and a missing checkpoint is reported rather than guessed at.
- Deleting a session cascades its store rows (journal, compaction markers, workspace rows,
  artifacts, file changes, usage, workers) transactionally. The on-disk session folder and spooled
  output are not removed by that path, so a deleted session can leave files under
  `~/.vikram/sessions/`; that cleanup is not implemented.
