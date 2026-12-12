# VIKRAM_UPGRADE_REPORT.md — Autonomous Engineering Transformation (2026-12-12)

> Orchestrated multi-agent audit + repair. 7 specialist audit agents, 9 fix
> agents (disjoint files), orchestrator integration. Live record:
> `VIKRAM_PROGRESS.md`. No commits made by agents; working tree only.

## 1. What Vikram actually is (architecture map, verified)

Rust workspace, 23 crates, ~411k lines. The core coding loop is sound and
already hard-gated in places its competitors are not:

- **Loop**: `turn/mod.rs` `run_turn` (~2,000-line fn) — provider stream →
  tool batch (conflict lanes, semaphore 8) → observations → repeat, bounded by
  hard step limit (120), 4h deadline, truncation continues (2), StopChain
  gates (announced-not-performed, unverified-edits, unverified-claim,
  terminal-guard, plan-pending), StuckDetector, RepeatGuard, AutoRepair.
- **Verification**: evidence ledger (checks must post-date last edit;
  shell-masking `||`/pipes rejected), declared `verify_command` run by the
  runtime, `verify` tool with stack detection, strict completion default-on.
- **Tools**: 179 builtins behind 14-family admission (~23 schemas/request,
  cap 40 / 14,800 tokens), spool-before-truncate output handling.
- **Context**: stable prefix → transcript → volatile suffix (prefix-cache
  friendly); tiered compaction; tree-sitter codeindex + grep fallbacks;
  five memory stores (SQLite FTS hybrid recall, files, evolution, mem0).
- **Policy**: deny-first engine, mandatory floor evaluated before rules,
  structural (non-bypassable) prompts for denylist/sandbox grants, 8 modes.
- **Durability**: append-only journal per session, SQLite store, durable
  `session_plans`, worker tickets/kanban.

Dec-3 audit (`VIKRAM_AUTONOMY_AUDIT.md`) P0s are mostly already fixed in
current code — it is stale history, not a work list.

## 2. Why Vikram felt weak (root causes, evidence-backed)

1. **Breadth >> depth + monoliths.** Voice/companion/gateway(28 platforms)/
   evolution/hives dilute the core loop; `turn/mod.rs` is 16.5k lines,
   `runtime.rs` 11.5k. Change risk concentrates in one function.
2. **Verification bypassable by construction.** Empty reply bypassed all stop
   gates; shell/MCP edits were invisible to the evidence ledger; a passing
   declared `verify_command` didn't clear strict-completion evidence.
3. **State not kept in front of the model.** Plan never re-injected after
   restart/compaction; codeindex context = one longest-word query/turn from
   an index that never refreshed (and wedged permanently on build failure).
4. **No task-success measurement.** `vikram-bench` measures in-process
   timings + synthetic store counts + personality similarity. Zero
   agent-task scenarios; CI runs no bench/eval. Quality regressions were
   invisible by construction.
5. **Delegation split.** `spawn_worker` is contract-rich; the advertised
   `bot.run`/`hive.delegate` path validated nothing and delivered *Failed*
   turns to the parent framed as results.
6. **Silent-failure surfaces.** Session recaps leaked to the `global` memory
   scope (cross-user); bot memories were write-only for auto-recall;
   compaction `target` was dead code while the summarizer prompt was
   unbounded; token ledger counted only the last provider round; provider
   error text was live-only, never journaled; model-authored worker
   `verify_command`s executed shell with no policy judging.
7. **CLI surface blindness.** `vikram chat` showed nothing for up to 60s
   pre-first-token, dropped thinking deltas, ignored tool durations, and
   swallowed approval-answer failures (→ 300s stall).

## 3. Fixes implemented (all with tests)

