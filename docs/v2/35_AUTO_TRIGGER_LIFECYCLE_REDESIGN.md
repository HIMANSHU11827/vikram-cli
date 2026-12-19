# Next-gen redesign — auto-trigger capability lifecycle and verification

> **Status:** Design proposal (2026-12-18) — not implemented.
> **Scope:** `vikram-loop` (`intent.rs`, `policy.rs`, `context.rs`, `turn.rs`, `goal.rs`),
> `vikram-tools` (`output.rs` plans, `tickets.rs`, `verify.rs`, `shell.rs`, `process.rs`,
> `skill_create.rs`), `vikram-os` (`app.rs` resume hook, `memory_tools.rs`, `mcp_client.rs`,
> `cron.rs`, `custom_commands.rs`, `commands.rs`, `runtime.rs`), `vikram-hive`
> (`subagent.rs`, `bot.rs`, `verifier.rs`), `vikram-memory` (KG, MemFS, Dreamer,
> `skill_compiler.rs`), `vikram-tui-v2`.
> **Relation:** builds on docs 19 (goal), 33 (intent + critic), 34 (resume hook).
> Design record only; each wave below lands separately as small commits.

---

## 0. One-line direction

**The model auto-triggers planning, goals, cron, skills, delegation and memory based on the
task; the harness guards the boundaries.**

Guidance tells the model *when*. Code decides what counts as done and what the model may not
change. The user's permission cage stays separate from the model's planning choice.

---

## 1. Evidence base

Source-level comparison against:

* **Claude Code** — local source `~/Work/claude-code`; docs `code.claude.com/docs`
  (`permission-modes`, `skills`, `sub-agents`, `scheduled-tasks`, `goal`, `mcp`, `memory`,
  `hooks`, `tools-reference`).
* **Codex CLI** — docs `learn.chatgpt.com/docs` (`agent-approvals-security`, `skills-and-plugins`,
  `agent-configuration/subagents`, `customization/memories`, etc.); no local source clone.
* **OpenCode** — local source `~/Work/opencode` (`packages/core/src/plugin/{plan,agent,goal}.ts`,
  `packages/core/src/tool/plugin/{todo,subagent}.ts`, `packages/core/src/session/runner/`).
* **Hermes agent** — local source `~/.hermes/hermes-agent` (`agent/plan_prompt.py`,
  `hermes_cli/goals/manager.py`, `tools/{todo_tool,delegate_task_tool,memory_tool,cronjob_tools,kanban_tools}.py`,
  `agent/curator.py`, `cron/*`).
* **MiniMax Code** — local source `~/Work/minimax-code` (`packages/agent-extension/src/plan-mode.ts`,
  `packages/local-runtime-v2/src/service/plan/*`, `packages/agent-tools/src/desktop/{builtin-defs,local-todowrite}.ts`,
  `packages/agent-modules/goal/*`).
* **v1 Vikram** — legacy crates `vikram-skills`, `vikram-runtime`, `vikram-mcp`,
  `vikram-evolution`, `vikram-daemon`.
* **Next-gen literature** — Anthropic "Building effective agents" / "Effective context
  engineering" / "Advanced tool use" / "Multi-agent research system"; Cursor "Scaling
  long-running autonomous coding" / "Towards self-driving codebases"; Cognition "Multi-Agents:
  What's Actually Working"; Agent Skills spec; MCP 2025-06-18 and 2025-11-25 changelogs;
  arXiv papers: 2605.21384 (SpecBench reward-hacking gap), 2606.26300 (Verification Horizon),
  2503.13657 (MAST multi-agent failures), 2611.05306 (short-context compaction), 2610.29357
  (memory-centric continual learning), 2501.13956 (Zep temporal KG).

### 1.1 What the others do (short)

