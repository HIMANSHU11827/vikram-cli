# V2 Comparison: MiniMax Code -> Vikram CLI

> **Reference:** MiniMax Code `787f87a` (`https://github.com/MiniMax-AI/minimax-code.git`, MIT for
> first-party code; `third_party/sandbox-runtime` stays Apache-2.0, Pi keeps upstream terms).
> **Target:** `v2/agent-loop-redesign` (Rust workspace, crates `vikram-kernel`, `vikram-loop`,
> `vikram-tools`, `vikram-memory`, `vikram-hive`, `vikram-presence`, `vikram-gateway-v2`,
> `vikram-tui-v2`, `vikram-os`).
> **Method:** four parallel read-only sub-agent comparison lanes (agent loop, tools/permissions/
> sandbox, TUI/CLI surface, safety nets/packaging) over both trees. Every row below cites
> `file:line` evidence from the two repositories.
>
> This document records **what to add** (missing capability), **what to redesign** (present but
> wrong shape), and **what not to copy** (cloud/platform-bound). It is the evidence base for the
> increment plan at the end.
>
> **Status note (2026-12-18):** this is a point-in-time gap map; later increments closed
> A11 (TUI Goals surface, see `29_TUI_RUNTIME_INSPECTOR.md`), A15 (durable goal contract wired
> end to end, see `19_DURABLE_GOAL_CONTRACT.md`), and A28 (gateway ACP goal status wired to
> the kernel store). See `README.md` for the status of every v2 doc.

---

## 1. Executive summary

Vikram V2 is already stronger than MiniMax Code in three places that must not be traded away:

- **Permission-based, non-widenable permission floor.** Vikram: `crates/vikram-loop/src/permissions.rs:1-33`,
  `crates/vikram-policy/src/lib.rs:1396-1599`. MiniMax: `allow|deny|ask` primitives with a
  cloud-classifier `auto` posture (`packages/agent-modules/permission/src/types.ts:7-14`,
  `packages/local-runtime/src/permissions/facade.ts:860-979`).
- **Capability leases that only narrow.** Vikram: `crates/vikram-kernel/src/capability.rs`.
  MiniMax's OAuth lease is *authentication*, not an approval scope
  (`packages/oauth-lease-protocol/src/contracts.ts:1-8`).
- **Non-`Off` sandbox profiles fail closed.** Vikram: `crates/vikram-sandbox/src/lib.rs:1309-1340`.
  MiniMax fails open in some credential-mask paths
  (`third_party/sandbox-runtime/src/sandbox/sandbox-manager.ts:1801-1809`).

Everything below therefore *adds capability inside Vikram's existing model*. No MiniMax cloud,
account, OAuth, marketplace, or desktop dependency is portable to a local Rust CLI.

---

## 2. Gap map — add (missing capability)

