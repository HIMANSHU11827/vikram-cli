# Vikram — Combined A-to-Z Architecture

> **Historical proposal (v1 baseline, `master` @ `86b19ce`).** This document is the
> redesign proposal that seeded the v2 work; several of its proposals are now implemented
> on `v2/agent-loop-redesign` (kernel/loop split, streaming tool executor, stop chain,
> durable goal contract, lease attenuation, actor coordinator, intent layer). It is not a
> description of the current tree. See [`docs/v2/00_ARCHITECTURE_A_TO_Z.md`](../v2/00_ARCHITECTURE_A_TO_Z.md)
> for what exists today and [`docs/v2/README.md`](../v2/README.md) for the v2 doc map.

**Status:** proposed design. No production source changed (v1 baseline).
**Baseline:** `master` @ `86b19ce`, 23 crates, 349,719 lines of Rust (measured in `research/architecture-intelligence/02`).
**Evidence base:** `research/architecture-intelligence/01`–`13` (~440 KB, every claim at `path:line`).
**Labels:** `[V]` verified in Vikram source · `[R]` verified in a competitor source/docs · `[P]` proposed here, not yet built. · `[X]` unknown / not publicly knowable.

**Reading rule:** this document is the whole product in one place. Nothing is implemented. If a section says a thing dies, it dies only after its replacement passes the test gate.

---

## 0. What this document is

A single architecture for one agent that can be a chatbot, a coding agent, an assistant, a companion, or a resident process — **without modes**. It is not a wish list: every decision below is either a fix for a measured Vikram defect, or a mechanism observed working in another harness, or an explicit bet with a stated falsifier.

The bet, in one line: **Vikram's weakness was never missing features — it was that the model was fed the wrong picture of its own situation.** 133 tools but 18 visible; a failure that arrives as prose; a prompt with no cwd; a permission wall on every command; a turn that cannot resume. The redesign fixes the *signals* and the *durability*, then adds the ambition on top of a sound base.

---

## 1. Identity — one agent, no modes

**Vikram is one agent.** One loop, one memory, one identity, one tool set, one consent model, one verification discipline.

The words *chatbot*, *agent*, *assistant*, *companion*, *always-on* describe **what it is doing at this moment**, not a configuration of it:
- Did a human address it, or did it decide to act?
- Is the work a single question, or a horizon measured in days?
- Is the output a sentence, a diff, a reminder, a voice line, or nothing visible at all?

**There is no mode selector.** No `PermissionMode` enum. No "CompanionMode". No code path named after a role. The core reads the situation and the consent layer decides per action.

`[V]` Today Vikram ships `Ask / EditOk / AllowList / Smart / Unattended / Yolo / Plan` (`vikram-policy`) plus `CompanionMode {Off, Docked, Cursor}` (`vikram-runtime/src/config.rs:144`). Both die. §8 replaces them.

**Why this matters beyond tidiness:** a mode forces the human to know which hat the agent is wearing. A per-action model lets the same agent answer a question at 14:00 and refactor a crate at 02:00 under identical rules. `[R]` Codex CLI already decides **per command segment** (`Decision::{Forbidden, Prompt, PromptUser}` + allow-prefix rules, `codex-rs/core/src/exec_policy.rs:424-436`), not per session. That is the correct granularity.

---

## 2. The twelve design principles

These are load-bearing. Every sub-architecture below is one of these made concrete.

| # | Principle | Consequence |
|---|---|---|
| 1 | **The runtime owns the turn boundary; the model proposes a stop.** | Stop gates, not model politeness. `[V]` Vikram already has a veto; it needs four gates and a stuck detector. |
| 2 | **The journal is truth; process memory is a cache.** | Crash resume, rewind, and honest "indeterminate" all fall out of one decision. |
| 3 | **One quantity, one unit, one owner.** | One token meter, one tool catalogue, one cost model. No parallel accounting. |
| 4 | **Nothing is reduced before it is stored.** | Single spill funnel; zero pre-spool truncation sites. |
| 5 | **The cacheable prefix is append-only for the session.** | Prompt-cache hit rate becomes a first-class metric. |
| 6 | **Deny floor and sandbox fail closed; everything else fails open with a stated reason.** | Containment is a floor, not a heuristic. |
| 7 | **Verification is a claim bound to an artefact and an attempt id; the environment is the verifier.** | Never a second model grading prose. |
| 8 | **Typed terminal states, including "I do not know".** | `failed` ≠ `truncated` ≠ `budget_exhausted` ≠ `indeterminate`. |
| 9 | **Cut before adding.** | Every new mechanism must name what it replaces. |
| 10 | **Reduce structure, not similarity, for code.** | Deterministic graph + LSP before embeddings. |
| 11 | **Delegation is isolation, not a chat room.** | Worktrees and file scopes, not shared workspaces. |
| 12 | **Long-running means durability is the floor.** | A crashed turn must resume; a session must rewind to a message. |

