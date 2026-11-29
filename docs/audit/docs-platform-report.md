# Platform docs audit — gateway, evolution, MCP, modular tier

Verified against `101895d` on 2026-11-27. Working tree carried uncommitted changes in
`vikram-cli`/`vikram-runtime`; every claim below was read from that tree, not from the commit alone.

Evidence run for this report:

```
cargo check -p vikram-gateway -p vikram-mcp -p vikram-evolution --all-targets   # clean
cargo test  -p vikram-gateway -p vikram-mcp -p vikram-evolution                # 1,465 passed, 0 failed
    vikram-gateway    1,246 unit
    vikram-mcp           14 unit + 12 integration
    vikram-evolution    137 unit + 20 + 15 + 7 + 14
```

The workspace-wide check and test were **not** re-run.

---

## 1. Gateway (`crates/vikram-gateway`)

**Real status: implemented.** 81,949 lines, **26 `impl PlatformAdapter for …`** plus A2A's own
`A2aEngine` (JSON-RPC over `/a2a`, which is not an adapter trait impl), one file per platform plus
`dingtalk_stream.rs`, 1,246 tests. `vikram gateway` constructs all 27 from env credentials;
`PLATFORM_SPECS` in `gateway_config.rs` has exactly 27 entries and their names match the adapter
module names. `authorize_source` runs on every inbound event before a session exists.
`DeliveryLedger` (MAX_ATTEMPTS 3, 24h stale reclaim, `flood_not_before`) and `partial_overflow`
resume are real and tested.

**Structural finding the docs hid:** the crate has *no* `vikram-runtime` dependency — its
`Cargo.toml` says so explicitly and explains why. The runtime wiring (turn per event, session per
chat, media fetch, draft/reaction/card markers) lives in `crates/vikram-cli/src/gateway.rs`
(3,441 lines) and `gateway_config.rs` (1,768). Both docs said "wired" as if the crate did it.

**Second finding:** `registry.rs` (1,058 lines — lazy registration, deferred loaders, activation
predicates, `check_fn`/`ensure_deps_fn` split) has **zero callers** outside its own module. The CLI
hand-builds adapters. Consequence: a third-party platform cannot be added. The docs describe plugin
platforms as a plugin-host concern; nothing loads one.

### Claims deleted or corrected

| Claim (file:line before edit) | Reality |
|---|---|
| "Routes whose signatures are not implemented (Google Chat, Teams, QQ Bot) are deliberately not exposed rather than accepting unverified traffic." (`gateway-platforms.md` §Webhook ingress) | All three routes are registered (`gateway.rs` 1355/1410/1253) and verify. `jwt.rs` does RS256/ES256 over the compact JWS against the platform JWKS with aud/iss/exp; `/qqbot` verifies Ed25519 with `ring`. |
| "Verified end-to-end against a local Bot API double: `getUpdates` → runtime turn → `sendMessage`" | No such harness is in the tree. The 40 CLI gateway tests are marker/ledger unit tests. Downgraded to "manual verification at the time; not reproducible from the repo". |
| 27 per-platform test counts, every one too low (telegram "27" → 61, slack "19" → 69, teams "24" → 50 …) | Recomputed from `grep -c '#\[test\]\|#\[tokio::test\]'`. Table updated. |
| "All 27 adapters … ported and wired into `vikram gateway`" (`§Platform status`) | True, but the wiring is in the CLI crate, not the adapter crate. Qualified. |
| Module-map rows for `botloop.rs` ("max_events 20/300s, cooldown 600s"), `dead_targets.rs` ("forbidden\|not_found whole-chat skip"), `stream.rs`, `ts_prefix.rs`, `media.rs` ("128 MiB cache", "`MEDIA:` directive parser") (`gateway-port-plan.md`) | **None of these files exist.** Deleted and replaced with "not implemented". |
| "Config precedence: env > yaml > json > defaults, `_enabled_explicit` is load-bearing" | Env only: process env → `$VIKRAM_HOME/.env` → `gateway.json` toggles. No yaml, no json config, no `_enabled_explicit`. |
| "20 crates" | 23. |
| Invariants 3, 4, 7, 8 asserted as MUST-hold | 3/4/7/8 do not hold (no yaml precedence, no multiplex, streamed finals do create ledger rows, no silent-narration suppression). Marked individually. |
| `gateway_config.rs` listed as a `vikram-gateway` module | It is in `crates/vikram-cli/src/`. |

