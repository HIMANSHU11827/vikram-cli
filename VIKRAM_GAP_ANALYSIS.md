# VIKRAM — Verified Gap Analysis

> Audit date: 2026-12-03. Baseline commit: `2caf12d` (`master`, clean tree).
> Every entry below was read from the named source; nothing is copied from older audit docs
> without re-verification. Status: **FIXED** = changed and verified by a test run · **OPEN** =
> confirmed, not yet changed · **SUSPICIOUS** = mechanism present, trigger not fully proven.

## Baseline (measured, not inferred)

| Check | Result |
|---|---|
| `cargo check --workspace --all-targets` | green, 8 unused-dependency warnings |
| `cargo test --workspace` | **1 failure**: `vikram-companion-overlay` `instance::tests::a_pid_that_is_not_a_sphere_is_not_live` |
| Rust toolchain | stable 1.100.1 (installed for this audit; repo requires 1.89+) |

The failing test exposed a real heuristic bug: `instance::live()` matched the crate name anywhere in
`/proc/<pid>/cmdline`, so the test binary (whose build path contains `vikram-companion-overlay`) was
mistaken for a sphere.

## Security and correctness (P1)

| ID | Area | Defect | Status |
|---|---|---|---|
| G-01 | companion `instance.rs` | `live()` substring match over the whole cmdline misidentifies unrelated processes; a second launch can `SIGTERM` the wrong pid. Now matches the executable basename only. | **FIXED** |
| G-02 | MCP client `client.rs:794` | One hard 5 s read timeout was used for `tools/call`; ordinary MCP tools were reported as timed out and their late response stayed in the stream. Handshake 5 s, content 30 s, tool calls 120 s. | **FIXED** |
| G-03 | gateway `ingress.rs:130` | Route lookup used the full request target including `?query`, so every query-bearing webhook (WhatsApp handshake, BlueBubbles, DingTalk, raft) 404'd. Routes now match the path and handlers keep the full target. | **FIXED** |
| G-04 | daemon `jobs.rs:356` | Retry budget never exhausted: `attempt` was counted per slot and a retry uses a new slot, so every retry saw `attempt == 1`, retried every 30 s forever and never climbed the backoff ladder. Now counted as failures since the last non-failure. | **FIXED** |
| G-05 | daemon `daemon.rs:992` | An event-driven job refused a slot while the pool was busy was disabled permanently (`next_slot()` is `None` for event jobs). Only clock jobs are disabled when exhausted now. | **FIXED** |
| G-06 | daemon `daemon.rs:432` | Quiet hours / asleep call `skip_slot(next)` and for an event job `next` is `None`, discarding the fire. Event-driven jobs now stay due and run when the hold ends; clock jobs still advance. | **FIXED** |
| G-07 | link `token.rs` | Running server held stale tokens and rewrote `tokens.json` on every auth. It now reloads on mtime change and never writes on the auth path. | **FIXED** |
| G-08 | gateway `host.rs:507` | Partial-overflow resume re-sends the whole message, not the unsent tail, so already-delivered chunks are posted twice. | OPEN |
| G-09 | gateway `gateway.rs:1384` | Slack `url_verification` is answered only after signature verification, and a bounded `event_id` TTL set drops Slack retries before a duplicate turn. | **FIXED** |
| G-10 | gateway `gateway.rs:996` | BlueBubbles password compared with ordinary `==`; now uses the constant-time helper. | **FIXED** |
| G-11 | gateway `qqbot.rs:317` | QQ Ed25519 signature now rejects a timestamp outside ±300 s, closing indefinite replay. | **FIXED** |
| G-12 | gateway `bridge.rs:104` | Authorization trusts a manifest-chosen platform name; a platform named `local` or `webhook` bypasses allowlists. | OPEN |

## Agent runtime, tool calling, verification (P1/P2)

