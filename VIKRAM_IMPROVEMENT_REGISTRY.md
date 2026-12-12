# VIKRAM_IMPROVEMENT_REGISTRY.md — Central Finding Register

> Severity: CRITICAL (security/data-loss/reliability) · HIGH (major weakness) ·
> MEDIUM (significant opportunity) · LOW (small optimization) · EXPERIMENTAL.
> Status: DONE (implemented+tested) · IN-FLIGHT · QUEUED · REJECTED (with reason).
> Companion docs: `VIKRAM_UPGRADE_REPORT.md` (per-round detail),
> `VIKRAM_VS_CLAUDE_CODE.md` (comparison), `VIKRAM_PROGRESS.md` (live record).
> Reference repo `/home/himanshu/Work/claude-code` used at principle level only.

## CRITICAL

| ID | Finding | Evidence | Status |
|---|---|---|---|
| C-0 | Post-fold attachment reads arbitrary files host-side (denied reads count as provenance; no containment/redaction) → secret exfil to provider | session.rs PostFoldAttachment::build; compaction.rs provenance | DONE (r8 S-1: successful-only provenance, resolve_within containment, redact, untrusted framing) |
| C-0b | Unredacted tool-call `arguments` on event bus → forwarded verbatim over link wire; VerifyEvidence/declared-check journals store raw commands/output | turn/mod.rs event construction; vikram-link wire.rs | DONE (r8 S-2/S-3: redact_json at event source + journal payloads) |
| C-0c | Worker `verify_command` judged unrestricted scope (evades brief grant); no-judge fallback runs denylist-only | tools/shell.rs run_declared_check | DONE (r8 S-4: brief-scoped judging, fail-closed without judge) |
| C-1 | Session recap leaked to `global` memory scope (cross-user) | runtime.rs save_with_embedding "global" | DONE (user-shelf scoping, r1) |
| C-2 | Model-authored worker `verify_command` executed shell unjudged | shell.rs run_declared_check | DONE (policy judge + hazard fallback, r1/r2) |
| C-3 | `browser.eval` SideEffect::None skipped mandatory floor | tools/browser.rs | DONE → LocalMutation (r1) |
| C-4 | Destructive tools ran quietly under default allows | contracts resolve() passthrough | DONE → prompt in Ask/AcceptEdits/Auto, deny Unattended (r2) |
| C-5 | Release panic=abort defeats TurnGuard/catch_unwind; poisoned lock aborts hub | Cargo.toml profile | DONE → unwind (r2) |
| C-6 | Instruction ladder walked to filesystem root (injection surface) | context.rs ancestors | DONE → bounded at $HOME (r1) |
| C-7 | Unverified completion reported success | StopChain empty-reply Allow, shell edits invisible, declared-check evidence bug | DONE (r1) |

## HIGH

| ID | Finding | Status |
|---|---|---|
| H-1 | run_turn monolith: 35 mut locals, duplicated exit blocks, no internal taxonomy | QUEUED — EXTRACT-ONLY plan (Runtime Architect): TurnState+fail_turn → stream_round → decide_stop → ingestion → Step enum |
| H-2 | No per-tool timeout: hung tool = hung turn forever | DONE (central ceiling r2 + turn-deadline capping r3) |
| H-3 | No worker wall-clock deadline; heartbeat unenforced | DONE (deadline_secs + spawn/rearm/boot timers r2–r5) |
| H-4 | Token ledger counted only last provider round; cache dropped; failures swallowed | DONE (cumulative + cache columns + journaled errors r1–r2) |
| H-5 | Plan lost to model after restart/compaction | DONE (per-round reinjection r1) |
| H-6 | Codeindex permanent wedge + never refreshed; single-token query | DONE (r1) |
| H-7 | Bot delegation delivered Failed turns as results; prose brief | PARTIAL — outcome-labelled delivery DONE r1; brief unification IN-FLIGHT (r8 batch 5) |
| H-8 | No task-level evaluator (bench measured timings/personality only) | DONE seed (agent_tasks.rs r1); real-model mode needs credentials |
| H-9 | External Stop hook cannot force continuation (parity gap vs reference) | QUEUED (separate PR after extraction, bounded by StopChain budget) |
| H-10 | `note_signal` string-marker stop reasons; `Indeterminate` never assigned | QUEUED (typed stop_reason PR; assign-or-document Indeterminate) |

## MEDIUM