| Agent | Planning trigger | Plan artifact / edit block | Todo | Goal judgement | Architecture |
|---|---|---|---|---|---|
| Claude Code | User picks `plan` mode; model may ask via `EnterPlanMode` (user approves), exit via `ExitPlanMode` (user approves). Prompt has 7 when-to-use conditions. | Plan file under `~/.claude/plans/`; permission mode blocks writes in code. Plan/Explore subagents. | `TodoWrite` (in-memory) or Tasks v2 with deps; hooks can roll back create/complete. | User `/goal`; separate small/fast evaluator per turn (Met / Not yet / Impossible); Stop-hook enforced; auto-clears. | Permission modes + tools + hooks + markdown agents/skills. |
| Codex | No plan tool/mode; planning is internal reasoning. Read-only sandbox for no-edit planning. | No artifact. | None documented. | Goal loop described in cookbook; CLI surface unverified. | AGENTS.md + TOML config + OS sandbox + approvals + rules. Skills progressive disclosure; memories off by default. |
| OpenCode | Separate `plan` primary agent vs `build`; **user-only** switch (`Session.switchAgent`); no Enter/ExitPlanMode tool. | No artifact; prompt says write only under `~/.opencode/plan`. Permission rules deny `edit *` except plan dir — shell/subagent not denied. | `todowrite` opt-in, off by default; full snapshot; pending/in_progress/completed/cancelled; no store, no gate. | `/goal` plugin (user-only): idle hook + LLM judge (done/continue/blocked/wait); 50 rounds, 3 stalls, 30-min wait. | Agents + allow/ask/deny rulesets enforced on snapshot and call; plugins; SQLite sessions. |
| Hermes | `/plan` is prompt-only; durable work uses a **Kanban board** (dispatcher with atomic claim, heartbeat, stale reclaim, auto-block). | Plan markdown in `.hermes/plans/`; no gate. | `todo_list`: 3+ steps, one in_progress, verified before completed; in-memory, re-injected after compression, 256 items cap. | `/goal` user-only: deterministic shell gates must pass, then judge LLM (continue/done/wait/blocked); budget; subgoals; freeze paths. | Tool registry + toolsets + plugins + hardline approval floor; prompts/tool descriptions carry detailed when-to-use rules; SQLite cron with dedup. |
| MiniMax Code | Session mode `default`/`plan`. User `/plan`; model `EnterPlanMode` beta-off + asks user confirm. `ExitPlanMode` freezes snapshot → review → approvePlan runs implementation turn. | Canonical `<session>/artifacts/plan.md` + draft backup; tool guard blocks write/edit/apply_patch except plan file (bash/MCP prompt-only). Required plan sections. | `todowrite` with when/skip text; full snapshot; statuses; in-memory + history projection; stale reminder. No turn gate. | Goal module: `create_goal` only on explicit request; continuation; independent evaluator/read-only verifier subagent; final-reply gate; budgets. | Pi-style turn runner + per-turn assembly (prompt contributors, reminders, hooks, policy guards) + modules; SQLite; capability ceilings. |
| **Vikram v2 today** | Heuristic TaskClass adds a guidance line. No requirement to plan. User-only Plan posture is a read-only cage with no exit bridge. | `plan.update` checklist in kernel blackboard; stop gate only if plan exists; plan never expires. | Same checklist; no separate todo. | `goal.set`/`goal.update`; gate unless Satisfied + Passed, but **verification is self-reported**; veto cap 4 lets it slip; goal overwrite allowed. | Kernel blackboard/events/leases + StopChain + permission postures + hooks + signed Wasm plugins; critic opt-in and broken pre-compaction. |

### 1.2 Key lessons

1. Nobody lets the model switch plan mode silently. Model asks → user approves, or user
   switches. Plan artifact is explicit and approval-gated.
2. A todo list is a notebook, not a gate (Claude Code hooks are the exception).
3. Goal completion is judged by a separate evaluator/verifier, not the model's word.
4. Auto-triggering works when tool descriptions carry positive **and** negative trigger rules
   (e.g. "Use when … Skip when …") plus prompt-level task framing.
5. Enforcement should be at the lease/tool layer; plan-mode prompt text is not a sandbox.
6. Check-before-create and update-in-place beat creating duplicates (skills, cron, memory,
   tickets).
7. Durable multi-session work needs a real board/job store (Hermes Kanban, cron dedup/catch-up).

---

## 2. Canonical capability lifecycle map (A-to-Z)

Universal rules:

1. **Lifetime picks the home:** one message → context; one session → plan/todo; across
   sessions → ticket; forever/reusable → skill, memory, cron, bot.
2. **Facts → memory, procedures → skill.**
3. **Model decides (auto); code guards.**
4. **Check before create; update in place.**
5. **Guidance says when; gates enforce.**

