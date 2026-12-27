# AGENTS.md — Project Development Instructions

## Overview

Vikram CLI is a terminal AI runtime (Rust workspace). This file provides project-wide development instructions. Runtime Agent entity definitions are separate (see the `entities` tables in `crates/vikram-store`; per-entity `agents/` directories live under `$VIKRAM_HOME`, not in this repo).

## Architecture

See HARNESS.md for the v1 architecture. v2 docs: `docs/v2/README.md` is the doc index and
status map, `docs/v2/00_ARCHITECTURE_A_TO_Z.md` is the as-built v2 architecture;
`docs/v2/01_AGENT_LOOP_SPEC.md` and `docs/v2/03_TOOLS_MCP_SKILLS_GATEWAY_SPEC.md` are
historical target specs (banners at top). `docs/architecture/VIKRAM-ARCHITECTURE-A2Z.md`
and `docs/redesign/00_MASTER_ARCHITECTURE_A2Z.md` are v1 baselines/proposals, also
bannered.

## Technology Stack

- Rust 2024 edition, rust-version 1.89
- tokio async runtime
- rusqlite (bundled SQLite)
- ratatui + crossterm TUI
- clap CLI
- OpenAI-compatible providers

## Coding Conventions

- Use existing patterns and module structure.
- No comments unless necessary.
- Tests in each crate's `#[cfg(test)]` modules.
- Run `cargo fmt`, `cargo clippy`, `cargo test --workspace` before finishing.

## Build Commands

```
cargo build --workspace
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets
```

## Testing Commands

```
cargo test --workspace
```

## Security Requirements

- Deny-first permissions; mandatory floor cannot be widened.
- User/profile/entity isolation.
- No secrets in Markdown files.
- Hive participants only get authorized shared context.

## Development Restrictions

- Do not introduce CLAUDE.md.
- Do not duplicate functionality; reuse existing components.
- Markdown files are context resources, not the database.

## Standing Instructions & Session Memory — READ EVERY SESSION

These rules persist. The user must never have to repeat them.

### Branch & merge rules (hard rules)

- All v2 work happens **only** on branch `v2/agent-loop-redesign`.
- **Never merge into `master`** (there is no `main` branch) without the user's explicit
  go-ahead in that moment (e.g. "merge now"). Authorization to commit/push the v2 branch
  is standing; authorization to merge/push `master` is not.
- Small conventional commits on the v2 branch (`feat(v2):`, `fix(v2):`, `docs(v2):`,
  `refactor(v2):`, `test(v2):`), each leaving the touched crates green. Pushing commits
  to `origin/v2/agent-loop-redesign` is pre-authorized; pushing anything else is not.