| # | Fix | Files |
|---|---|---|
| 1 | Plan re-injected into volatile suffix every round while unfinished (compaction/restart-proof) | `turn/mod.rs` |
| 2 | Empty reply no longer bypasses unverified-edits gate | `turn/mod.rs:449` |
| 3 | Shell edits (redirect/`tee`/`cp`/`sed -i`/`git apply`/…) now mark tree unverified via `command_looks_like_edit` | `turn/mod.rs:1259` |
| 4 | Passing declared `verify_command` writes ledger evidence + recomputes verdict (eval-harness-found bug) | `turn/mod.rs` |
| 5 | Token ledger cumulative across rounds; usage-write failures journaled, not swallowed | `turn/mod.rs` |
| 6 | Finish journal record gains `model` + `error` on stream failure | `turn/mod.rs` |
| 7 | Bot delegation delivery framed by outcome (`[VIKRAM delegation incomplete]` for Failed/partial; runtime + turn call-site) | `runtime.rs`, `turn/mod.rs` |
| 8 | Session recap scoped to owning user (session fallback), never `global`; bot shelf auto-recalled | `runtime.rs` |
| 9 | Codeindex: marker expiry (failed 1h / building 10min), stale-index background refresh, no permanent wedge | `tools/codeindex.rs` |
| 10 | Codeindex auto-context: up to 3 ranked identifier tokens (was: longest word) | `turn/mod.rs:2266` |
| 11 | Instruction ladder bounded at `$HOME` by default (was: filesystem root) | `context.rs` |
| 12 | Compaction `target` enforced (token-sized tail, min 4); summarizer input map-reduced under 4k-token chunks | `compaction.rs` |
| 13 | Providers: empty-string args = `{}` on OpenAI (parity), non-object args rejected with fix-it text, Anthropic start-block `input` preserved, `parallel_tool_calls` sent with strip-on-reject fallback | `openai.rs`, `anthropic.rs` |
| 14 | `browser.eval` → `LocalMutation`; `browser.submit/upload` → `ExternalChange`; `terminal.exec` policy resource binds target | `tools/browser.rs`, `tools/terminal.rs` |
| 15 | Redactor: JWT shapes, PEM blocks, bare sensitive `key=value` names | `redact.rs` |
| 16 | Declared checks policy-judged (deny refuses, approval-required fails closed); `tool_context_for` populates `ctx.runtime` (consumer-audited) | `tools/shell.rs`, `runtime.rs` |
| 17 | CLI chat: started indicator, 10s heartbeats, thinking deltas, tool durations, per-turn receipts, approval-failure surfacing | `vikram-cli/src/chat.rs` |
| 18 | `PREAMBLE` trust `External` → `Host` | `turn/mod.rs` |
| 19 | **Agent-task eval harness**: 5 canned loopback scenarios (read-edit-verify, unverified-refused, error-recovery, verify-gate hand-back, parallel multi-file) + env-gated real-model mode | `tests/agent_tasks.rs` (new) |

## 4. Verification (orchestrator-run, this tree)

- `cargo fmt --all --check` — clean.
- `cargo clippy --workspace --all-targets` — no new warnings (one test
  `await_holding_lock` in our new shell test fixed with crate-standard allow;
  remaining warnings are pre-existing in vendor `wavo`/docs tests).
- `cargo test --workspace` — **all 23 workspace crates pass**: runtime 1929,
  gateway 1288, cli 457, tui 376, voice 243, companion-overlay 204, daemon
  199, evolution 169, link 91, store 87, … plus integration suites
  (`agent_tasks` 5 passed / 1 ignored real-model).
- Only failures: **vendored `wavo` ASR model tests** — pre-existing
  environmental (Hugging Face models not downloaded; `vendor/` untouched).
- Baseline comparison: before fixes the same command passed except one
  load-induced link-hub timeout flake (user has since raised that wait to 30s
  in `c17bcfc`). No regressions; ~35 new tests added.

## 5. Competitive principles applied (research)

