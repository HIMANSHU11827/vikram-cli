# VIKRAM — master continuation plan

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Status: 23 workspace crates, ~330k lines of Rust under `crates/`, 4,707 test annotations across 278
files. `cargo test`/`cargo clippy` were **not** run for this revision of the doc — the counts come
from the source tree, not from a test run, so treat pass/fail as unverified.

## v2 branch snapshot — current work (read this first)

> Updated on branch `v2/agent-loop-redesign` @ `706ec23`. The master-plan content below this
> section describes the legacy (pre-v2) crates and is kept as reference only.

- **Branch rule:** all work on `v2/agent-loop-redesign`; **never merge to `master`** without
  the user's explicit go-ahead. Standing rules live in `AGENTS.md` (§ "Standing Instructions
  & Session Memory") — read them every session; the user should never have to repeat them.
- **v2 state (verified):** 10 new crates (`vikram-kernel`, `vikram-loop`, `vikram-providers`,
  `vikram-tools`, `vikram-memory`, `vikram-hive`, `vikram-presence`, `vikram-gateway-v2`,
  `vikram-tui-v2`, `vikram-os`) + `docs/v2/`; `cargo test` on them: 325 passed, 0 failed;
  clippy scoped clean; `cargo fmt --check` still fails only in `vikram-tools/src/browser.rs`
  and three `vikram-tui-v2` files. `master` untouched at `54023a3`.
- **Next work (Phases 1–4 in `AGENTS.md`):** polish (fmt/docs/floor audit) → unify `vikram-os`
  wiring on `VikramOsApp` → delete old crates in waves (never `vikram-sandbox` /
  `vikram-codeindex`; `vikram-policy` only after the floor-equivalence test) → merge-readiness
  gate, then stop and report. User decisions still needed before the final wave: binary rename
  `vikram` → `vikram-os` and fresh-start `kernel.db`.

## Shipped (verified in code)

- **Modularity**: stage points and pass-decline, a 14-point hook registry
  (`crates/vikram-runtime/src/hooks.rs`), process and wasm plugin tiers (wasmi, in-process,
  permission-scoped), provider/memory seams, transforms + force, registry + doctor, signed dist
  bundles (HMAC + Ed25519), presets lifecycle, module SDK.
- **Evolution**: learning loop with reflection and proposals, approval gates, benchmark suites,
  opt-in scheduled cycles (`evolution.auto_cycle`, default off), performance metrics, relations
  tool, user/project/hive memory scopes, repeated-failure proposals, MAPE-K self-check including
  the integrity watch.
- **Gateway**: outbound verbs have producers (text/media/poll/card/draft/reaction) through the
  marker chains; ACP terminals; TUI images; a delivery ledger wired into the host
  (`crates/vikram-gateway/src/host.rs`).
- **Store**: pagination on the hot lists, journal deep-prune, interrupted-session scan,
  keyed mutators returning `StoreError::NotFound` on zero rows (45 call sites), memory-table
  consolidation, session FTS5 index with a LIKE fallback.
- **Tools**: 160 built-ins with a 13-tool default request surface, family admission
  (40 tools / 4000 schema tokens), `tools.search` discovery and sticky activation.
- **Verification**: the turn stop is vetoed when files were edited with no passing evidence after
  the last edit, bounded by `verification_nudge_limit` (3); `verify` is stack-aware
  (`tools/verify/stack.rs`) and compares declared expectations against git evidence.
- **Presence**: durable liveness states (`awake`/`dozing`/`asleep`) with `/sleep`, `/doze`, `/wake`,
  `/presence`, and the `daemon presence|sleep|doze|wake|quiet` verbs
  (`crates/vikram-daemon/src/presence.rs`).
- **Voice**: local wavo ASR and piper/espeak-ng TTS through `cpal`, opt-in cloud STT/TTS with
  fallback, and the optional Cactus engine (off by default).

## Remaining — prioritized

### P0 — deepest remaining

1. **Semantic verification of the model's own claim.** `ExpectationPolicy` (`expected_changes`,
   `expect`, `strict`) compares declarations against git evidence, but the free-text claim in a
   reply is not parsed into those expectations; a "tests pass, feature missing" answer still needs
   a human or a stricter caller.
2. **WASM `prompts` component type.** Not present: plugin manifests declare `stages` and `hooks`
   only. Deferred — a feasibility pass found the consumer already exists in other forms:
   `context_build` hooks/stages inject arbitrary prompt text today, and `transforms` + skills ship
   prompt-like content. A declarative `prompts` component is only justified by a plugin needing
   static prompt fragments *without* an execution permission; no such consumer exists.
