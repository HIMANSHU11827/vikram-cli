# VIKRAM-OS v2: Roadmap & Cutover Checklist

> **Status:** Active plan and verified current state for `v2/agent-loop-redesign`
> (updated 2026-12-18).
> **As-built architecture:** [`00_ARCHITECTURE_A_TO_Z.md`](00_ARCHITECTURE_A_TO_Z.md).
> **Doc index:** [`README.md`](README.md).

---

## 1. Current state (2026-12-18)

* **Ten v2 crates landed:** `vikram-kernel`, `vikram-loop`, `vikram-providers`,
  `vikram-tools`, `vikram-memory`, `vikram-hive`, `vikram-presence`, `vikram-gateway-v2`,
  `vikram-tui-v2`, `vikram-os`, plus reused `vikram-sandbox` and `vikram-codeindex`.
* **Single wiring path:** every `vikram-os` command runs on `VikramOsApp`; `AppRuntime` /
  `RuntimeOptions` / `to_runtime()` are retired; CRUD and `doctor` open kernel-only without
  provider credentials.
* **Tests / gates (last verified on this branch):**
  * `vikram-loop`: 92 unit + 31 integration tests green.
  * `vikram-os`: 92 lib + 31 `cli_e2e` green.
  * `vikram-tui-v2`: 90 lib tests green. `vikram-gateway-v2`: lib green, ACP integration
    green.
  * `cargo clippy -p vikram-loop -p vikram-os -p vikram-tui-v2 --all-targets -- -D warnings`
    clean; rustfmt clean on the files touched by recent commits.
  * Known workspace fmt debt outside touched files: `crates/vikram-tools/src/browser.rs`
    and parts of `vikram-tui-v2` (fix scoped, not `--all`).
* **Legacy crates untouched:** `vikram-runtime`, `vikram-store`, `vikram-gateway`,
  `vikram-cli`, `vikram-tui`, etc. remain in the workspace and still ship in `Dockerfile`,
  `install.sh`/`install.ps1`, and `.github/workflows/release.yml` until the Phase 3 waves.
* **Mercury items landed since the original plan:** intent layer + critic seam + critic
  gating, durable goal contract wired end to end (tools, persistence, stop gate, TUI Goals
  surface, ACP status), LCM triad (`expand`/`describe`/`grep`) + ticket resume note,
  session-resume retrieval hook, TUI `/permissions` and `/thinking` pickers, ACP parity and
  namespaced extensions, atomic effect journal, append-only transcript tables (kernel-only),
  model-aware context budget (wired via `TurnPolicyConfig::model_context_window`),
  approval fingerprint broker, post-approval revalidation, canonical protected paths,
  foreground shell deadline/output cap, stream-JSON + exit taxonomy, session reports and
  export, local `--profile`.

---

## 2. Phase 1 — Kernel + Loop (DONE)

`vikram-kernel` (protocol, belief, capability, store with WAL writer thread + 7 core tables
+ transcript/session_state tables, event bus) and `vikram-loop` (`CompletionRequest`/
`Provider`, `Tool` + builtins + `ToolRegistry`, `StreamingToolExecutor`, `locks`,
`context` with `PromptCacheGuard` + LCM, `policy` with `StuckDetector`/`StopChain`/
`VerifyRunner`/critic, `permissions`, `goal`, `intent`, `coordinator`, `step`, `turn`).
Design records: `01_AGENT_LOOP_SPEC.md` (historical target; see banner) and docs 06–23.

## 3. Phase 2 — Providers, Tools, Multi-agent (DONE)

`vikram-providers` (OpenAI-compatible + Anthropic adapters, SSE, retries, routing),
`vikram-tools` (all builtins, code.execute batch DSL, bash AST, protected paths, approved
write targets, output spillover), `vikram-hive` (hives, bots, subagents, DAG, worktrees,
integrator, verifier, `LoopCritic`), `vikram-sandbox` (bubblewrap/Seatbelt/JobObjects,
fail-closed gate, env scrub). Design records: `03_..._SPEC.md` (historical target),
06–18, 26, 29, 33.

## 4. Phase 3 — Memory, Presence, Gateway, TUI, OS (DONE)

`vikram-memory` (bi-temporal KG, MemFS, dreamer, skill compiler), `vikram-presence`
(reflex/GUM/gate/talker/pet), `vikram-gateway-v2` (HTTP/SSE, `/mcp`, ACP, adapters, web UI),
`vikram-tui-v2` (queue, inspector, doctor, permissions/thinking pickers, render budget),
`vikram-os` (all commands on `VikramOsApp`, profiles, settings, reports, export, stream-JSON,
resume hook). Design records: 07, 09–12, 21–23, 25, 27, 29–32, 34.

---

## 5. Phase 4 — Delete legacy, harden, cut over (NOT STARTED)

### 5.1 Deletion waves (one green commit per wave)

1. Delete unreferenced legacy crates and their workspace entries.
2. Remove `vikram-cli` / `vikram-tui` / `vikram-gateway` / `vikram-runtime` /
   `vikram-store` and update `Dockerfile`, `install.sh`, `install.ps1`,
   `.github/workflows/release.yml` (`-p vikram-cli` → `-p vikram-os`) in the same wave.
3. Keep `vikram-sandbox` and `vikram-codeindex` (v2 depends on them). Do **not** delete
   `vikram-policy` until a mandatory-floor equivalence test exists for the v2 floor.

### 5.2 Hardening / known gaps before merge-readiness

- [ ] Independent security re-test of Security Gates #1–#8 before wiring untrusted senders
      (`AGENTS.md` lists the gate status and commits).
- [ ] Docker confinement backend (currently parses and fails closed by design; real daemon
      testing blocked on user membership in the `docker` group).
- [ ] Full Phase 4 gate: `cargo fmt --all -- --check`, `cargo clippy --workspace
      --all-targets -- -D warnings`, `cargo test --workspace --exclude wavo`,
      `cargo doc --workspace --no-deps`, `vikram-os doctor` smoke.
- [ ] Loop items marked "characterize with tests before changing": approval wait timeouts,
      epoch fencing enforcement, queue durability/backpressure, ephemeral thinking text
      (no Anthropic signature replay in v2 adapters).
- [ ] Quick wins noted in the quality gate: browser TLS `.expect` fallback and
      `wait_until_loaded` timeout error.
- [ ] Remove stale `AGENTS.md` spawn-gate list (as-built debt is only the v1-only
      `vikram-mcp` client).

### 5.3 User-owned decisions (ask, do not assume)

1. Binary rename `vikram` → `vikram-os`.
2. Fresh `kernel.db` with no migration from the v1 store.
3. Explicit go-ahead to merge into `master` (never push `master` without it).

---

## 6. Explicitly out of scope for this branch (target-only features)

Listed in [`00_ARCHITECTURE_A_TO_Z.md`](00_ARCHITECTURE_A_TO_Z.md) §11: `vikram-teams` crate,
`monty`/`rquickjs` Code Mode, `rmcp`/Streamable HTTP/OAuth MCP, A2A, WASI Component Model
plugins, Docker backend, voice/desktop inside `vikram-os`, outbound gateway platforms, full
append-only transcript wiring in loop/CLI.