From Claude Code/Codex/SWE-agent/OpenHands docs (sources in
`VIKRAM_PROGRESS.md` audit notes): make done a harness predicate (already
Vikram's strength — now un-bypassable on the paths above); tiered early
compaction with pinned state (plan now survives folds by construction);
JIT context over stale indexes (index refresh + multi-token queries);
delegation for isolation with outcome-labelled returns; tools validated at
the boundary with instructional errors (provider arg rejections).

## 6. Deliberately NOT changed (decisions for the operator)

1. **Shipped default posture beyond the Destructive tier** (`Allow Execute *`,
   `AcceptEdits` default): arbitrary *non-destructive* shell still runs quietly
   by design. Round 2 made Destructive-tier calls prompt (below). Review
   `security.ask_for_every_command` if you want every command gated.
2. **Release `panic="abort"`** — RESOLVED in round 2: now unwinds (see §9).
3. **Monolith production split** (`turn/mod.rs` 7.9k prod lines,
   `runtime.rs` 7.4k): test modules extracted in round 3 (14k lines moved);
   splitting the production bodies remains a dedicated refactor, not done.
4. **Interactive strict completion off** (`chat.rs`): documented rationale
   (human present); left as-is.
5. **Sandbox fail-open** (no bwrap/Windows stub): platform work, plus the
   honest "ran UNSANDBOXED" notice already surfaces it.

## 7. Remaining known limitations

- Central per-tool timeout (round 2) + turn-deadline capping inside tool
  calls (round 3) landed, but neither can kill a blocking tool that ignores
  its cancel token — it abandons and detaches it (`spawn_blocking` limit).
  Custom `tool_dispatch` stage handlers don't receive the deadline.
- Worker deadlines re-armed on resume/boot in round 3; a `Partial` worker
  with no live turn at boot stays unenforced until deliberately resumed
  (then a past deadline fires immediately).
- Five overlapping memory stores remain (consolidation silo still not
  promoted into recall); schema unification is a project of its own.
- Real-model eval (`agent_tasks::real_model_runs_all_scenarios`) needs
  endpoint credentials; run it to get the first before/after model+harness
  numbers: `VIKRAM_EVAL_BASE_URL=… VIKRAM_EVAL_MODEL=… VIKRAM_EVAL_API_KEY_ENV=… cargo test -p vikram-runtime --test agent_tasks -- --ignored`
- `vikram-bench` still measures no agent quality; the new harness is the
  seed — extend scenarios per regression found in the wild.
- Cache-token accounting (round 2) and opt-in cost display (round 3) landed;
  cost appears only when the operator configures `pricing` — no built-in
  price table exists, by design.

## 8. Files touched (round 1)

13 modified files in `vikram-runtime`/`vikram-cli` (+3,316/−205 lines incl.
tests), 1 new test file, this report + `VIKRAM_PROGRESS.md`. User's staged
companion changes and committed hive/link work untouched.

## 9. Round 2 (same day, "fix etc do")

| # | Fix | Files |
|---|---|---|
| R2-1 | Release profile `panic="abort"` → unwind (TurnGuard/`catch_unwind` design assumption restored; ~90 `lock().expect` sites no longer abort the hub process on poison) | `Cargo.toml` |
| R2-2 | Central per-tool timeout (`context.tool_timeout_secs`, default 1200s, 0 disables): hung blocking tools are abandoned with a model-visible failure instead of stalling the turn forever; centrally-timed-out calls exempted from transient retry | `config.rs`, `turn/mod.rs` |
| R2-3 | Worker wall-clock deadlines: `spawn_worker` `deadline_secs` arg, persisted deadline, spawn timer cancels via existing path, board/collect show countdown | `orchestrator.rs`, `worker_board.rs` |
| R2-4 | Destructive-tier evaluator-Allows now prompt in Ask/AcceptEdits/Auto and deny in Unattended (resolve layer — policy rules cannot see side-effects); Bypass/Plan/AllowList unchanged | `vikram-contracts/src/policy.rs` |
| R2-5 | Memory consolidation silo closed: activation promotes observations into recallable memory (deterministic keys, supersede retracts untouched user edits), daemon path covered | `consolidation.rs`, `memory.rs`, `tools/memory.rs` |
| R2-6 | Cache-token ledger: `cache_read/write_tokens` columns (additive migration), cumulative per-turn accounting, `vikram usage` display + JSON | `vikram-store`, `turn/mod.rs`, `vikram-cli/usage.rs` |

Round-2 integration (orchestrator-run): `cargo fmt --all --check` clean;
clippy no new warnings; `cargo test --workspace` — **5,921 passed**, only the
54 vendored-`wavo` model tests failing (pre-existing: HF models not
downloaded). One timing-marginal pre-existing test
(`a_turn_deadline_ends_the_turn_and_keeps_the_held_answer`, 1s deadline vs
cold first-round assembly) was widened to 2s/2.5s margins — semantics
unchanged, stable 3/3.

Totals across both rounds: 25 files modified (+4,797/−255 incl. tests), 1 new
test file (`agent_tasks.rs`), ~45 new tests. No commits made by agents.

## 10. Round 4 (continued again)

| # | Fix | Files |
|---|---|---|
| R4-1 | Single-pass per-round token estimation (eliminates one redundant full-transcript pass per round; `estimate_messages` is a pure sum, so numbers are bit-identical) + `ToolDispatchPayload.turn_deadline` for custom stage handlers (registry bridge kept as fallback) | `turn/mod.rs`, `pipeline.rs` |
| R4-2 | Skill-catalog fingerprint TTL memo (5s, keyed by workspace+persona; lock never held across the walk) — removes a full filesystem stat-walk per provider round | `runtime.rs` |
| R4-3 | Direct `RuntimeHandle::metrics()`/`worker_snapshots()` accessors; TUI pickers no longer clone full snapshots for one field | `runtime.rs`, `vikram-cli/src/terminal.rs` |
| R4-4 | Hub slim routes `GET /link/metrics|bots|tasks` (same auth/tier + serialization as `/snapshot` fields) + client methods; TUI hub arms use them, falling back to full snapshot only on route-not-found (older hub) | `vikram-link/{server,local}.rs`, `terminal.rs` |
| R4-5 | Boot settles past-deadline Partial workers without launching a turn (shared `settle_worker_at_deadline` helper; identical journal/notice shapes) | `orchestrator.rs` |
| R4-6 | Production extraction: shell-command parsing cluster (324 lines, 12 pure fns) → `turn/shell_parse.rs`, re-exported so all call sites/tests unchanged | `turn/{mod,shell_parse}.rs` |

Round-4 integration: fmt clean, clippy no new warnings,
`cargo test --workspace --no-fail-fast` — **5,977 passed**; failures are the
56 vendored-wavo environmental tests plus ONE previously-known flake
(`a_hub_is_discoverable…` SessionCreated timeout under full-workspace CPU
saturation; passes alone in 0.22s and the whole `vikram-link` suite passes
standalone — user already raised its wait to 30s in `c17bcfc`).

## 11. Round 3 (continued)

| # | Fix | Files |
|---|---|---|
| R3-1 | Turn deadline now bounds tool execution at dispatch (deadline instant plumbed to `run_tool_once`; abandonment journaled with `limit: turn_deadline`, exempt from transient retry) | `turn/mod.rs` |
| R3-2 | Worker deadlines re-armed on resume/boot-restore (single funnel `resume_partial_turn`; atomic claim so racing timers settle exactly once; past deadlines fire immediately) | `orchestrator.rs` |
| R3-3 | Live-metrics path no longer clones every transcript every 250ms (`SessionRuntime::message_count()`; only the busiest session cloned, once, tie-breaking preserved) | `session.rs`, `runtime.rs` |
| R3-4 | Optional operator pricing (`Config.pricing` per-model rates; NO built-in prices invented): `vikram usage` shows estimated cost only when configured, cache slices correctly treated as subsets of recorded prompt tokens, unpriced mixes noted not summed | `config.rs`, `vikram-cli/usage.rs` |
| R3-5 | Monolith test extraction: `turn/mod.rs` inline tests (9,951 lines) → `turn/tests.rs`; `runtime.rs` inline tests (4,321) → `runtime/tests.rs`. Prod files now 7,920 / 7,443 lines. Pure move, rustfmt-normalized, bodies byte-identical | `turn/{mod,tests}.rs`, `runtime/{mod→rs,tests}.rs` |
| R3-6 | Two timing-boundary test flakes fixed: turn-deadline test margins (1s→2s deadline, 2.5s slow tool; stable 3/3) and worker-board deadline fixture (180s boundary → 150s mid-bucket) | `turn/tests.rs`, `tools/worker_board.rs` |

Round-3 integration (orchestrator-run): fmt clean; clippy no new warnings;
`cargo test --workspace --no-fail-fast` — **5,972 passed**, 56 failed, every
failure inside vendored `wavo` tests (missing HF models/sample wavs on this
box; `vendor/` untouched).

Grand totals across all rounds (incl. round 4, §10): 30 modified files plus
4 new files (`tests/agent_tasks.rs`, `turn/tests.rs`, `runtime/tests.rs`,
`turn/shell_parse.rs` — the middle two are moves), ~70 new tests, zero
commits by agents. (`git diff` line counts are dominated by the test
extractions moving ~14k lines into their new files.)

## 15. Round 8 — CC-gap implementation + deep audits

Comparison: `VIKRAM_VS_CLAUDE_CODE.md` (A–Z, micro/major). Registry:
`VIKRAM_IMPROVEMENT_REGISTRY.md`. Reference trace at principle level only;
nothing copied from the leaked source (UNLICENSED).

**Security fixes (from re-audit, landed first):** post-fold attachments
contained to workspace via canonical resolver + successful-results-only
provenance + redaction (C-0); journal/event argument redaction incl. link
wire (C-0b); worker `verify_command` judged under brief scope, fail-closed
without judge (C-0c).

**Batches:** (1) post-fold file pinning w/ drift rebuild; (2) live per-turn
cost in finish journal + once-per-session threshold warn; (3) gate-synthesized
approval previews (Command/Body fallback); (4) session checkpoint
(anchor/estimator/totals journaled at finish, applied on hydrate when replay
len ≥ anchor); (5) bot delegation brief gains parent-plan acceptance +
session verify_command, delivery shows plan progress; (6) sticky-tool
demotion after 25 idle admission rounds (core exempt); (7) model resolution:
fold summarizers + session overrides now live-model/served-checked with
fallback — root cause of the operator's `test-model` 400 (boot-time
`provider.model()` in summarizers while chat used the switched model).