- Purpose of this branch (user's intent, made with the Antigravity agent): redesign
  Vikram CLI from scratch into one true AI agent, delete the old trash code in verified
  waves, and eventually replace `master` — only after the Phase 4 gates pass and the user
  decides the two user-visible breaks: binary rename `vikram` → `vikram-os`, and a fresh
  `kernel.db` (no migration from the old store). (Source note: the shipped binary is
  already `vikram` from package `vikram-os` — `[[bin]]` in
  `crates/vikram-os/Cargo.toml:9-11`; release/Docker/install already use it, so no
  rename is pending in source.)

### How to work with this user

- The user voice-types; messages may be broken English. Reply in **simple plain English,
  short sentences, answer first**. Do not ask the user to explain technical details —
  infer them from the repo, specs (`docs/v2/`), and sub-agent reports.
- Ask at most one focused question, and only for irreversible or user-owned decisions
  (merge to `master`, deleting old-crate waves, binary rename). Everything else: decide,
  do it, verify it, report it.
- Full-access autonomy is granted for this project: a local-only `opencode.jsonc` in the
  repo root allows all tools without prompts. It is excluded via `.git/info/exclude` —
  **never commit or push `opencode.jsonc`**.
- Use ECC workflow: launch specialized sub-agents in parallel for independent review
  lanes (rust-reviewer, security-reviewer, planner, tdd-guide), then the main agent
  implements the fixes, re-runs tests, and commits. Sub-agents are read-only unless
  given disjoint file ownership.

### Verified state at `706ec23` (re-verify before trusting)

- 10 new v2 crates committed and pushed: `vikram-kernel`, `vikram-loop`,
  `vikram-providers`, `vikram-tools`, `vikram-memory`, `vikram-hive`,
  `vikram-presence`, `vikram-gateway-v2`, `vikram-tui-v2`, `vikram-os`; plus `docs/v2/`.
  `master` unchanged at `54023a3`.
- `cargo check` (10 v2 crates): pass. `cargo test` (10 v2 crates): **325 passed, 0 failed**.
  `cargo clippy` (10 v2 crates, `--all-targets`): no warnings.
- `cargo fmt --check`: FAILS only in `vikram-tools/src/browser.rs` (6 hunks) and
  `vikram-tui-v2/src/{lib,render,viewport_gfx}.rs` (4 hunks). Fix scoped, not `--all`.
- Known gaps (planner audit, `docs/v2/`): dead `reflex`/`gum`/`pet`
  fields on `VikramOsApp` (constructed, never read); `vikram-policy` mandatory floor has
  no verified v2 equivalent yet — **do not delete `vikram-policy` until a floor-equivalence
  test exists**; **never delete `vikram-sandbox` or `vikram-codeindex`** (v2 depends on them).

### Verified state after intent/goal/LCM waves (2026-12-18, after `b56525f`)

- `656ee73`: when-to-use/skip intent guidance in the meta-tool descriptions (`plan.update`,
  `skill.create`, `memory.search/assert`, `cron.*`, `ticket.*`, `verify.run`, `shell.run`,
  `process.*`, `ask.user`, `skills.list/read`, `tools.search`, `lcm.expand`, `subagent.spawn`,
  `bot.run`) plus the system-prompt planning/memory/skill/ticket/delegation rules.
- `4ce4993`: durable goal contract wired live: `goal.set`/`goal.update` tools registered in
  `ToolRegistry::with_builtins`, GoalState persisted in the `goals` blackboard space, step budget
  consumed each step, active goal shown in volatile context, and `StopGate::GoalIncomplete`
  vetoes final replies until Satisfied + verification Passed (Failed/Abandoned release the turn).
- `3e5913d` (parallel session): `ReminderPolicy` bounds volatile reminder notes (8/step, 512 chars,
  dedupe); `10801df`: background tool ops routed through the coordinator notify.
- `d94c2c5`: `lcm.describe` + `lcm.grep` tools complete the LCM retrieval triad before
  `lcm.expand`, and open workspace tickets surface as a bounded turn-start resume reminder.
- Checks after these waves: `cargo test -p vikram-loop --lib --test loop_integration` (87 + 28),
  `cargo test -p vikram-os -p vikram-tools -p vikram-hive --lib` (2 + 89 + 101),
  `cargo clippy -p vikram-loop -p vikram-os -p vikram-tools -p vikram-hive --all-targets -- -D warnings`
  clean, rustfmt clean on touched files.
- Wave 4 critic verifier seam: `vikram-loop::CompletionCritic` + `CriticRequest`/`CriticVerdict`
  in `policy.rs`; a configured critic runs before `TurnOutcome::Completed` and a `Reject` records a
  veto + `StopVetoed { gate: "critic_rejected" }`. `vikram-hive::LoopCritic` adapts
  `AdversarialVerifier` (reviews `git diff HEAD` only when files were edited). Wired opt-in in
  `vikram-os` via `VIKRAM_CRITIC=1` (default off so no extra provider call or scripted-test drift).
- Goal surfacing: TUI `/inspect` gained a `Goals` runtime-inspector surface (7 surfaces total,
  ordered before `Memory` so the last-surface scroll contract holds) listing persisted goals from
  the `goals` space via `vikram_loop::goal::list_session_goals`; gateway ACP
  `vikram/session/goal/status` reports the persisted session goal when `AcpHandler::with_goal_store`
  is wired (done in `vikram-os acp`), and still returns unavailable when no goal exists.
- Session-resume hook (`SessionResumeHook` in `crates/vikram-os/src/app.rs`): on step 1 of every user
  prompt (both `open` and `coordinator_with` coordinators) extracts up to 6 non-stopword keywords
  (len >= 4) from the last user message, queries the knowledge graph (`query_at` top 3 facts,
  secret-scrubbed) and matches skills by name/description keywords, then pushes one compact
  `[Session Resume]` volatile-suffix note (<=500 chars, under the 512-char hook cap). Returns
  `Continue` when nothing matches and skips step > 1. Tests: keyword/stopword filter, skill
  matching, async hook with a temp `MemoryFabric`. `cli_e2e` core-tool count updated to 79
  (lcm.describe/lcm.grep/goal.set/goal.update).
- Task-intent layer (`crates/vikram-loop/src/intent.rs`): `TaskClass` (`question` / `trivial` /
  `standard` / `complex` / `durable`) from deterministic heuristics on the last user message
  (question markers without edit verbs, durable markers, complex markers/length/sentences,
  single-clause action => trivial). Turn start stores it on `TurnPolicyState.task_class`; the
  volatile suffix renders `[Task Class] <class> — <guidance>` (complex prompts say call
  `plan.update` before editing, durable say `goal.set`). Critic gating: the completion critic
  is skipped for `question` turns unless the turn edited files (`recently_edited_files`), so
  `VIKRAM_CRITIC=1` no longer pays for pure Q&A; other classes still run the critic. Tests:
  classifier unit tests + `loop_integration` `question_turn_skips_completion_critic_and_renders_task_class`
  and `complex_turn_renders_plan_guidance_and_runs_critic`.
- Checks after intent-layer commit: `cargo test -p vikram-loop --lib` (92),
  `cargo test -p vikram-loop --test loop_integration` (31), `cargo test -p vikram-os --lib` (92),
  `cargo test -p vikram-os --test cli_e2e` (31), `cargo test -p vikram-gateway-v2 --lib` (5),
  clippy `-D warnings` loop/os/tui-v2 all-targets clean, rustfmt clean.
- Intent/goal/LCM/critic waves (1–4) are now all implemented on this branch; remaining
  candidates are larger features from the inventory (voice, outbound platforms, session CLI
  flags/parity), not open items from this wave list.
- Wave A lifecycle hardening (2026-12-18, docs/v2/35): intent classifier word-boundary /
  filename-split / polite-prefix / wrapper-strip fixes + steer recompute; plan `expires_ms`
  TTL and turn-scoped `sync_plan_from_store` (dead `initial_plan`/`plan_incomplete` removed);
  goal gate fail-closed, veto cap never releases an active goal, `goal.set`
  `replace`+`expected_epoch` guard, goal tools `Mutating`, `Failed`/`Abandoned` release;
  critic receives turn `edited_paths` without compaction, `LoopCritic` scopes diff to edited
  paths + untracked files and tolerates git failures; `lcm.grep` match-context snippet +
  session scoping/bounds; verifier readonly registry matches its allowlist. Checks:
  `cargo test -p vikram-loop` (101 lib + 33 integration), `cargo test -p vikram-hive --lib`
  (2) + `--test hive_integration` (14), `cargo test -p vikram-tools --lib` (101) + plan
  persistence test, clippy `-D warnings` all-targets loop/hive/tools clean,
  `cargo check -p vikram-os --all-targets` clean, rustfmt clean on touched crates.
- Wave B1 structured intent + plan-required gate (2026-12-18): `intent.rs` adds
  `IntentAssessment { task_class, suggested_capabilities, plan_requirement, goal_expected }`
  + `classify_intent`; `TurnPolicyState.intent` via `apply_intent`; volatile `[Intent]` line;
  `StopGate::PlanRequired` vetoes a `Complex` turn until a plan checklist exists (also
  enforced in the veto cap, workers with `max_vetoes=0` stay ungated). Tests:
  `cargo test -p vikram-loop` (103 lib + 34 integration), clippy `-D warnings` loop all-targets
  clean, rustfmt clean. Docs 33 updated.
- Wave B2 unified session resume (2026-12-18): new `LoopHook::session_resume_sections`
  (memory/skills from the OS hook); loop builds one bounded `[Session Resume]` block on
  step 1 (hook sections + 3 newest open tickets + active goal + active plan, 1400-char cap,
  suppresses duplicate `[Active Goal]`/`[Active Plan]` lines while present); OS hook no
  longer emits its own `ModifyText` note. Checks: `cargo test -p vikram-loop` (103 lib +
  34 integration), `cargo test -p vikram-os --lib` (92), clippy `-D warnings` loop/os
  all-targets clean, rustfmt clean. Docs 34 updated.
- Wave B3 goal harness verification (2026-12-18): `goal.set` optional `check` command;
  `GoalState` persists `check` + `GoalVerificationProvenance` (`checker/check/passed/
  summary/checked_at_ms`); `GoalCheckRunner` trait in `vikram-loop::policy`,
  `CommandGoalCheckRunner` in `vikram-os/src/verify.rs` attached in both coordinator paths;
  `turn.rs::run_goal_check_if_needed` runs the check before the final-reply gate and records
  `record_harness_verification`; `mark_satisfied`/`GoalCompletionGate` require provenance
  for checked goals so self-report cannot satisfy; failed checks are not re-run until
  edited paths change. Tests: `cargo test -p vikram-loop` (105 lib + 35 integration),
  `cargo test -p vikram-os --lib` (92), clippy `-D warnings` loop/os all-targets clean.
  Docs 19 updated.
- Permission access-only model (2026-12-18): `ActionClass::Meta` + `action_class_for_tool`
  (`plan.*`/`goal.*`/`cron.*`/`ticket.*`/`memory.*` → Meta; `subagent.spawn`/`bot.run`/
  `hive.message` → Delegate); `PermissionPosture::judge` allows Meta and Delegate in every
  posture and judges only Read/Write/Shell (hardline still denies all). `StreamingToolExecutor`
  narrows a delegate call's lease to the parent posture's non-asking access set
  (`Plan`/`Unattended`/`Ask`/`AllowList`: read+meta+delegate tools, empty writable roots;
  `AcceptEdits`: read+write+meta+delegate; `Auto`/`Bypass`: all) so subagents/bots inherit
  the access boundary instead of silently getting Bypass access. Checks: `cargo test -p
  vikram-loop` (107 lib + 36 integration), `cargo test -p vikram-os --lib` (92), clippy
  `-D warnings` loop/os/hive all-targets clean. Docs 04 updated.
- Lifecycle CRUD completion (2026-12-18): `ticket.delete` (core, hard delete with
  find-first), `skill.delete` (core, workspace/user scope, symlink/lease guards),
  `memory.forget` (provider-gated, `BiTemporalStore::forget_fact` tombstones active KG
  edges preserving history), `cron.update` (provider-gated, edits schedule/prompt/enabled/
  bot_name, recomputes next_run, preserves run history), plus live skill rediscovery in
  `skills.list`/`skills.read` and `SessionResumeHook` (new/edited/deleted SKILL.md files
  appear without restart; quarantine filtering still applied). Core tool counts: 76
  vikram-tools (was 74) and 81 kernel-only `vikram-os`. Tests: `cargo test -p vikram-tools
  --lib` (104), `cargo test -p vikram-memory --lib` (10), `cargo test -p vikram-os --lib`
  (96), cli_e2e `doctor_registers_81_core_tools...` passes, clippy `-D warnings`
  loop/tools/memory/os all-targets clean. Docs 35 updated.
- Memory decay + skill activation (2026-12-18): KG query ordering multiplies confidence
  by age buckets (`<1d 1.0`, `<7d 0.85`, `<30d 0.6`, older `0.35`) for empty/FTS/LIKE
  paths; `SkillSummary.activation` (`auto`/`suggested`/`manual`, parsed from SKILL.md
  frontmatter; `skill.create` optional `activation`), shown by `skills.list`; resume hook
  skips `manual` skills and auto-loads one matched `auto` skill body (600-char cap).
  Tests: `cargo test -p vikram-tools --lib` (104), `cargo test -p vikram-memory --lib`
  (11), `cargo test -p vikram-os --lib` (97), clippy `-D warnings` all-targets clean.
  Docs 35 updated.
- Plan document + approve bridge (2026-12-18): `plan.update` accepts optional `document`
  (<=8000 chars) stored as a `plans`/`plan_doc` tuple (24h TTL) alongside the checklist;
  `turn.rs::sync_plan_from_store` loads the turn-scoped doc into
  `TurnPolicyState.plan_document`, render `[Plan Document]` (inside the step-1 resume note,
  or as its own volatile line), and `PlanRequired` is satisfied by steps or a document.
  TUI `/approve-plan` (`/approve_plan`) queues `AcceptEdits` when current posture is `Plan`
  (warns otherwise); `VikramOsApp::coordinator_with` now applies `permission_posture()` to
  new coordinators. Tests: `cargo test -p vikram-loop` (107 lib + 37 integration),
  `cargo test -p vikram-tools` (104 lib + 20 integration), `cargo test -p vikram-tui-v2 --lib`
  (90), `cargo test -p vikram-os --lib` (97), clippy `-D warnings` loop/tools/tui-v2/os
  all-targets clean. Docs 35 updated.
- Tool trigger guidance completed (2026-12-18): all remaining 61 `vikram-tools` core tool
  descriptions plus the 3 provider extras (`bot.list`, `hive.message`, `hive.status`) now
  state what they do + "Use when …; skip when …" (or use X instead), matching shell.run/
  plan.update/ticket.create. Descriptions only; no behavior/schema/tests changed. Tests:
  `cargo test -p vikram-tools` (104 lib + 20 integration), clippy `-D warnings` tools clean.
  Docs 35 updated.
- Eval-gated skill authoring (2026-12-18): provider-gated `skill.compile` in `vikram-os`
  (registration gated on `provider.is_some()`) requires non-empty `holdout_cases` and runs
  `MemoryFabric::compile_skill` + `ReplaySkillEvaluator` (static policy scan, deterministic
  replay, >=0.80 pass rate). Rejected writes nothing and returns `{admitted:false,reason}`;
  Admitted commits audit `skills/<name>/SKILL.md` to MemFS then delegates workspace/user
  persistence to `SkillCreateTool` (lease/approval errors propagate; MemFS audit entry is
  retained if delegation fails). `skills.list` remains the discovery path; runtime guidance
  and `skill.create` description point to `skill.compile` when holdout checks exist.
  Tests: `cargo test -p vikram-os --lib` (103), `skill_compile_is_provider_gated` e2e,
  `cargo test -p vikram-tools --lib` (104), clippy `-D warnings` os/tools all-targets clean.
  Docs 35 updated.
- Memory KG scope + TTL layer (2026-12-18): `KgFact` gains serde-defaulted `scope`
  ("global") and `expires_at_ms` (None); idempotent schema migration adds columns/indexes.
  New `assert_fact_scoped`, `query_at_scoped` (scope filter in all query paths + expiry
  filter against as_of), `forget_fact_scoped` (optional scope), `purge_expired` soft
  tombstone or hard delete with FTS cleanup (idempotent, actor-threaded), legacy methods
  unchanged. `Dreamer` Phase 4 soft-purges expired facts and reports counts;
  `MemoryFabric::sweep_expired`; `MemFs::delete_and_commit`/`delete_many_and_commit` keep
  git clean. Tests: `cargo test -p vikram-memory --lib` (20), clippy `-D warnings` memory
  all-targets clean. OS tools/resume scoped wiring still pending. Docs 35 updated.

### Refine/improve plan on this branch (Phases 1–4)

1. **Polish:** fix roadmap/spec drift, scoped `cargo fmt`, clippy `-D warnings` per crate,
   dead-field cleanup, mandatory-floor audit test.
2. **Unify wiring (done 2026-12-18):** every `vikram-os` command runs on `VikramOsApp`;
   `AppRuntime`/`RuntimeOptions`/`to_runtime()` are retired and kernel-only CRUD/doctor open
   `VikramOsApp::open_kernel_only` without provider credentials.
3. **Delete old trash in waves** (one commit, green build per wave; `Dockerfile`,
   `install.sh`, and the release workflow already build `-p vikram-os` — no
   `crates/vikram-cli` exists in source).
4. **Merge-readiness gate:** fmt check, clippy `-D warnings`, workspace tests
   (CI excludes `wavo`), doc build, `vikram-os doctor` smoke — then stop and report.
   Merging still needs the user's explicit go-ahead.

### Verification commands

```
cargo test -p vikram-kernel -p vikram-loop -p vikram-providers -p vikram-tools -p vikram-memory -p vikram-hive -p vikram-presence -p vikram-gateway-v2 -p vikram-tui-v2 -p vikram-os
cargo fmt -p vikram-tools -p vikram-tui-v2 -- --check
cargo clippy -p vikram-os --all-targets -- -D warnings
```

## Security Gate (from security review of `706ec23` — DO NOT VIOLATE)

Overall risk was rated HIGH. Criticals 1–4 and gates 5–8 below are fixed on
`v2/agent-loop-redesign` (with tests), but **do not wire to untrusted senders until an
independent re-test/review confirms the fixes**. Status:

1. **[Fixed v2, `a53b172`] Lease attenuation discarded:** `Submission` carries an optional
   lease; channel router attaches attenuated leases; coordinator intersects per turn and
   checks awakeable session ownership. Regression test covers untrusted write/execute denial.
2. **[Fixed v2, `a53b172`] Gateway unauthenticated by default:** bearer token required by
   default (serve/web generate ephemeral run token); loopback unauth is explicit opt-in;
   Host/Origin/Sec-Fetch-Site and JSON content-type checks added; peer IP threaded.
3. **[Fixed v2, `a53b172`] Forgeable approvals:** `/v2/submit` rejects
   Approve/ResolveAwakeable/AnswerAskUser/Shutdown; owner-only `/v2/approvals/resolve`;
   SSE requires session filter for non-owners and hides awakeable/approval/ask-user frames.
4. **[Fixed v2, `636b821`] Workspace auto-exec:** MCP config is home-only by default
   (workspace `.vikram/mcp.json` needs explicit VIKRAM_HOME trust marker); workspace Wasm
   plugins require pinned keys under `$VIKRAM_HOME/plugin-keys/` (no workspace self-trust).
5. **[Fixed v2, `bcbe457`] `db.query` bypass:** SQLite authorizer denies
   `READFILE`/`WRITEFILE`/`LOAD_EXTENSION`/`ATTACH`/`DETACH`/vtab/unsafe pragma and
   `pragma_*` table reads in both read and write modes (vikram-tools + runtime db tool).
6. **[Fixed v2, `4678524`] `bash_ast` bypasses:** redirect targets deny param/glob expansion;
   protected-path glob matching is stricter for dot/protected names; mutating/exec flags
   (`fd -x`, `rg --pre`, `sort -o`, `tree -o`, `git --output`) are denied/approval-gated;
   workspace-executing runners/builds (`make`, tests) classified as mutating.
7. **[Fixed v2, `d23374a`] Sandbox fails open:** non-`Off` profiles fail closed when no
   sandbox mechanism is enforced; enforced wrap path also clears/scrubs child env by default.
   (Legacy `vikram-runtime` spawn sites still need the same treatment.)
8. **[Fixed v2, `636b821` + existing web tools] Network lease ignored:** `web.fetch`/`web.search`
   already check `lease.allow_network`; HTTP MCP tool calls now also require network lease.
   MCP startup connect/initialize remains host-side (not a turn-lease path).

Positive notes from the same review (keep): `fs.rs` containment/protected paths,
`CapabilityLease::narrow()` monotonicity, webhook verification failing closed, gateway
non-loopback bind refusal without token, pattern redaction in bus/store, no real
hard-coded secrets (all `sk-…` hits are redaction-test fixtures).

## Command Map & Run Environments (inventory — check before inventing commands)

### Binaries and commands

- **Shipped binary `vikram`** (package `vikram-os`, `[[bin]] name = "vikram"` in
  `crates/vikram-os/Cargo.toml:9-11`; entry `crates/vikram-os/src/main.rs`): `tui`,
  `doctor` (must work without provider credentials), `run`, `chat`, `subagent`, `bot`,
  `hive`, `presence`, `dream`, `serve`, `web`, `acp`, `cron`, `init`, `completions`, plus
  subcommand groups `provider` (add/use/remove/auth/models/list), `memory`
  (list/search/forget), `approvals` (list/clear/revoke), `skills`, `plugins`, `mcp`,
  `usage`, `undo`. There is no `crates/vikram-cli` crate; `Dockerfile:13-15,29`,
  `install.sh`, and `.github/workflows/release.yml` already build `-p vikram-os` (release:
  8 targets, packaged renamed `vikram`); `install.ps1` installs the release `vikram.exe`
  (it does not build from source). The Phase 3 packaging switch is already done in source.
- **Repo/CI commands** (`.github/workflows/ci.yml` is the contract): `cargo fmt --all --
  --check`, `cargo clippy --workspace --all-targets --all-features`,
  `cargo test --workspace --all-targets --exclude wavo`, `cargo doc --workspace --no-deps`,
  `cargo check --workspace`, `cargo build --workspace --locked`. Scripts: `scripts/mock-openai.py`
  (fake provider for `vikram-os run` smoke tests), `scripts/gateway-fidelity.sh`,
  `scripts/voice-smoke.sh` (legacy surfaces).
- **OpenCode harness (this project):** local-only full-access `opencode.jsonc` (gitignored,
  never commit); this `AGENTS.md` is the persistent memory — update it in the same commit
  whenever a standing rule or verified state changes.
- **Always use specialized sub-agents to work (standing user rule — ALWAYS, no exceptions):**
  for every work unit, launch the right ECC sub-agent lanes in parallel first (`planner`,
  `rust-reviewer`, `security-reviewer`, `tdd-guide`, `code-reviewer`, `explore`, `architect`,
  `general`, etc. by task type; read-only unless a lane gets disjoint file ownership), then
  the main agent implements, verifies with tests, commits and pushes the **v2 branch only**.
  Never skip sub-agents because a task looks small — at minimum one specialist lane per task.

### Run environments — pick the right one, never improvise paid cloud

1. **Host native (default):** `cargo run -p vikram-os -- <command>` in this repo; state in
   `VIKRAM_HOME` (default `~/.vikram`). Use a temp `VIKRAM_HOME` for smoke tests.
   `--profile <name>` isolates `VIKRAM_HOME` to `~/.vikram-<name>` (global flag; conflicts
   with explicit `VIKRAM_HOME`, exit 3; kernel state still follows `--data-dir`). See
   `docs/v2/30_LOCAL_PROFILES.md`. `run` persists a redacted per-session report artifact
   readable via `sessions report <id>` (`docs/v2/31_SESSION_REPORTS.md`); `sessions export <id>
   --output <path>` writes a canonical secret-free JSON bundle (report/state/events/plans/
   transcript/tool receipts + duplicate diagnostics, symlink/unsafe-target refusal;
   `docs/v2/32_SESSION_EXPORT.md`). TUI `/doctor` and `/inspect` are wired in `vikram-os`
   via read-only doctor/runtime-inspector adapters (skills/hooks/MCP/cron/background
   tasks/memory).
2. **Vikram's own sandbox** (`crates/vikram-sandbox`, used by v2 tools at runtime — it does
   not sandbox the OpenCode agent itself): profiles `Off` / `Build` (toolchain + target
   writable) / `Strict` (default; workspace writable, network unshared, `$HOME` hidden).
   Policy decides *whether* a command may run; the sandbox shrinks what it can reach.
