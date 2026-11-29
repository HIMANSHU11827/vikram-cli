# docs-core audit — claims checked against `101895d` (2026-11-27)

Scope: README.md, HARNESS.md, CONTINUE.md, REFINEMENT.md, and the 19 core `docs/*.md` pages listed
in the brief. Every claim in those files was matched to a source location; anything that could not
be matched was deleted or labelled unverified. No `.rs` file was touched, nothing was committed.

Method: `rg` for counts and identifiers, direct reads of `crates/vikram-runtime/src/{config,turn,
context,compaction,context_engine,workspace,rules,runtime,session,memory,titling}.rs`,
`crates/vikram-runtime/src/tools/{core,families,catalogue,fs,search,verify,relations}.rs`,
`crates/vikram-policy/src/lib.rs`, `crates/vikram-contracts/src/{policy,journal}.rs`,
`crates/vikram-store/src/lib.rs`, `crates/vikram-cli/src/{main,settings,voice,link,bench,dist,
companion}.rs`, `crates/vikram-gateway/src/{access,platforms}`, `crates/vikram-tui/src/{commands,
layout,app,input}.rs`, `crates/vikram-sandbox/src/lib.rs`, `crates/vikram-runtime/src/hooks.rs`,
`modules/*/plugin.json`. Counts came from `rg -c`, not memory.

## Claims deleted as false (per file)

### README.md
1. "41 slash commands" — the table has 42 entries; `/companion` was missing.
2. "4,357 `#[test]` annotations in 263 of its 327 Rust files (308k lines)" — actual 4,707
   annotations, 278 of 352 files, ~330k lines.
3. Tests badge "4300+" — replaced with the verified annotation count.
4. Crate list presented as complete — it omitted `vikram-cactus`, `vikram-cactus-sys`, `vikram-gpu`
   (23 workspace members).
5. `vikram companion --mode cursor --connect` shown with no value — `--connect` takes a URL.
6. "First run creates `~/.vikram/` with config, database, and journal" — the directory (0700) and DB
   are created; the config file is only written by `vikram config init`.
7. "Every mutating verb verifies the target exists before claiming success" — CLI verbs check, but
   only 45 keyed store mutators return `StoreError::NotFound`; the sweep is not provably complete.

### HARNESS.md
8. `vikram-voice` described as a "voice transport scaffold (helper-driven, no audio engines yet)" —
   it depends on `cpal`, vendored `wavo`, `hound` and `vikram-cactus`, and runs real ASR/TTS.
9. Crate list omitted `vikram-link`, `vikram-companion`, `vikram-companion-overlay`,
   `vikram-cactus`, `vikram-cactus-sys`, `vikram-gpu`.
10. Store description listed `agents`, `teams`, `team_members` tables; none exist (agents/bots are
    `bots` + `entities`, teams are `hive_rosters`/`hive_roster_members`).

### CONTINUE.md
11. "3,627 tests passing at local HEAD `189e4d7` … Architecture is production-grade" — stale hash,
    unverified count, puffery.
12. Phase B ("liveness states + `/sleep` `/wake`") listed as not done — it ships
    (`crates/vikram-daemon/src/presence.rs`, `daemon presence|sleep|doze|wake|quiet`).
13. Phase D described as pending acceptance — the voice transport is built and wired.
14. "verify now reports git changes but doesn't judge intent" — `ExpectationPolicy`
    (`expected_changes`, `expect`, `strict`) already compares declarations against git evidence.

### REFINEMENT.md
15. The per-batch log asserted states at commits that no longer resolve and could not be re-earned
    at HEAD; removed, with a pointer to `git log`. Specific stale claims: "DeliveryLedger … dead
    code", "context estimator anchor not cleared", "bots pane chips have no keyboard path", "shell
    timeout kills only the direct child" — all four are fixed in the current tree.

### docs/runtime.md
16. "Three named profiles — `Off`, `Build`, `Strict` (default)" — `SandboxSettings::default()`
    selects **Build**; only the enum's own `Default` is `Strict`.
17. "the kernel is no longer used" — there is no kernel crate at all; reworded.

### docs/concepts.md
18. "Every other table hangs off the user id, which is the isolation boundary" — the runtime memory
    table has no user column; sessions/entities do.
