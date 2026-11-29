# Audit 01 — Turn loop & session lifecycle

Scope: `crates/vikram-runtime/src/{turn.rs,pipeline.rs,session.rs,compaction.rs,workspace.rs,hooks.rs,runtime.rs}`,
`crates/vikram-store/src/lib.rs`, `crates/vikram-cli/src/{chat.rs,main.rs}`, `crates/vikram-daemon/src/`.
Baseline: Claude Code (10 terminal turn states, append-only JSONL, message-boundary revert, cooperative cancel, stop hooks that veto "done", background tasks that survive the process).

Read-only. Every claim below was read from the file named; "inferred" marks the few I did not execute.

---

## 1. Terminal states of a turn

Vikram's outcome vocabulary is `TurnState` — **six** variants, of which four are reachable as a terminal:

`crates/vikram-runtime/src/types.rs:214`

```
Idle, Streaming, Tooling, WaitingApproval, Cancelled, Failed
```

| # | How the turn ends | `TurnState` | Durable evidence written | Model sees it next turn? |
|---|---|---|---|---|
| 1 | Text-only answer | `Idle` | assistant `RecordKind::Message` (`turn.rs:2740` → `:2774`) | yes |
| 2 | Answer truncated at `max_tokens` | **`Idle`** | message with `TRUNCATION_NOTE` + `Status{stop_reason:"max_tokens"}` (`turn.rs:1642-1685`) | yes (note is in the text) |
| 3 | Model refusal / content filter | **`Idle`** | `Status{stop_reason:"refusal"}` (`turn.rs:1667-1684`) | no — status record is not replayed |
| 4 | Stream died mid-answer | `Failed` | partial text committed (`turn.rs:1725-1756`) | partial text only; **no error record** |
| 5 | Cancelled between steps | `Cancelled` | held answer committed first (`turn.rs:1167-1186`) | yes |
| 6 | Cancelled mid-tool-batch | `Cancelled` | per-call `"cancelled while running"` ToolResult (`turn.rs:3748-3760`) | yes |
| 7 | Stage refusal / stage error | `Failed` | `RuntimeEvent::Error` only (`turn.rs:3937`) | **no** |
| 8 | Panic inside `run_turn` | `Failed` via `TurnGuard::drop` (`turn.rs:3106-3129`) | nothing | **no** |
| 9 | Worker hits its turn budget | **`Idle`** + `workers.mark_partial` (`turn.rs:2191-2195`) | worker record only (`orchestrator.rs:294`) | no |
| 10 | Step budget (`max_steps`) reached | **not terminal** — notice only, loop continues (`turn.rs:1963-1977`) | — | — |
| 11 | `prompt_too_long` | not a state; 2 retries then `Failed` (`turn.rs:1618-1635`) | notice | no |

**Judgement: partial.** Claude Code's ten terminal states are distinguishable *by name*; Vikram collapses 2, 3, 9 into `Idle`, so a caller cannot tell a finished answer from a truncated one without parsing the text for `[response truncated:` (`turn.rs:76`). Worse, the reason is carried only by a transient `RuntimeEvent` — nothing writes a per-turn outcome row. After a restart, no query answers "how did turn 7 end".

**Confirmed gap:** `RecordKind::Cancellation` is declared (`crates/vikram-contracts/src/journal.rs:28`) and **never written anywhere in the workspace** (verified by `grep -rn 'RecordKind::Cancellation'` over `crates/`). A cancelled turn leaves no durable marker.

---

## 2. Capability table