3. **Presence session.** Built: durable per-identity binding, `presence.enabled` config,
   routing on interactive chat / gateway DMs / TUI launch / event-driven daemon turns /
   `vikram voice chat`. Open: voice transport binding (barge-in). See `docs/always-on.md` §4.1.
4. **Multi-agent orchestration depth.** Phase 1 built: `vikram graph` read-only projection
   (`delegation_graph.rs` — delegates_to/reports_to/depends_on/member_of from workers, session
   lineage, tickets, assignments, hive participants) + `score_agents`/`best_agent` agent routing.
   Phase 2 built: declared `category` reaches the child session's experience record
   (`spawn_agent_with_category` → journaled `delegation_category` → `Experience.task_category`);
   `ticket.assign` routes by recorded outcomes when `assignee` is omitted; `strategy=sequential`
   assignments gate on `parent_assignment` completion (park `pending`, auto-promote).
   Design + phase 3: `docs/delegation-graphs.md`. Open: graph-aware scheduling,
   declared depends-on edges on the tool surface, roster JSON.

### P1 — coverage

5. Card/Draft/Reaction per-adapter long tail — **skip (triaged)**: typed refusals are the designed
   answer; missing verbs mostly lack platform APIs (coverage table is generated and current).
6. `plugins update` for non-registry sources — **done (triaged + fixed)**: `--from` now
   re-records `plugin-sources.json`, and `install_with_sources` tracks dependency installs so
   bare `plugins update` can find them.
7. TUI: richer rendering — **mostly shipped (triaged)**: markdown pass, reasoning collapse and
   fs.edit diffs exist; residual polish = links/images/task-lists only.
8. `session fork` media/artifact carry-over — **done (triaged + fixed)**: carry-over is correct
   by design; the leak was deleted sessions orphaning `~/.vikram/sessions/<id>/` dirs. Fixed:
   `Store::session_workspace_paths` + `WorkspaceManager::remove_session_dir` guard (forks inherit
   the source's `workspace_path`, so a still-referenced dir is kept), wired into `sessions rm`,
   `users rm`, `profiles rm` cascades, and `RuntimeHandle::delete_session`.

### P2 — long tail

9. Journal: compaction-state GC for deleted sessions' artifacts — **done (triaged + fixed)**:
   `delete_user`/`delete_profile`/`RuntimeHandle::delete_session`/`sessions rm` now reclaim
   `~/.vikram/sessions/<id>/` via the fork-safe `remove_session_dir` guard.
10. Provider-specific features — **done (triaged + fixed)**: Anthropic ephemeral prompt caching
    shipped earlier; OpenAI `prompt_cache_key` now sent per-session (`CompletionRequest.cache_key`,
    strict endpoints that 400 it self-heal via the optional-field downgrade). Structured outputs
    remain deferred — no consumer exists.
11. Relations: temporal decay — **done (triaged + fixed)**: 30-day half-life on read in both the
    `relation` tool and `Store::relation_context` (confidence discounted, never zeroed).
12. Distribution: plugin marketplace signing chain — **defer (triaged)**: dist bundles already
    sign (HMAC+Ed25519); plugin `plugin.sig` is presence-only and no marketplace exists — L,
    unjustified until one does.

### Companion-class track (docs/companion-class.md, docs/voice-plan.md, docs/always-on.md)
- [x] docs/voice-plan.md — phased voice plan, honest limits
- [x] docs/always-on.md — presence-session design (phases A–D)
- [x] Event-driven daemon triggers (`on <trigger>` schedules, EventBus, `daemon_events` dedup,
      quiet hours, `daemon_audit` trail)
- [x] Personality-consistency harness (`vikram bench personality`, deterministic local scoring)
- [x] Phase A: durable presence session identity (`presence_sessions` binding +
      `Store::presence_session` resolver + `vikram daemon presence` shows it)
- [x] Phase B: liveness states (awake/dozing/asleep) + `/sleep` `/wake` `/doze` + boot-time
      stale-heartbeat detection (`settle_stale_lock` — dead previous lock owner → `asleep`)
- [x] Phase C: proactive turns via triggers into presence session — event-driven `agent` jobs
      (`on <trigger>` schedules) resolve the presence session at dispatch (`AgentRequest::in_session`);
      interactive `vikram chat`, gateway DMs and TUI launch also resolve to it (`presence.enabled`,
      default on; explicit `--session`/`--fresh`/session picks always win). Open: voice transport
      binding (Phase D)
- [x] Phase D: voice transport — `vikram voice status|listen|say|transcribe|chat`, energy-gate VAD,
      helper discovery, cloud backends
- [x] Desktop companion — `vikram companion`, cursor/docked modes, click-through layer-shell
      surface, drag/pin persisted

### Verification
```bash
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets
```
