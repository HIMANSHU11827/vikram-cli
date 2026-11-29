# Docs verification — companion, voice, link, always-on, background

> Verified against `101895d` on 2026-11-27.

Scope: 17 documents that described the companion/voice/link/background surface in the present tense.
Method: every factual sentence was checked against the crate or file it names; the two companion
test suites were executed. No `.rs` file, plan, audit, research or `IMPLEMENTATION_PLAN.md` file was
touched.

Reading scope note: the working tree carries uncommitted changes beyond `101895d` (121 files). The
specific facts verified here were re-checked at `HEAD` where it mattered — `presence.rs` in both
`vikram-daemon` and `vikram-companion-overlay`, `apply_input_region` in `surface.rs`, and the test
counts (48 / **164** at `HEAD`, not the 158 the docs claimed). The test run itself was on the
working tree.

## Result at a glance

| Document | Status after this pass | What changed |
|---|---|---|
| `docs/companion.md` | Implemented | test count 158 → **164** (executed); `--auto-hide` is standalone-binary only, not a `vikram companion` flag; `--toggle`/`--unit`/`--size` added to the flag table; "moods colour the sphere" → moods change motion/level/heart, never palette |
| `docs/companion-class.md` | Partial | **27 → 28** gateway platform modules; `projects` removed from the relationship model (it is workspace directories); "Presence — built" split into liveness (built) vs presence session (missing); the **55-item specification** removed (no such list in `docs/concepts.md`); all taxonomy/film material moved under "Design" and labelled intent |
| `docs/design/companion.md` | Implemented | "uncommitted" → committed at `101895d`; input region "**empty** `wl_region`" → the sphere's grab disc; "**Seven** flags" → nine (`--auto-hide`, `--unit`); test count 158 → 164 |
| `docs/design/ui-language.md` | Partial | ω **90 → 9** in the principles table (the same doc already said 9 in §5); "the overlay draws neither" bubble nor card → it composes both; §7 "input region is an empty `wl_region` … the only behaviour" → grab disc; §7 "auto-presence … not implemented" → implemented behind `--auto-hide`; §14.3 "current behaviour follows the OS setting" → no OS reduced-motion check exists; `ui.mode` → the real key is `companion` |
| `docs/voice-plan.md` | Partial | crate list was missing `engines.rs`, `webspeech.rs`, `cloud_stt.rs`, `cloud_tts.rs`; CLI block was missing `voice model pull|list` and `transcribe --repeat`; the CPU timing figures are labelled author-reported, not re-measured; added the concrete barge-in gap with line numbers |
| `docs/link.md` | Implemented | no false claims found; added the verified route/tier/token/audit evidence and the one real gap (no shipped client) |
| `docs/always-on.md` | Partial | the liveness table described `asleep` as "process down … detected via heartbeat staleness" — the code's `Asleep` is an operator switch that stops new work and holds non-urgent reports; split the built switch from the unbuilt ambient model; noted `CONTINUE.md`'s "Phase B unchecked" line is stale |
| `docs/tickets.md` | Implemented | replaced the false pointer "See README.md 'Unified Ticket System' section" (README only indexes the doc) with the real `vikram tickets …` command list |
| `docs/agents.md` | Partial | `RuntimeHandle::hive_run` **does not exist** → `hive_append_message` / `hive_roster_delegate`; `spawn_agent`'s third argument identified as the parent session; the "friend and family member, virtually present" description moved to intent |
| `docs/background/README.md` | Implemented | status line only |
| `docs/background/cli.md` | Implemented | command list was missing `daemon quiet`, `presence`, `sleep`, `doze`, `wake` |
| `docs/background/cron.md` | Implemented | no false claims found; status line |
| `docs/background/daemon.md` | Implemented | no false claims found; status line |
| `docs/background/delivery.md` | Implemented | no false claims found; status line |
| `docs/background/heartbeat.md` | Implemented | no false claims found; status line |
| `docs/background/workers.md` | Implemented | no false claims found; status line |
| `docs/development/hive-bots-implementation.md` | Design only | relabelled as a historical plan; added what actually landed and that `hive.rs`/`TeamManager` never existed; the "§32 checklist covered" claim marked unverified |

## Claims deleted or corrected, with evidence

1. **"`cargo test -p vikram-companion-overlay` → 158 passed"** (two docs). Executed:
   `cargo test -p vikram-companion -p vikram-companion-overlay` → 48 passed, **164 passed**, 0 failed.
2. **"Input region: an **empty** `wl_region`"** (`design/companion.md` §3.1, `ui-language.md` §7).
   False since dragging landed: `surface.rs:518` applies `drag::sphere_input`, a disc of radius + 6 px
   with the top 12 px clipped. The same doc's §3.4/§3.5 already contradicted §3.1.
3. **"the overlay draws neither"** bubble nor card (`ui-language.md` §6). False:
   `panel.rs:300` calls `render_bubble`, `panel.rs:333` calls `render_card`.
4. **"ω = 90"** for the follow spring (`ui-language.md` §1). `spring.rs` uses 9 rad/s, as the same
   doc said in §5.
5. **"Auto-presence *(specified, not implemented)* … the overlay today draws until the process
   exits"** (`ui-language.md` §7). `presence.rs` implements it behind `--auto-hide` (IDLE_AFTER
   1500 ms, EXIT_DURATION 200 ms, blank frame, surface stays mapped). It remains opt-in and
   `vikram companion` hard-codes `auto_hide: false`.
