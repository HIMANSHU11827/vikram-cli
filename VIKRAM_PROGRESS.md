# VIKRAM_PROGRESS.md — Autonomous Engineering Transformation

> Started: 2026-12-12. Orchestrator session. This file is the live record.
> Rule: nothing is marked done without build/test output seen by the orchestrator.

## Baseline (verified 2026-12-12)

- Workspace: 23 crates, ~411k lines of Rust, 5,739 test annotations.
- `cargo check -p vikram-runtime -p vikram-cli` — PASS (18s).
- `cargo test -p vikram-runtime -p vikram-codeindex -p vikram-policy` — PASS.
- `cargo test --workspace` — PASS except one load flake:
  `vikram-link local::tests::a_hub_is_discoverable...` timed out waiting for
  `SessionCreated` while 8 fix agents were compiling concurrently; re-run alone
  passes in 0.14s. Recorded as P2 flake (channel timeout too tight under load).
- Pre-existing uncommitted work (NOT ours, untouched): `crates/vikram-cli/src/main.rs`, `crates/vikram-link/src/server.rs` (hive_run live transcript streaming).

## Reality check vs Dec-3 audit (`VIKRAM_AUTONOMY_AUDIT.md`)

Most Dec-3 P0s are already fixed in current code: hard step limit (120),
`strict_completion=true`, 4h turn deadline, durable `session_plans` table,
runtime-run `verify_command`, shell-masking (`||`, pipes) rejected as evidence,
truncation auto-continue. The Dec-3 audit is stale — treat it as history.

## Specialist audits received

- [x] Agent loop/runtime (`turn/mod.rs` trace, budgets, stop gates)
- [x] Tools + model/provider (179 tools, family admission, parsing gaps)
- [x] Context/memory/codeindex (stale index, 5 memory stores, dead `target`)
- [x] Security/policy/sandbox (deny-first OK; defaults permissive; fail-open sandbox)
- [x] Competitive research (Claude Code / Codex / SWE-agent / OpenHands principles)
- [x] Planning/sub-agents/bench (plan not re-injected; bot validation = none; no task eval)
- [x] UX/perf/observability (token ledger undercounts multi-round turns; provider
  errors live-only/not journaled; CLI chat blind pre-first-token; ~90
  `lock().expect` + release `panic="abort"` = process abort on poison)

## Root-cause summary (consolidated)

Vikram does not feel weak because the loop is naive — the loop is elaborate
(StopChain gates, stuck detection, evidence ledger, verify repair). It feels
weak because:

1. **Breadth >> depth**: 411k lines across voice/companion/gateway(28 platforms)/
   evolution/hives; the core coding loop competes for attention with everything.
2. **Monoliths**: `turn/mod.rs` 16,536 lines (one ~2,000-line `run_turn`),
   `runtime.rs` 11,552 lines — change risk concentrated, review-ability low.
3. **Verification is nudge-and-label, bypassable by construction**: empty reply
   Allows; shell/MCP edits invisible to the ledger; after 3 nudges the
   unverified answer ships; interactive chat disables strict completion.
4. **State the model needs is not kept in front of it**: plan not re-injected
   per round / after compaction / after restart (model-side); codeindex context
   is one longest-token query per turn and the index never refreshes.
5. **No task-success measurement**: `vikram-bench` = in-process timings +
   synthetic store counts + personality similarity. No scenario corpus, no CI
   bench/eval job. Regressions in agent quality are invisible.
6. **Delegation split**: `spawn_worker` is contract-rich; advertised
   `bot.run`/`hive.delegate` path validates nothing and delivers Failed turns
   to the parent as "[result] X said".
7. **Silent-failure surfaces**: codeindex permanent wedge markers; compaction
   summarizer unbounded input degrading to keyword fold; memory recap leaked
   to `global` scope; five overlapping memory stores.

## Implementation batches (dispatched to sub-agents, disjoint files)