**Audits:** Runtime Architect verdict EXTRACT-ONLY (reject QueryEngine
rewrite) with 5-phase plan; phases 1–2 implemented (TurnLocalState bundle
40 fields + `fail_turn` helper at 5 sites, `stream_round` extracted verbatim;
182 turn tests green unmodified at each gate; phases 3–5 queued).
Performance: release bench baseline recorded (journal 29µs, recall 2.25ms);
session_root memoized + fingerprint TTL 30s (persona/project caches
deliberately skipped — cross-process invalidation hazards documented).
Testing: 4 new e2e scenarios in `agent_tasks.rs` (overflow recovery,
approval-denial over HTTP, post-fold-on-wire, checkpoint-after-restart).
Presets: `spawn_worker` explore/plan/verify briefs (registry-derived
read-only sets; verify adds check tools + PASS/FAIL contract) + catalogue
refinement + WORK_CONTRACT line.

**Integration fixes by orchestrator:** docs-truth crate count 23→24
(operator's `vikram-desktop` crate); agent_tasks harness now serves `/models`
without consuming scripted rounds (batch-7 probe interaction); photon test
key-order sort (serde_json `preserve_order` feature unification made the
assertion build-dependent).

**Round-8 integration:** fmt clean; clippy no new warnings in touched code
(gateway warnings are the operator's concurrent commits);
`cargo test --workspace --no-fail-fast` — **6,072 passed**, failures only
vendored-wavo environmental (56) at that point; photon fixed after.
Uncommitted in working tree at report time (operator commits between rounds).

## 12. Round 5

| # | Fix | Files |
|---|---|---|
| R5-1 | `active_context_tokens_with_estimates` in compaction (anchored tail-sum from precomputed estimates; mismatch falls back to original path verbatim); turn metered figure migrated | `compaction.rs`, `turn/mod.rs` |
| R5-2 | Instruction-ladder assembly cache: (mtime,len) signature over all candidates; hits skip canonicalize/read/assembly/estimate/fit (single-entry fitted cache keyed by remaining budget); explicit invalidation clears it | `context.rs` |
| R5-3 | Direct accessors `approvals()`/`session_count()`/`workspace_root()`/`status()` + hub routes `/link/approvals` (pre-existing, slimmed server-side), `/link/workspace`, `/link/status`; Status/Version/Approvals TUI pickers converted (Local + Hub with 404 fallback) | `runtime.rs`, `terminal.rs`, `vikram-link/{server,local}.rs` |

Round-5 integration: fmt clean; clippy no new warnings (one
`await_holding_lock` in a new accessor test fixed with the crate-standard
allow); `cargo test --workspace --no-fail-fast` — **5,986 passed**, only the
56 vendored-wavo environmental failures (hub flake did not trigger).
Residual (round 6 target): `prepare_context_with_model` still re-estimates
in `should_compact`/`prune_transcript` per round.

## 13. Round 6

| # | Fix | Files |
|---|---|---|
| R6-1 | Estimates plumbed through `prepare_context_with_model_with_estimates`: turn prices the transcript once pre-prepare; `should_compact_with_estimates` decides, hook payload reuses the sum, `prune_transcript_with_estimates` maintains totals incrementally per digest. Equivalence tests (with/without estimates identical transcripts + budgets; zero fold journal rows when no fold) | `runtime.rs`, `compaction.rs`, `turn/mod.rs` |
| R6-2 | `instruction_dirs()` memoized per ContextLoader lifetime (dirs are a pure function of construction-time inputs; `invalidate*` clears defensively) | `context.rs` |

Round-6 integration: fmt clean; clippy no new warnings;
`cargo test --workspace --no-fail-fast` — **5,990 passed**, only the 56
vendored-wavo environmental failures. Honest residuals now: turn prices the
transcript twice per unchanged round (pre-prepare + post-prepare metering —
reusable when prepare reports "unchanged", not yet plumbed); pre-prepare
pricing clones `session.messages()` (a clone-free locked-estimates accessor
on SessionRuntime would remove it); fold rounds still re-estimate on the
folded transcript (rare by design); `maybe_speculate_fold` stays on the
plain `should_compact` path.

## 14. Round 7

| # | Fix | Files |
|---|---|---|
| R7-1 | `SessionRuntime::transcript_estimates()` locked accessor — pre-prepare pricing no longer clones the transcript; `prepare_context_with_model_with_estimates` returns an `unchanged` flag and turn reuses pre-prepare estimates for metering when unchanged (estimator-identity guard: ratio/observations bits must match, else recompute) | `session.rs`, `runtime.rs`, `turn/mod.rs` |
| R7-2 | Production extraction: memory-recall impl block (249 lines, 4 methods) → `runtime/memory_recall.rs`; 1 adjustment line total, zero caller/visibility changes | `runtime.rs`, `runtime/memory_recall.rs` (new) |

Round-7 integration (orchestrator-run, after a server restart):
fmt clean; clippy — no new warnings in touched code (the only new warnings
vs round 6 are in `vikram-gateway` from the operator's own concurrent
commits `01d37fd`–`e3a67ae`, untouched here);
`cargo test --workspace --no-fail-fast` — **6,001 passed**, only the 56
vendored-wavo environmental failures. The operator committed rounds 1–7 as
`2506cfc` ("refactor(runtime): split runtime and turn, cache-aware usage,
destructive prompts", 37 files) during this session.