| Capability | Create when | Use when | Update when | Do not update when | Delete / expire when | Upgrade when |
|---|---|---|---|---|---|---|
| **Plan** | Complex task: 3+ steps, multi-file, unclear, risky; or user asks | Read-only explore, write artifact, review, then execute | Scope changes or a step fails | Tiny one-step task; never silently change an approved plan | Approved and done; new task; abandoned. Expire per turn/task | Add tests/acceptance section, artifact sections |
| **Todo** | 3+ steps or user asks; in plan phase | Model notebook; UI progress | Full snapshot; `in_progress` before start, `completed` after verified; reconcile before final | Simple task; stale open items | All done → clear; session ends | Add deps/blockers, stale reminder |
| **Goal** | Durable task with verifiable finish; user sets it, or model on durable class / explicit ask | Gates "done"; drives continuation between turns | Status via judge/verifier; pause/resume; subgoals; budget | Never self-declare done; never quietly redefine condition | Met / impossible / user clear; budget dead | Add real check/proof, independent verifier |
| **Skill** | Repeatable procedure: 5+ tool calls, dead end solved, user corrected; check `skills.list` first | Metadata always visible; body loads when matched or user `/name` | Used and wrong/outdated → patch in place; fix description | Don't fork near-duplicates; don't store facts | Archive/retire stale; curator; pinned protected | Scripts/references, version, eval-gate, trust scan |
| **Tool** | Only if no existing tool can do it; prefer skill/command | Model calls by description; deferred tools via `tools.search` | Tool = code → developer updates; description improved from failures | Model never rewrites registry | Disabled/uninstalled by config | Version + manifest + permissions |
| **MCP server** | Keep copying data from another system | Connect at start; tools via search; call when needed | Config/trust/scope; refresh on `list_changed` | No silent scope change; project config needs trust approval | Remove config; disable; delete tokens | Reconnect backoff, pagination, health |
| **Plugin** | Reusable bundle of skills + hooks + MCP | Enable → MCP starts, hooks merge, skills namespaced | Update files; reload; data dir survives | Plugin frontmatter can't override security | Uninstall → skills unload | Signed manifest, compatibility, allow/deny |
| **Cron** | Recurring or delayed work; check `cron.list` first | Fires automatically in fresh session | Prefer updating existing job; pause/resume/toggle | Don't duplicate; agent can't change model/provider | Need ends; one-shot self-delete; recurring expiry | Missed-run catch-up, dedup, history, durable runner |
| **Subagent** | Context flood (4+ files), independent parallel work, fresh-eyes review; run 2–3 reads yourself first | Returns condensed summary or file ref; background default | Stateless — nothing to update | Don't delegate sequential dependent work; no overlapping writes | Dies at task end; resume same child only for follow-up | Role ceilings, output schema, concurrency cap |
| **Bot / specialist** | Same role needed repeatedly | `bot.run` when role fits; check `bot.list` first | Definition changes when role changes | Avoid duplicates | Prune unused | Better prompt/role, eval pass rate |
| **Ticket / kanban** | Work outlives session or needs human visibility | Check at session start; claim before work; update as you go | Status, priority, assignee, comments, deps | Not for one-turn work | Done → close; archive, not hard delete; auto-block after failures | Triage → ready → running → done; dispatcher |
| **Memory** | Fact true in every session: prefs, stable environment, conventions | Auto-loaded index + relevant search at turn start | Re-assert same fact = correct old; patch/remove; budget capped | Skip trivial, re-discoverable, task logs, temporary state | Forget wrong/old; TTL/decay; user clear | Promote procedure → skill; background consolidation |
| **Background task / shell** | Long build/server/watcher → background; quick → foreground | Read output, write stdin; check before ending turn | Kill stale; write stdin | Don't leave servers running | Timeout/session end; explicit kill; reap | Notify on completion; persist across reset; durable work → cron |
| **Session** | New conversation | Resume/continue/rewind/branch | Append events; compaction keeps same id | Don't lose artifacts on branch/rewind | Delete cascades artifacts/reports/plans; retention prune | Export/import, report, rewind, fork |
| **Checkpoint** | Auto before mutation | Restore after bad edit | None | — | Age out / GC | List/restore UI, scoped snapshots |
| **Custom command** | Repeatable prompt template with args | User `/name`; model only if allowed | Edit markdown; reload live | Don't duplicate a skill | Delete file | Merge into skill when it grows |
| **Hooks** | Enforce/observe at a lifecycle event | Run on match; exit code can block | Change command; test | Don't add noisy hooks | Remove when unused | Package in plugin |

---

## 3. Auto-trigger map (model decides, code guards)

| Capability | Model auto-decides when | Code guard |
|---|---|---|
| Plan | Complex task; user asks; or model requests plan mode | Plan artifact stored/showed; stop gate blocks ending with unchecked steps; expiry per turn; approved plan immutable without new approval |
| Todo | Same as plan steps | Status rules, stale reminder, reconcile before final |
| Goal | Durable/verifiable finish; explicit user ask | One active goal; no silent replace; budget cap; completion verified by command/verifier, stored receipt |
| Skill | Repeatable workflow (5+ calls, fixed mistake, user correction) | Check `skills.list` first; eval-gate + trust before active; live rediscovery; curator retires stale |
| Cron | Recurring/delayed work (poll, daily, reminder) | Check `cron.list` first; dedup; expiry; catch-up policy; no model/provider change |
| Delegate | Context flood (4+ files), independent parallel work, fresh-eyes review | Narrow child tools, depth + concurrency caps, no overlapping writes |
| Memory | Fact true in every session | Facts only, budget, TTL/decay, forget |
| Ticket | Work outlives session or needs human visibility | Claim/heartbeat/reclaim; close/archive |
| Background shell | Long build/server/watcher | Timeout, output cap, cleanup, completion notify |
| Tool / MCP / plugin | **Not auto** — model may only suggest or use a skill | User installs/removes/trusts |