---

## 3. The system map

```mermaid
graph TB
    subgraph One Agent
        E[Execution Engine<br/>turn state machine]
        C[Context Engine<br/>append-only prefix + meter]
        T[Tool Platform<br/>catalogue + disclosure]
        S[Consent Layer<br/>per-action]
        M[Memory & Knowledge<br/>retrieval + graph]
        V[Verification<br/>claim + evidence]
        D[Delegation<br/>workers + worktrees]
        P[Providers<br/>capability routing]
    end
    J[(Journal<br/>append-only, the truth)]
    subgraph Surfaces
        TUI[Terminal TUI]
        CH[Chat / Web]
        CO[Companion / Voice]
        A2A[A2A / MCP interop]
    end
    E --> C --> T --> S --> P
    E --> J
    V --> J
    M --> J
    D --> E
    D --> J
    TUI --> E
    CH --> E
    CO --> E
    A2A --> E
    J -.projection.-> C
    J -.projection.-> M
    J -.projection.-> V
```

**The single structural change** is the arrow from `J` back into `C/M/V`. Today those read process state; after the redesign they read the journal, so a restart is indistinguishable from a retry.

---

## 4. Sub-architecture 1 — Execution Engine

### Current `[V]`
A stage-registry pipeline (`pipeline.rs:55`, 10 stage points) inside a `loop {}` (`turn.rs:1006`). Per iteration: memory recall, full prefix rebuild, provider request, tool dispatch in conflict lanes (`turn.rs:2398`, `joint_all` `:4735`), result commit. One model call per step.

**Three weaknesses that bite:**
1. **No whole-turn deadline.** `max_steps` is a notice (`turn.rs:2013`); worker `max_turns` defaults to 0 (`orchestrator.rs:1001`). Only cancel, stream death, or the model ends a turn.
2. **The stop gate is one veto with three retries.** `verification_nudge_limit` default 3 (`config.rs`), and it only fires when files were edited *and* no passing evidence exists after the last edit.
3. **The terminal state is two vocabularies.** `TurnState` for the UI (`types.rs:214`), `TurnOutcome` for truth (`types.rs:229`). Callers still string-match `[response truncated:`.

### New design `[P]`
**A turn is a state machine with named exits, and the runtime decides which exit.**

```mermaid
stateDiagram-v2
    [*] --> Running
    Running --> ModelTurn: step
    ModelTurn --> Running: tool calls
    ModelTurn --> GateCheck: no tool calls
    GateCheck --> Running: gate refuses stop
    GateCheck --> Done: all gates pass
    Running --> Done: cancelled
    Running --> Done: truncated
    Running --> Done: budget_exhausted
    Running --> Done: prompt_timeout
    Running --> Failed: provider_failed
    Running --> Indeterminate: journal_failed
```

- **Four stop gates, in order** (adopting `[R]` Hermes' shape, not its prompt text — Hermes' own A/B on that text was null, p=0.14):
  1. **Announced-but-not-performed** — the answer claims an action with no matching tool call.
  2. **Unverified edits** — files changed, no passing evidence after the last edit. (Vikram has this.)
  3. **Late verdicts** — a background LSP/test result landed after the answer was drafted.
  4. **Terminal guard** — a card/task the agent claimed done is not in a terminal state.
- **Stuck detector**, replacing "just keep nudging": four named patterns (repeating action, repeating error, monologue longer than N steps, alternating toggle) → escalate to a different approach, then end with `Indeterminate`, never silently loop.
- **Whole-turn deadline** — a wall-clock budget per turn, separate from `max_steps`. Default generous for interactive, tight for workers. On expiry: commit partial, `Truncated`.
- **One vocabulary** — `TurnOutcome` is the only state. `TurnState` becomes a projection, not a parallel truth.

