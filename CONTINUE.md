# VIKRAM — master continuation plan

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

Status: 23 workspace crates, ~330k lines of Rust under `crates/`, 4,707 test annotations across 278
files. `cargo test`/`cargo clippy` were **not** run for this revision of the doc — the counts come
from the source tree, not from a test run, so treat pass/fail as unverified.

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
- **Tools**: 125 built-ins with a 13-tool default request surface, family admission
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
   only. Needs a real consumer before it is added.
3. **Presence session.** The liveness switch is durable; one designated conversation that every
   surface resolves to does not exist, so no proactive turn lands in it. See
   `docs/always-on.md` §4.1.
4. **Multi-agent orchestration depth.** Hives work; delegation graphs and performance-driven
   routing of agents are not built (model routing is per task category from recorded experiences,
   not per agent).

### P1 — coverage

5. Card/Draft/Reaction per-adapter long tail (verbs refuse honestly today).
6. `plugins update` for non-registry sources — the source is recorded at install so update can
   find it, but the edge cases are covered by tests only in part.
7. TUI: richer rendering beyond the markdown pass (diffs, reasoning collapse states).
8. `session fork` media/artifact carry-over audit — fork copies the journal, not artifacts.

### P2 — long tail

9. Journal: compaction-state GC for deleted sessions' artifacts.
10. Provider-specific features (prompt caching, structured outputs) — neither is sent today.
11. Relations: temporal decay and inference from conversations (dialectic insights decay; the
    `relations` table has closeness but no decay).
12. Distribution: plugin marketplace signing chain beyond the manifest signature.

### Companion-class track (docs/companion-class.md, docs/voice-plan.md, docs/always-on.md)
- [x] docs/voice-plan.md — phased voice plan, honest limits
- [x] docs/always-on.md — presence-session design (phases A–D)
- [x] Event-driven daemon triggers (`on <trigger>` schedules, EventBus, `daemon_events` dedup,
      quiet hours, `daemon_audit` trail)
- [x] Personality-consistency harness (`vikram bench personality`, deterministic local scoring)
- [ ] Phase A: durable presence session identity
- [x] Phase B: liveness states (awake/dozing/asleep) + `/sleep` `/wake` `/doze`
- [ ] Phase C: proactive turns via triggers into presence session (trigger half built, turn half not)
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