3. **Docker (local, verified available):** `Dockerfile` is multi-stage (rust 1.89 → debian
   slim, non-root `vikram` user, `VIKRAM_HOME=/data/vikram` volume, healthcheck via
   `--version`); `docker compose` mounts `./:/workspace` with a tty — headless use:
   `docker compose run --rm vikram chat "..."`. Note: the image already builds package
   `vikram-os` (`Dockerfile:13-15`) and installs the binary as `vikram`
   (`Dockerfile:29`).
4. **Cloud = GitHub Actions only** (`ci.yml`, `release.yml` on branch pushes). There is **no**
   standing authorization to provision paid cloud servers, buy services, or spend money —
   never do that without the user's explicit instruction. Free CI on the v2 branch is the
   cloud path.

## Comparative Redesign Mandate — Commands & Sandbox (standing user instruction)

The user cannot specify technical details, so the agent must do the comparison itself,
every time, before redesigning — never invent from imagination:

1. **Commands:** understand how the *old* `vikram-cli` commands work and how the *new*
   `vikram-os` commands work; compare both against **OpenCode** commands (CLI verbs, slash
   commands, sub-agents, permissions model — use the OpenCode docs/source of truth, e.g.
   opencode.ai/docs) and **Hermes** (verify what Hermes' command surface actually is from
   official sources first — do not fabricate). Then redesign/improve the v2 command surface
   (including the split-brain `VikramOsApp` vs `AppRuntime` wiring) and implement in v2.