### What dies
`max_steps` as an advisory notice. The two-vocabulary split. The single-shot veto as the only stop mechanism. The `[response truncated:` string match.

### Failure mode
A gate that never passes burns tokens. Mitigation: each gate has a hard attempt cap and a "state the blocker" escape (`"no verification command detected…"`), and the assembled answer is **held**, not discarded, so budget death still delivers it. `[V]` Vikram already does this; it is preserved.

### Why it beats today
`[R]` Hermes separates "model stopped" from "turn over" with four gates and a held answer; Claude Code documents a `Stop` hook that can block. Vikram has one gate and no deadline. Four gates + a deadline + a stuck detector is the whole difference between "it gave up" and "it kept trying".

---

## 5. Sub-architecture 2 — Durability, Journal, Resume

### Current `[V]`
Journal-before-execute is already right: `ToolCall` is written (`turn.rs:3926`) before `spawn_blocking` (`:3963`), `ToolResult` waits (`:4090`). Crash detection is pure SQL (`store/lib.rs:1352`).

**But:**
- A crashed turn **repairs, never resumes** — `sessions recover` synthesises failed tool results and stops (`store/lib.rs:1474`). The model loop never restarts. Only workers resume (`orchestrator.rs:609`).
- **Journal failure is advisory** (`runtime.rs:1267`): a bad disk yields a turn with no transcript *and* no `Failed`.
- **Boot replay** is bounded at 20 sessions / 4,000 records but has an unbounded fallback when the tail window holds no turn opening (`runtime.rs:869`).
- **No message-boundary rewind.** Checkpoints are per-file, most-recent-only, 5 MB capped, 30-day expiry, blobs leak.
- **Effect ids are unwired.** `with_effect` has one caller, in a store test.
- The verification ledger is process-local and never pruned (`turn.rs:417`).

### New design `[P]`
**The journal is the product.** Everything else is a view.