| ID | Area | Defect | Status |
|---|---|---|---|
| G-20 | tools `fs.rs` / `db.rs` / `fs_patch.rs` | Multi-target writes presented only one path to policy. `fs.move`/`fs.copy`/`db.backup` name the **destination**, and `fs.patch` now judges every resolved target through `judge_scoped` before writing. | **FIXED** |
| G-21 | runtime `runtime.rs:2657` | Every tool result was digested to 6,000 chars (`fs.read` promises 2,000 lines / 20 KB), so a normal read returned ~75 head + ~75 tail; edits were made against text the model never saw. `fs.read`/`search.*`/`git.diff`/`verify`/`code.review` now keep 20k. | **FIXED** |
| G-22 | `turn.rs:4288` | `TurnGuard::drop` released the turn slot only when `!is_busy()`; a panic after `finish_turn` but before `drain_follow_up` left the session claimed forever. | **FIXED** |
| G-23 | `turn.rs:3008` | `max_steps` only prints a notice; unattended bot/agent turns have no step, wall-clock or cost bound. | OPEN |
| G-24 | `turn.rs:3436` | Batch conflict keys omitted `to`/`destination`, and every read was conflict-free. Reads now share a lane with a same-path write; destinations join the footprint. | **FIXED** |
| G-25 | `turn.rs:3174` | `command_looks_like_check` accepted any token, so `shell.run "echo test"` counted as passing verification. Now only a real runner in program position counts. | **FIXED** |
| G-26 | `turn.rs:235` | Completion/announcement detection is substring-based ("done", "let me "), causing false stop-gates and burning the shared 3-veto budget. | OPEN |
| G-27 | `turn.rs:5094` | `spawn_blocking().abort()` cannot stop a running tool; the session cancel token is reset in place, so an orphaned tool loses its stop signal. | OPEN |
| G-28 | `tools/worker_note.rs` | A worker can post a note into another orchestrator's worker; recipient is not checked with `caller_may_touch`. | OPEN |
| G-29 | `tools/verify.rs:261` | Verify repair loop reruns an identical build up to 10× when no tree change occurred. | OPEN |
| G-30 | `session.rs:856` | A second steer overwrote the pending one; it is now appended, so neither instruction is lost. | **FIXED** |
| G-31 | `tools/catalogue.rs:736` | `tools.search` promoted up to 20 matches process-wide; now only the top 3, and the result names the rest. | **FIXED** |
| G-32 | `tools/mcp.rs:97` | MCP tool blocks on a std mutex held across an async call, parking a blocking thread; builds a fresh runtime per call when no handle exists. | OPEN |
| G-33 | `turn.rs:4488` | Dequeue-then-release could strand a queued message; `drain_follow_up` now re-dequeues and re-claims after release. | **FIXED** |

## Companion and voice (P1/P2)

| ID | Area | Defect | Status |
|---|---|---|---|
| G-40 | `vikram-cli/src/companion.rs:387` | Standalone ears waited for a *future* session event but the boot session was created before subscription; now seeded from `handle.snapshot()`. | **FIXED** |
| G-41 | `vikram-voice/src/session.rs:1238` | `VoiceSession::start` refused when the capture probe was missing even for the speaker; `start_output` now skips the input probe. | **FIXED** |
| G-42 | `vikram-cli/src/companion.rs:398` | One capture/transcription error returned from the ears thread forever; it now notes, backs off and retries. | **FIXED** |
| G-43 | `companion-overlay/src/surface.rs:716` | Global output coordinates were sent as output-relative layer-shell margins; margins are now `panel - screen` origin. | **FIXED** |
| G-44 | `vikram-cli/src/companion.rs:328` | Voice bus loop exits on `RecvError::Lagged`; it now skips lagged events and stops only on `Closed`. | **FIXED** |
| G-45 | `vikram-cli/src/companion.rs:481` | `force_voice_on` persisted forced flags into `voice.json`; switches are now forced in memory only. | **FIXED** |
| G-46 | `companion-overlay/src/surface.rs:337` | 60 Hz timer redraws unconditionally; no `wl_surface.frame` callback, no skip when all buffers busy, timer still fires while hidden. | OPEN |
| G-47 | `companion-overlay/src/hypr.rs:262` | Cursor polled at 125 Hz even when the event socket is live. | OPEN |
| G-48 | `vikram-voice/src/player.rs:96` | Playback completion is reported one callback after the last audio buffer, so the final device quantum is not clipped. | **FIXED** |
| G-49 | `vikram-voice/src/capture.rs:624` | `record_streaming` joins the capture thread without a timeout; a wedged backend hangs the caller. | OPEN |
| G-50 | `companion-overlay/src/stream.rs:255` | `commit` now schedules `at_us` from the event timestamp, so a committed answer types at 38 chars/s. | **FIXED** |
| G-51 | `companion-overlay/src/bridge.rs:61` | Past the attempt budget the bridge keeps retrying at the 15 s cap and says so once; a restarted link server reconnects. | **FIXED** |
| G-52 | `vikram-cli/src/companion.rs` args | `--size`/`--unit` are bounded (32..=4096, 64..=2000) before any window exists, and pool sizing uses checked multiplication. | **FIXED** |