2. **Sandbox:** compare *our* sandbox — old `vikram-sandbox` usage and the v2 tool layer
   (`shell.rs`, `process.rs`, `verify.rs`, `bash_ast`/capability policy) — against OpenCode's
   permission/sandbox model and Hermes', plus the legacy source. Fix/redesign gaps (start with
   Security Gate #7 fail-open and #8 network lease) and implement in the new v2 code.
3. **Features have vs missing:** maintain an evidence-based have/missing feature map (old
   Vikram vs v2 vs OpenCode vs Hermes) and implement the missing high-value features on the
   v2 branch in small tested commits. The user cannot enumerate features — derive the list
   from code, docs, and comparisons yourself; ask only for user-owned decisions.
4. Record every comparison's conclusion in this file (or `docs/v2/`) with sources, in the same
   commit as the implementation. External comparisons must cite real docs/code, never memory.

## Comparison Findings — Hermes, Sandbox, Features (verified sub-agent reports)

- **Hermes = NousResearch/hermes-agent** (verified from official repo/docs fetched by the
  research sub-agent; live-main docs, not version-pinned — treat as directional). Hermes:
  huge command surface (profiles, session lifecycle browse/export/prune/branch/rewind/handoff,
  skills hub+audit+curator, kanban boards, 25+ messaging platforms, `config`/`secrets`,
  `doctor`/`usage`/`backup`/`update`), `delegate_task` subagents, gateway-owned sessions.
  **Sandbox contrast is the key lesson:** Hermes' own SECURITY.md says only the OS is a real
  boundary vs an adversarial LLM — default local runs as host user with approval heuristics
  (smart/manual/off) + a hardline blocklist even under YOLO; containers skip command checks;
  whole-process Docker/OpenShell is the recommended posture. Copy-worthy Hermes ideas:
  deny-glob floor, per-context deny defaults for unattended runs, env name-filtering, SSRF
  guard with redirect re-validation, pairing/allowlists, session lifecycle + skills hub.
  Vikram-stronger-by-design (not yet by proof — Gates #1/#6/#7/#8 stay open): default Strict
  OS sandbox, per-caller capability leases, signed Wasm plugins, hive verified-merge integrator.
- **Sandbox comparison (ours vs OpenCode, from fetched opencode.ai/docs/permissions+config):**
  OpenCode has **no OS sandbox** — shell runs with full host authority, protection is
  permission rules/approvals only (last-match-wins, pattern-scoped approvals — copy that UX).
  Ours regressed vs the old code: old = policy fail-closed + sandbox fail-open-but-loud
  (notice in tool output, doctor warns, git env-scrubbed); new v2 = bash_ast fail-closed +
  sandbox fail-open-*and-quiet* + more unsandboxed spawners (most git tools,
  `CargoCheckRunner` incl. workspace `.vikram/verify.json`, MCP stdio spawn). Redesign order:
  P0 enforce-or-refuse + env scrub at tool layer + route every spawner through the gate;
  P1 pattern-scoped approvals + ordered rule engine (floor stays ours) + decouple lease
  network from sandbox profile + per-command `escalate`; P2 workspace-trust gate, doctor/
  `sandbox rules|env` parity, cache detection once. Keep our sandbox as backstop; adopt
  OpenCode's approval UX, not its host-authority shell.
- **Commands comparison (old 58 verbs vs new 23 vs OpenCode — from fetched opencode.ai/docs):**
  New-better: runnable `bot`, `subagent`, hive task-graph `run`, `presence`, `dream`, `serve`,
  one `provider` group, `undo` name, `mcp call`, signed-Wasm `plugins init/verify`,
  `--sandbox/--data-dir/--allow-code-mode` globals. Biggest gaps: **no `sessions` CLI at all**,
  no CLI `steer`, `run`/`chat` missing script parity (`--json/--session/--continue/--file/
  --verify-command`/stdin), `doctor` exits 1 without a provider and has no `--dry-run`,
  `run` timeout returns `Ok` (false pass), custom commands not expanded in the `chat` REPL,
  no `sandbox rules|env` inspect verb, no `config` group. OpenCode model worth borrowing:
  `session list/delete/export/import`, ` auth`, `stats`, `debug paths`, action-ID palette,
  file commands with `agent/model/subagent` fields. Order: finish collapsing split-brain
  (doctor/info commands via optional-provider `VikramOsApp`) → fix doctor/run exit semantics →
  `sessions` CLI → run flags → chat slash/help + custom-command expansion. Do **NOT** copy
  OpenCode's always-on shared service/`pair --remote`, `!shell` blocks in custom commands,
  custom-overrides-builtin, allow-`*` defaults, raw `api` verb, or npm plugin installs —
  each breaks our 7-posture permission method (hardline/lease/kernel-submission floors) security model.
- **Loop comparison (old `vikram-runtime` vs new `vikram-loop`):** old = single-owner
  sequential ReAct in a monolithic `run_turn` god-struct, tools after stream ends in conflict
  lanes, poll-based cancel (250 ms stream pass / 50 ms watcher), 5 stop gates with per-gate
  budgets, journal-replay persistence. New = session-actor explicit `StepTransition` state
  machine, **mid-stream** tool execution with lane gates + sibling shell abort, token-based
  out-of-band interrupt (zero polling), `PromptCacheGuard`, tiered LCM compaction, 4 stop
  gates with one shared budget, whole-transcript snapshot persistence. **Keep the new loop**
  (user decision). Proven bugs to fix test-first, small commits (loop caution applies):
  **B1** skipped verification counts as a verified pass (same as H1 — fix first);
  **B2** `turn_timeout` is only checked at loop top, so a stalled provider stream hangs a turn
  forever (add a stream-silence timeout like the old watchdog);
  **B3** one unparseable tool call fails the whole turn and loses the round (add a
  `ToolCallRejected` event like the old loop: answer that one call with an error, keep siblings).
  Uncertain — characterize with tests before any change: approval waits have no timeout,
  epoch fencing unenforced, queue backpressures at 64 and is non-durable, thinking text is
  ephemeral (no Anthropic signatures). Intentional keeps: mid-stream execution, sibling abort,
  actor interrupt, `max_steps` as hard wall, deterministic summarizer, effect-log replay.
- **Features have vs missing (evidence-based inventory):** have/partial core is real (74 tools,
  kernel/loop, hive integrator, cron, MCP client+server, inbound webhooks, codeindex reuse).
  Missing/partial priorities: voice (missing), desktop/companion (missing), outbound gateway
  platforms (23 of 28 lost, inbound only), evolution/learning (partial — Dreamer only),
  sessions CLI + users/profiles/entities (missing), skills install/trust (partial), packaging
  ships the `vikram-os`-built `vikram` binary (release.yml, 8 targets). Top-10 implement list lives in the feature
  inventory report; security items #1–#3 there are the same Gates above — do those first.

## Confinement Modes — approved design (2026-12-15, user decision)

Full design: `docs/v2/04_CONFINEMENT_MODES.md`. Summary the agent must not re-litigate:

- **User chose exactly three modes: `none`, `sandbox`, `docker`.** Flag `--confinement none|sandbox|docker`,
  default `sandbox`. `--sandbox strict|build|off` stays unchanged as the policy profile *inside*
  `sandbox` mode (additive, no existing invocation changes).
- **Two orthogonal axes:** execution (`none|sandbox|docker`) and approval (7 postures:
  `ask`, `accept edit`, `plan`, `auto`, `unattended`, `bypass`, `allow list`). Fully
  independent — neither implies the other, changing one never changes the other. Approval
  can only add a prompt, never widen confinement. Do not collapse them back into one flag.
- **Research basis (verified):** Docker and bubblewrap share the host kernel — a kernel escape
  affects both, so `docker` is not a categorical jump; its real gains are a separate rootfs,
  cgroup limits, and reproducibility. The only true jump is a second kernel (microVM/gVisor),
  which is out of scope. `chroot` is not a tier. Ubuntu 24.04 restricts unprivileged userns by
  default, so fail-closed must fire and explain itself.
- **Approved defaults:** refuse-and-explain when the mechanism is unavailable (never silent
  fallback); network off with per-tool lease; ship a default Docker image overridable via
  `--confinement-image`; Docker caps 2 GB / 2 CPUs / 256 pids.
- **Hardening baseline for `docker` mode:** `--cap-drop ALL`, `no-new-privileges`, non-root user,
  read-only root + tmpfs, `--network none`, never `--privileged`, never mount `docker.sock`,
  never host PID namespace.
- **Single-gate invariant:** every `Command::new` goes through the sandbox gate. The coverage
  test is **function-level** (`crates/vikram-os/tests/spawn_gate_coverage.rs`, `syn`-parsed);
  `PENDING_GATE` lists remaining debt by `path::fn` and fails when an entry goes stale. Gated:
  `shell`, `process`, all six git tools (one `run_git`), `tools/verify` git probes, `doc.read`,
  `os/verify` (`CargoCheckRunner`), `os/commands`, `os/mcp_client` stdio servers. Still ungated:
  `browser`, `computer`, `lsp`, `media`, `vikram-mcp/client.rs` (v1-only crate), `vikram-hive/{worktree,integrator}.rs`.
- **Stdio must be configured *after* `wrap_command*`.** The wrap rebuilds the `Command`
  (`rewrap`) and `std::process::Command` has no stdio getter, so `stdin`/`stdout`/`stderr` set
  before the wrap are silently dropped and the child inherits the runtime's descriptors. The
  failure is silent: a wrapped `unzip` exited 0 with an empty capture; a wrapped MCP server
  would have written to the terminal instead of its JSON-RPC pipe. `Command::output()` and
  `status()` mask it by forcing pipes — only manual `spawn()` + `.take()` exposes it.
  Enforced by `every_wrapped_command_configures_stdio_after_the_wrap`.
- **A relative workspace root must never reach `--bind`.** `--bind . .` resolves the destination
  inside the new root, rebinding `/` onto the workspace (`bwrap: execvp sh: No such file or
  directory`). `rules_for` and `push_bind` absolutise; `a_relative_workspace_root_never_rebinds_the_root`
  guards it.
- **A skipped verification is never a pass:** `VerifyRunner` `passed && skipped` vetoes the stop,
  and the hive `WorkspaceCheck` returns an error — a merge cannot be reported verified when no
  checker ran (it used to: `passed` alone was checked).
- **`strict` cannot build (D7):** it tmpfs-es `$HOME` and unshares the network, so rustup's
  `cargo`/`rustc`/registry and Go's cache are unreachable — empirically `bwrap: execvp cargo:
  No such file or directory`, while `python3`/`npx` still run. The verifier refuses before
  spawning and names `--sandbox build`; it never widens the profile silently. **Use
  `--sandbox build` for coding sessions, `strict` for untrusted commands.** A strict
  verification configuration refusal no longer burns stop-chain vetoes (`815901f`):
  `verification_config_refused` records the refusal as a policy miss rather than a failed
  verification; skipped verification still remains a veto.
- **TUI `/permissions` picker (2026-12-18):** `/permissions` (alias `/permission`) opens the
  seven postures (ask, accept edit, plan, auto, unattended, bypass, allow list) in the TUI, and
  `Tab` / `Shift+Tab` cycle them directly from the composer; confirming calls
  `SessionCoordinator::set_permissions` for the next turn and persists via
  `settings::persist_permissions`. `/status` shows the current posture; `/approvals` manages saved
  rules used by `allow list`. OpenCode V2 uses an ordered wildcard `action`/`resource`/`effect`
  ruleset with project-scoped saved allow patterns and per-agent defaults (no posture picker); the
  comparison and the decision to keep our seven postures are recorded in
  `docs/v2/04_CONFINEMENT_MODES.md` §3.6.
- **Thinking / reasoning axis implemented (2026-12-18):** `/thinking` (alias `/reasoning`) opens a six-mode picker (`default`, `off`, `low`, `medium`, `high`, `max`); `/thinking <value>` applies directly. Mode lives in `vikram-loop::ReasoningMode`, flows `TurnPolicyConfig` -> `StepParams` -> `CompletionRequest`, shared live via `SessionCoordinator::set_reasoning`, and persists in `config.json` key `thinking` (`vikram-os config set thinking`). Provider adapters map per model: OpenAI `reasoning_effort` (`off` -> `none`, `max` -> `high`), NVIDIA open-weight `chat_template_kwargs.enable_thinking`, Anthropic `thinking` disabled/enabled with `budget_tokens` derived from `max_tokens` (25/50/75/95%, >=1024, < max_tokens). `ctrl+o` remains display-only collapse of thinking blocks. OpenCode comparison recorded in `docs/v2/04_CONFINEMENT_MODES.md` §3.7.
- **Permission axis implemented (D8):** `crates/vikram-loop/src/permissions.rs` (7 postures,
  two-tier floor: `Hardline` refused even under `bypass`, `Destructive` asks unless the
  operator saved an answer; `auto safe` dropped into the floor). The executor judges before
  every tool call; `Ask` reuses the existing once/session/always flow. Settings mirror
  confinement: `permissions` key + `VIKRAM_PERMISSIONS` + `--permissions`, same precedence,
  invalid values are hard errors. `vikram-os setup` asks confinement then posture (`none` and
  `bypass` need the word typed back); first agent run asks whatever is unconfigured; non-TTY
  defaults (`sandbox` + `accept edit`) print a note and persist nothing. Headless worker
  turns (subagent/bot/verifier) run `bypass` internally — the spawn was already judged by the
  caller's posture. Approvals cover the **tool** for ordinary asks (v1 parity) but the
  **exact action** (`action_key = sha256(tool, canonical args)`) for the destructive floor:
  approving `git status` never silently approves `git push --force`, while a repeated
  `rm -rf build` does not re-ask. `always` persists both tuples (`approval_rule:{tool}` and
  `approval_rule:{tool}:{action}`); legacy tool-only tuples hydrate as tool-wide ordinary
  answers and never lift the destructive floor. The executor checks tool-wide approval only
  when `danger != Destructive`, both for initial pre-approval and the `ApprovalRequired`
  recovery path; exact-action approval always counts. Comparative verdicts: no
  sandbox→auto-approve coupling (Hermes container skip and Claude Code
  `autoAllowBashIfSandboxed` rejected by user decision); OpenCode has no confinement axis at
  all; Claude Code `plan` is a prompt contract, ours hard-denies.
- **Blocker:** real Docker integration testing needs `himanshu` in the `docker` group (sudo).

## Quality Gate (from rust review of `706ec23` — verdict was BLOCK)

Fix before merge-readiness, in order: **H1** skipped verification must not count as a verified
pass (`skipped` flag on `VerifyResult`; `os/verify.rs` + `loop/policy.rs`); **H2** bound every
subprocess capture (`.take(cap+1)`) and add timeouts (`tools/verify.rs`, standalone
`shell.rs`, hive `integrator.rs`/`worktree.rs` — a hanging check must not wedge `merge_lock`);
**H3** `bot.run`/`subagent.spawn` must return tool *errors* on non-`Completed` outcomes
(done for bot/hive tools — keep covered by tests); **H4** hive must not report
merged/completed for zero integrated changes and `hive run` CLI must exit non-zero on Reject;
**H5** collapse dual runtime wiring (same issue as Phase 2 unify). Scoped `cargo fmt` is done;
browser TLS `.expect` fallback (like `web.rs`) and `wait_until_loaded` timeout errors are the
next quick wins — do them with H2.

**Loop-change caution (standing user instruction):** the agent loop was intentionally
redesigned in v2 (6-stage `TurnLoop`, `SessionCoordinator` actor, `StreamingToolExecutor`
sibling-abort, `PromptCacheGuard`, evidence-gated `StopChain`). That design is deliberate —
do **not** revert, simplify, or restructure loop semantics casually while comparing with the
old loop. Treat old-vs-new loop differences as *intended until proven broken*: any loop change
needs a failing-test-first reproduction, all `vikram-loop` integration tests green after, and
a small single-purpose commit. When in doubt, leave the loop alone and report the concern.
**User decision:** use the NEW redesign loop (`vikram-loop`) in hive and bots — not the old
runtime loop. Bot/hive/subagent tools already execute via `execute_agent_turn` → `run_turn`;
all `vikram-os` commands now use `VikramOsApp` (runner paths use full wiring incl.
bot/hive/memory/cron/MCP/ask-user tools, coordinator, hooks, verify runner; CRUD/doctor
open kernel-only without credentials). Loop *shape* changes still need the caution above.
