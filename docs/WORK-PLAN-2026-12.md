# Vikram work plan — December 2026

Status legend: [ ] todo · [~] in progress · [x] done and verified by my own run

Everything below ships only when `cargo test` and
`cargo clippy --all-targets --no-deps -j 1 -- -D warnings` pass on my own run.
Commits only on request.

## Phase 0 — unblock the model (blocked on a credential)

- [ ] Export `NVIDIA_API_KEY` (or `OPENAI_API_KEY`) in the environment the TUI inherits,
      restart the TUI, confirm with `vikram chat "reply with OK"`.
- [ ] If no key is available: re-login the `nous` OAuth credential
      (`~/.vikram/auth.json` records `relogin_required`).

## Phase 1 — honesty of the self-check

- [ ] Minimum sample size before a failure rate can mark a subsystem Degraded
      (5 samples currently report 40 % failure as if it were a trend).
- [ ] Stop labelling a global experience rate as `provider:`; outcomes carry no provider id,
      and the latency figure is borrowed from reflection-job mean.
- [ ] Dedupe `create_skill` proposals at save time, the way `record_issue` now does.
- [ ] `vikram learning reject` must accept the ids `vikram learning pending` prints
      (it prints `lrn-…`, the store holds `prop-…`).

## Phase 2 — browser debugging (gap 5)

- [ ] `browser.console` — `Runtime.consoleAPICalled` + `Log.entryAdded`, buffered before navigation.
- [ ] `browser.network` — request/response/loadingFailed, optional response bodies, client-side filter.
- [ ] `browser.perf` — `Performance.getMetrics` with named counters, units stated.
- [ ] `browser.trace` — `Tracing.*` to a Chrome-loadable `{"traceEvents":[…]}`, report `dataLossOccurred`.
- [ ] `browser.heap` — `HeapProfiler.takeHeapSnapshot` streamed to a `.heapsnapshot` file.
- [ ] `browser.lighthouse` — external `lighthouse` CLI against the debug port, JSON output,
      and say plainly when the binary is missing.

## Phase 3 — live browser pane

- [ ] CDP `Page.startScreencast` pump with per-frame ack, one frame in flight, 8-lane cap respected.
- [ ] `ratatui-image` pane inside a bordered block; half-block fallback on terminals without
      kitty/sixel/iTerm2.
- [ ] Lifecycle bound to the `browser-N` session; toggle key; resize restarts the screencast.

## Phase 4 — tool gaps, by value

- [ ] `browser.fetch` parity: methods, headers, body, real timeout, size cap, content type kept.
- [ ] Scheduler/cron tool (recurring or one-off prompts).
- [ ] Git write surface: push, pull, fetch, checkout, tag, commit --amend.
- [ ] Process control: start/restart, signal choice, env and cwd.
- [ ] SQL query tool (read-only by default).

## Phase 5 — voice polish

- [ ] Resident piper (kill the ~0.5 s model-load pre-roll per utterance).
- [ ] Re-measure STT accuracy with `asr_language = en` on real dictation.
- [ ] Optional: Parakeet TDT 0.6B v3 CQ4 (347 MB) as a higher-quality Cactus model.

## Phase 6 — trust

- [ ] Tool-disclosure bug: the bot answered "no browser or curl" while 22 browser tools were registered.
- [ ] Catalogue drift: `shell.run` claims no stdin (it has it), `fs.glob` documents `limit`
      but takes `max_results`, `code.review` promises session changes but diffs the worktree.

## Known good as of this file

- [x] Permission methods renamed, Accept edit default.
- [x] Piper TTS with `en_GB-alan-low`, rate 260, streaming playback (~465 ms to first audio).
- [x] Dictation reads the real `voice.json` (language, keywords, record window).
- [x] Cactus Whistle STT verified on a real WAV (3.33 s audio, ~142 ms on an idle machine).
- [x] `record_issue` auto-applies and dedupes; duplicate backlog cleared from the store.
- [x] `fs.patch` strict unified diff, atomic multi-file writes.
- [x] Bounded parallel tool dispatch (8 lanes, conflict-aware).
- [x] Headless/unattended network reads allowed (web.search, browser.*) while writes stay denied.