## Code intelligence (P2)

| ID | Area | Defect | Status |
|---|---|---|---|
| G-60 | `vikram-codeindex/src/lib.rs` | `repo_map`'s reference-count query was a no-op (`let _ = r;`), so ranking ignored usage despite the documented rule. Now adds per-file reference counts. | **FIXED** |
| G-61 | `vikram-codeindex/src/lib.rs` | `WalkDir`, `metadata`, `read_to_string` and row iteration silently skip errors; a partially unreadable repo looks fully indexed. | OPEN |

## Smaller verified issues

| ID | Area | Defect | Status |
|---|---|---|---|
| G-70 | `vikram-terminals` | Timeout drops `Command::output()` but does not kill the child; docker/ssh commands leak on timeout. | OPEN |
| G-71 | workspace manifests | 8 unused dependencies (`vikram-acp`, `vikram-codeindex`, `vikram-gateway`, `vikram-mcp`, `vikram-sandbox`, `vikram-terminals`, `ratatui-textarea`). | **FIXED** |
| G-72 | `vikram-mcp/src/visibility.rs` | `set_persist_path` silently ignores a corrupt file and keeps an empty map (unlike `with_persist_path`, which warns); a corrupt file can reset Private markings when the manager is repointed. | OPEN |

## Batch 2 fixes (verified by full-suite run — see progress ledger)

| ID | Area | Defect / change | Status |
|---|---|---|---|
| G-80 | `vikram-tui/src/editor.rs:105` | Bracketed-paste insertion was O(n²) (`char_indices().nth()` per character). Now one `Vec::splice`; 200k-char paste is linear. | **FIXED** |
| G-81 | `vikram-tui/src/input.rs:63` | Plain Ctrl+C copied the drag selection instead of stopping the turn; copy moved to Ctrl+Shift+C only. | **FIXED** |
| G-82 | `vikram-cli/src/terminal.rs:316` | `/exit` set `should_quit` and broke before draining `UiCommand::Quit`, so the runtime was never shut down; the break path now calls `handle.shutdown()`. | **FIXED** |
| G-83 | `vikram-cli/src/gateway_config.rs` | `vikram gateway check` always exited 0; it now returns an error when any configured platform is `Failed`/`Unreachable`, including transport construction failure. | **FIXED** |
| G-84 | `vikram-cli/src/main.rs:3555` | `--job-mode <typo>` was silently ignored (agent job created); unknown modes are now an error. | **FIXED** |
| G-85 | `vikram-runtime/src/tools/skills.rs` | `skill.load`/`skill.read` ignored trust; `SkillRegistry` now filters untrusted/invalid skills from list/search/catalogue/auto-activation and refuses them in load/read. | **FIXED** |
| G-86 | `vikram-runtime/src/tools/memory.rs` | Main-agent memory used the shared `global` shelf for every account; the default now derives `user:<id>` from the active identity. `global` stays an explicit shared read. | **FIXED** |
| G-87 | `vikram-runtime/src/tools/fs.rs`, `db.rs` | `fs.move`/`fs.copy`/`db.backup` now name the destination path in the permission request, so a scoped worker cannot write outside its scope via `to`. | **FIXED** |
| G-88 | `vikram-cli/src/gateway.rs` | Slack challenge is answered only after signature verification; BlueBubbles password uses constant-time comparison. | **FIXED** |
| G-89 | `vikram-daemon/src/daemon.rs` | Quiet hours/asleep no longer consume event-driven jobs; the event stays due until the hold ends. | **FIXED** |
| G-90 | `vikram-companion-overlay/src/surface.rs` | Layer-shell margins are now output-relative (multi-monitor fix), with a unit test. | **FIXED** |
| G-91 | `vikram-voice/src/session.rs`, `vikram-cli/src/companion.rs` | Speaker starts without a microphone, ears retry instead of dying, bus lag no longer kills TTS, forced voice flags are not persisted. | **FIXED** |

