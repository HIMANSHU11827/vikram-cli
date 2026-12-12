# VIKRAM vs CLAUDE CODE — A-to-Z Comparison

> Claude Code side: leaked snapshot `/home/himanshu/Work/claude-code`
> (Mar 31 2026 leak per its README, ~8 months stale at time of writing),
> mapped at architecture/module level only. No code copied anywhere.
> Vikram side: this repo after upgrade rounds 1–7 (+ round 8 in flight),
> verified in source. "Gap" = worth fixing in Vikram, independently.

## 1. Agent loop

| | Claude Code (leaked) | Vikram |
|---|---|---|
| Driver | `QueryEngine.ask()` (headless) / REPL calls `query()` directly | `run_turn` in `turn/mod.rs`, one path for all surfaces |
| Continue/stop | `Terminal`/`Continue` taxonomy (completed, blocking_limit, prompt_too_long, max_turns, aborted…), recovery continues (reactive compact, max-output retry) | StopChain gates + hard step limit (120) + 4h deadline + truncation continues; outcomes typed incl. `BudgetExhausted`, `PromptTimeout` |
| Done signal | Model stops emitting tool calls — trust-based | **Evidence-gated**: unverified edits → nudges → `BudgetExhausted`, strict completion default-on. Vikram stricter |
| Stop hooks | End-of-turn hooks can force continuation | Turn-end stage hooks exist; stop gates are built-in, not hook-driven |

**Micro-diff:** CC separates REPL loop from headless engine (two drivers);
Vikram has one loop for TUI/CLI/hub/workers — less divergence risk, more
pressure on the one function. **Verdict: Vikram ahead on trust, CC ahead on
loop modularity** (injectable deps `query/deps.ts` make its loop unit-testable
without a provider; Vikram tests via ScriptedProvider instead).

## 2. Tools

| | CC | Vikram |
|---|---|---|
| Count/shape | ~40 tools, one dir each bundling schema+prompt+UI+exec | 179 tools, schema+exec in Rust traits, UI in TUI/CLI surfaces |
| Discovery | Deferred (`ToolSearchTool`, tool pool assembly per turn) | Family admission: 23 default, cap 40 / 14,800 schema tokens, `tools.search` promotes top-3 sticky |
| Execution | validate → PreToolUse hooks → permission → call → PostToolUse; streaming executor runs safe tools during streaming | Hook stages → policy judge → approval → checkpoint → `spawn_blocking`; conflict lanes (parallel safe, serial same-path), semaphore 8 |
| Results | Per-tool `maxResultSizeChars`, spill to disk, generated UI summaries | Spool-first then head/tail preview (`carried()`), 6k ceiling central, 20k for evidence tools, `output.read` paging |
| Errors | `toolErrors`, rejected-tool rendering | Errors as tool results with hints + edit-distance suggestions for unknown tools |

**Micro-diffs:** CC results carry per-tool size caps (Vikram: central ceiling
+ evidence floor — comparable). CC tool prompts are co-located with code
(Vikram: central catalogue rewrites descriptions for ~40 tools).
**Gap (fixing):** sticky tools never demote within a session → budget-rot.

## 3. Context + compaction

| | CC | Vikram |
|---|---|---|
| Assembly | Cached vs uncached prompt sections, env appended, user-context prepended, cache breakpoints | Stable prefix → transcript → volatile suffix (cache-optimal ordering) |
| Project rules | CLAUDE.md hierarchy managed→user→project→local, path-conditional rules, char cap | AGENTS.md ladder (any ancestor file), now bounded at $HOME (round 2), 24KB cap with per-file reserves |
| Compaction | Staged: micro-compact (clear tool results in place / server cache edits) → auto-compact (model summary + boundary) → reactive on prompt-too-long; session-memory variant; **post-compact re-attaches recent files (capped)** | Microcompact at 50% → fold at 72% to 45% target (token-sized tail, min 4) → prune digests; model summarizer map-reduced under 4k chunks; warm speculation at turn end |
| Token counting | API counts + heuristic fallback | Structural estimator calibrated against reported usage, anchored |