Also added: `vikram gateway list\|enable\|disable\|add\|check` exists (`GatewayAction`) — neither
doc mentioned the command surface that actually ships.

**Verdict: keep, trim the port plan.** `gateway-platforms.md` is the strongest doc in this cluster
and only needed corrections. `gateway-port-plan.md` is a historical plan whose module table was
half fiction; keep it as a port memo, but it should not be read as a status page.

---

## 2. Evolution (`crates/vikram-evolution`)

**Real status: implemented learning loop; most `self_*` engines dormant.**

Does it learn from real sessions today, and what does it change? **Yes, and by default almost
nothing visible.**

- `on_turn_end` (`vikram-runtime/src/learning.rs:823`, called from `turn.rs:3205`) records an
  `Experience` on every turn that used tools, failed, errored, or contained a detected correction.
- A heuristic reflector turns that into proposals (correction → `AddMemory`, failure →
  `RecordIssue`, reusable clean success → `CreateSkill`).
- **Default policy is `approval`** (`default_policy_str` → `"approval"`). Under it, nothing is
  applied: proposals queue in `~/.vikram/learning.json` for `vikram learning approve`.
- With `runtime:learning_memory_policy=auto`, correction-derived memory facts are written and
  recalled into later turns. Skills are never auto-created.
- Three same-signature verify failures raise a proposal (`REPEATED_VERIFY_FAILURES = 3`).
- The model-driven transcript review is **off** by default (`learning_review_every = 0`).
- The MAPE-K cycle can run on a timer, but `evolution.auto_cycle` defaults to `false`.

So the honest one-liner: *it records every qualifying turn and can improve remembered facts; it
never touches its own code, model, provider, permissions or skills without a human.*

### Claims deleted or corrected

`evolution.md` (the user-facing page) was the worst offender — it read as a capability list:

| Deleted claim | Reality |
|---|---|
| "`SelfAwarenessEngine`: … Vikram understands its actual architecture, capabilities, tools, providers, and limitations" | No caller. Provider status is hard-coded `Unknown`; the self-model is store tallies plus compiled-surface declarations, never a probe. |
| "`SelfConfigurationEngine`: independent management of models, providers, runtime settings, context budgets, agent configuration, and tool/MCP integrations" | Writes exactly three keys: `context:memory_budget_tokens`, `runtime:learning_memory_policy`, `runtime:learning_skill_policy`. Refuses the rest by design (`config_surface.rs`). |
| "`SelfDevelopmentEngine`: … source code modifications through a safe 14-stage lifecycle" | `modify_source_code` builds a `DevelopmentProject` record from a changeset string. No file is touched, no build runs, no branch exists. |
| "`SelfRecoveryEngine`: … automatic rollback" | Snapshots and drift detection are real; rollback records intent. |
| "Controlled self-modification with full lifecycle and rollback path" (Security) | No self-modification exists. |
| "Complete audit trail for all autonomous actions" | Proposal outcomes and staged records are logged. That is not the same claim. |
| Level 2 autonomy "modify source code, run tests" listed as granted | Not built. |
| "`crates/vikram-evolution/tests/lifecycle.rs` covers the 12 acceptance scenarios" | 15 tests, and not twelve named scenarios. |

`evolution-design.md` — retitled and marked **Scaffolding**, with an up-front status section.
Deleted: every reference to a **kernel** ("kernel's permission gates", "kernel's effect system",
"kernel's grant system") — *there is no kernel crate or module in this workspace*; "Use existing
`vikram-store`" — the crate depends on `rusqlite` directly and owns `evolution.db`; "AgentManager"
— renamed to `BotManager`; safety guarantee "Source code changes go through full lifecycle" and
"Every change has a rollback mechanism"; and the success-criteria list, which now carries a
pass/fail per item (3 pass, 2 partial, 7 fail).

`evolution-architecture.md` — was the accurate doc, but stale in three ways that made it *too
pessimistic*:

| Deleted claim | Reality |
|---|---|
| "`self_*` engines hold in-memory `Vec`s … a restart loses pending opportunities/executions" | Persisted to `engine_records` and reloaded on `Engine::open`. The real gap is callers, not storage. |
| "MAPE-K mutating cycle is never scheduled … nothing calls them on a timer" | `evolution.auto_cycle` (default off) runs one bounded `run_cycle` per `cycle_interval_hours`; `auto_benchmark` re-runs recorded benchmarks. |
| "`vikram evolution` — **read-only** inspection … every other mutation stays in `vikram learning`" | `cycle`, `benchmark`, `approve`, `reject` mutate, each behind `--yes`/confirmation. |
| "`StageRegistry::run` dispatches each point to exactly one handler" | It dispatches a chain with `StageOutcome::Pass` continuation; all-pass is a `StageError`. |
| Commit `3d69c5e` | `101895d`. Line citations were drifting by 100–300 lines (e.g. `on_turn_end` at :643 → :823, `retrieved_memory` at :1230 → :1427); replaced the worst with function names and added a "line numbers are indicative" note. |

`evolution-surface.md` — already the most honest doc in the repo, and it was right about nearly
everything. One wrong file attribution: hive lessons are recorded/injected in
`runtime.rs` `hive_run` (`HIVE_LESSON_CONTEXT = 3`), not `hive_chat.rs`.

**Verdict: keep all four, but split the roles.** `evolution-surface.md` is the source of truth;
`evolution.md` is now the user-facing summary; `evolution-architecture.md` is the engineering
walkthrough; `evolution-design.md` is explicitly the unimplemented vision and should never be
linked as a feature description. Do not add a fifth.

---

## 3. MCP (`crates/vikram-mcp`, 2,235 lines)

**Real status: implemented client + STDIO server; partial ecosystem.** 26 tests green.

Verified in code:

- **Transport: STDIO only.** Child process spawned with piped stdin/stdout, one JSON line per
  message. No HTTP, no SSE, no Streamable HTTP.
- **Auth: a shared token, not OAuth.** `auth_required` + `auth_token` gate every request
  including `initialize` (`-32001`); a config with `auth_required` and an empty token is refused
  before serving.
- **Schemas are passed through, not deferred.** `ToolInfo.input_schema: Value` keeps the server's
  JSON Schema verbatim; annotations are parsed best-effort.
- **Failure behaviour:** a `tools/list` failure fails that connection (a server you cannot
  enumerate is unusable); optional `resources/list` / `prompts/list` failures leave the connection
  up with zero of each; `connect_all` reports "N of M configured MCP servers failed to connect" and
  the rest stay usable; an `initialize` rejection kills the child; there is no reconnect loop.
- **Server side:** allowlist `approved_tools` with no default (empty approves nothing), and
  `vikram mcp serve` refuses to start with it empty.
- **Visibility:** Public is the default and `McpTool::run` enforces Private; a corrupt
  `mcp-visibility.json` refuses to reset Private marks to Public.

### Claims deleted or corrected

Few. `overview.md` opened with "VIKRAM includes a **complete** Model Context Protocol ecosystem" —
deleted "complete" and enumerated what is missing. The rest of the file, `architecture.md` and
`audit.md` were already honest (`audit.md` is a labelled historical baseline whose seven
"landed" items all check out).

**Verdict: keep all three.** `audit.md` earns its place as the record of what was false;
`architecture.md` is current; `overview.md` needed one adjective removed.

---

## 4. Modular platform, module SDK, plugins

**Real status: partial, and the interesting part is the gap between manifest and runtime.**

Counts, verified literally:

- **10 `StagePoint` variants** — `ContextBuild, MemoryRecall, ProviderRequest, ToolDispatch,
  ResultCommit, UserInput, ResponseCommit, TurnEnd, SessionLifecycle, AgentLifecycle`. Correct in
  every doc that states it.
- **14 `HookPoint`s** — `HookPoint::ALL: [HookPoint; 14]`, names match the docs exactly.
- **6 `OutboundVerb` variants** — Text, Media, Reaction, Poll, Card, Draft. 26 `PlatformAdapter`
  impls (A2A is an engine, not an adapter), of which 20 override `send_media`.