---

## 4. Redesign items

### 4.1 Intent router (`vikram-loop/src/intent.rs`, `turn.rs:176-181`)

Current: deterministic 5-class classifier (`Question`/`Trivial`/`Standard`/`Complex`/`Durable`)
run once on the last user message; only `Question` changes behavior (critic skip).

Gaps:

* Sentence splitting counts dots in filenames (`Fix typo in README.md` splits into 2 fragments
  so `Trivial` is unreachable; a name with ≥2 dots reaches `Complex`).
* `has_edit_verb` checks `str::contains` with spaces; questions with edit verbs (`How do I delete a branch?`) are not `Question`.
* `ACTION_VERBS` are not `EDIT_VERBS` (`run`, `verify`, `test`), so `Can you run cargo test?` → `Question`.
* Durable markers are raw substrings checked before `Complex` (`Add a cron parser`, `chronic`, `reschedule`, `monitor dashboard`); `schedule` is a durable marker only, not an action verb.
* `Trivial` requires verb at byte 0 so natural phrasing (`Please fix …`) → `Standard`.
* No `recurring` class or cron suggestion; durable guidance mentions only `goal.set`.
* No `suggested_capabilities` / `plan_requirement` concept.
* Classified once per turn; not recomputed on steer; bot/hive prefixes defeat prefix checks.
* No enforcement: `Complex` → plan is advice only; `Durable` → goal is advice only.

Target:

* Fix splitter (word-boundary markers; strip filename/extension/version patterns before sentence count), use word-boundary matching for markers, put `Question` after action/durable detection or expand `EDIT_VERBS` with action verbs.
* Add `Recurring` (or a `recurring` flag) with `cron.create` + `ticket` guidance; widen guidance to mention `plan.update`, `skill.create`, `memory.assert` where relevant.
* Emit structured intent: `task_class`, `suggested_capabilities`, `plan_requirement`, `goal_expected`, as a blackboard event + volatile suffix line.
* Recompute on steer messages; strip bot/hive prefixes before classification.
* Drive at least: plan existence gate for `Complex` (only if `plan_requirement`), goal suggestion for `Durable`, critic gating, volatile guidance.
* Tests for every failing input above.

### 4.2 Plan and todo (`output.rs:109-241`, `turn.rs:739-795`, `policy.rs:634-653,764-776`)

Current: `plan.update` is a step checklist persisted in the `plans` blackboard space
(`expires_ms = i64::MAX`), rendered each step as `[Active Plan]`, and
`StopGate::IncompletePlan` vetoes completion only if `state.plan_incomplete` or an existing
plan has unchecked items. No plan is required; no plan document exists; plans never expire;
`TurnContext.initial_plan`/`plan_incomplete` are test-only (production passes `None`/`false`).

Target:

1. **Two objects:**
   * **Plan artifact** — summary, scope/non-goals, current state, architecture, steps,
     tests/acceptance criteria, risks. Stored in the kernel (e.g. `plans` tuple kind `plan_doc`
     or a plan file under `.vikram/plans/`). Rendered once; referenced later.
   * **Todo checklist** — live steps `pending/in_progress/done` (existing `plan.update`).
2. **Plan lifecycle:** created per task, bound to the turn/task id, expires when the task
   ends or a new user prompt starts. Old unfinished plans do not veto a new prompt.
3. **Plan-mode bridge:** in user-owned `Plan` posture, model reads, researches, writes the
   plan artifact; user approval flips to execute (the model still cannot switch posture).
   Model may *request* plan mode; user approves.
4. **Enforcement:** when `plan_requirement` is true for the turn, completing without a plan
   (or with unchecked items) is vetoed by StopChain; `plan.update` remains read-class so it
   works in every posture.
5. **Todo lifecycle:** status validation, one in `in_progress`, cadence reminder if stale,
   reconcile before final reply; clear when complete.
6. Remove dead `initial_plan` fields or wire them in tests only.

### 4.3 Goal and verification (`goal.rs`, `turn.rs:845-879`, `policy.rs:778-795`)

Current: durable `GoalState` (status, budget, epoch, verification), `goal.set`/`goal.update`
tools, blackboard persistence, step budget, `StopGate::GoalIncomplete`. Verification is
self-reported by the model in `goal.update`; `GoalCompletionGate` is pure state with no
command/verifier; veto cap (`max_vetoes` default 4, `policy.rs:692-694`) returns `Allow`
before the gate; `GoalError` fail-open; `goal.set` overwrites active goal; goal tools are
`IdempotentDryRun` (read-class) despite mutating state.

Target:

* **Verifier-first goal:** `goal.set {condition, check}` where `check` is either a shell
  command or a declarative verification request. Completion requires the harness running the
  check (via `VerifyRunner`/sandbox) and recording a receipt: command, exit code, output
  hash, timestamp, verifier id/prompt hash if LLM-judged.
* The model cannot mark `Satisfied` with a self-written `passed`; `goal.update` only
  proposes, gate accepts only harness-verified pass. Independent verifier subagent/critic can
  also judge conditions that are not commands.
* **One active goal:** `goal.set` fails unless `replace: true` or no non-terminal goal exists.
* **Veto cap:** an active/unsatisfied goal is not released by exhausting `max_vetoes`; cap
  only bounds nudges, not goal satisfaction.
* **Fail-closed:** `GoalError` results in veto/error, not allow.
* **Failed/Abandoned semantics:** align `GoalCompletionGate` and `StopChain` docs/tests
  (choose one; document that terminal non-satisfied goals end the obligation).
* **Effect class:** goal mutators are `Mutating` with `goal` conflict key so they hit the
  effect ledger and approval posture; idempotency via expected epoch from the caller.
* **Provenance:** extend `TurnResult`/receipts with goal verification provenance so
  TUI/ACP/report can show which check passed.

### 4.4 Completion critic (`policy.rs:604-632`, `turn.rs:641-680`, `hive/src/verifier.rs`)

Current: `CompletionCritic` seam + `LoopCritic` (AdversarialVerifier). Default `None`;
enabled only by `VIKRAM_CRITIC=1`. Gated by `TaskClass::runs_completion_critic()` (only
`Question` skips). `critic_applies` uses `policy.recently_edited_files`, which is populated
only after compaction → on normal turns `edited_paths` is empty and `LoopCritic` auto-approves
without a model call. Diff is whole-workspace `git diff HEAD` (untracked invisible); criteria
is assistant's own final text; `run_git` failure propagates as turn error.

Target:

* Always pass the turn's real edited paths (`TurnState.edited_paths`) to the critic — not
  only the post-compaction `recently_edited_files` copy — and gate on them too.
* Scope diff to this turn's edited paths; include untracked (and gitignored) edited files;
  tolerate git probe failure with a transparent Approve note instead of aborting the turn;
  verifier turn failures map to Reject, cancellation propagates.
* Give critic the user prompt + goal condition + plan + diff; keep it context-isolated
  from the author's trajectory.
* Store verdict + notes in events/receipts; surface `Approve{notes}` rather than discard.
* Decide default policy: off by default via env stays, or enable for `Complex`/changes with
  an explicit cost note; gate tests cover both.
* Fix readonly allowlist mismatch (`VERIFIER_READONLY_TOOLS` vs `with_builtins` registry:
  `goal.*`, `lcm.describe`, `lcm.grep`, `bot.list`, `hive.status`).

### 4.5 Context, resume, memory (`app.rs:857-975`, `turn.rs:184,797-843`, `context.rs:450-496`)

Current: `SessionResumeHook` (step 1 only) injects up to 3 KG facts + up to 3 skill names
(500/512-char cap). Tickets are a separate loop note (step 1 only, oldest 5, workspace-wide,
no owner filter, duplicate `[Session Resume]` header). Active goal/plan are separate
volatile fields. Workers (subagents/bots) get no hook/prefix.

Target:

* **One unified `[Session Resume]` block** assembled on step 1: relevant memory facts,
  matching skills (names), open tickets filtered by owner/assignee (newest first, bounded),
  active goal status, active plan/checklist. One header; bounded well (compute sections
  first, then trim; never cut the skills line).
* Memory search: keep KG top-k but fix OR-query over-recall (use AND/ranked scoring or rank
  by matches); include MemFS relevance where cheap.
* **Skills:** live rediscovery after `skill.create`/file change (watch or re-scan), catalogue
  refresh for existing coordinators; v1 activation policy (`Auto`/`Suggested`/`Manual`),
  selector, activation set, trust/quarantine; glob path activation; re-anchor latest skills
  after compaction; eval-gate `SkillCompiler` wired into creation path.
* **Subagent/bot turns:** share the resume block/short skill catalogue (bounded) or document
  difference; at least give a concise version.

### 4.6 LCM (`tool.rs:445-699`, `context.rs:183-247`)

Current: triad `expand`/`describe`/`grep` registered in `with_builtins`; folding uses
deterministic excerpt summaries + compact JSON CAS artifacts; folded marker tells model to
call `lcm.expand` directly while prompt/tool docs say describe/grep first.

Target:

* Session-scope `lcm.expand` and `lcm.describe(node_id)` (check `node.session_id == ctx.session_id`).
* Fix `lcm.grep` raw matching: artifacts are single-line compact JSON, so `lines()` + first
  240 chars never shows the match. Search within the JSON text and extract match context;
  bound bytes/CPU and check cancel while scanning.