| # | Area | MiniMax Code pattern (evidence) | Vikram V2 status | Action |
|---|---|---|---|---|
| A1 | Foreground shell deadline | Bash tool validates/caps timeouts (`packages/agent-tools/src/core-tools/bash-tool.ts:180-270`) | V2 foreground shell waits only for cancellation; no tool-level timeout (`crates/vikram-tools/src/shell.rs`) | Add validated + capped timeout, new `ToolError::Timeout` |
| A2 | Foreground output bounds | Output limit with head/tail preview and continuation metadata (`packages/agent-tools/src/core-tools/pi-bash.ts:34-51`, `packages/agent-tools/src/desktop/output-limit.ts:80-180`) | V2 foreground shell accumulates stdout/stderr without a byte cap; the *background* path already caps at 16 processes / 128 KiB per stream (`crates/vikram-tools/src/process.rs`) | Reuse the background cap pattern for foreground output, with explicit truncation signalling |
| A3 | Structured tool error taxonomy | MCP call errors carry code + retryable (`packages/agent-modules/mcp/src/runtime/call-error.ts:1-45`) | V2 `ToolError` has no `Timeout` / `OutputLimit` / `SandboxUnavailable` variants (`crates/vikram-loop/src/tool.rs`) | Add variants; keep every existing variant and mapping intact |
| A4 | Approval fingerprint dedupe | Pending asks dedupe by session/tool/rule fingerprint (`packages/agent-modules/permission/src/permission-request-store.ts:35-48`) | V2 emits per-call approval ids; no fingerprint broker found | One pending-ask per fingerprint; abort/teardown denies the waiters |
| A5 | Post-approval re-validation (TOCTOU) | Approved writes are re-resolved against symlink swap (`packages/agent-tools/src/desktop/permission-execution.ts:72-98`) | V2 canonicalizes before the decision, but no re-bind after approval | Bind approval to canonical path/argv/cwd hash; re-check before the effect |
| A6 | Layered rule scopes | Rules merge `global|agent|session` with deny > ask > allow (`packages/local-runtime/src/permissions/facade.ts:641-645`, `rules.ts:275-315`) | V2 keeps one global rule set (`crates/vikram-runtime/src/rules.rs`) | Add agent/session layers; floor stays non-widenable |
| A7 | One canonical protected-path service | Sensitive identity checks centralized (`packages/agent-modules/permission/src/tools/fs-permission.ts:875-1029`) | V2 splits protected-path logic across `fs.rs` and `bash_ast.rs` | Single canonical protected-path predicate shared by both |
| A8 | Typed stream-JSON headless output | Headless emits ordered JSONL events + final result (`packages/tui/src/headless/output.ts:13-68`) | V2 `run --json` is final-only (`crates/vikram-os/src/main.rs`) | Add a stream-JSON event mode |
| A9 | Stable exit-code taxonomy | Exit policy `0,2,3,4,6,7,70,130,141` (`packages/tui/src/headless/exit-policy.ts:4-14`) | V2 documents no exit taxonomy | Publish and test an exit-code contract |
| A10 | Editable queue panel | Queue is editable, steer/queue is explicit (`packages/tui/src/tui/features/queue/panel.ts:10-30`, `composer.ts:243-258`) | **Closed** — TUI queue panel supports enqueue/edit/remove/promote-to-steer; queued ops drain after turn (`crates/vikram-tui-v2/src/lib.rs`) | Implemented in `vikram-tui-v2` |
| A11 | Unified runtime inspector | Task panel shows active/waiting/failed background work (`packages/tui/src/tui/background-work/panel.ts:32-44`) | **Closed for read-only visibility** — inspector panel/provider with 7 surfaces incl. Goals; `vikram-os` wires read-only doctor/inspector adapters (skills/hooks/MCP/cron/background tasks/goals/memory) (`crates/vikram-os/src/commands.rs`, `docs/v2/29_TUI_RUNTIME_INSPECTOR.md`) | Live task detail/log tail still optional |
| A12 | Local profile isolation | `--profile` selects `~/.minimax-<name>` (`packages/tui/src/cli/contract.ts:307-319`) | **Closed** — global `--profile <name>` relocates `VIKRAM_HOME` to `<HOME>/.vikram-<name>`; `docs/v2/30_LOCAL_PROFILES.md` (`crates/vikram-os/src/profile.rs`) | Implemented; fails closed on `VIKRAM_HOME` conflict or bad names (exit 3), Seatbelt denies profile homes |
| A13 | Doctor inside the TUI | `/doctor` in the TUI catalog (`packages/tui/src/tui/commands/catalog.ts:152-557`) | **Partial** — TUI doctor panel exists and `vikram-os` wires a read-only doctor adapter; `--fix` remains CLI-only (`crates/vikram-os/src/commands.rs`, `docs/v2/25_TUI_DOCTOR_PANEL.md`) | Expand checks/parity as needed; no TUI mutation |
| A14 | Cost-aware streaming | Streaming presentation paces by cost (`packages/tui/src/tui/transcript/streaming-presentation.ts:47-92`) | **Closed for bounded redraws / partial cost-aware** — coalesced drain + frame budget bound redraws; no cost-paced presentation (`docs/v2/07_TUI_RENDER_BUDGET.md`) | Keep redraw bounds; add cost-aware pacing only if needed |
| A15 | Durable goal contract | Goal state, budget, epoch, completion gate (`packages/agent-modules/goal/src/types.ts:272-300`, `final-reply.ts:129`) | **Closed** — `GoalState`/`GoalBudget`/`GoalCompletionGate` in `vikram-loop/src/goal.rs`, persisted per session in the kernel `goals` blackboard space via `goal.set`/`goal.update` tools, enforced by `StopGate::GoalIncomplete`, rendered in `[Active Goal]`, listed by the TUI Goals surface and the gateway ACP goal status (`docs/v2/19_DURABLE_GOAL_CONTRACT.md`) | Done |
| A16 | Trusted loop signals | Six runaway-guard signals with trusted progress (`packages/agent-modules/runaway-guard/src/contracts.ts:3-15`) | V2 `StuckDetector` has four shapes plus a hard `max_steps` wall (`crates/vikram-loop/src/policy.rs:94-120`) | Add action fingerprints + progress reset, keep the hard wall |
| A17 | Managed background tasks | Task lifecycle/status/output/stop managed (`packages/agent-modules/background-task/src/manager.ts:36-183`) | **Partial** — coordinator now signals ProcessManager background notify for `Op::BackgroundActiveTool` (OS wired); process manager handles lifecycle/output/stop, but no durable per-session task ledger (`crates/vikram-loop/src/coordinator.rs`, `crates/vikram-os/src/app.rs`, `crates/vikram-tools/src/process.rs`) | Add durable/session-scoped task ledger if needed |
| A18 | Separate steer vs follow-up queues | Two distinct queues with priority (`third_party/pi-mono/packages/coding-agent/src/core/agent-session.ts:1207,1227`) | V2 steers immediately (`crates/vikram-loop/src/coordinator.rs:225-268`) | Two queues: steer interrupts, follow-up waits |
| A19 | ACP permission/queue parity | ACP wires permission, questions, and FIFO prompt queue (`packages/tui/src/acp/extensions.ts:146-221`) | **Partial** — v2 ACP handles session/prompt/cancel/update basics; shipped gateway-v2 ACP now streams `ApprovalRequested`/`AskUserRequested` updates and accepts `session/answer` + `session/approve` control submissions; full request-permission correlation/cancel-wakeup parity still incomplete (`crates/vikram-gateway-v2/src/acp.rs`) | Add true permission request/response correlation and remaining queue parity |
| A20 | Session report | Per-session report artifact (`packages/agent-modules/session-report`) | **Closed** — `run` stores redacted `RunReport` as a CAS artifact indexed by `session-report:<id>`; `sessions report <id>` prints it (`docs/v2/31_SESSION_REPORTS.md`) | Implemented for `vikram-os run`; latest report replaces previous tuple |
| A21 | Wider stuck detection | Runaway guard detects action/result repeats, error families, ABAB cycles, polling repeats, unchanged verified progress (`packages/agent-modules/runaway-guard/src/signals.ts:15-231`) | **Partial (mostly implemented)** — V2 detector already covers action/error/result/error-family/alternating/polling/unchanged-verified-progress/monologue; this pass hardened wrapped-error family classification (`network`/`rate_limit` + wrapped permission/timeout) (`crates/vikram-loop/src/policy.rs`) | Continue conservative taxonomy/polling refinements with tests |
| A22 | Safety telemetry in reports | Guard summaries and partial report diagnostics (`packages/agent-modules/runaway-guard/src/contracts.ts:154-218`, `packages/agent-modules/session-report/src/session-report-service.ts:44-107`) | V2 `RunReport` carries session/outcome/text/usage only (`crates/vikram-loop/src/turn.rs:546-591`) | Add stuck-signal counts and veto reasons to events and JSON reports |
| A23 | Verification provenance | Checker identity, scope, freshness, and settlement separated from model proposals (`packages/agent-modules/goal/src/verification/verification-policy.ts:18-26`) | V2 `VerifyResult` has passed/skipped/summary only (`crates/vikram-loop/src/policy.rs:238-405`) | Add checker identity + timestamp; skipped stays a veto |
| A24 | Bounded reminder registry | Reminder providers gated by allowlist, criticality, and bounded schedules (`packages/agent-modules/system-reminder/src/service.ts:81-219`) | **Partial** — loop now admits volatile reminders through bounded policy (deny ids, max count/chars, dedupe) and routes truncation/verification/compaction-hook notes through it (`crates/vikram-loop/src/policy.rs`, `turn.rs`, `step.rs`) | Extend with per-reminder schedules/criticality registry if needed |
| A25 | Portable session artifacts | Transcript/plan/artifact bundles with duplicate diagnostics and symlink refusal (`packages/agent-modules/session-report/src/session-report-service.ts:44-203`) | **Closed (local bundle)** — `sessions export <id> --output <path>` writes canonical redacted JSON bundle (report/state/events/transcript/plans/tool receipts + duplicate diagnostics; symlink/unsafe-target refusal) (`docs/v2/32_SESSION_EXPORT.md`) | Implemented; no import/restore command yet |
| A26 | Scheduled compatibility matrix | OS/Node matrix on a schedule with uploaded artifacts (`.github/workflows/compatibility.yml:1-44`) | **Closed** — scheduled cross-OS Rust/toolchain compatibility workflow with uploaded logs (`.github/workflows/compatibility.yml`) | Keep matrix green; extend only when new targets matter |
| A27 | Release provenance | Versioned source-file manifest shipped beside artifacts (`release/public-source.json:1-3`) | **Closed** — release workflow publishes artifacts/checksums; installer requires SHA256SUMS and validates source manifest when present (`.github/workflows/release.yml`, `install.sh`) | Keep manifest/checksum verification strict |
| A28 | Namespaced ACP reporting | Goal/queue/delegation ACP methods (`packages/code-acp/acp.js:60-85,870-923`) | **Partial** — `vikram-acp` has safety/goal/queue status methods; `vikram-gateway-v2` ACP answers `vikram/session/goal/status` from the kernel goal store when `AcpHandler::with_goal_store` is wired (`vikram-os acp`), and returns clean unavailable/invalid-params otherwise; safety/queue providers still unwired there (`crates/vikram-gateway-v2/src/acp.rs`) | Wire safety/queue providers on shipped ACP path |