**Micro-diffs:** CC's micro-compact emits server-side cache edits (provider
feature Vikram can't use on OpenAI-compat). CC compaction keeps skills/plan
attachments (Vikram: plan re-injected per round — equivalent/better).
**Gap (fixing #1):** CC re-attaches recent *files* post-compact; Vikram's
fold summary only lists paths. → Post-fold file pinning.

## 4. Errors & recovery

| | CC | Vikram |
|---|---|---|
| Provider | Retry wrapper, non-streaming fallback, reactive-compact retry on prompt-too-long | 3-attempt retry w/ jitter + Retry-After caps, quota-aware classification, optional-field strip-and-resend, context-overflow drop-and-retry (≤2) |
| Tool errors | Rejected/error renderers per tool | Model-readable hints, transient retry (read-only only), RepeatGuard advice every 3 failures, stuck detector |
| Mid-stream death | Recovery continues in taxonomy | Terminal `Failed` (no resume) — **gap, accepted**: partial committed, error now journaled |

## 5. Permissions, hooks, approvals

| | CC | Vikram |
|---|---|---|
| Modes | default/acceptEdits/bypass/dontAsk/plan (+internal auto w/ classifier) | 8 postures incl. AutoSafe re-judge, Unattended, AllowList |
| Engine | Rule lists per source/tool + validators, dangerous broad allows stripped at setup | Deny-first + **mandatory floor before rules** (grant-verb veto, depth cap, workspace confinement w/ symlink resolution) |
| Approvals | Per-tool-kind dialogs (Bash/FileWrite/WebFetch/Sandbox…), coordinator forwards to leader | Typed previews (Diff/Command/Body) but opt-in per tool — **gap (fixing #3: default preview synthesis)** |
| Hooks | Pre/PostToolUse, Stop, UserPromptSubmit, SessionStart, PermissionRequest, Compact hooks; command/HTTP/prompt/agent executors; can rewrite tool input | 17 hook points, declarative/process/wasm, stage pipeline — comparable or broader |
| Destructive | Classifier + ask rules | Destructive-tier prompts in Ask/AcceptEdits/Auto (round 2), denylist prompts structural (never bypassable) |

## 6. Sub-agents / delegation

| | CC | Vikram |
|---|---|---|
| Model | Agent presets (explore=read-only, plan, verification, general), custom agents from files/plugins, fork/resume by agent id, coordinator mode (main restricted to delegation tools) | `spawn_worker` typed brief (objective, allowlist, file_scope, acceptance, verify_command, deadline) + bot/hive personas |
| Isolation | Filtered tool pools per agent type, separate transcripts (sidechains) | Fresh child session, brief-only context, capability intersection, transcript never shared |
| Result | Structured per-agent return | Worker: DONE/PARTIAL artifact contract + optional runtime verify; bot path: prose brief + last-text answer — **gap (fixing #5: unify bot brief/delivery with worker contract)** |
| Control | Task registry, swarm mailboxes, background tasks | Worker board w/ deadlines (rounds 2–3), heartbeat reporting (no auto-kill by design), ticket records (coordination only, no executor) |

## 7. Planning

| | CC | Vikram |
|---|---|---|
| Todo/plan | `TodoWriteTool` first-class task list | `update_plan` (durable `session_plans` + HashMap), plan-pending stop gate |
| Survival | Plan as tool state (survives compact via re-render in prompt assembly) | Plan **re-injected every round** while unfinished (round 3) — survives folds/restarts |

## 8. Memory & sessions

| | CC | Vikram |
|---|---|---|
| Persistent memory | `memdir/`: MEMORY.md entrypoint (capped) + relevance-scanned files; background extraction + "dream" consolidation | 5 stores: SQLite hybrid recall (BM25+overlap+recency+hash-embed), MEMORY.md/USER.md files, evolution layered memory, mem0, consolidation observations (promoted to recall round 2) |
| Session store | Per-project JSONL transcripts + subagent sidechains, interrupt detection on resume | Append-only SQLite journal (one truth) + compaction projection; boot tail-replay |
| Resume | Reconstruction incl. metadata (title/tags/mode), cross-project resume, transcript search | Journal replay + hydrate plan/evidence — **but estimator anchor/calibration reset (gap fixing #4: session checkpoint)** |

## 9. Cost / tokens

| | CC | Vikram |
|---|---|---|
| Tracking | Central cost tracker + model pricing, `cost`/`usage` commands, threshold dialogs, token-budget continue/stop | Cumulative ledger (prompt/completion/cache, rounds 1–2) |
| Surface | Session/command totals + threshold warnings | `vikram usage` w/ opt-in operator pricing (round 3); **no live per-turn $ (gap fixing #2)** |

## 10. UI / surfaces

| | CC | Vikram |
|---|---|---|
| Terminal UI | Custom React/Ink renderer, virtual DOM, per-tool render components | Ratatui TUI (live tool rows, plan strip, ctx meter) + plain/JSON CLI + hub-attached surfaces |
| Headless | Print mode: stream-json out, SDK control protocol, permission prompts via control requests | `chat` one-shot + `--json` NDJSON; approvals auto-deny (documented dead-end, TUI is the approval surface) |
| Extensibility | Plugins contribute hooks/commands/agents/styles/MCP/LSP; marketplace | Skills, MCP, plugins (workspace-discovered refused until installed), ACP server/client, gateway platforms (28 — breadth neither CC nor Vikram needs for coding) |

## 11. Providers / streaming

| | CC | Vikram |
|---|---|---|
| Client | Anthropic API only (first-party), cache breakpoints controlled | OpenAI-compat + Anthropic native, 26 presets; wire-name escaping for dotted tools; reasoning/thinking per-family tables |
| Streaming | Streaming executor overlaps tool exec with generation | Tools run after `[DONE]` flush (OpenAI path) — **micro-gap**: no tool-call streaming to UI; Anthropic flushes per-block |
| Fallback | Non-streaming fallback | Model fallback + endpoint chain, reasoning stripped on failover |

## 12. Testing / eval

| | CC | Vikram |
|---|---|---|
| Loop tests | Injectable query deps (`QueryDeps`) — loop testable without provider | ScriptedProvider in-file (1,900+ runtime tests) + new `tests/agent_tasks.rs` loopback scenarios (round 1) |
| Task eval | External (SWE-bench) — not in repo | None built-in; env-gated real-model mode added round 1, needs credentials |

## Summary verdict

**Vikram ahead:** completion honesty (evidence gates), permission floor,
durable plans, worker deadlines/verification, journal-as-truth, hook breadth.
**CC ahead (fixing now, round 8):** post-compact file re-attachment (#1),
default approval previews (#3), unified delegation contract (#5), resume
calibration checkpoint (#4), live per-turn cost (#2), sticky-tool demotion (#6).
**Accepted divergences:** streaming tool execution overlap, mid-stream resume,
classifier-based auto mode, coordinator-only main thread — deliberate or
provider-bound, documented in `VIKRAM_UPGRADE_REPORT.md`.