- **WASM tier executes, in-process, via `wasmi = "1"`** — not wasmtime, not a `component` model,
  no WASI. `WASM_FUEL_LIMIT = 50_000_000`, ABI v2 JSON-over-memory, host imports `vikram.log` and
  `vikram.read_resource` (path-confined). 931 lines, tested.

**The finding:** `plugin.json` accepts twelve `components` keys, and exactly three are read
anywhere — `hooks` (`hooks.rs:1089`), `stages` (`manifest.rs:149`), `wasm` (`wasm.rs:152`).
`tools`, `skills`, `agents`, `commands`, `mcp`, `providers`, `channels`, `services`, `ui` parse and
are inert. A plugin that declares `components.providers` changes nothing. `components.tools` is
also dead, though a *top-level* `tools` array does register through `tools/core.rs`.

### Claims deleted or corrected

| Claim | Reality |
|---|---|
| `modular-platform.md` gap #11: "poll/card/draft verbs are deliverable but nothing produces them yet (no real trigger); media is produced only from screenshot artifacts" | Wrong in the pessimistic direction. `gateway.rs` parses `POLL:`/`CARD:`/`DRAFT:`/`REACT:` markers out of allow-listed tool results and delivers them as ledgered verbs, with per-marker byte caps and tests. |
| Implied that all twelve `components` keys are functional | Nine are inert; documented explicitly now. |
| "WASM modules … no fs, no env, no network unless the host import is added later — currently none exists" | Accurate. Kept verbatim. |
| `module-sdk.md`'s "no network, no registry upload, no signature verification" | Accurate, and worth keeping as the first line. `pack` does shell out to the exact deterministic `tar` invocation documented. |

`plugins.md` was 25 lines and correct; it now also states what a manifest can and cannot change.

**Verdict: keep everything, but stop implying the `components` block is a capability matrix.**
`modular-platform.md` is a roadmap with honest gaps — its problem was listing twelve keys as if
they worked. `module-sdk.md` is the best author-facing doc here and should stay as-is in tone.

---

## 5. Rename doc

**Real status: implemented.** `BotManager`/`ManagedBot` in `bots.rs`, `HiveRosterManager`/
`HiveRosterId` in `hive_roster.rs`, `bots` table plus `save_bot`/`list_bots`, no `team.*` tool name
left in `crates/`.

### Claims deleted or corrected

- "`teams.json`→`hive-roster.json` (**legacy teams.json still read**)" — false. `hive_roster.rs`
  reads only `hive-roster.json`; there is no `teams.json` string anywhere in the tree.
- "`worker.rs` still accepts `"team"` as alias → Workflow (compat)" — there is no `worker.rs`;
  `JobMode` is `agent|script|workflow|delegate|maintenance` and has no `team` alias.
- "`agents` table → `bots` (**migration ran on live vikram.db**)" — checked the live DB: `bots`,
  `agents`, `teams`, `hive_rosters` and `hive_roster_members` all exist. The migration adds and
  copies; it does not drop. "Renamed" means the code reads the new tables.
- "`cargo test --workspace` all green" — not re-run; replaced with the checks actually executed.

**Verdict: keep.** It is a changelog, not a spec, and its value is the "kept intentionally"
section. Two of its completion claims were wishful.

---

## Cross-cutting observations

1. **The docs' failure mode is consistent: over-claiming on the outer surface, under-claiming in
   the internals.** `evolution.md` promised ten engines; `evolution-surface.md` told the truth.
   `gateway-platforms.md` was right about adapters and wrong about signature verification.
   `modular-platform.md` was right about counts and wrong about `components`.
2. **Counts were the reliable part.** Every "N StagePoints / HookPoints / adapters / verbs" claim
   checked out. Prose adjectives ("complete", "autonomous", "wired") were not.
3. **Two files claimed modules that do not exist** (`botloop.rs`, `dead_targets.rs`, plus
   `stream.rs`, `ts_prefix.rs`, `media.rs`, and a `kernel`). A grep for each filename would have
   caught all of them; that is the cheapest audit step available and it was skipped.
4. **Line-number citations rot silently.** `evolution-architecture.md` cited 20+ ranges that had
   moved by 100–300 lines. Function names survive; line numbers do not.
5. **The dormant-engine pattern needs one canonical table, not three.** It already exists —
   `evolution-surface.md`. The other evolution docs should link to it and stop restating it, which
   is where they drift.