| Capability | Vikram status | Evidence (file:line) | What Claude Code does better | Effort |
|---|---|---|---|---|
| Distinct terminal states | **partial** | `types.rs:214` (6 states, 4 terminal) | 10 named states; `prompt_too_long`, `hook_stopped`, `image_error` are first-class | M |
| Durable per-turn outcome | **missing** | `runtime.rs:1210` journals only Message/ToolCall/ToolResult/Policy/Approval/Status/Compaction/Hook/Verify; `finish()` (`turn.rs:3196`) writes nothing | append-only JSONL record per turn | S |
| Partial answer survives failure | **present** | `turn.rs:1725-1756`, `:1167-1186` | — (parity) | — |
| Error visible to the next turn | **missing** | `turn.rs:1640` `emit(Error)` only; no journal | error record in transcript/JSONL | S |
| User message durable before model work | **present** | `turn.rs:4755-4760` journal `Message` inside `user_input` stage | — (parity) | — |
| Tool call durable before execution | **present** | `turn.rs:3713` journal `ToolCall`; `spawn_blocking` at `:3744` | — (parity); secrets redacted (`redact_json` `:3709`) | — |
| Tool result durable after execution | **present** | `turn.rs:4524` push + `:4550` journal | — | — |
| Crash detection (unanswered calls) | **present** | `lib.rs:1352-1460` SQL over `journal.kind`, deduped replay | — (parity, arguably better: pure SQL candidate scan) | — |
| Crash **repair** | **present** | `recover_interrupted_session` `lib.rs:1474`; CLI `sessions recover` / `sessions interrupted --recover` `main.rs:866-874`, `:1400-1431` | — | — |
| Crash **resume** (continue the turn) | **missing** | repair only synthesizes `"the run ended before this call finished"` results (`compaction.rs:1126-1131`); the loop is not restarted. Verified: no `spawn_turn` call anywhere in the recover path (`main.rs:1400-1431`) | turn resumes from the transcript after a failure, no operator action | M |
| Replay reconstructs coherent transcript | **present, strong** | `compaction.rs:1016-1135`: pruned-prefix detection, compaction marker folding, unanswered-call synthesis, turn durations | — (parity+) | — |
| Transcript is a file (greppable, diffable, streamable) | **missing** | SQLite `journal(session, seq, ...)` `lib.rs:5157`; no per-session file on disk | append-only JSONL per session, subagent sidechains as separate files | M |
| Fork / branch | **present** | `fork_session` `lib.rs:1228-1294`: full journal copy, FTS copy, usage copy, `forked_from` lineage; CLI `sessions fork` `main.rs:853` | — (parity) | — |
| Fork *at a message* | **missing** | fork copies `SELECT ... WHERE session=?1` with no `seq <= ?` bound (`lib.rs:1256-1259`) | branch from any earlier message | S |
| Export | **present** | `export_session_text` JSON/Markdown `lib.rs:1322-1350`; CLI `sessions export --format` `main.rs:856` | — | — |
| Search | **present** | FTS5 `session_fts` `lib.rs:5558`; `search_sessions` `:929`; snippets `:999`; indexed on every Message journal `runtime.rs:1200-1216` | — | — |
| Mid-turn steering | **present** | `SessionRuntime::steer` `session.rs:738`; consumed at safe points `turn.rs:2170` (after tool batch) and `:2253`; journaled as `Message` | — (parity) | — |
| Queueing | **present** | `session.rs:611-703` (cap 32, reorder/update/remove); drained in `finish` `turn.rs:3255-3266` — on **every** outcome incl. Cancelled/Failed | — (parity) | — |
| Cooperative cancellation | **present** | token checked every 250 ms pass (`turn.rs:1516`); between steps `:1167`; tools poll it (`verification.rs:625`); blocking tool aborted `turn.rs:3748` | 5 s cooperative then hard kill — Vikram is cooperative-only, no hard deadline | S |
| Stop hook that vetoes "done" | **missing as a hook** | `TurnEnd` hook result discarded: `let _ = run_hook(...)` `turn.rs:2670-2686` — a plugin cannot refuse completion | `stop_hook_prevented` / `hook_stopped` are terminal states | S |
| …but a built-in equivalent exists | **present (unpluggable)** | verification gate holds the answer and nudges: `turn.rs:1770-1850` (`UNVERIFIED_TURN_NUDGE`, bounded by `verification_nudge_limit`), delivered when the budget runs out (`:1836-1850`) | — (Vikram's version is domain-specific but effective) | — |
| Message-boundary workspace revert | **missing** | see §4 | every message can roll the workspace back | L |
| Per-file one-step undo | **partial** | `restore_file` `workspace.rs:320-338` — most recent checkpoint for one path only | — | — |
| Background tasks survive the process | **present** | `daemon_runs` + `adopt_orphans` `daemon/store.rs:811`, run at boot `daemon.rs:412`; claim CAS `store.rs:528-545`; retries+backoff `jobs.rs:352-390`; `timeout_ms` per job `store.rs:290`; overdue coalescing `jobs.rs:415-440` | — (parity; orphan adoption is arguably stronger) | — |
| Session load is bounded | **missing** | boot replays the **whole journal of every active session**: `list_sessions()` (unbounded, `lib.rs:831`) → `replay_messages()` (no LIMIT, `lib.rs:4236`) in a loop `runtime.rs:3458-3478`. Bounded variants exist (`replay_messages_page` `:4245`) but the boot path does not use them | lazy resume + tail read | M |
| Session GC | **none** | `prune_retention` touches only `hive_messages, ticket_events, usage, file_changes` (`lib.rs:4810`); sessions/journal never age out | configurable retention | S |
| Journal GC | **present, correct but rarely armed** | `prune_journal` `lib.rs:4829`: orphans >30 d **and** compaction-covered prefix. Deep prune requires a `session_compaction` row, i.e. a session must actually compact | — | — |
| Checkpoint blob GC | **missing** | `checkpoints/{ms}-{name}` written `workspace.rs:277-285`, never deleted (no references outside `workspace.rs`); the DB row that locates it is deleted at 30 d (`lib.rs:4810`) → orphaned disk + undo silently expires | — | S |

---

## 3. Can a turn be resumed after a crash?

**No — it can be repaired, not resumed.**

- The durable record is the SQLite `journal` table (`lib.rs:5157`), appended synchronously via `RuntimeInner::journal` (`runtime.rs:1196-1222`).
- Ordering is correct: `RecordKind::ToolCall` is appended **before** the tool runs (`turn.rs:3713` vs `:3744`), and the result after it returns (`turn.rs:4550`). A kill between the two is detectable, by construction.
- On restart `replay_transcript` synthesizes a failed result for every unanswered call (`compaction.rs:1126-1131`), so the transcript is internally consistent.
- What does **not** happen: the model loop is not restarted. `sessions recover` (`main.rs:1400-1416`) only calls `store.recover_interrupted_session`, which appends those synthetic results (`lib.rs:1474-1500`). The session lands in `Idle` and waits for the operator to type "continue".
- Exception: delegated **worker** sessions *are* resumed at boot — `resume_restored_workers` (`orchestrator.rs:544-590`, called `runtime.rs:3509`). The mechanism exists and is not applied to operator sessions.

Also: `synchronous=NORMAL` (`lib.rs:683`) — with WAL, a committed journal row can be lost on OS crash (power cut), though not on process kill. Acceptable, but it is weaker than `FULL`, and the journal is the only transcript.

---

## 4. Workspace snapshot / rewind

**No message-boundary rewind. Per-file, one-step, most-recent-only undo.**

- `record_file_change` (`workspace.rs:265-313`) copies the pre-image to `sessions/{id}/checkpoints/{now_ms}-{filename}` — written **only** when the caller passes `before` as bytes, capped at 5 MB (`:19`, `:276-289`). Larger files, and deletions without a prior read, get a row with `checkpoint_path: None` and are unrecoverable.
- `restore_file` (`:320-338`) picks `.rev().find(|c| c.path == canon && checkpoint_path.is_some())` — the **latest** checkpoint for that one path. There is no way to say "as of message 42", no multi-file restore, no tree snapshot, and no content-addressed store (the FNV-1a checksum at `:361-385` is used only for comparison, never as a blob key).
- CLI surface is exactly that: `workspace changes` and `workspace restore <path>` (`main.rs:892-900`).
- `workspace restore` cannot reach history older than 30 days: `prune_retention` deletes `file_changes` rows (`lib.rs:4810`) while the checkpoint files themselves are never collected — so the undo silently disappears *and* the disk is not reclaimed.

Effort to reach parity (snapshot per message + tree revert): **L**.

---

## 5. Journal compaction and load-years-later

- Compaction: `session_compaction.prunable_through_seq` (`lib.rs:5178-5182`) authorizes a prefix delete; `prune_journal` honours it (`:4832-4841`). The marker is written only after the fold record commits (`runtime.rs:1980-2002`), and replay handles a pruned prefix by detecting `seq > 1` (`compaction.rs:1031-1068`). This design is careful and correct.
- The **30-day age rule does not apply to live sessions** — only to orphans (`lib.rs:4834`). A session that never compacts keeps its entire journal forever, and there is no size cap, no row cap, no per-session byte budget.
- Load years later: the data survives, and replay is version-tolerant (missing keys default, unknown kinds are skipped via `keeps` filter `compaction.rs:1078-1082`). But **boot cost is linear in total journal bytes across all active sessions** (`runtime.rs:3458-3478`), read through a single `Mutex<Connection>` (`lib.rs:698`). A user with a year of sessions pays that on every `vikram` invocation — this is the single biggest O(history) path in the repo.

---

## 6. Every unbounded wait in the loop

| # | Wait | Location | Bounded? |
|---|---|---|---|
| 1 | Provider stream silence | `turn.rs:1481` (`timeout(250ms, stream.next())`), watchdog `:1490` | **yes** — `stream_silence_secs` (default 60, `config.rs:674`); `last_progress` resets only on real content (`:1533,1549,1574,1589,1594,1600`), so keep-alives cannot postpone it. Correctly built. |
| 2 | Turn total duration | — | no cap by design; `max_steps` is a notice (`turn.rs:1963`), not a wall |
| 3 | Approval prompt | `turn.rs:3648` `wait_for_approval(rx, cancel)`; impl `:4902-4913` | **NO timeout** — only cancellation. In any posture that reaches `RequireApproval` with no operator answering, the turn holds the session's only turn slot indefinitely and every later submit queues behind it (cap 32, `session.rs:611`) |
| 4 | `ask_user` answer | `turn.rs:3777-3800`; impl `wait_for_answer` `:4916-4930` | **NO timeout** — same wedge |
| 5 | Paused bot | `turn.rs:3279-3295` `wait_unpaused` — `sleep(100ms)` loop | intentional, cancellation-reachable |
| 6 | Tool execution | `run_tool` `turn.rs:3356-3384`; `spawn_blocking` `:3744` | **no per-call timeout wrapper.** `shell.run` and friends bound themselves (`verification.rs:583-630` kill-tree + `DRAIN_AFTER_KILL`), but a tool without an internal timeout has none. Cancel calls `blocking.abort()` (`:3757`) — which **cannot abort a `spawn_blocking` task already running**, so the thread leaks and the result is discarded. The turn is freed; the thread is not. |
| 7 | Tool retry loop | `turn.rs:3366-3383` | bounded (`TRANSIENT_ATTEMPTS`, 250 ms × attempt) |
| 8 | Store mutex | `lib.rs:698-700` `Mutex<Connection>`, held across any query | **no timeout.** A full journal replay for one session blocks every other writer in-process. Cross-process is `busy_timeout=5_000` (`lib.rs:681`) — a 5 s wait then `SQLITE_BUSY`, surfaced as a journal-append failure notice (`runtime.rs:1214-1219`) |
| 9 | CLI event drain | `chat.rs:276` `events.recv().await`, no timeout | **not bounded.** Also: `Err(err) => return Err("event stream: {err}")` (`chat.rs:340`) — a `broadcast::RecvError::Lagged` (capacity 4096, `bus.rs:12`) **aborts a `--print` run mid-stream**. `terminal.rs:223`, `companion.rs:250`, `runner.rs:209` all handle `Lagged` explicitly; the headless chat path is the one that turns it into a failure |
| 10 | Daemon tick | `daemon.rs:1219-1231` `loop { tick }` + `select!(stop, wake, sleep(tick_ms))` | **yes** — sleeps between ticks, per-job `timeout_ms`, orphan adoption (`daemon.rs:412`) |
| 11 | `provider.stream` total connect/handshake | `provider.rs` (not in slice) | unknown — not audited here |

---

## 7. Ranked top-10 — what most makes Vikram feel weaker than Claude Code

1. **A crashed turn cannot be resumed, only repaired.** `sessions recover` writes synthetic failures and stops (`main.rs:1400-1416`, `lib.rs:1474`); the operator must manually tell the model to continue. Claude Code picks the turn back up. The resume machinery already exists in this repo — for workers only (`orchestrator.rs:544`). *[M]*
2. **Boot replays every session's entire journal.** `list_sessions()` (unbounded, `lib.rs:831`) × `replay_messages()` (no LIMIT, `:4236`) in one loop (`runtime.rs:3458-3478`). Cold start degrades linearly with total history; bounded reads exist but are unused on this path. *[M]*
3. **Terminal states collapse to `Idle`.** Truncated, refused, and worker-budget-exhausted all report success (`types.rs:214`, `turn.rs:1642/1667/2191`). Callers must string-match `[response truncated:` to know the answer is incomplete. *[M]*
4. **No message-boundary rewind.** Checkpoints are per-file, most-recent-only, 5 MB-capped, and expire at 30 days while the blobs leak (`workspace.rs:277-338`, `lib.rs:4810`). *[L]*
5. **Two waits can wedge a session forever.** Approval (`turn.rs:3648`) and `ask_user` (`:3790`) have no timeout — only cancellation. A turn that nobody answers holds the single turn slot and silently queues everything after it. *[S]*
6. **No durable record of how a turn ended.** `finish()` writes nothing (`turn.rs:3196-3276`); `RecordKind::Cancellation` is dead code. Every diagnostic lives in a transient event. *[S]*
7. **Transcripts are rows, not files.** `journal` table (`lib.rs:5157`) means no `jq`, no `grep -r`, no per-session diff, no sidechain files. Export exists (`lib.rs:1322`) but is a pull, not the storage format. *[M]*
8. **Stop hooks cannot veto completion.** `TurnEnd` result is discarded (`turn.rs:2670`). Vikram's built-in verification gate is good, but it is hard-coded policy, not a plugin contract. *[S]*
9. **Headless streaming can abort on backpressure.** Any `Lagged` on the 4096-slot bus ends a `--print` run (`chat.rs:340`, `bus.rs:12`) where three other consumers handle it gracefully. *[S]*
10. **Nothing is ever garbage-collected except orphans.** Sessions, journals of never-compacted sessions, and checkpoint blobs all grow without bound (`lib.rs:4810`, `:4829`; no checkpoint deletion anywhere). *[M]*

**Where Vikram is genuinely at or above parity** (do not "fix" these): the journal's write ordering (call before execution), `replay_transcript`'s pruned-prefix + compaction-marker handling, the stream-silence watchdog, the crash-detection SQL, fork/export/FTS search, queueing with edit/move, and the daemon scheduler (orphan adoption, slot CAS, retry backoff, overdue coalescing).