| Batch | Agent | Files | Status |
|---|---|---|---|
| A | Memory scope leaks + bot recall scopes | `runtime.rs` | DONE — recap now user-shelf (session fallback), bot shelf auto-recalled; 2 tests pass. Follow-up dispatched: populate `ctx.runtime` for declared-check judging (audit consumers first). |
| B | Codeindex wedge expiry + stale refresh | `tools/codeindex.rs` | DONE — 9 tests pass (verified in clean HEAD worktree; main tree was mid-flight). Note: this agent ran `cargo fmt --all` workspace-wide — formatting only. |
| C | Instruction ladder bound at $HOME | `context.rs` | DONE — 55 context tests pass, 5 new ladder tests. |
| D | Provider parsing parity + `parallel_tool_calls` | `openai.rs`, `anthropic.rs` | DONE — agent-verified 131 provider tests pass; orchestrator diff-reviewed (clean, minimal). Full re-run at integration. |
| E | Turn loop: empty-reply gate, shell-edit ledger, PREAMBLE trust, codeindex query | `turn/mod.rs` | DONE (agent-reported; integrated test run pending) |
| F | Compaction `target` real + bounded summarizer input | `compaction.rs` | DONE — agent-verified 62 compaction tests pass, 5 new; clippy clean for file. Note: summarizer bound `FnOnce`→`FnMut` (callers compile). |
| G | Security classifications (browser.eval/submit/upload, terminal resource, redactor patterns, declared-check judging) | `tools/browser.rs`, `tools/terminal.rs`, `redact.rs`, `tools/shell.rs` | DONE — classifications + redactor (JWT/PEM/bare keys) + terminal target binding; declared-check now policy-judged when ctx.runtime present, hazard-fallback otherwise. Orchestrator applied the 3-line `tools/tests.rs` expectation updates. FOLLOW-UP DONE: `tool_context_for` now populates `ctx.runtime` (full consumer audit: no-op in turn path, judge engages for declared checks). 4 declared-check + 2 verify_command tests pass. |
| H | Agent-task eval harness (canned loopback scenarios + env-gated real-model mode) | `tests/agent_tasks.rs` (new) | DONE — 5 canned scenarios pass, 1 real-model test #[ignore]d (env-gated). Found bug: passing declared `verify_command` doesn't clear strict-completion ledger evidence (see Batch L). |
| I | Plan re-injection per round (follow-up to E agent) | `turn/mod.rs` | DONE — unfinished plan rendered into volatile suffix each round; test passes |
| J | Bot delegation validation: Failed ≠ result framing | `runtime.rs` deliver path / `turn/mod.rs` finish | turn-side DONE (correction message); runtime-side framing dispatched as final follow-up |
| K | CLI chat blindness: started indicator, thinking deltas, durations, receipts, approval-error surfacing | `vikram-cli/src/chat.rs` | DONE — 457 vikram-cli tests pass. Note: /tmp filled during runs (disk quota) — use TMPDIR under target/ for integration runs. |
| L | Token ledger cumulative across rounds + journaled finish error text + record_usage error surfacing + declared-check evidence bug | `turn/mod.rs` | DONE — cumulative sums, usage-write failures journaled, finish record gains model+error, declared-check pass now writes ledger evidence; 170 turn tests pass |
| M | Release `panic="abort"` vs TurnGuard/`catch_unwind` design assumption | `Cargo.toml` profile | decision queued (size tradeoff) |

## Completed tasks

- Repository discovery + architecture trace (orchestrator + 7 audit agents)
- Baseline build/tests: workspace green except load flake (since fixed upstream by user, `c17bcfc`)
- Batches A–H, K, L, I, J-turn, J-runtime, ctx.runtime follow-up: DONE (see table)
- Orchestrator integration: `cargo fmt --all --check` clean; clippy no new warnings
  (1 fixed); `cargo test --workspace` ALL workspace crates pass (runtime 1929,
  gateway 1288, cli 457, agent_tasks 5+1 ignored). Only vendor/wavo model tests
  fail — pre-existing environmental (models not downloaded), vendor untouched.
- `VIKRAM_UPGRADE_REPORT.md` written.

## Blockers

- None known. Real-model eval needs provider credentials (env-gated test provided instead).

## Test results

- (recorded per batch as agents report with output; orchestrator re-runs before sign-off)

## Round 2 (user: "fix etc do") — dispatched 2026-12-12

