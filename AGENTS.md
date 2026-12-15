# AGENTS.md — Project Development Instructions

## Overview

Vikram CLI is a terminal AI runtime (Rust workspace). This file provides project-wide development instructions. Runtime Agent entity definitions are separate (see the `entities` tables in `crates/vikram-store`; per-entity `agents/` directories live under `$VIKRAM_HOME`, not in this repo).

## Architecture

See HARNESS.md for the full architecture.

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
  `kernel.db` (no migration from the old store).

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
- Known gaps (planner audit, `docs/v2/`): split-brain wiring in `vikram-os`
  (`VikramOsApp` vs lean `AppRuntime` — unify in Phase 2); dead `reflex`/`gum`/`pet`
  fields on `VikramOsApp` (constructed, never read); `vikram-policy` mandatory floor has
  no verified v2 equivalent yet — **do not delete `vikram-policy` until a floor-equivalence
  test exists**; **never delete `vikram-sandbox` or `vikram-codeindex`** (v2 depends on them).

### Refine/improve plan on this branch (Phases 1–4)

1. **Polish:** fix roadmap/spec drift, scoped `cargo fmt`, clippy `-D warnings` per crate,
   dead-field cleanup, mandatory-floor audit test.
2. **Unify wiring:** migrate every `vikram-os` command onto `VikramOsApp` (optional-provider
   path first so `doctor` still works without credentials), retire `AppRuntime`.
3. **Delete old trash in waves** (one commit, green build per wave; update `Dockerfile`,
   `install.sh`, release workflow in the wave that removes `vikram-cli`).
4. **Merge-readiness gate:** fmt check, clippy `-D warnings`, workspace tests
   (CI excludes `wavo`), doc build, `vikram-os doctor` smoke — then stop and report.
   Merging still needs the user's explicit go-ahead.

### Verification commands

```
cargo test -p vikram-kernel -p vikram-loop -p vikram-providers -p vikram-tools -p vikram-memory -p vikram-hive -p vikram-presence -p vikram-gateway-v2 -p vikram-tui-v2 -p vikram-os
cargo fmt -p vikram-tools -p vikram-tui-v2 -- --check
cargo clippy -p vikram-os --all-targets -- -D warnings
```

## Command Map & Run Environments (inventory — check before inventing commands)

### Binaries and commands

- **New binary `vikram-os`** (`crates/vikram-os/src/main.rs`): `tui`, `doctor` (must work
  without provider credentials), `run`, `chat`, `subagent`, `bot`, `hive`, `presence`,
  `dream`, `serve`, `web`, `acp`, `cron`, `init`, `completions`, plus subcommand groups
  `provider` (add/use/remove/auth/models/list), `memory` (list/search/forget),
  `approvals` (list/clear/revoke), `skills`, `plugins`, `mcp`, `usage`, `undo`.
- **Legacy binary `vikram`** (`crates/vikram-cli`): still built by `Dockerfile`,
  `install.sh`/`install.ps1`, and `.github/workflows/release.yml`. Update all three only in
  the Phase 3 wave that removes `vikram-cli` (`-p vikram-cli` → `-p vikram-os`).
- **Repo/CI commands** (`.github/workflows/ci.yml` is the contract): `cargo fmt --all --
  --check`, `cargo clippy --workspace --all-targets --all-features`,
  `cargo test --workspace --all-targets --exclude wavo`, `cargo doc --workspace --no-deps`,
  `cargo check --workspace`, `cargo build --workspace --locked`. Scripts: `scripts/mock-openai.py`
  (fake provider for `vikram-os run` smoke tests), `scripts/gateway-fidelity.sh`,
  `scripts/voice-smoke.sh` (legacy surfaces).
- **OpenCode harness (this project):** local-only full-access `opencode.jsonc` (gitignored,
  never commit); ECC specialized sub-agents for parallel lanes (`planner`, `rust-reviewer`,
  `security-reviewer`, `tdd-guide`, `code-reviewer`, etc. — read-only unless given disjoint
  files); this `AGENTS.md` is the persistent memory — update it in the same commit whenever a
  standing rule or verified state changes.

### Run environments — pick the right one, never improvise paid cloud

1. **Host native (default):** `cargo run -p vikram-os -- <command>` in this repo; state in
   `VIKRAM_HOME` (default `~/.vikram`). Use a temp `VIKRAM_HOME` for smoke tests.
2. **Vikram's own sandbox** (`crates/vikram-sandbox`, used by v2 tools at runtime — it does
   not sandbox the OpenCode agent itself): profiles `Off` / `Build` (toolchain + target
   writable) / `Strict` (default; workspace writable, network unshared, `$HOME` hidden).
   Policy decides *whether* a command may run; the sandbox shrinks what it can reach.
3. **Docker (local, verified available):** `Dockerfile` is multi-stage (rust 1.89 → debian
   slim, non-root `vikram` user, `VIKRAM_HOME=/data/vikram` volume, healthcheck via
   `--version`); `docker compose` mounts `./:/workspace` with a tty — headless use:
   `docker compose run --rm vikram chat "..."`. Note: the image still builds the **legacy**
   `vikram` binary until the Phase 3 wave switches it to `vikram-os`.
4. **Cloud = GitHub Actions only** (`ci.yml`, `release.yml` on branch pushes). There is **no**
   standing authorization to provision paid cloud servers, buy services, or spend money —
   never do that without the user's explicit instruction. Free CI on the v2 branch is the
   cloud path.
