# VIKRAM — Autonomy Audit (2026-12-03)

> Read-only audit of the turn-to-done loop against Claude Code, Codex, OpenCode, Gemini CLI,
> Aider, SWE-agent and OpenHands. Full code references are in the audit report; this page is the
> durable summary and work order.

## Verdict

**Vikram can run without a human. It cannot yet be trusted without one.**

- The main turn has **no hard step, time or token bound** for interactive/headless sessions.
  `max_steps` is a one-time notice; `turn_deadline_secs` defaults to `None`.
- **Completion is lexical, not evidence-gated.** A turn that edits files and never verifies is
  delivered as `Completed`, and headless `chat` exits `0` after a warning.
- The strongest autonomous path is a **delegated worker** with `verify_command`: the runtime runs
  the check, rejects the report, resumes once with the failure, then degrades.
- Headless autonomy currently works by **refusing to ask** (silent switch to `Unattended`), not by
  proving the work. A task needing one prompt-gated action fails, often as `Completed`.
- `ask_user` can still stall a daemon job for 300 s; a daemon timeout does not cancel the turn.
- The plan is a process-local `HashMap`, not durable task state; compaction and restarts lose it.

## P0 gaps (fix first)

| ID | Gap | Fix |
|---|---|---|
| P0-1 | No hard bound on the turn loop | `hard_step_limit` (default 120) + non-interactive default deadline; stop with a non-success outcome |
| P0-2 | Unverified completion is success | `strict_completion`: edited + no evidence since last edit ⇒ `Unverified`, exit 1, JSON carries evidence |
| P0-3 | Daemon timeout leaves an orphan turn | cancel the session on timeout, wait for idle, journal `job.timed_out` |
| P0-4 | Headless silently switches to `Unattended` | explicit effective mode; record policy denials; per-run profile |
| P0-5 | `ask_user` stalls daemon 300 s | answer immediately in unattended runs or fail the call |
| P0-6 | Plan is not durable | SQLite plan table, hydrate on load, inject each round, pin through folds |
| P0-7 | Main turn has no runtime-run verification | `task.verify_command` at completion, reuse worker semantics |

## P1 gaps (trustworthiness)

- Evidence is not artifact-bound (`Claim::supports` compares only sequence numbers).
- `cargo test || true` / `cargo test | tail` count as passing verification.
- Verification stack detection covers only Cargo/Node/Python/Go/Make.
- A no-edit "I fixed it" turn is never checked.
- Retry advice repeats indefinitely every 3 failures.
- Truncated answers stop and need a human "continue".
- Compaction drops superseded plans and (in the degraded path) cuts user text to 300 chars.
- No scoped per-run authorization profile (network hosts, push target, read roots).
- Concurrent sessions share a workspace with only per-batch locks.
- Background shell commands outlive the turn.
- Worker budget exhaustion needs a manual resume.
- No pre-run snapshot / `runs restore`.
- No structured "blocked, need X" outcome in unattended mode.

## Staged plan

1. **Truthful receipts + hard stops** (P0-1, P0-2, P0-3): stop lying before running longer.
2. **Durable task state** (P0-6): plan/objective/acceptance survive crashes and folds.
3. **Independent verification** (P0-7, P1 evidence): runtime-run check, artifact-bound evidence,
   reject shell masking, cover more stacks or require an explicit command.
4. **Scoped unattended policy** (P0-4, P0-5, P1 profile): per-run profile, no silent mode switch,
   immediate question handling, journaled auto-allow provenance.
5. **Recovery and concurrency** (P1 snapshots, leases, background registry).
6. **Evaluation**: fixed task corpus; track verified resolution, false completion, human touches,
   tokens and time.

## Non-negotiable human gates

Publishing (`push`/merge/deploy), spend/credentials, permission and identity changes, destructive or
out-of-workspace actions, choosing the acceptance command, and scope expansion after a resume.

## The honest ceiling

"Verified" means "the declared check passed". If the model writes both the change and the test, the
proof is circular. Trusted autonomy needs an **external oracle**: repository tests, a task-provided
test patch, or an operator-authored `verify_command`.

## Sources

Claude Code permission modes / hooks / checkpoints / subagents; Codex sandbox, approvals and rules;
OpenCode permissions and agents; Gemini CLI policy engine and checkpointing; Aider auto-commit,
auto-lint, auto-test; SWE-agent ACI; OpenHands confirmation modes and sandboxes. URLs are recorded in
the full audit report delivered 2026-12-03.

## Operational autonomy gaps (hourly operation)

A second audit traced the scheduler, crash recovery, worker leases and delivery. Key P0s:

| ID | Gap |
|---|---|
| OP-1 | A crash made the next boot set presence `asleep`; now auto-recovers to awake with one notice | **FIXED** |
| OP-2 | An interrupted one-time job is disabled, marked `interrupted`, audited and named once | **FIXED** |
| OP-3 | Pool saturation now leaves the slot due; it does not consume or disable the job | **FIXED** |
| OP-4 | Daemon timeout cancels the turn and confirms idle, or reports unknown | **FIXED** |
| OP-5 | Runtime self-check task and shutdown flag; every daemon run closes its runtime | **FIXED** |
| OP-6 | `vikram inbox` reads/clears the default local delivery log | **PARTIAL** (no ack/unread state) |
| OP-7 | No per-job token/cost ceiling; run rows do not record tokens, cost or the session id |

P1: heartbeat blind to `unknown`/`NULL next`/delivery failures, silent auto-pause, trigger jobs
without `--auto-approve` refused forever, no durable outbox, TOCTOU daemon lock, worker resume races,
unbounded session/journal growth.

Stages: (0) stop leaks, cancel timeouts, wake after crash, readable delivery; (1) leases and a
durable run ledger; (2) resumable execution + durable inbox/outbox; (3) deadlines, cost caps and
preflight; (4) incidents and honest reporting; (5) 7-day soak with injected failures.