---

## 3. Gap map — redesign (present, wrong shape)

These are not "missing". They exist in Vikram but must change shape to be crash-safe or honest.

1. **Atomic effect journal.** V2 records an effect *after* execution
   (`crates/vikram-loop/src/streaming_executor.rs:678-792`) while the journal contract promises
   atomicity (`crates/vikram-contracts/src/journal.rs:78-94`). Write the intent first, then commit
   the result and idempotency marker atomically, so a crash between the two cannot duplicate an
   external effect.
2. **Pending / interrupted settlement.** MiniMax distinguishes resumable pending calls from
   interrupted ones and never blind-replays (`packages/agent-core/src/pi-turn-runner/agent.ts:340-459`,
   `third_party/pi-mono/packages/agent/docs/durable-harness.md:134-152`). V2 has no pending-call
   state. Persist `pending|settled|unknown` and settle deterministically at startup.
3. **Append-only transcript.** MiniMax keeps an append-only, branchable history tree
   (`third_party/pi-mono/packages/coding-agent/src/core/session-manager.ts:747,950,1241`); V2 overwrites
   a single snapshot (`crates/vikram-kernel/src/store.rs:534,1354`). Append message/compaction events
   so resume is exact and branches are possible.
4. **Provider-stream ownership.** MiniMax closes non-cooperative provider streams through a lease
   (`packages/agent-core/src/pi-turn-runner/llm-call-lifecycle.ts:114-198`); V2 only selects
   cancellation (`crates/vikram-loop/src/step.rs:100,145`). Give the provider stream explicit close
   ownership on abort.
