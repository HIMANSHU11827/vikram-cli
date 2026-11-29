# 07 — Multi-agent: workers, hive, subagents, kanban, evolution

Read-only audit of Vikram's multi-agent surface against the Claude Code subagent baseline
(spawn → typed brief → isolated child → **summary only** → single handback → depth 5) and the
Hermes agent-team baseline (21 profiles, 15-tool SQLite kanban, single-writer dispatcher tick,
concurrency caps, heartbeat + PID liveness, reclaim-not-duplicate, "do not complete a task you
didn't finish; block it").

**Method.** Static read only. No `cargo`, no edits. Files read in full or in the cited ranges:
`crates/vikram-runtime/src/orchestrator.rs` (2666), `tools/kanban.rs` (634), `worker_store.rs`,
`tools/worker_note.rs`, `hive_chat.rs`, `hive_roster.rs`, `tools/hive_roster.rs`,
`crates/vikram-policy/src/lib.rs` (scope + floor), `crates/vikram-daemon/src/daemon.rs` (dispatcher),
`crates/vikram-daemon/src/worker.rs` (pool), `crates/vikram-cli/src/{kanban,workers,evolution}.rs`,
`crates/vikram-store/src/lib.rs` (schema), and the `vikram-evolution` surface. Line counts of the
rest of the crate were measured, call sites counted by grep.

---

## 1. There are three separate multi-agent systems, not one

This is the single most important structural finding. Each has its own spawn path, its own
isolation story and its own settlement rules. They do not share a registry, a status model or a
CLI view.

| Path | Spawned by | Child gets | Result returns as | Visible in |
|---|---|---|---|---|
| **Orchestrator worker** (`spawn_worker`) | a model turn in a session | fresh session + typed brief, narrowed `CapabilityScope` | artifact file + `worker.collect` | `vikram workers`, sessions list |
| **Kanban dispatcher** | `vikram-daemon` tick | fresh `run_agent` turn with the card text | card status via `kanban.update` | `vikram kanban`, daemon audit |
| **Hive delegate** | `hive.delegate` tool | one bot session per member + shared hive transcript | hive messages | `vikram hive` |

The orchestrator's own header states the doctrine it intends to hold
(`orchestrator.rs:1-12`): scope is the intersection of parent and brief, results cross as
artifacts never transcripts, and a failed worker never kills the team. The code mostly honours
that doctrine — see §2.

### 1.1 Orchestrator worker, end to end

1. `SpawnWorker::run` reads `ctx.session` as the parent and calls
   `RuntimeHandle::spawn_worker` (`orchestrator.rs:1004-1022`).
2. Depth is `parent_session.depth() + 1` and is refused above
   `policy.max_delegation_depth()` (`orchestrator.rs:854-860`). Default is **3**
   (`vikram-policy/src/lib.rs:870`), floor veto at `depth >= 3` (`lib.rs:891`).
3. Scope is `CapabilityScope::narrowed(parent, brief.tools, brief.files)`
   (`orchestrator.rs:863-867`, `policy/lib.rs:128-146`). An empty intersection refuses the spawn
   (`orchestrator.rs:868-872`) — a real check, not a warning.
4. A **new session** is created with a derived title, `parent`, `depth`, the scope, the worker
   turn budget and the model (`orchestrator.rs:875-894`). Nothing of the parent's transcript
   crosses: the only inbound content is `Message::text(Role::System, brief.render(), Trust::Host)`
   (`orchestrator.rs:897`).
5. `spawn_turn` → `tokio::spawn` (`turn.rs:919-921`). The child runs **detached and concurrently**
   with the parent, in the same process and the same workspace.
6. On finish, `finish_worker` (`orchestrator.rs:604`) takes the **last non-empty assistant
   message**, writes it to `$VIKRAM_HOME/artifacts/<worker-id>.md`, registers it as an artifact,
   marks the record done and posts one system line to the parent:
   `[worker X finished — result stored as artifact A; read it with worker.collect]`
   (`orchestrator.rs:746-794`).
7. The parent reads the artifact by id through `worker.collect` (`orchestrator.rs:433-505`).

**Does the parent ever see the child's tool calls?** No. The journal is per-session
(`store` `journal(session, seq)`), and the only cross-session transfer is `notify_parent`'s
single system message (`orchestrator.rs:805-820`). A human can open the child session
(`RuntimeEvent::SessionCreated`, `orchestrator.rs:935`); the parent model cannot.

**Is the result merged or just text?** Just text, and only the child's final prose. The child's
file edits are *not* merged, staged, or reported: nothing in `finish_worker` inspects a diff,
so a worker that edited ten files hands back one paragraph and the parent has to go look.

### 1.2 What happens when a child fails, hangs, or runs out of turns

| Case | Behaviour | Evidence |
|---|---|---|
| Turn fails, first time | Marked retry, a system message is injected and the same session re-runs the brief | `orchestrator.rs:643-672` |
| Turn fails, second time | Brief **reassigned** to a fresh worker, original `degraded`; if reassignment is refused the result is forgone | `orchestrator.rs:673-710` |
| Hit `max_turns` | Status `Partial`, session + transcript kept, parent told it is resumable | `orchestrator.rs:718-745`, `:135` |
| Resume | `worker.resume` (`tools/worker_note.rs:177`) re-stamps scope + budget and re-launches the turn | `orchestrator.rs:520-537` |
| Boot after crash | Every `Partial` record is auto-relaunched once, unattended, and a failure there returns it to `Partial` instead of walking the retry ladder | `orchestrator.rs:544-590`, `:621-640` |
| Model goes silent mid-stream | Aborted by the stream-silence watchdog (`stream_silence_secs`) | `turn.rs:1468-1500` |
| Tool hangs (long shell) | **No worker-level timeout.** The turn slot is held until the tool returns | no cap found in `turn.rs`/`orchestrator.rs` |
| Child is slow/looping | **No cancel.** There is no `worker.cancel`; only `RuntimeHandle::cancel(session)` by session id (`runtime.rs:4429`), which no worker tool exposes | `tools/worker_note.rs` has note/notes/resume only |

A failed turn does not touch siblings, does not interrupt the orchestrator, and does not end the
run — contract 3 in the module doc is genuinely implemented.

---

## 2. Capability matrix

Status: ✅ present and enforced · ⚠️ partial or convention-only · ❌ absent.

| Capability | Status | Evidence (file:line) | Effort to fix |
|---|---|---|---|
| Typed brief, not prose, crossing the boundary | ✅ | `orchestrator.rs:57-70`, `:897` | — |
| Child cannot see parent transcript | ✅ | `orchestrator.rs:896-903` | — |
| Scope = intersection(parent, brief), monotone narrowing | ✅ | `policy/lib.rs:128-146`; `orchestrator.rs:863` | — |
| Scope re-checked at **call time**, not just at spawn | ✅ | `turn.rs:3572-3576` → `policy/lib.rs:1120-1139` | — |
| Tool list **hidden** from the child by scope | ❌ | `turn.rs:4317` builds `tools: specs_for_mode(inner.mode())`; mode-filtered only. A worker is offered `shell.run` it will be denied | M |
| `file_scope` enforced on file reads/writes | ✅ | `policy/lib.rs:1131-1137` (Read/Write only) | — |
| `file_scope` enforced on `shell`/`process`/`terminal` | ❌ | `evaluate_scoped` skips the path check for `ActionKind::Execute`; `shell.run`'s resource is the whole command string, from which no path is derived (`tools/shell.rs:141-161`) | M |
| Depth cap | ✅ | `policy/lib.rs:870,891`; `orchestrator.rs:854` (max nesting = 3) | — |
| Max concurrent children | ❌ | `WorkerRegistry::insert` has no cap (`orchestrator.rs:241-254`); no counter anywhere in the runtime | S |
| Token budget for a child | ⚠️ | only `max_turns` (`orchestrator.rs:986`); no token ceiling, no cost accounting per worker | M |
| Result as artifact + reference | ✅ | `orchestrator.rs:756-794` | — |
| Single handback call ("exactly once") | ❌ | completion is inferred from the final assistant message; a child that never writes one yields `"(the worker finished without a final statement)"` (`orchestrator.rs:755`) | M |
| Retry once, then reassign-or-degrade | ✅ | `orchestrator.rs:643-710` | — |
| Partial / resumable at budget wall | ✅ | `orchestrator.rs:294-307`, `:718-745` | — |
| Boot-time resume of partial workers | ✅ | `orchestrator.rs:544-590` | — |
| Durable worker rows | ✅ | `store/lib.rs:5448-5460`; `worker_store.rs:16-31` | — |
| Heartbeat / liveness with PID | ❌ | `workers` table has no `pid`, no `last_seen` (`store/lib.rs:5448-5460`). A crashed child stays `running` until the next process boot | M |
| Reclaim of a stuck live worker | ❌ | kanban has it (`daemon.rs:582-607`); the runtime registry does not | M |
| Cancel a running child | ❌ | no `worker.cancel`; `cancel` exists only per session (`runtime.rs:4429`) | S |
| Child can outlive the turn | ✅ | `tokio::spawn` (`turn.rs:919`) | — |
| Poll a child's progress from the parent | ⚠️ | `worker.collect` is result-only; no status/progress tool. `vikram workers show` is human-only | S |
| Two children write the same file safely | ❌ | no worktree, no branch, no file lock anywhere in the runtime; `verification.rs:955-990` makes a worktree only for verification attempts | L |
| Child cannot self-approve | ✅ | model output can never mint a grant; `Deny` is final in every mode (`vikram-contracts/src/policy.rs:203-273`). `Delegate` is never auto-allowed except in `Yolo` | — |
| Worker posture inherited from operator, not its own | ⚠️ | `inner.mode()` is runtime-global (`turn.rs:3576`), so a `Yolo` operator silently gives every worker `Yolo` edits | S |
| Note passing between workers | ⚠️ | 2000-char cap, drained on read (`orchestrator.rs:166`, `:366-428`), but `from` is caller-supplied → **identity is forgeable** (`tools/worker_note.rs:21`, `:54`) | S |
| Secrets kept from a child's tool output | ⚠️ | `redact_secrets` on tool output (`turn.rs:3848`) and on journaled args (`:3710`); no redaction inside `fs.read` itself (`tools/fs.rs` has no `redact`) | M |

---

## 3. Kanban: a real dispatcher lives in the daemon, not in the tool

`tools/kanban.rs:4-7` says, in the module doc, **"There is no autonomous dispatcher in v1: a card
moves ready → running only when a session or bot calls `kanban.claim`."** That statement is
wrong today. `vikram-daemon` implements the dispatcher:

| Element | Implementation | Evidence |
|---|---|---|
| Claim | CAS `UPDATE … WHERE id=? AND status='ready' AND (assignee IS NULL OR assignee=?)` | `store/lib.rs:4482-4503` |
| Tick order | due jobs → `kanban_sweep` → `collect` → `reconcile_lost` → `sweep_state` → `beat` | `daemon.rs:440-486` |
| Reclaim stale `running` | age > `KANBAN_STALE_MS`, capped at `KANBAN_MAX_ATTEMPTS` | `daemon.rs:580-586` |
| Reclaim orphaned claim | claiming session no longer exists → reclaimed immediately, no waiting | `daemon.rs:587-607` |
| Bounded requeue | `failed` under the cap → `ready`; at the cap stays `failed` | `daemon.rs:608-614` |
| Concurrency cap | `pool.has_room(TaskClass::Agent)` before claiming; semaphore per class | `daemon.rs:626`, `worker.rs:222-227` |
| Dispatch | `pool.dispatch(id, TaskClass::Agent, kanban_work(card, timeout))`; a refused dispatch returns the claim to `ready` | `daemon.rs:645-679` |
| Prompt the worker gets | card id, title, description, plus "report with `kanban.update`: done / review / failed" | `daemon.rs:1338-1354` |
| Settlement | ok turn that never reported → `review`, not `done`; cancelled → returned to `ready` | `daemon.rs:685-731` |
| Assignment respect | only unassigned cards or cards addressed to `KANBAN_DISPATCHER` are taken | `daemon.rs:615-622` |
| Dependency ordering | `depends_on` column exists; dependent cards start `todo` | `store/lib.rs:5478`; `tools/kanban.rs:168-173` |

**Verdict on the board: it is a real single-writer dispatcher and it is the closest thing in the
codebase to the Hermes model.** It has the CAS claim, the reclaim-not-duplicate rule, the attempt
cap, the class-scoped concurrency cap and the honest settlement rule. It is *not* dead weight.

What it lacks relative to Hermes: no heartbeat column (staleness is timestamp-age only, not
liveness), no PID fingerprint (a card claimed by a live-but-frozen process is not distinguished
from one claimed by a dead one until the stale window expires), 15 tools → **5**
(`kanban.create|list|claim|update|show`), and no promote step for `todo`→`ready` on dependency
completion (the column is written but nothing transitions on it — `daemon.rs:574` admits "todo
cards have no dependency model to promote on").

The real defect is **documentation and surface drift**, not the mechanism: the tool docstring
denies the dispatcher exists, `vikram workers list` shows only orchestrator workers, and
`vikram kanban` shows cards but not the daemon run behind a card.

---

## 4. Hive is a chat room, not an orchestrator

- `HiveManager` persists `hive_sessions` / `hive_participants` / `hive_messages`
  (`hive_chat.rs:1-45`, `store/lib.rs:5245-5278`). The entity is a **group conversation**, stated
  explicitly at `hive_chat.rs:3-4`.
- A per-hive run guard (`HiveRunGuard`, `hive_chat.rs:15-38`) prevents two `hive_run`s from
  interleaving transcript appends. That is the only concurrency control.
- `hive.delegate` records the task on the roster and then spawns **one real session per member**
  through the same path `agent.delegate` uses (`tools/hive_roster.rs:196-231`).
- No shared workspace, no shared artifact shelf beyond memory scope tags
  (`runtime.rs:6138-6148` gates what is shared), no merge of member output.

So hive is a fan-out of independent bot sessions plus a shared transcript. It adds no isolation
guarantee that the orchestrator path does not already have, and it inherits the same
shared-workspace problem.

---

## 5. Evolution (21,173 lines): reachable, partly live, partly ornamental

Not scaffolding. The crate is a dependency of `vikram-runtime`, `vikram-cli`, `vikram-daemon` and
`vikram-bench`, and two of its subsystems sit in hot paths:

- **Model routing is live.** Every qualification turn reads recorded experiences and routes to the
  model the outcomes argue for, minimum 5 samples per category (`turn.rs:4343-4364`,
  `ROUTED_MODEL_MIN_SAMPLES` at `:4337`). This is a genuine behaviour change driven by the crate.
- **Learning on turn end is live.** `learning::on_turn_end` runs from `turn::finish`
  (`turn.rs:3205`) and delegates experiences, reflection and proposals to the evolution store
  (`learning.rs:823-928`).
- **Config changes are gated and honest.** `apply_change` refuses without a live surface and the
  surface vetoes any key that would widen permissions (`self_config.rs:465-500`). A test asserts
  the refusal is truthful rather than a fake mutation (`self_config.rs:574`).
- **MAPEK is reachable but off by default.** `run_cycle` is behind `vikram evolution cycle --yes`
  (`cli/evolution.rs:71-76`) and an `auto_cycle` config that defaults off
  (`runtime.rs:9532`). `monitor`/`analyze` are read-only and reachable.
- **Tests exist and assert:** 200 `#[test]`/`#[tokio::test]` fns, including
  `tests/store_backed_metrics.rs` (772) and `tests/autonomous_evolution.rs` (677).

**Unreachable mass.** Counting external references to each subsystem's engine:

| Module | Lines | External refs | Read |
|---|---|---|---|
| `self_adaptation.rs` | 683 | **0** | dead from user paths |
| `self_awareness.rs` | 1273 | **0** | dead from user paths |
| `optimization.rs` | 183 | **0** | dead from user paths |
| `self_development.rs` | 1442 | tests + one string in `self_awareness` | effectively test-only |
| `conversational.rs` | 1563 | 6 (`vikram evolution ask`) | thin CLI wrapper |
| `mapek.rs` | 4131 | 20+ (cycle/status) | live, mostly stores and planning data |

≈ **3,581 lines have no caller outside the crate** (`self_adaptation`, `self_awareness`,
`optimization`) and a further 1,442 (`self_development`) are exercised only by tests. That is
24% of the crate that cannot change a user outcome.

**Verdict: KEEP, but cut to the load-bearing half.** The crate is not the problem; its sprawl is.
Routing + experiences + proposals + curator + `self_config`'s vetoed surface + `mapek` monitor are
a coherent, tested, reachable feature. `self_development`, `self_adaptation`, `self_awareness` and
`optimization` are 3.5k lines of self-description with no actuator and no caller. Cutting them
before v1 removes no capability a user can reach and removes the strongest argument that this
codebase ships ambitious-looking dead code.

---

## 6. Isolation holes, ranked by what they actually let through

1. **`shell.run` bypasses `file_scope` entirely.** A worker briefed with `file_scope: ["/ws/lib"]`
   and `tools: ["fs", "shell"]` can `shell.run("rm -rf /ws/other")` or write anywhere the process
   can. `evaluate_scoped` only checks `contains_path` for Read/Write
   (`policy/lib.rs:1131-1137`), and `shell.run` reports the command string as its resource
   (`tools/shell.rs:143-159`), from which no path is extracted. The scope documentation
   (`policy/lib.rs:100-105`) claims the opposite. In `Yolo` the operator's posture auto-allows it.
2. **Two children, one directory.** Every worker session is created against the same
   `workspace_root` (`runtime.rs:2257`) and runs concurrently. No worktree, no branch, no lock. Two
   workers told to "fix the tests" will interleave edits with no detection. `verification.rs`
   already knows how to make a worktree (`:955-990`) — the worker path never calls it.
3. **Unbounded fan-out.** `spawn_worker` has no concurrency cap (`orchestrator.rs:241-254`). A model
   that emits twenty `spawn_worker` calls in one turn gets twenty detached `tokio` tasks, all in
   the operator's workspace, all spending the operator's tokens. Depth 3 bounds nesting, not
   width.
4. **`worker.note` identity is caller-supplied.** `from` is read from the arguments
   (`tools/worker_note.rs:21`, `:54`), so any worker can post a note that appears to come from a
   sibling or from the orchestrator. Notes are instructions the recipient is told to trust.
5. **No liveness, so no honest status.** A child that panics after its turn starts leaves a
   `running` row with no heartbeat and no PID (`store/lib.rs:5448-5460`). The kanban path reclaims;
   the worker path does not, and `finish_worker` only runs if the turn actually returns.
6. **A child cannot be stopped.** No `worker.cancel`. The only lever is cancelling the child
   *session* by id, which no worker-facing tool exposes. An orchestrator that spawned a runaway
   loop has no way to end it.
7. **Posture is global, not per-child.** `inner.mode()` decides auto-approval for parent and child
   alike (`turn.rs:3576`, `vikram-contracts/src/policy.rs:203-273`). There is no "workers never
   auto-approve" rung; an operator in `Yolo` has no way to run children in `Ask`.
8. **Child secrecy is only as good as the scope.** Reads are scope-checked, and output is redacted
   (`turn.rs:3848`), so a brief with a narrow `file_scope` does hold. But if the parent is
   unrestricted and the brief names the home directory, the child inherits it — narrowing is
   relative to the parent, and the parent is the operator.
9. **The parent cannot audit the child in-session.** Tool calls live in the child's journal only.
   The parent gets one paragraph and an artifact path. There is no "what did it touch" summary, so
   a parent that delegates a refactor cannot verify the blast radius without reading the diff
   itself.

---

## 7. The ten biggest gaps versus the baseline

| # | Gap | Baseline | Vikram | Impact | Effort |
|---|---|---|---|---|---|
| 1 | No workspace isolation between concurrent children | CC: optional worktree; Hermes: isolated home per profile | all children share `workspace_root`, no lock | corrupting interleaved edits; unreviewable diffs | L |
| 2 | `file_scope` bypassed by Execute verbs | scope is a real sandbox boundary | `shell.run`/`process`/`terminal` ignore it | a "narrow" worker can write anything | M |
| 3 | No concurrency cap on `spawn_worker` | CC caps; Hermes caps per class | unbounded detached tasks | runaway token spend, workspace thrash | S |
| 4 | No heartbeat / liveness / reclaim for workers | Hermes: heartbeat + PID fingerprint, reclaim-not-duplicate | status written on transitions only; crash leaves `running` | silent stuck workers, no honest board | M |
| 5 | No way to cancel a child | both baselines cancel | no `worker.cancel`; only whole-session cancel | runaway loops cannot be stopped | S |
| 6 | No explicit single handback | CC: dedicated handback called exactly once | final assistant message is inferred; missing → "(no final statement)" | silent empty results, no completion contract | M |
| 7 | Tool visibility not narrowed by scope | both hide tools (`check_fn` / profile) | full mode list offered, denial at call time | wasted turns, model plans around unusable tools | M |
| 8 | Two disjoint worker systems with different semantics | one dispatcher, one registry | runtime workers vs daemon kanban; `workers list` blind to kanban | operator cannot answer "what is running" | M |
| 9 | `worker.note` forgeable author | agent identity is structural | `from` is an argument | note-based instruction injection between workers | S |
| 10 | Kanban docs contradict the code | — | `tools/kanban.rs:4` says no dispatcher; `daemon.rs:576` is one | operators and models both act on false capability claims | S |

Not on this list because Vikram is at parity or ahead: monotone scope narrowing, call-time
re-check with depth, artifact-not-transcript handback, one retry then reassign-or-degrade,
partial-and-resumable at the budget wall, boot resume, CAS claim, bounded requeue, and
"finished but nobody said it was right → `review`" settlement.

---

## 8. Smallest set of changes that closes most of the gap

1. Gate `ActionKind::Execute` on `file_scope` by refusing Execute for any session whose scope
   carries a `file_scope` (or by running the child in a sandbox with that root). One condition in
   `evaluate_scoped` (`policy/lib.rs:1120`).
2. Cap live children per parent (`orchestrator.rs:241`), and count `WorkerStatus::Running` records
   per `parent` before insert.
3. Add `worker.cancel` next to `worker.resume` (`tools/worker_note.rs:177`) — it already has the
   session handle and `cancel_handle`.
4. Narrow the tool list in `turn.rs:4317` with the session's scope (`allows_verb`), which already
   exists at `policy/lib.rs:151`.
5. Write `last_seen_ms` on every worker status write and reclaim `running` rows older than a
   threshold on the next turn, mirroring `daemon.rs:582`.
6. Fix `tools/kanban.rs:4-7` to describe the daemon dispatcher, and add a `source` column so
   `vikram workers list` can show kanban-dispatched work.

---

## 9. Verdict

- **Orchestrator workers: keep, harden.** The security model (narrowed scope, call-time
  re-check, depth veto, artifact handback, retry-and-degrade) is better than most of what ships
  in this category, and it is tested (20 tests in `orchestrator.rs`). What is missing is the
  operational half: isolation, caps, liveness, cancel.
- **Kanban: keep, document.** It is a real single-writer dispatcher with CAS claims and honest
  settlement. Its only sin is that its own docstring denies it exists.
- **Hive: keep as a chat surface**, do not market it as orchestration. It adds no isolation.
- **`vikram-evolution`: KEEP the live half, CUT the ornamental half.** Keep routing, experiences,
  reflection/proposals, curator, `self_config`'s vetoed surface and `mapek` monitor/cycle. Cut
  `self_development.rs` (1442), `self_adaptation.rs` (683), `self_awareness.rs` (1273) and
  `optimization.rs` (183) — 3,581 lines with no caller outside the crate plus 1,442 that only
  tests touch. That is 24% of 21k lines bought back without losing a reachable capability.