| ID | Finding | Status |
|---|---|---|
| M-1 | Post-fold files not re-attached (summary lists paths only) | IN-FLIGHT (r8 batch 1) |
| M-2 | No live per-turn cost; threshold warnings absent | IN-FLIGHT (r8 batch 2) |
| M-3 | Approval previews opt-in per tool (~5 of 179) | IN-FLIGHT (r8 batch 3, gate synthesis) |
| M-4 | Resume loses estimator/anchor calibration | IN-FLIGHT (r8 batch 4, session checkpoint) |
| M-5 | Sticky tools never demote → 40-tool budget rot | IN-FLIGHT (r8 batch 6) |
| M-6 | Compaction `target` dead; summarizer prompt unbounded | DONE (r1) |
| M-7 | Triple redundant transcript estimation per round ×3 layers | DONE (r4–r7 single-pass + prepare plumbing + locked estimates + unchanged reuse) |
| M-8 | Skill fingerprint full walk per round; ladder re-walk per round | DONE (TTL memo + ladder/dirs caches r4–r6) |
| M-9 | Metrics path cloned all transcripts @250ms | DONE (message_count r3) |
| M-10 | Snapshot-for-one-field pickers (status/version/approvals/bots/tasks/metrics) | DONE (accessors + slim hub routes r4–r5) |
| M-11 | Provider parse asymmetries (empty args, Anthropic start-input, no parallel_tool_calls) | DONE (r1) |
| M-12 | CLI chat blind: no started/thinking/durations/receipts; approval errors swallowed | DONE (r1) |
| M-13 | Memory consolidation silo: observations never promoted to recall | DONE (r2) |
| M-14 | Bot memories write-only for auto-recall | DONE (r1) |
| M-15 | Tool result free-text conventions; no envelope/demotion metrics | PARTIAL — demotion in-flight (M-5); envelope REJECTED for now (verify-parsing risk > value, reassess after demotion) |

## LOW

| ID | Finding | Status |
|---|---|---|
| L-1 | PREAMBLE Trust mislabel | DONE (r1) |
| L-2 | `turn/mod.rs`/`runtime.rs` test extraction (14k lines moved) | DONE (r3) |
| L-3 | Shell-parse cluster extraction | DONE (r4) |
| L-4 | Memory-recall block extraction | DONE (r7) |
| L-5 | publish_session/sync_view full-transcript clones | KEPT — genuine need (TUI sync), documented |
| L-6 | `vikram usage` N+1 queries | OPEN (low impact at CLI scale) |

## Testing gaps (R8 Agent 10, 2026-12-12)