6. **"Current behaviour follows the OS setting"** for reduced motion (`ui-language.md` §14.3).
   Contradicts §5 of the same doc and the code: no reduced-motion setting is read.
7. **"reach across 27 platform adapters"** (`companion-class.md`). `crates/vikram-gateway/src/platforms/`
   has 28 modules (`pub mod` count) besides `mod.rs`.
8. **"`relations` / `relation_facts` / `projects` … injected as `known_relations`"**
   (`companion-class.md`). `known_relations` reads `list_relations` only (`runtime.rs:1570`); the
   `projects` table is workspace directories (`id, name, path, status`), unrelated to people.
9. **"Full 55-item specification: see `docs/concepts.md`"** (`companion-class.md`). `docs/concepts.md`
   is 89 lines and contains no such list; the claim was removed.
10. **"Presence … built (liveness + reach)"** (`companion-class.md`). Liveness is built; the
    *presence session* is not — no `presence` config key exists in `Config`, and no surface resolves
    a session. The row now says so.
11. **`Asleep` = "process down, detected via heartbeat staleness"** (`always-on.md` §2.2). The code's
    `Liveness::Asleep` is a durable operator switch: `starts_work() == false`, reports below
    `URGENT_PRIORITY` held. No heartbeat-staleness detector writes a presence state.
12. **"Two crates are new in this tree and uncommitted at the time of writing"**
    (`design/companion.md`). Both are in `101895d` and are workspace members.
13. **"Seven flags"** for the overlay (`design/companion.md` §3.6). `args.rs` parses nine:
    `--mode`, `--connect`, `--entrance`, `--reset-pin`, `--exit-after-secs`, `--size`, `--unit`,
    `--auto-hide`, `-h/--help`.
14. **"`RuntimeHandle::hive_run`"** (`agents.md`). No such method: `hive_*` is
    `hive_create`/`hive_add_participant`/`hive_append_message`/`hive_roster_delegate`/…
    (`runtime.rs:5585-5700`).
15. **"See README.md 'Unified Ticket System' section"** (`tickets.md`). No such section; `README.md:298`
    only indexes this doc. Replaced with the real CLI reference.
16. **`crates/vikram-voice` "holds `asr.rs`, `capture.rs`, `player.rs`, `session.rs`, `vad.rs`,
    `helpers.rs`, `cancel.rs`"** (`voice-plan.md` §3). The directory also holds `engines.rs`,
    `webspeech.rs`, `cloud_stt.rs`, `cloud_tts.rs` — all described later in the same doc.
17. **The `vikram voice` CLI block** omitted `model pull|list` and `transcribe --repeat`; restored from
    `crates/vikram-cli/src/voice.rs:24-145`.
18. **Unverifiable measurement figures** (39.0 ms first token, 221 tok/s, ~120 ms for 3.74 s audio,
    vikram-voice 16.9 MB) presented as "measured". Kept but labelled author-recorded and not
    re-measured in this pass — the harness and hardware were not available here.

## Confirmed true (spot list)

- `vikram companion` exists with `--mode`, `--entrance`, `--connect`, `--reset-pin`, `--with-tui`,
  `--toggle`, `--unit`, `--size`, `--exit-after-secs`; refusal of `--with-tui` + `--connect` is real
  (`companion.rs:181`); the in-process `Source::Channel` path and the `--connect` `Source::Link` path
  are both real.
- Single instance via `$VIKRAM_HOME/companion/pid` checked against `/proc` + cmdline
  (`instance.rs`); pin at `$VIKRAM_HOME/companion/pin.json` (`pin.rs`).
- `/settings` companion row mints a secret, binds a link server on `127.0.0.1:0`, spawns the overlay
  with the token in the child environment (`settings.rs:782-860`); cycle off → docked → cursor → off
  (`config.rs:192`).
- Liveness: `presence.rs`, `vikram daemon presence|sleep|doze|wake`, TUI `/presence /sleep /doze
  /wake`, `presence.set` audit rows.
- Voice: `cpal` 0.18 `pipewire`, vendored `wavo` 0.6, `vikram-cactus`, piper/espeak-ng, live
  captions, `stt_enabled`/`tts_enabled`, `--enable` gating, the `/voice` worker that never listens
  while speaking, `Ctrl+G` dictation.
- Link: eight routes, seven tiers + four legacy aliases, salted SHA-256 token store at 0600,
  `audit.jsonl` at 0600, `127.0.0.1:7717`, `link.max_temp`, `VIKRAM_LINK_TOKEN` bootstrap.
- Daemon: tick order, `/proc` start-time lock validation, crash rows → `unknown` "interrupted by a
  restart", systemd/launchd/Task Scheduler units, missed-run coalescing, five targets with the
  "Background reports" fallback and remembered `delivery.session`.
- Workers: 8/4/2/1/2 ceilings, `Busy(class)`, duplicate-run refusal, `Finished` shape.
- Tickets: schema fields, `TicketManager`, visibility rules, 6 store + 5 runtime tests.
- Hive/bots: `hive.delegate` really calls `spawn_agent`; `bot.*`/`agent.*`/`worker.*` tools exist.

## Open problems found but not fixed (outside doc scope)

- `CONTINUE.md` still lists "Phase B: liveness states" as unchecked although the states ship. That
  file is not mine to edit; flagged here.
- `docs/design/ui-language.md` §13 cites a Codrops article dated 2026-01-04 — future-dated relative to
  most of the tree; not re-fetched, left as-is.
- `docs/concepts.md` is referenced by several docs as a specification that it does not contain.