* Add cancel + depth/size bounds to `lcm.expand include_children`; add `max_tokens` (or
  char budget) to match docs.
* Make the folded-node marker say describe/grep first, consistent with prompt/tool docs.
* Consider deferring LCM tools when the session has no folded nodes (prompt budget).

### 4.7 Tool surface and descriptions

Current: `ToolRegistry::with_builtins()` = 6 tools (tools.search, lcm.*, goal.*);
`vikram-tools` core = 74 (73 without code.execute); `vikram-os` provider extras = 15;
~95 total core with provider. Trigger guidance present on 31, missing on 64. No v2 equivalent
of v1's description test. v1 had admission budget (40 tools / 14,800 schema tokens), sticky
discovery, family pruning.

Target:

* Every core tool description says **what it does + when to use + when to skip**;
  add a v2 test asserting the minimum (guidance phrase + length) for the core registry.
* Port v1 admission budget + sticky activation + deferred tool schemas + `tools.search`
  compact/full schema split; keep hot tools always loaded.
* Add `input_examples` where schema is complex.
* Model never creates tools/plugins itself (only skill creation).

### 4.8 MCP (`vikram-os/src/mcp_client.rs`, `main.rs:505-536`, `commands.rs:4194-4382`)

Current: home `mcp.json` plus workspace `.vikram/mcp.json` gated by a trust marker file that
**no CLI produces**; add/remove/call/list CLI; connect at app open; deferred `mcp.<server>.<tool>`
tools; all Mutating; no reconnect/refresh/remove; stdio gated via sandbox wrap; network lease
checked for tool calls (not startup handshake).

Target:

* Port v1 `vikram-mcp` features: reconnect/backoff, `notifications/tools/list_changed` refresh,
  bounded cursor pagination, visibility, fail-closed on corrupt visibility.
* Add CLI trust grant/revoke for workspace `.mcp.json` (producer for the marker);
  display trust state in `mcp list`.
* Per-tool read-only/destructive annotation from server metadata (default Mutating when
  unknown); route through permission policy.
* Registry unregister/reload path so stale `mcp.*` tools can be removed; server health/status
  refresh; disable server in config.
* Pin/record startup handshake network use or route it through explicit setup approval.

### 4.9 Plugins (`vikram-tools/src/plugins.rs`, `vikram-os/src/extensions.rs:105-252`, `commands.rs:4004-4192`)

Current: signed Wasm hook plugins (6 hooks, Allow/Deny/Annotate), home trust co-located key,
workspace requires pinned key at `$VIKRAM_HOME/plugin-keys/`, CLI `plugins list|init|verify`,
loaded once at app open, cannot register tools/commands, no install/update/remove.

Target:

* Add `plugins install <path>`, `update`, `remove`, `enable/disable`, `reload`; record plugin
  sources for update.
* Manifest permission surface (fs/net/exec or declared capabilities) alongside fuel limit;
  version + compatibility check; key rotation/revocation command.
* Surface verification warnings at startup (and `/plugins`), hot reload catalog; keep signed
  workspace policy.
* Optionally allow plugins to register tools/commands through the same lease/approval path.

### 4.10 Cron (`vikram-os/src/cron.rs`, `main.rs:226-230,433-455`, commands)

Current: `cron.*` tools (provider-gated) + CLI; blackboard `cron_jobs`/`cron_runs`; in-process
Tokio scheduler only while a provider-bearing app process lives; fires between turns; no
missed-run catch-up, dedup/claim, retry, result capture; `bot_name` only decorative; soft delete.

Target:

* Durable scheduler path: either a daemon/background service (`vikram-os serve`/dedicated
  `cron` runner) or explicitly document process-bound lifetime + `cron run` guidance.
* Claim/dedup per scheduled instant (unique slot+attempt like v1 daemon) so two app
  instances don't double-fire; catch-up policy per job; expiry/limits.
* Capture run outcome/error; retry/backoff; CLI `cron runs`/history; purge old runs; hard
  delete or archive.
* Wire `bot_name` to actual bot session/soul or drop the field; respect approvals default
  deny in unattended cron.
* Guidance already covers list-first / skip-for-this-turn; add "update existing over duplicate".

### 4.11 Delegation (`vikram-hive/src/{hive,bot,subagent,verifier}.rs`, `vikram-os/src/app.rs:306-321`)

Current: `subagent.spawn` has evidence-based thresholds (4+ files, independent subtasks,
fresh-eyes); `bot.run` lacks them. Registered core only when provider present. Worker turns
build default `TurnPolicyConfig` (`max_vetoes: 0, strict_completion: false`, no verify runner,
no critic) so all stop gates are disabled in subagents/bots; workers get parent registry
(incl. `goal.*`) but no resume hook/skill catalogue.

Target:

* Add same thresholds to `bot.run`; document `bot.list` check.
* Decide and document worker gate policy: either set a small non-zero gate budget/verification
  contract for workers, or explicitly state workers are un-gated and rely on parent gates.
* Pass focused skill catalogue/resume context to workers; return references/artifacts rather
  than payloads; concurrency/depth caps; handoff artifact schema.
* Hive verified-merge stays; keep delegation off by default for sequential dependent work.

### 4.12 Tickets (`vikram-tools/src/tickets.rs`, `vikram-os/src/commands.rs:2748-3288`)

Current: `ticket.create/list/update/comment`; no dedicated model delete/assign tool
(`ticket.update` can set `assignee`); CLI add/assign/update/comment/delete (hard)/export/
search/stats; schema divergence (`tkt-` vs `t-`, assignee `Option<String>` vs `""`, expiry
sentinel mismatch); whole-payload rewrite (last-write-wins); workspace-global; resume note
oldest-first step-1-only.

Target:

* Lifecycle: `closed`/archive state or documented `done` + archive command; prevent hard
  delete without audit; add deps/links; add `ticket.assign` routing parity (v1 outcome-based)
  if appropriate.
* Unify tool/CLI schema and ID; optimistic concurrency/version; comment history.
* Assignee validation against bots/agents; filter resume note by owner/assignee.

### 4.13 Background tasks and shell (`vikram-tools/src/{process,shell}.rs`)

Current: `process.spawn/read/write/list/kill`, `shell.run` background flag/auto-bg after 15s,
128 KiB ring buffers, max 16 managed processes; in-memory only (lost on restart); no
completion injection into transcript; `VikramOsApp::shutdown` doesn't kill all; no CLI
list/kill.

Target:

* Decide durability: persist a lightweight background-task summary/results (not full ring)
  across restart, or explicitly state session-only and clean at shutdown.
* Completion notification into transcript/volatile suffix when process exits (especially
  backgrounded commands); `process.wait`; CLI `vikram-os processes list|kill`.
* Ensure `shutdown` kills/cleans all managed processes; surface exited retention.
* Keep shell timeout/output cap and sandbox gating.

### 4.14 Sessions and custom commands (`vikram-os/src/{commands,custom_commands}.rs`, `tui-v2`)

Current: sessions list/show/report/export/delete/rewind/branch (no import/prune); rewind
doesn't rewind transcript; branch omits reports/plans/artifacts; delete doesn't clean report
tuples/plans/artifacts; chat can't resume; TUI picker no delete/fork. Custom commands:
markdown in two roots, only `description` frontmatter, single-pass expansion in core but
duplicated sequential replace in TUI, no CLI group, no trust gate, loaded at startup.

Target:

* `sessions import`, prune/GC orphan artifacts/reports/plans, rewind transcript too, branch
  copies plans/reports/artifacts, chat `--resume/--continue`, TUI delete/fork.
* Custom commands: one expansion implementation (reuse core), live reload, `vikram-os
  commands list|show|validate`, trust gate for workspace commands, args/frontmatter schema,
  alias `/custom` consistent.

### 4.15 Verification provenance and receipts

Current: SHA-256 tool receipts in kernel; verify gate tracks unverified edits; goal
verification is self-reported; no per-session hash chain or verification receipt provenance.

Target:

* Verification receipt per pass: command, exit code, stdout digest, suite hash, verifier
  id/prompt/rubric hash, timestamp, turn/step id.
* Goal, verify.run, stop gate success all reference receipts; TUI/ACP/report can show proof.
* Detect skipped verification as non-pass (already in v1 audit; keep invariant).
* Optional hash-chained session receipt log (design later).

---

## 5. Explicitly out of scope (this branch)

`vikram-teams` crate, `monty`/`rquickjs` Code Mode, `rmcp`/Streamable HTTP/OAuth MCP, A2A,
WASI Component Model plugins, voice/desktop inside `vikram-os`, outbound gateway platforms,
full append-only transcript wiring in loop/CLI. Also not: letting the model switch plan mode
or clear a goal by itself; making multi-agent delegation the default.

---

## 6. Build order (small commits, green per commit, v2 branch only)

### Wave A — Correctness fixes (existing behavior is wrong today)

1. `intent.rs` classifier bugs + recompute on steer/prefix strip; add recurring guidance; tests.
2. Plan turn scoping/expiry; remove or wire dead `initial_plan`/`plan_incomplete`.
3. Goal: fail-closed on error; veto cap must not release unsatisfied goal; no silent overwrite
   (replace flag); mark goal tools mutating; align Failed/Abandoned semantics.
4. Critic: populate edited paths on all turns; diff scope/untracked; git failure handling;
   readonly allowlist match.
5. `lcm.grep` raw snippet; session scoping on expand/describe; expand cancel/bounds.
6. Tests covering each fix.