19. "Memory … Isolated per user/profile/entity in SQLite" — the memory table is one shared table
    separated by a free-form `scope` (the doc's own memory page says so).

### docs/cli.md
20. Command groups omitted `kanban`, `companion` and `tui`.
21. "`vikram daemon … sleep|doze|wake`" — `doze` is a TUI slash command; the CLI has
    `start|stop|restart|status|health|install|uninstall|enable|disable|reload|quiet|presence|sleep|wake`.
22. "MCP serve … refuses to start with an empty `approved_tools` list" — it starts and exposes
    nothing; only `auth_required` with an empty token fails validation.
23. Voice section omitted the Cactus engine and `voice model`, and overstated "local by default"
    without noting Cactus is off by default.
24. `vikram config set` "voice.* group" — voice is a separate `voice config set`; `config set`
    covers top-level, `context.*`, `search.*` and `companion`.

### docs/tools.md
25. `send` listed as a built-in — it is not registered and has no gate entry (it appeared only as a
    test plugin callable).
26. `build_check` / `test_run` implied as separate tools — they are gate aliases only.
27. Missing tools: `kanban.*`, `computer.*`, `tools.search`, `verify.status`, `worker.note`,
    `task`, `terminal`.
28. No mention of the 13-tool default surface or the family ceiling — added.

### docs/permissions.md
29. "Built-in defaults (reads allowed, workspace writes allowed, execute/network **ask**)" —
    Execute is **Allowed** by default; `security.ask_for_every_command` restores the ask posture.
30. "ask accumulates, allow sets flag" — within a tier an `ask` outranks an `allow`.
31. "Grants (`GrantSet`) are checked separately" — no `GrantSet` type exists; replaced with
    `CapabilityScope` and the `ApprovalTicket` path.

### docs/security.md
32. "landlock by profile" — Landlock is detected and reported but not applied; Windows has a
    Job-Objects stub that degrades to pass-through.
33. MCP-serve gap reworded to the actual behaviour (empty allowlist exposes nothing; no per-client
    scopes).

### docs/sessions.md
34. "`/retitle` is the only way back" — no `/retitle` command exists in the TUI; `/rename` is the
    interface path and `retitle_session(force)` is a handle API.

### docs/session-workspace.md
35. "`vikram session list|new|…`" — the command is `vikram sessions`.
36. "auto-titling … is **not** implemented" — implemented (`titling.rs`, background model call
    capped at 24 output tokens, offline fallback, `PRAGMA user_version`-gated migration).
37. "FTS5 conversation search … not implemented (journal LIKE scan)" — `session_fts` exists and is
    the primary path, with LIKE as fallback.
38. "sessions.rs … (7 tests)" — 19.
39. "Deleting a session removes … its home-directory session folder" — only store rows are
    cascaded; the on-disk folder and spool are not removed.
40. TUI "files/projects panels" — `/files` exists; there is no project or workspace panel.

### docs/CONTEXT_COMPACTION.md
41. "**Zero usable budget is a trigger, not silence** … folding runs" — `should_compact` returns
    `false` when `usable == 0`.
42. Old text omitted the merge of the previous checkpoint, the 15% progress rule and the
    `summary_ceiling` clamp; added from code.

### docs/TOKEN_MANAGEMENT.md
43. "starts from `vikram_kernel::TokenMeter::estimate`" — no `vikram_kernel`; `TokenEstimator` has
    its own structural estimator plus a calibrated ratio.

### docs/memory.md
44. "Isolated per user/profile/entity in SQLite" — one shared `memory` table, free-form `scope`,
    no user column.
45. "`retrieved_memory` confines `recall_terms`" — it calls `hybrid_recall`.

### docs/MEMORY_INTEGRATION.md
46. "Matching is done with parameterized `LIKE` clauses" — primary path is BM25 over FTS5; LIKE is
    the fallback.
47. "`retrieved_memory` … `recall_terms`" — it uses `hybrid_recall(terms, scopes, 8, …)`.

### docs/store.md
48. Tables "agents, teams, team_members" — do not exist.
49. Row types "`AgentRow`, `TeamRow`" — do not exist.
50. "`sessions.rs`, `tickets.rs` (6 + 6 = 12 tests)" — 19 + 6 = 25.
51. Table list was missing `bots`, `hive_rosters`, `hive_roster_members`, `session_compaction`,
    `usage`, `relations`, `relation_facts`, `workers`, `kanban_cards`.

### docs/tui.md
52. Slash table had 41 rows — `/companion` (alias `/sphere`) missing.
53. Layout table said composer "1–8" and omitted the status row — actual `(lines+2).clamp(3, 10)`
    plus a 1-row status region; panes need ≥4 main rows and <16 total rows is "compact".

### docs/hooks.md
54. "evaluates them at **five** points" and "There is deliberately no `turn_end` point" — there are
    14 points and `turn_end` is one of them.
55. Effect/point matrix was wrong (e.g. `append_result`/`set_ok` are `tool_result` only,
    `arguments_set` is `tool_call` only, `max_output_tokens` is `model_request` only).
56. Permission mapping stated as one rule; tool-surface points (incl. `memory_recall`/`memory_write`)
    need `tools`, the rest `agents`, and process/wasm need `process` or `network`.

### docs/roadmap.md
57. "16 crates, ~172k lines of Rust, 2,523 tests passing" — 23 crates, ~330k lines, 4,707
    annotations (pass/fail not asserted).
58. "27 messaging platforms wired" — 28 platform modules.
59. "Reactions … 5 done" — 6 adapters implement `react`.
60. Invented benchmarks "chunker now linear, ~0.26 ms/64 KiB" and "memory.recall (~0.72 ms)" —
    no reproducible measurement in the repo; deleted.
61. Status flips substantiated in code: CI matrix exists, delivery ledger is wired, ACP handlers are
    workspace-confined, TUI markdown rendering landed.

### docs/CONTEXT_MANAGEMENT.md
62. The four-step assembly order was incomplete and misplaced memory; replaced with the actual
    13-block prefix order plus the trailing `[clock]` message. Absolute `file:///` links replaced
    with relative paths.

### docs/CHECKPOINT_AND_RECOVERY.md
63. "Deletion cascades: removing a session removes … spool" — the store cascade removes rows only;
    the spool directory and session folder are left behind.

## Behaviour added to docs after verification (previously undocumented)

- Family admission: 13-tool `Core` default, `MAX_TOOLS = 40`, `MAX_SCHEMA_TOKENS = 4000`,
  `tools.search` discovery and sticky activation (`tools/families.rs`, `tools/core.rs`,
  `tools/catalogue.rs`).
- Ask-mode default: in-workspace Execute allowed, command denylist always prompts and is denied in
  `unattended`, read-only network allowed, `security.ask_for_every_command`, `security.allow_push`.
- Verification veto bounded by `verification_nudge_limit` (3), only after an edit with no passing
  evidence since it, with a 1-nudge budget when the workspace reports no check exists.
- `fs.read` numbered output with `offset`/`limit`/2000-line default; `fs.edit` whitespace-tolerant
  retry with ambiguity reporting; `search.text` ripgrep-backed with `is_regex`/`glob`/`context_lines`;
  `verify` stack detection across Cargo/npm/Python/Go/Make.
- Compaction: previous-checkpoint merge, `usable/8` summary ceiling clamped `800..=12_000`, ≥15%
  freed required, zero-usable-budget is a non-trigger.
- Thinking: Anthropic `thinking.budget_tokens` + signature replay; OpenAI-compatible
  `reasoning_effort` only for o1/o3/o4/gpt-5; config keys `thinking_budget_tokens`,
  `thinking_effort`.
- Prompt shape: `[environment]` block and separate trailing `[clock]` message.
- Presence/liveness: `awake`/`dozing`/`asleep` + `/sleep` `/doze` `/wake` and daemon verbs.

## Could not verify (labelled in docs, not asserted)

- Test pass/fail and clippy cleanliness: the suite was not run. Docs state annotation counts only.
- Windows runtime behaviour (PTY default, plugin runners, Job-Objects sandbox): the code paths
  exist, but nothing was executed on a Windows host.
- Per-adapter delivery behaviour beyond method presence: counts come from which adapters override
  `send_media`/`send_card`/`react`/`send_poll`/`send_draft`, not from live platform calls.
- Exact built-in tool total beyond the pinned test: I enumerated 118 names from spec constructors
  plus 6 `s.name` overrides; the pinned assertion (125) is quoted as the authoritative total rather
  than re-derived.