| ID | Finding | Status |
|---|---|---|
| T-1 | Context-overflow recovery e2e: ABSENT (0 test hits) | QUEUED P0 (ScriptedProvider error→drop+retry) |
| T-2 | Permission-deny on chat surface e2e: PARTIAL (unit only) | QUEUED P0 (`answer_approval(false)` scenario) |
| T-3 | Session-checkpoint hydration + post-fold-on-wire after restart | QUEUED P0 (depends R8 batch 4 landing first) |
| T-4 | Resume mid-tool main session (side-effect idempotency) | DONE (r9 P1-A: synthetic recovery, tool ran exactly once, idempotent) — found: recovery is manual-only, no Notice event |
| T-4b | fs write TOCTOU: stale-check + write non-atomic; cross-worker torn writes possible | FIX DISPATCHED (r9: per-path lock registry) |
| T-4c | shell capture >4MiB silently elided (spill claims completeness it doesn't have) | FIX DISPATCHED (r9: elision marker) |
| T-4d | Runtime Drop leaves zombie turns (flag only, no cancellation) | FIX DISPATCHED (r9: cancel all session tokens on Drop) |
| T-5s | Concurrent workers same file semantics pinned: allowlist not lock; first-write-wins via stale guard under forced ordering | DONE (r9 P1-B test) |
| T-5 | Concurrent workers same file: ABSENT/undefined | QUEUED P1 (define outcome: LWW or conflict error) |
| T-6 | Large-output e2e stress (20MB, repeated, paging) | QUEUED P1 |
| T-7 | Flake register F1–F8 (hub discover retry budget, deadline Notify-gating, token-expiry clock injection…) | QUEUED P1 (S each) |
| T-8 | CI: clippy/doc without `-D warnings`; win/mac build-only matrix; nightly canary continue-on-error; no bench/eval job | QUEUED P0 (S, ci.yml honesty) |
| T-9 | 500k-token session + journal prune e2e; nightly tape-replay eval | QUEUED P2 |
| T-10 | `browser_live`/`computer_live` silent-skip false greens on CI | QUEUED (explicit env requirement) |

## Deep-trace findings (R8 reference-source mechanism trace, 2026-12-12)

Principle-level only; no code copied. Queued behind R8-IMP + security fixes.

| ID | Finding | Class | Status |
|---|---|---|---|
| D-1 | No JSON-schema validation layer: wrong-typed args silently coerced/defaulted. Reference validates schema → named error result before anything privileged runs | HIGH | QUEUED — subset validator (required/type/enum/additionalProperties) in dispatch before permission, instructional errors |
| D-2 | Truncation/spill decisions re-derived on replay (cache prefix unstable after resume); reference freezes + persists replacement decisions per message | MEDIUM | QUEUED — persist spill decisions in journal, reapply verbatim on replay |
| D-3 | No sibling-abort: reference cancels sibling shell subprocesses on a shell failure; pending tools get synthetic results on discard/interrupt, per-tool interrupt behavior | MEDIUM | QUEUED (narrow design: shell-only sibling abort) |
| D-4 | No agent presets as data (explore/plan/verify roles with structural tool restrictions + instruction-file omission for speed) | MEDIUM | QUEUED — preset brief templates for spawn_worker |
| D-5 | Resume lacks interrupt classification (prompt-never-started vs mid-turn death vs completed) + synthetic continuation; Vikram store-level recovery exists but model isn't told | MEDIUM | QUEUED (after batch-4 checkpoint lands) |
| D-6 | Post-fold attachments in reference also carry async-agent statuses + delta re-announcements (deferred tools/MCP) | LOW | QUEUED (fold into batch-1 follow-up if cheap) |
| D-7 | Streaming tool execution overlap (safe tools start mid-stream) | EXPERIMENTAL | INVESTIGATE (OpenAI path flushes at [DONE] today) |
| D-8 | Fork-by-omission sibling cache sharing | REJECTED (Vikram isolation-by-design wins for workers) |
| D-9 | Repair-on-load as designed resume stage (relink preserved segments, recover parallel orphans, drop unresolved uses) | MEDIUM | QUEUED (design with D-5; Vikram journal replay is simpler — assess need) |

Reference mechanisms confirmed KEEP-worthy as-is in Vikram: layered
narrow-only permission gates, every-tool_use-gets-shaped-result invariant
(Vikram: rejected calls answered in transcript), tiered compaction,
boundary metadata in journal, sidechain-style worker artifacts.

## Performance (R8 Agent 8, measured baseline 2026-12-12)

Release bench (`cargo run -p vikram-bench --release`, exit 0): journal append
29µs, session insert 24µs, replay 250 msgs 677µs, memory recall 2.25ms,
codeindex ranked_context 141µs, tool dispatch 328ns. Unmeasured: turn loop,
assemble_context, snapshot/publish, boot, TUI draw, fingerprint walk.

| ID | Finding | Class | Status |
|---|---|---|---|
| P-1 | `snapshot()` clones all transcripts + fresh uncached `SkillRegistry::for_workspace` discovery walk per call; `publish_session` same per state event (13 sites); TUI deep-compares | REDESIGN | QUEUED (lightweight/delta snapshot; skills from TTL catalog) |
| P-2 | ~5 SQLite reads + dozens of stats per provider round (persona, project text, machine_line, session_root, ladder signature) | IMPROVE | QUEUED (per-session caches + signature TTL) |
| P-3 | Skill fingerprint walk spike every 5s TTL expiry | IMPROVE | QUEUED (30–60s TTL or background refresh) |
| P-4 | Boot: eager second skills discovery + plugin scan + capped replay sequential (20×4000) | IMPROVE | QUEUED (defer skills, lazy/parallel replay) |
| P-5 | TUI unconditional draw per event/tick, no coalescing | IMPROVE | QUEUED (drain+cap fps) |
| P-6 | Prepare transcript clone + overhead clone per round | IMPROVE | QUEUED (slice passing; Arc transcript long-term) |
| P-7 | Journal per-record txn+MAX(seq) ~29µs | KEEP (durability semantics; optional batch API later) |

## EXPERIMENTAL / REJECTED

| ID | Item | Status |
|---|---|---|
| X-1 | QueryEngine/queryLoop rewrite à la reference | REJECTED (Runtime Architect: seams already exist; extract-only instead) |
| X-2 | Coordinator-only main thread (main may only delegate) | REJECTED for now — Vikram's direct+worker mix is a feature; revisit if worker quality data supports |
| X-3 | Classifier-based auto permission mode | INVESTIGATE — needs misuse data; AutoSafe re-judge covers deterministic subset |
| X-4 | Sandbox Landlock/Windows ports | OPEN (platform work; honest UNSANDBOXED notice exists) |
| X-5 | Streaming tool execution overlap (OpenAI path) | OPEN (provider-dependent; Anthropic path already flushes per-block) |
| X-6 | Five-store memory unification | OPEN (large; promotion fix landed, silo remains by design) |
| X-7 | Production-body split of turn/runtime beyond extractions | QUEUED behind H-1 phased plan |

## Milestone mapping (§6)

M1 Foundation = rounds 1–2 · M2 Runtime = r8 extraction queue (H-1) ·
M3 Tool Intelligence = r1 + r8 batches 3/6 · M4 Context = r1–r7 ·
M5 Agent Intelligence = r2–r5 + r8 batch 5 · M6 Memory = r1–r2 ·
M7 Reliability = r3/r5 + r8 batch 4 · M8 Performance = r3–r7 (+profiling agent) ·
M9 DX = r1/r4/r5 · M10 Advanced = cost pricing r3, eval harness r1.