### Wave B — Auto-trigger guardrails

1. Plan artifact + todo split; plan-mode bridge/approval; plan requirement gate.
2. Goal external verification + provenance + independent verifier/critic path.
3. Unified Session Resume block (memory/skills/tickets/goal/plan) with bounded assembly.
4. Structured intent output (`suggested_capabilities`, `plan_requirement`) driving gates.

### Wave C — Lifecycle completion

1. Skill activation policy/selector/trust + live rediscovery + eval-gate + curtains.
2. Tool descriptions complete + admission budget/sticky/deferred + v2 description test.
3. MCP client port + trust CLI + reload/unregister + tool read-only class.
4. Plugin install/update/remove/toggle/reload + permissions/compat/warnings.
5. Cron durable runner/claim-dedup/catch-up/results/history.
6. Delegation: bot thresholds, worker gates decision, resume context, handoff.
7. Tickets lifecycle/schema parity/assignment.
8. Memory scopes, KG tombstone/delete, TTL/decay, MemFS delete commit, Dreamer wiring.
9. Background persistence/notify/kill-all/CLI.
10. Sessions import/prune/rewind/branch parity + custom commands lifecycle.

### Wave D — Polish and docs

* TUI: goal/plan labels, inspector updates; docs updates (`00_ARCHITECTURE_A_TO_Z`,
  `02_EXECUTION_ROADMAP`, `19`, `33`, `34`, this doc); AGENTS.md verified-state note.

### Wave E — Existing Phase 4

Delete legacy crates in waves and run the merge gate (per `AGENTS.md`/roadmap). User-owned
decisions still open: binary rename `vikram` → `vikram-os`, fresh kernel.db, explicit go-ahead
to merge to `master`.

---

## 7. Open questions for the user

1. Plan mode entry: should the model always need user approval to enter plan mode, or may it
   self-enter in `ask`/`accept edit` postures when it only requests recording a plan (not
   locking)?
2. Goal verification: command-based only first, or also independent LLM verifier for
   non-command conditions?
3. Default critic: keep `VIKRAM_CRITIC=1` opt-in or make it default for `Complex` turns?
4. Background processes: persist across restart or explicitly session-only?
5. Skill activation: revive v1 `Auto/Suggested/Manual` + selector, or simply keep
   description-matching hints?

---

## 8. Implementation progress (2026-12-18)

* **Wave A complete** (`89b58d5`): intent classifier fixes, plan turn scoping/TTL, goal gate
  hardening, critic edited paths/diff scope, LCM session/bounds/snippet, verifier allowlist.
* **Wave B complete**:
  * `bdf9c62` — structured intent (`IntentAssessment`, `[Intent]`, `PlanRequired` gate).
  * `3b89ef7` — unified step-1 `[Session Resume]` block (hook memory/skills + tickets/goal/plan).
  * `f3e796f` — harness-attested goal checks (`goal.set check`, provenance, OS runner).
  * `740b30a` — permission postures judge access only (Read/Write/Shell); Meta + Delegate
    allowed everywhere; delegate child lease narrowed to parent posture's access.
  * Plan document + approve bridge (2026-12-18): `plan.update` optional `document`
    (`plan_doc` tuple), turn-scoped loading + `[Plan Document]` rendering, `PlanRequired`
    satisfied by checklist or document; TUI `/approve-plan` queues AcceptEdits in Plan
    posture; `coordinator_with` applies the app's current permission posture.
* **Wave C partial** (2026-12-18): lifecycle CRUD pieces landed — `ticket.delete`,
  `skill.delete` (+ live skill rediscovery for `skills.list`/`skills.read`/resume),
  `memory.forget` (bi-temporal KG tombstone), `cron.update` (edit schedule/prompt/enabled/
  bot_name in place, preserving run history), plus KG recall ranking with confidence decay
  (age buckets) and skill activation policy (`auto`/`suggested`/`manual`), live skill
  rediscovery, manual-skill auto-match exclusion, and auto-loading of matched `auto` skill
  bodies in the resume block; all 61 remaining `vikram-tools` core descriptions + 3 provider
  extras (`bot.list`, `hive.message`, `hive.status`) now carry "when to use / skip" trigger
  guidance; skill eval gate wired via provider-gated `skill.compile` (`skill_compiler` +
  deterministic replay evaluator + holdout cases, delegates persistence to `skill.create`);
  memory KG layer gained scope + expires_at columns/migration, scoped assert/query/forget,
  expiry filters, soft/hard `purge_expired` with FTS cleanup, Dreamer sweep, and MemFS
  `delete_and_commit`.
* Remaining: memory tools/resume scoped TTL wiring; full Wave C (MCP/plugin/cron daemon
  catch-up, background/session/custom-command polish); Waves D–E.