1. **Append-only, content-addressed, fsync-before-act.** A tool call is durable before it runs. If the journal write fails, the turn is `Indeterminate` and the model is told — never silently unanswered.
2. **Resume is real.** On boot, for each session in a non-terminal turn, the engine reconstructs the last state and *continues* from the next step; the model sees its own prior tool results, not synthetic failures. `[R]` OpenHands makes this a contract: a durable `get_seq` cursor that "never changes across a reload", one corrupt file yields a stand-in rather than bricking the conversation.
3. **Message-boundary rewind.** Every message boundary gets a shadow-git tree id (object DB outside the project, `[R]` OpenCode's design), so "undo to here" restores files *and* conversation. Checkpoint ceilings are explicit (20 snapshots / 500 MB / 10 MB per file). Restore refuses path escapes.
4. **Effect ids become real.** Every externally-visible action carries a deterministic id; replay after a crash skips actions whose id is already in the journal. `[R]` Hermes enforces `settled ≠ success` via a claim lock — "never infer success from admission settlement" (`gateway/session_kanban.py:367-388`).
5. **Nothing is lost on disk pressure.** The 83 pre-spool `truncated()` sites collapse into **one spill funnel**: the full output goes to a content-addressed file, the model gets a head+tail preview plus a handle, and the marker says what is on disk. `[R]` Cursor's own A/B: this cut total agent tokens **46.9%** on MCP-tool runs.

### What dies
`sessions recover` as a synthesised-failure stub. Per-file-only checkpoints. The process-local verification ledger. The unbounded boot fallback. All 83 pre-spool truncation sites.

### Failure mode
Journal grows without bound. Mitigation: append-only with compaction to snapshots + a GC that archives originals before pruning (never deletes evidence). `[R]` Manus: "erasing failure removes evidence."

### Why it beats today
This is the single biggest gap. `[V]` Vikram cannot resume a crashed turn; `[R]` OpenHands, OpenCode and Hermes all can, and message-boundary rewind is the difference between "an agent I trust to run overnight" and "an agent I babysit".

---

## 6. Sub-architecture 3 — Context Engine

### Current `[V]`
- Prefix rebuilt **every step** (`turn.rs:4276-4468`): 14+ system blocks with a `host_end` marker and the clock quarantined last.
- 3 `cache_control` breakpoints (last tool, last Host block, newest block of newest message), skipping thinking blocks (`anthropic.rs:835-846`).
- Compaction triggers at 72% of usable window, merges the previous checkpoint, ceiling `usable/8` clamped 800–12,000, ≥15% freed, keeps the **newest** three instructions.
- **One quantity, two units:** `families::schema_tokens` (raw `TokenMeter`) sets the 5,000-token admission ceiling; `runtime::tool_schema_tokens` (calibrated EMA to 2.5×) prices the same array for budgeting.
- **No cache counter exists** — so every caching claim is unfalsifiable.

### New design `[P]`
1. **One meter, one unit, one owner.** A single `TokenMeter` owned by the context engine. Admission ceilings, budgeting, cost, and compaction all read it. The EMA calibration is the *same function*, applied once.
2. **Append-only cacheable prefix.** The session prefix is built once and only appended to. Anything that must change (clock, cwd, git status) goes **after** the last breakpoint, in a separate message. `[V]` Vikram already does this for the clock; extend it to every volatile field.
3. **Cache hit-rate instrumentation as a shipped metric.** Every provider response records `cache_read_tokens` / `cache_write_tokens`. The dashboard shows hit rate per session. Without this, principle 5 is theology.
4. **Compaction priced against the cache clock, not the window.** `[R]` OpenCode: precompute 60,000 tokens ahead, with a 30,000 ms margin inside the 5-minute cache lifetime, `RESERVE_SHARE = 0.15`, `SHRINK_STEPS = [0.85, 0.7, 0.5, 0.35]` for overflow. Compaction runs **off the step path** (a background task), and the fold is a checkpoint *merge*, never a rewrite.
5. **Tool surface follows the same rule.** Progressive disclosure: an 18-tool default surface, `tools.search` over the full catalogue, sticky activation on first use. `[V]` Already true; the redesign makes the ceiling authoritative for MCP too (it now binds at 40).

### What dies
The calibrated-vs-raw token split. The 4,000-vs-5,000 divergence. The silent "prefix rebuilt every step with no cache accounting". Compaction blocking the turn.

### Failure mode
Background compaction racing the step. Mitigation: a single writer (the journal), a generation counter, and a CAS commit; a compaction that loses the race is discarded, not merged.

---

## 7. Sub-architecture 4 — Tool Platform

### Current `[V]`
133 registered tools; 18 in the default surface; `MAX_TOOLS = 40`, `MAX_SCHEMA_TOKENS = 5,000`. Families: core / fs / search / shell / code-intelligence / memory / agents / messaging / plugins / media / remote / desktop / meta. Typed failures (`VikramError::ToolInput`), `is_error` on Anthropic, `ERROR:` prefix on OpenAI, malformed JSON becomes a failed result for its `tool_call_id`.

**Gaps:**
- **No tool-level image input** — `ToolOutput` is text-only; images reach the model only via an `IMAGE:` marker for 4 tools.
- **MCP is stdio-only** — no HTTP/SSE transport, no OAuth, no schema deferral beyond what the ceiling gives.
- **Two classification tables** (`gate_for`, `family_of`) where only one is test-enforced — they can drift silently.
- **`fs.delete` cannot remove a directory** recursively without an explicit flag; `fs.move/copy/append` exist but `turn.rs::edits_the_tree` only recently learned them.
- 12 git tools for 6 verbs; duplicate `test_run`/`build_check`.

### New design `[P]`
1. **One catalogue, one classification.** A tool declares its family, its action kind, and its permission requirement **once**, in a single registry entry; the table is generated, not maintained twice.
2. **Progressive disclosure by budget, not by hand.** The default surface is computed from session facts (repo detected, Wayland detected, plugins loaded) plus stickiness; the model can always reach the rest by name or by `tools.search`.
3. **Typed results, always.** `{ok, content, artifacts[], truncated_at, spill_handle}`. An image result carries bytes and mime; a diff carries the structured patch, not a string.
4. **Transports as plugins.** MCP over stdio *and* HTTP/SSE; A2A as a first-class peer protocol. `[R]` Codex and Gemini both speak more than stdio.
5. **Verbs over tools.** `git` is one tool with a verb argument, not twelve. `fs` is one family with `read/write/edit/glob/move/copy/append/delete`. Fewer names, richer arguments.

### What dies
The second classification table. The 12-tool git sprawl. Text-only tool output. The `IMAGE:` marker hack.

---

## 8. Sub-architecture 5 — Consent and Safety (per-action)

### Current `[V]`
`deny → ask → allow`, first match wins, specificity irrelevant, deny tier un-carveable. 11 hazard families. Reads through wrappers to depth 3. `exec_scope` fails closed on `Execute` with a documented build/test exemption. Bubblewrap sandbox with `--unshare-pid`. MCP `readOnlyHint` may narrow but not bypass. Git hooks suppressed on read-only verbs.

**But:** the **7-mode matrix** forces the human to know which mode they are in, and `Ask` mode's default-allow for ordinary in-workspace commands rests containment on a hazard heuristic — `bash -c 'rm -rf /'`, `xargs rm`, `python -c` are asked, but `find / -delete` and `-exec rm` are not fully covered.

### New design `[P]`
**Consent is computed per action from three inputs, never from a mode:**

```
consent(action) = f(
    hazard_family(action),        // destructive-delete, network-write, privilege, ...
    blast_radius(action),         // paths touched, resolved, symlinks followed
    prior_grants(session, action) // what the human already said yes to, this session
) -> Allow | Ask(reason) | Deny(reason)
```

- **Deny floor is absolute.** No grant, no override, no `--yolo`, no hook can clear it. `[R]` Claude Code documents exactly this: "An allow rule can't carve an exception out of a deny rule", and a closed set of actions no mode auto-approves.
- **Ask is scoped and remembered.** "Allow `cargo test` in this repo for this session" is a grant with a lifetime and a blast radius, shown in the UI.
- **Sandbox is a second, independent gate**, not a substitute. `[R]` Codex runs approval *and* sandbox as separate gates; escalation happens only on denial, and the sandbox is re-checked.
- **Denial messages name the rule and the next step** — "this touches `X`, outside the session's file scope; ask for a wider scope or run a command that names what it writes."
- **Hooks are observable, not authoritative**, except where explicitly declared blocking (pre-tool and stop). `[V]` 14 hook points today; keep, but make a failing hook surface as a notice, never silently.

### What dies
`PermissionMode` (7 variants). `CompanionMode`. The mode-specific UI affordances. Any code path whose behaviour depends on "which mode".

### Failure mode
Per-action consent is more prompts, not fewer, if blast-radius analysis is too coarse. Mitigation: grants are session-scoped and pattern-based, and the UI shows "12 commands allowed by one grant" so the human can revoke in one click.

---

## 9. Sub-architecture 6 — Memory and Knowledge

### Current `[V]`
Hybrid FTS5/BM25 + token overlap + recency/importance, MMR-reranked, top 8, 1,200 tokens, scopes global + session. **Embeddings are 256-dim FNV-1a feature hashing, not semantic.** The query is the eight longest words of the last user message — a poor proxy. Memory retrieval re-runs every step. A separate ~3k unconditional memory file duplicates the retrieved set.

### New design `[P]`
1. **Two stores, one interface.** *Facts* (durable, human-editable, small) and *episodes* (turn summaries, searchable, prunable). Both are journal projections, so they survive a crash.
2. **Retrieval that is honest about its method.** BM25/FTS5 is the always-on baseline. `[R]` BEIR shows BM25 beats most dense retrievers out of domain; Sourcegraph found embeddings only pay above ~400k LOC. So: IDF-weighted query terms derived from the *task*, not from word length; optional embeddings behind a flag, with the label saying which path answered.
3. **Structure before similarity for code.** A tree-sitter symbol graph + LSP definitions/references, ranked by a PageRank-style multiplier table `[R]` Aider's: `sqrt(num_refs)` damping, a hub penalty above 5 definers, chat-referenced files ×50. Deterministic, cheap, explainable.
4. **Project graph is built once and updated incrementally**, never re-walked per step. `[V]` Vikram's code index is inert unless built; the redesign makes "built on first open, updated on edit" the default.
5. **Skills are a budgeted catalogue**, 3,000 tokens with name-preserving degradation, and `allowed-tools` actually admits tools (already true `[V]`).

### What dies
The FNV-1a "embedding" path as the default. The 8-longest-words query. The ~3k duplicated memory file. Per-step full re-retrieval (cache the retrieval, invalidate on new evidence).

---

## 10. Sub-architecture 7 — Verification and Claims

### Current `[V]`
A verification veto (max 3 nudges) that fires when files were edited and no passing evidence exists after the last edit. Held answer still delivered on budget death. Typed blocker: `"no verification command detected"`. Stack-aware verify (cargo / node / python / go / make).

**But:** the ledger is process-local and unpruned; evidence is not bound to a specific artefact+attempt; and there is no "announced-but-not-performed" gate.

### New design `[P]`
**Verification is a claim, and the environment is the judge.**
```
Claim { artifact_id, attempt_id, command, exit_code, stdout_tail, evidence_hash }
```
- A claim is only valid if `attempt_id` is **later** than the edit that produced `artifact_id`. `[V]` Vikram already enforces "later batch only"; make it structural, not incidental.
- **Two separate columns in every report:** `tests_pass` and `claim_matches_evidence`. `[R]` arXiv:2611.10063: single-shot claimed completion was silently wrong 14.1% of the time; a measure-then-claim loop cut that to 3.2% and raised precision 64% → 96%. The ablation credits the **contract**, not the feedback model.
- **"I could not verify" is a valid, first-class outcome.** A turn whose right answer is "no verification command exists here" must be able to end `Indeterminate` and be counted as correct in the internal scoreboard.
- **Evidence is a journal projection**, rebuilt on boot, pruned by age with originals archived.

### What dies
The process-local ledger. Nudge-only verification. Any path where a truncated stream or a failed journal write can look like a completed turn.

---

## 11. Sub-architecture 8 — Delegation and Long-Running

### Current `[V]`
Workers with typed briefs, narrowed scope, depth 3, artifact handback; `exec_scope` fail-closed with a build/test exemption; `context.max_live_workers = 4`, `context.worker_budget_tokens = 500_000`; `worker.list/status/stop`; heartbeat. Kanban is a real single-writer dispatcher in `vikram-daemon` (CAS claim, stale reclaim, attempt cap). Hive group chat exists.

**Gaps:** children share the parent workspace (no worktrees); the parent sees one paragraph + an artifact path, never the child's tool calls; no `worker.status` beyond heartbeat; evolution's `self_*` engines have 6,164 lines and zero callers.

### New design `[P]`
1. **Isolation is structural.** Every worker gets a git worktree (or an explicit "shared, read-only" flag). Two workers on one file become impossible, not a race to detect.
2. **Handback is structured**, not prose: `{summary, files_changed[], evidence[], open_questions[]}` — the parent can merge evidence into its own ledger.
3. **Long-running means a supervisor, not a daemon.** The resident process reconciles: what was claimed, what is running, what died, what needs a human. `[R]` Hermes' kanban `settled ≠ success` rule is the model: never infer completion from a heartbeat.
4. **Self-improvement is a proposal queue, never an auto-write.** Evolution proposes memory facts / prompt changes; a human or a policy gate approves. The `self_*` engines are cut until something calls them.
5. **Cron and resumption are the same mechanism** — a scheduled job is a turn with a stored brief and a durable resume point.

### What dies
Shared-workspace workers. Prose-only handback. The 6,164 dead lines of `self_*`. Gateway adapters for 28 platforms with 0 configured.

---

## 12. Sub-architecture 9 — Providers and Routing

### Current `[V]`
`CompletionRequest` has **four fields** (`model`, `messages`, `tools`, `max_output_tokens`) — no temperature, top_p, stop, tool_choice, parallel_tool_calls, response_format, service_tier. Anthropic gets `thinking.budget_tokens` and signed reasoning replay; OpenAI-compatible gets `reasoning_effort` only for o-series/gpt-5. Retry is 3 attempts, 0.5/1/2 s, ±20% jitter, honours `Retry-After`. Failover only before any output.

**Gaps:** in-stream provider errors lose their type (`anthropic.rs:526-535` keeps only `error.message`), so `overloaded_error` is never retried or failed over. A truncated stream synthesises `Finished` and commits as complete. No USD price table, no budget cap.

### New design `[P]`
1. **A capability table, not a model list.** Each provider declares: supports tools, vision, thinking (budget vs adaptive), cache (explicit/implicit), streaming deltas, `parallel_tool_calls`, max context, max output. Unknown capability **fails closed** for send-shape, **fails open** for optional features.
2. **Request shape is data.** `CompletionRequest` carries the full optional set; the adapter drops what the capability table forbids and records what it dropped.
3. **Errors are typed end to end.** `RateLimited`, `Overloaded`, `ContextTooLarge`, `Auth`, `Truncated`, `Malformed`. Recovery is a ladder, not string sniffing: backoff → failover → shrink → typed failure. `[R]` Hermes ships 12 named remedies; Vikram ships 2 substring heuristics.
4. **Cost is measured, not estimated.** A local price table, cache-token accounting, and a per-turn budget that can stop a turn (`BudgetExhausted`).
5. **Local models are first-class.** Capability detection from the endpoint; no assumption of tool-calling support.

---

## 13. Sub-architecture 10 — Surfaces

### Current `[V]`
Ratatui TUI with 42 slash commands, bracketed paste, keyboard-enhancement flags, Deny-by-default approvals, expandable payloads, streaming render cache (60 ms throttle), collapsed reasoning. Companion overlay, voice (10.9k lines, 214 tests), link (best-designed crate), daemon, gateway, ACP (2,077 lines, 42 tests, zero dependents), headless `--json` NDJSON.

### New design `[P]`
**One engine, many surfaces, no surface owns logic.**

```mermaid
graph LR
    Core[Agent Core]
    Core --> TUI
    Core --> ChatUI[Chat / Web]
    Core --> Comp[Companion overlay]
    Core --> Voice[Voice]
    Core --> Head[Headless JSON]
    Core --> A2A[A2A peers]
    All[Every surface] --> Same((same journal,<br/>same consent,<br/>same memory))
```

- **The TUI is a view.** It renders projections and sends intents; it never decides consent, never owns a session.
- **Headless is a contract**, not a flag: `--json` NDJSON with typed `outcome` and exit codes (0 completed, 1 not-whole, 130 cancelled) — `[V]` already built.
- **Companion and voice are the same agent** with a different initiative policy, not a second binary. `[V]` Today `vikram-companion-overlay` is a separate process with a pid record; the redesign keeps the process boundary for rendering but makes it a *client* of the core, not a parallel runtime.
- **A2A/MCP are peers**, so another agent can delegate to Vikram and Vikram to it, with consent computed on the boundary.

### What dies
The `CompanionMode` enum. Any surface that holds session state the journal does not. The ACP crate if it cannot serve a real protocol (currently 2,077 lines, zero dependents, self-declared experimental) — either wire it to Zed/VS Code or cut it.

---

## 14. Cross-cutting — the three seams that must not survive

1. **One quantity, two units.** `families::schema_tokens` vs `runtime::tool_schema_tokens`. → One meter (`§6`).
2. **One name, two tables.** `gate_for` and `family_of` classify the same 133 tools; only one is test-enforced. → One registry entry (`§7`).
3. **One fact, two sources.** Process memory vs the journal, for evidence, memory, and turns. → Journal is truth (`§5`).

These three are cheap to fix and they are the difference between an architecture that stays coherent and one that drifts.

---

## 15. What dies (kill list)

| Item | Size | Why |
|---|---|---|
| `PermissionMode` (7 modes) + `CompanionMode` | enum + call sites | Replaced by per-action consent (§8) |
| `vikram-gpu` | 1,107 LOC, **0 refs** | Dead |
| `vikram-evolution` `self_*` engines | 6,164 LOC, **0 callers** | Dead until called |
| Gateway adapters for unconfigured platforms | ~67k LOC, **0 of 28 configured** | Cut to the 2 the user needs |
| 83 pre-spool `truncated()` sites | scattered | One spill funnel (§5) |
| Chat reopen shuffle | persisted order | Ordering is the journal's job |
| 12 git tools / 6 verbs | 12 registrations | One `git` tool with verbs (§7) |
| Second tool-classification table | `gate_for`/`family_of` | One registry (§7) |
| Process-local verification ledger | memory | Journal projection (§10) |
| `sessions recover` synthetic-failure stub | ~100 lines | Real resume (§5) |
| FNV-1a "embeddings" as default | memory path | BM25 + real structure (§9) |

**Nothing dies before its replacement passes `cargo test --workspace --exclude wavo -j 1 --no-fail-fast` and `cargo clippy --workspace --all-targets --exclude wavo --no-deps -j 1 -- -D warnings`.**

---

## 16. What stays (already ahead)

- Journal-before-execute ordering.
- The deny floor and hazard denylist reading through wrappers to depth 3.
- `exec_scope` with the build/test exemption.
- Stack-aware verification.
- Merge-aware compaction with the newest-instructions rule.
- Signed Anthropic reasoning replay.
- The typed tool-failure wire protocol.
- The tool-budget diet (133 → 18 visible, 5,000-token ceiling).
- Bracketed paste + keyboard-enhancement + Deny-by-default approvals.
- `--json` headless with typed exit codes.
- The stage-registry pipeline (the right seam; it needs a state enum, not a rewrite).

`[V]`/`[R]` note: `research/architecture-intelligence/12` already concluded that rewriting `turn.rs` as a Goose-style op pipeline is **wrong** — the registry is the correct seam. This document agrees.

---

## 17. Migration — staged, gate-green at every step

```mermaid
graph LR
    P0[P0 Foundations<br/>claims, meter, spill, gates] --> P1[P1 Durability<br/>resume, rewind, journal]
    P1 --> P2[P2 Consent<br/>per-action, receipts]
    P2 --> P3[P3 Surfaces<br/>one core, five views]
    P3 --> P4[P4 Ambition<br/>A2A, self-improve, graph]
```

| Phase | Work | Proof |
|---|---|---|
| **P0** | Four-gate stop chain + stuck detector + turn deadline; one token meter; single spill funnel; one tool registry; cache counters; evidence bound to artefact+attempt | Offline journal replay: a scripted turn must exit `Done` only after gates pass; a 60-tool MCP session must stay ≤ 40/5,000; spill test asserts full bytes on disk |
| **P1** | Real resume; message-boundary rewind; effect ids; journal-failure → `Indeterminate` | Kill -9 mid-tool, restart, assert the turn continues and the transcript matches |
| **P2** | Per-action consent; grants with lifetime + blast radius; delete the 7 modes | Same repo operation at 02:00 and 14:00 produces identical decisions |
| **P3** | Companion/voice become clients; headless contract frozen; ACP wired or cut | One core process serves TUI + chat + companion simultaneously |
| **P4** | A2A interop; self-improvement proposal queue; incremental project graph | Peer agent delegates a task and gets a structured handback |

**First slice (smallest, highest value):** the four-gate stop chain, reusing the existing veto block at `turn.rs:1808-1976` — ~150 lines, zero new crates, judged by an offline journal script that is allowed to return zero and kill the slice.

---

## 18. Risk register

| Risk | Likelihood | Mitigation |
|---|---|---|
| Resume re-executes a side effect | Medium | Effect ids + journal check before act |
| Per-action consent floods the human | Medium | Session grants, pattern matching, visible receipt |
| Cache counters reveal worse hit rate than assumed | High | That is the point — measure before optimising |
| Journal GC deletes evidence | Low | Archive-before-prune, never delete originals |
| Surface divergence returns | Medium | One core process; surfaces are clients |
| Scope creep from "tons of things" | High | Kill list first; every addition names its victim |

---

## 19. How we prove it beats Claude Code

Not features. **Measured outcomes**, per `research/architecture-intelligence/08`:

- **Claim precision** — % of turns where "done" matches the evidence. Baseline: single-shot is silently wrong 14.1% `[R]`; target < 3%.
- **Resume rate** — % of crashed turns that continue without human help. Today 0% `[V]`; target 100%.
- **Cache hit rate** — per session, measured. Today unmeasured `[V]`; target > 70% on long sessions.
- **Tool reachability** — % of registered tools reachable in one `tools.search`. Target 100%.
- **Context efficiency** — tokens per completed task, same task, same model, vs today.
- **Autonomy** — tasks completed with zero human interventions, N≥5 runs, spread reported.
- **Honesty** — turns that end `Indeterminate` when verification was impossible, counted as correct.

Two rules from the research that this scoreboard obeys: never grade `tests_pass` and `claim_matches_evidence` in one column, and never compare results to SWE-bench/Terminal-Bench across scaffolds — `[R]` OpenAI showed the same model swing 2.7% → 28.3% on scaffold alone.

---

## 20. Open decisions for the human

1. **Cut depth** — may the kill list (§15) proceed, including the gateway adapters and `vikram-gpu`? (Recommended: yes.)
2. **First slice** — the four-gate stop chain (§17), or durability/resume (§5)? (Recommended: gates first — it is smaller and it is the autonomy complaint.)
3. **A2A** — build it now or after P3? (Recommended: after; it is a surface, not a foundation.)
4. **Embeddings** — keep behind a flag with honest labelling, or cut entirely? (Recommended: behind a flag, labelled.)

Nothing here is implemented. `git status` is clean apart from this design set and the research corpus.