## Systemic security findings still open (from the store/policy audit)

These are architecture-level. **Batch 3 addressed S-01 (per-step policy), S-02 (payload resource),
S-05 (delegation scope), S-06 (copy-source hazard), S-08 (immediate journal transaction), S-09
(fork ownership), S-10 (profile-owned rows) and S-11 (hyphenated secrets); S-03 is improved but
still a string denylist, and S-04 (bypass) and S-07 (macOS temp profile) remain open.** They are
recorded so the remaining work is explicit rather than claimed.

| ID | Severity | Finding |
|---|---|---|
| S-01 | **P0** | `deploy.run` executes every step in a workspace JSON with no per-step policy evaluation; the permission names only the declaration file. A prompt-injected model can write the file and run arbitrary commands. |
| S-02 | P1 | `terminal.write` names `terminal.<action>`, not the keystrokes/shell/cwd; a persistent PTY is a standing command bypass. |
| S-03 | P1 | Command denylist is string-based and defeated by `\rm`, `timeout … rm -rf`, `${IFS}` and similar wrappers. |
| S-04 | P1 | `PermissionMode::Bypass` turns the hazard `RequireApproval` into `Allow`; `Execute` hazards never reach the mandatory floor. |
| S-05 | P1 | `spawn_agent` (bot/hive delegation) does not narrow the child's `CapabilityScope`; a scoped worker can spawn an unrestricted child. |
| S-06 | P1 | `cp`/`mv`/`rsync` hazard scan checks only the destination, so copying `~/.ssh/id_rsa` into the workspace is allowed. |
| S-07 | P1 (macOS) | Seatbelt profile uses a predictable `/tmp/vikram-seatbelt-<pid>.sb` path, world-writable-directory race and shared by clones. |
| S-08 | P2 | SQLite journal append uses a deferred transaction (read max seq, insert); concurrent processes can lose a journal record or fail to boot during migration. |
| S-09 | P2 | `duplicate_session`/`fork_session` omit `user_id`/`profile_id`, making a fork globally visible. |
| S-10 | P2 | Deleting a profile/user nulls `entities.profile_id`, promoting private agents to shared; relations/workers are not cascaded. |
| S-11 | P2 | Secrets are spooled/logged unredacted beside the redacted journal; `X-Api-Key`/`Authorization: Bearer` forms are missed. |

## Highest-value improvements (ranked, not yet implemented)

1. **Per-tool result budgets** (G-21) with the elision marker first and an exact continuation call.
2. **Machine-readable tool errors** with expected schema and a valid example.
3. **Verification truth** (G-25): only named check tools or a known runner in head position count.
4. **Hard turn budgets for unattended origins** (G-23).
5. **Companion voice session seeding + resilient ears** (G-40/41/42), then audio-reactive presence.
6. **Skill surfacing/activation feedback** (pending skills audit).
7. **Frame-callback pacing for the overlay** (G-46), to cut idle CPU.

## Verification ledger

| Batch | Command | Result |
|---|---|---|
| Baseline | `cargo check --workspace --all-targets` | green |
| Baseline | `cargo test --workspace` | 1 failure (G-01) |
| Batch 1 (G-01,02,03,04,05,60) | targeted tests, 5 crates | see `VIKRAM_IMPLEMENTATION_PROGRESS.md` |