5. **Model-aware context budget.** MiniMax budgets against the model's real context window with safe
   cuts (`packages/agent-modules/context-manager/src/provider-budget.ts:6-48`); V2 uses a static
   threshold and a default excerpt summary (`crates/vikram-loop/src/turn.rs:192-204`,
   `context.rs:105-120`). Keep LCM, add window-aware budgeting.
6. **Split-brain runtime wiring (resolved 2026-12-18).** `AppRuntime`/`RuntimeOptions` are
   retired; every `vikram-os` command runs on `VikramOsApp`, with CRUD/doctor opening
   kernel-only without provider credentials.

---

## 4. Do not copy (not portable to a local Rust CLI)

- MiniMax managed account/OAuth login, cloud telemetry, feedback/check-in, official marketplace and
  publishing flows.
- The cloud `auto` permission classifier (a local runtime must stay deterministic).
- Seatbelt/SBPL, the Linux bubblewrap+seccomp fork, and the Windows native helper/ACL/WFP stack
  verbatim — Vikram already ships Bubblewrap/Seatbelt and must keep its non-`Off` fail-closed gate.
- Pi-derived terminal code, model catalogs, and bundled assets keep their upstream declarations
  (`third_party/pi-mono/LICENSE`, `THIRD_PARTY_NOTICES.md`).