| Batch | Fix | Files | Status |
|---|---|---|---|
| R2-A | Release `panic="abort"` → unwind (TurnGuard/catch_unwind assume it) + central per-tool timeout (`tool_timeout_secs`, default 1200) | `Cargo.toml`, `config.rs`, `turn/mod.rs` | DONE — profile unwind (release check passes 5m43s), timeout branch in run_tool_once with retry-exemption guard, hung-tool test passes |
| R2-B | Worker wall-clock `deadline_secs` + spawn timer enforcement | `orchestrator.rs`, `worker_board.rs`, `worker_note.rs` (test helper) | DONE — brief arg, persisted deadline, timer cancels via existing path, board/collect surface it; 42 orchestrator tests pass. Limitation: boot-restored/resumed workers not re-armed. NOTE: `turn::tests::a_turn_deadline_ends_the_turn_and_keeps_the_held_answer` fails in main tree — attributed to R2-A's in-flight turn edits; integration must re-check. |
| R2-C | Destructive-tier tools prompt in Ask/AcceptEdits (was: quiet via evaluator-Allow) | `vikram-contracts/policy.rs` (resolve layer — rules can't see side_effect) | DONE — Destructive+Allow → prompt in Ask/AcceptEdits/Auto, Deny in Unattended, Allow in Bypass; non-destructive untouched; contracts 29 + policy 65 pass, no tests needed changing |
| R2-E | Consolidation observations promoted into recallable memory on activation | `consolidation.rs`, `memory.rs`, `tools/memory.rs` | DONE — promote/retract by status sync in `run_consolidation` (daemon path covered), idempotent keys; 15 consolidation + 51 memory tests pass |
| R2-D | Cache-token ledger columns + cumulative cache accounting + usage display | `vikram-store`, `turn/mod.rs`, `vikram-cli/usage.rs` | DONE — additive migration, cumulative cache sums, usage display/JSON; orchestrator applied 2-line test fix in `vikram-store/tests/sessions.rs` |
| INT-2 | Round-2 integration: fmt clean, clippy no new warnings (5 needless-borrow fixed by orchestrator), workspace tests 5,921 passed / 54 failed (all vendored wavo, pre-existing environmental). Timing-marginal deadline test widened 1s→2s (orchestrator, stable 3/3) | — | DONE |

Deliberately not done: sandbox platform ports (Windows/Landlock — platform
work, honest UNSANDBOXED notice exists);
interactive strict-completion (documented rationale: human present);
heartbeat-stale auto-kill (false-kills legit long tool runs — deadline is
the honest mechanism); shipped default posture beyond the Destructive tier.

## Round 3 (user: "continue") — DONE + integrated

| Batch | Fix | Status |
|---|---|---|
| R3-A | Turn-deadline plumbing into tool dispatch (effective timeout = min(tool ceiling, deadline remainder); journaled `limit` field) | DONE, tests pass |
| R3-B | Worker deadline re-arm on resume/boot (atomic claim, past deadlines fire immediately) | DONE, 45 orchestrator tests pass |
| R3-C | `message_count()` accessor; metrics path clones only busiest session once | DONE |
| R3-D | Optional `Config.pricing` + usage cost display (no invented prices; cache = subset of prompt) | DONE, 13 usage + 65 config tests pass |
| R3-E | Test-module extraction: `turn/tests.rs` (9,951 lines), `runtime/tests.rs` (4,321) — pure moves by orchestrator | DONE |
| INT-3 | fmt clean; clippy no new warnings; workspace `--no-fail-fast`: **5,972 passed**, 56 failed all vendored-wavo environmental. Two timing-boundary flakes fixed (deadline test margins; worker-board 180s→150s fixture) | DONE |

## Round 4 (user: "continue" again) — DONE + integrated

| Batch | Fix | Status |
|---|---|---|
| R4-A | Single-pass estimation (bit-identical sums; `active_context_tokens` compound call retained — needs compaction.rs signature change to eliminate) + `ToolDispatchPayload.turn_deadline` | DONE |
| R4-B | Skill fingerprint 5s TTL memo; direct `metrics()`/`worker_snapshots()` handle accessors; TUI pickers switched | DONE (premise correction: bots/tasks Local arms were already direct) |
| R4-C | Boot settles past-deadline Partials without launching turns (shared settle helper) | DONE, 48 orchestrator tests pass |
| R4-D | Hub slim routes `/link/metrics|bots|tasks` + client + TUI hub arms with 404→snapshot fallback for older hubs | DONE, 63+17 link tests pass |
| R4-E | Shell-parse cluster (324 lines) extracted to `turn/shell_parse.rs` (orchestrator) | DONE, detector tests pass from new home |
| INT-4 | fmt clean; clippy no new warnings; workspace: **5,977 passed**, 56 wavo-env failures + 1 known hub-discovery flake under full-suite load only (passes alone 0.22s; full vikram-link suite green standalone) | DONE |

## Round 5 (user: "continue" again) — DONE + integrated

| Batch | Fix | Status |
|---|---|---|
| R5-A | `active_context_tokens_with_estimates` (anchored tail sums, mismatch fallback); turn metered figure migrated | DONE, 65 compaction tests pass. Residual: prepare path re-estimates → round 6 |
| R5-B | Instruction ladder cache (signature-gated assembly + fitted-result cache) | DONE, 63 context tests pass |
| R5-C | Direct approvals/session_count/workspace/status accessors + hub routes; 3 TUI pickers converted | DONE |
| INT-5 | fmt clean; clippy 1 new warning fixed by orchestrator (allow attr); workspace **5,986 passed**, 56 wavo-env only | DONE |

## Round 6 — dispatched

| Batch | Fix | Status |
|---|---|---|
| R6-A | Plumb precomputed estimates through `prepare_context_with_model` (should_compact decision; prune if clean) | DONE — with-estimates variants + equivalence tests; residual: turn prices twice on unchanged rounds, pre-prepare pricing clones messages (locked-estimates accessor is the clean follow-up) |
| R6-B | Memoize `instruction_dirs()` in ContextLoader | DONE — lifetime memo, 64 context tests pass |
| INT-6 | fmt clean; clippy no new warnings; workspace **5,990 passed**, 56 wavo-env only | DONE |

## Next actions (operator decisions / future batches)

1. Decide: release `panic="abort"` → `"unwind"` (TurnGuard/catch_unwind assume
   unwinding; ~90 `lock().expect` sites currently abort the process on poison).
2. Decide: shipped default posture (`Allow Execute *` quiet shell) — mitigations
   landed; tightening is a UX/product call (`security.ask_for_every_command`).
3. Next P0s: central per-tool timeout; worker wall-clock deadline + heartbeat watchdog.
4. Run env-gated real-model eval (`agent_tasks::real_model_runs_all_scenarios`)
   for first model+harness before/after numbers.
5. Monolith split of `turn/mod.rs` / `runtime.rs` as its own tested refactor.
6. Commit when ready (agents made no commits; user's staged companion work untouched).