- MiniMax's 90% compaction threshold is model-specific
  (`packages/agent-modules/context-manager/src/settings.ts:14-29`) and is not a general default.

---

## 5. Increment plan (small, green per commit)

Ordered so each commit is independently verifiable and leaves the touched crates green.

1. `fix(v2)` Browser: no panic on client build failure; page-load wait returns a timeout error
   (`crates/vikram-tools/src/browser.rs`).
2. `feat(v2)` Structured tool errors: `Timeout`, `OutputLimit`, `SandboxUnavailable`
   (`crates/vikram-loop/src/tool.rs`).
3. `fix(v2)` Foreground shell deadline + output cap reusing the background-process bound pattern
   (`crates/vikram-tools/src/shell.rs`).
4. `feat(v2)` TUI: bounded redraws during burst streaming (`crates/vikram-tui-v2`).
5. `feat(v2)` CLI: typed stream-JSON events + stable exit-code taxonomy (`crates/vikram-os`).
6. `feat(v2)` TUI: editable queue panel + unified runtime inspector (`crates/vikram-tui-v2`).
7. `feat(v2)` Loop: atomic effect journal, then pending/interrupted settlement
   (`vikram-contracts`, `vikram-kernel`, `vikram-loop`) — each needs a failing-test-first
   reproduction per the standing loop-change rule.
8. `feat(v2)` Loop safety: wider `StuckDetector` signals, safety telemetry in `RunReport`, and
   verification provenance (`crates/vikram-loop/src/policy.rs`, `crates/vikram-loop/src/turn.rs`).
9. `feat(v2)` Packaging: release provenance manifest + scheduled compatibility matrix
   (`install.sh`, `.github/workflows/`).

Every commit follows the standing rules: failing test first where behavior changes, scoped
`cargo fmt`, `cargo clippy --all-targets -- -D warnings` on the touched crates, the crate test
suite green, conventional `feat(v2):`/`fix(v2):` message, pushed to
`origin/v2/agent-loop-redesign` only. Merging into `master` still requires explicit user
approval.
