# Planning surface and install docs — verification report

Verified against `101895d` on 2026-11-27. Tree measured at **23 crates + 1 implicit member
(`vendor/wavo`), 352 Rust files, 330,187 lines**. `target/` measured at **156 GB** (147 GB `debug`,
9 GB `release`).

Two jobs: (1) make the planning docs say which parts shipped, without rewriting their intent;
(2) make the install/deployment docs match the artefacts they describe.

---

## Part 1 — Plans

Every file got a status block at the top. **No content was deleted and no file was moved.**
Nothing qualified as "fully superseded but still referenced": the only candidate,
`2026-11-22-companion-upgrade-plan.md`, had one inbound reference and its task history is still the
record of how the work was sequenced, so it stayed in place with a "fully absorbed" header. A
`docs/archive/` directory would have added a second location to keep honest for no reader benefit.

Inbound links before the change (checked with `grep -rn` across the repo, target/ excluded):

| file | inbound refs |
|---|---|
| `2026-11-22-harness-redesign.md` | 0 |
| `2026-11-22-learning-upgrade.md` | 0 |
| `2026-11-22-voice-upgrade.md` | 2 |
| `2026-11-22-companion-upgrade-design.md` | 1 |
| `2026-11-22-companion-upgrade-plan.md` | 1 |
| `2026-11-23-companion-build-plan.md` | 5 |
| `2026-11-23-companion-capabilities.md` | 2 |
| `IMPLEMENTATION_PLAN.md` | 0 |
| `IMPLEMENTATION_REPORT.md` | 0 |
| `VIKRAM_COMPLETE_REPAIR_ROADMAP.md` | 3 (all inside `docs/audit/`) |

### What shipped, per file

| file | status label | shipped (verified in code) | not shipped |
|---|---|---|---|
| `docs/plans/2026-11-22-harness-redesign.md` | historical design | `WORK_CONTRACT` (`turn.rs:790`); model-written compaction + fallback (`compaction.rs` `compact_with_summarizer`, `FoldSource::Model`, `DEGRADED_NOTE`); `StopSignal` (`turn.rs:92`); concurrent pipe drain (`verification.rs` `PipeReader`); `ApprovalPrompt.preview` (`types.rs:302`); MCP annotations (`vikram-mcp/src/client.rs` `parse_annotations`); paged `fs.read` (`tools/fs.rs` `read_window`); every-directory AGENTS.md ladder (`context.rs:412`); orchestrator (`orchestrator.rs` + `worker_store.rs`); claim-vs-diff (`turn.rs`); Anthropic prompt caching (11 `cache_control`) | P0-2 only half (truncation is head+tail 15k/4k, but tools call `truncated()` before `spool_output`); OpenAI prompt caching (0); P1-4 build-capable sandbox; P1-9 true turn resume; P1-10 tool-surface gating; all of P2 |
| `docs/plans/2026-11-22-learning-upgrade.md` | historical design | dialectic persistence (`dialectic.rs` `persist_to`/`persist_to_scope`, `InsightKind::Tone`); presence (`vikram-daemon/src/presence.rs`); measured routing (`routing.rs` `score_models`/`best_model`); orchestrator; claim-vs-diff; `vikram learning undo`; retention wired (`runtime.rs:2748` + store open) | policy self-edit on a held-out set (no `policy_trials` equivalent); scheduled per-memory forgetting (`LayeredMemory::forget` has no caller); per-agent learning state; `OptimizationEngine`, `SelfConfigurationEngine::{apply_change,rollback_change}`, `SelfDevelopmentEngine::integrate_change` still refusing/process-local |
| `docs/plans/2026-11-22-voice-upgrade.md` | historical design | `stt_enabled`/`tts_enabled` + `VoiceError::SttDisabled`; `voice config show\|path\|set`; interruptible reply (cancel token + `hush`); live captions (`listen_live`); `tts_language` voice picking; cloud STT/TTS seam | V1 early stop, V2 endpointing, V3 pre-roll, V5/V6 barge-in + AEC (zero `barge`/`aec` hits), V9 wake word (no `wake.rs`), V11 speaker ID, V12 `vikram voice calibrate` (absent), V16 spoken approvals, V19 hot-plug |
| `docs/plans/2026-11-22-companion-upgrade-design.md` | historical design (design of record) | orchestrator with typed briefs/scope/trust; presence identity + liveness + TUI `/presence` `/sleep` `/doze` `/wake`; relationship model (`relations`, `relation_facts`, `projects` + `known_relations`); claim-vs-diff; daemon event triggers; arc-reactor glyph + team HUD (partly); `vikram-companion` + `vikram-companion-overlay` | Step 0 premise obsolete (tree clean, 23 crates); artifact-store handoffs only partly; `vikram-ui` PWA; plugin-marketplace signing; WASM prompts; Windows/Termux isolation |
| `docs/plans/2026-11-22-companion-upgrade-plan.md` | historical execution plan — fully absorbed | Task 0 (voice crate in workspace), Task 1 (`spawn_worker`, briefs, scope denial, trust narrowing), Task 2 (presence, relationship model, semantic verification), Task 3 (glyph + HUD, partly), Task 4 (daemon triggers) | nothing still open here; open work moved to the build plan and the ledger |
| `docs/plans/2026-11-23-companion-build-plan.md` | implemented (work order, current) | P1.1-P1.3, P2.4-P2.6, P3.7-P3.9, P4.10-P4.12, P5.13-P5.16, P6.18, Cycle 2-5 (`likely_next_step`, `HostProfile`/`machine_line`, `worker.resume`/`resume_partial_turn`, `project_disk_fill`, `configure_integrity_watch`, `routing::best_model`, `vikram workers`, `vikram evolution trial`, `embed.rs`) — each named test located | P6.17 `▲ degraded` and its test `the_status_glyph_follows_liveness` (already labelled partial by the file) |
| `docs/plans/2026-11-23-companion-capabilities.md` | implemented (ledger, current) | all `have`/`partial` evidence symbols located, including `tools/{doc,research,terminal,system,db,deploy,threat,cross_check,worker_note}.rs`, `worker_store.rs`, `vikram-evolution/src/{routing,self_trial,mapek}.rs` | unchanged `missing`/`never` rows (14, 18-19, 21-24, 58-60, 71-74, 78-79, 81-82, 84); one stale test name in row 41 |
| `docs/IMPLEMENTATION_PLAN.md` | design only — parked | none of the 210 items as specified; adjacent real parts: store/journal, daemon (`daemon_*`), memory, hive/bots, voice, presence, orchestrator, TUI, gateway | sensing layers (phases 1-4), context model, standing intents, initiative evaluation, per-tool authority tiers, kill switch/audit replay, vault, calibrated confidence, leader election. No `findings`/`actions`/`now` tables exist (store tables are sessions/journal/memory/teams/hive/workers/tickets/kanban) |
| `docs/IMPLEMENTATION_REPORT.md` | implemented (historical record) | `context_engine.rs`, `compaction.rs`, `spill.rs` + `output.read`, `memory.rs`, `memory_files.rs`, `embed.rs`, `turn.rs`, `verification.rs`; `usage`/`session_compaction`/`workers` tables | its own listed limitations remain (per-turn not per-request usage rows, host-scoped memory only, no usage graph). Test counts are the 2026-11 run (459 → now 1,150+ `vikram-runtime` lib tests) |
| `docs/VIKRAM_COMPLETE_REPAIR_ROADMAP.md` | historical progress log (partial) | the four §2 repairs; retention now wired | durable mid-turn resume; Windows/Termux isolation; MCP still hand-rolled. Crate/LOC counts (10 crates, 64k lines) are now 23 crates / 330k lines — off by ~5× on lines and 2.3× on crates |

### Drift found while verifying (left in the body, called out in the header)

- `companion-capabilities.md` row 41 cites `an_unverified_turn_gets_one_more_round_to_verify`; the
  test in the tree is `an_unverified_turn_is_told_to_verify_before_it_may_finish`.
- `learning-upgrade.md` §2c says journal pruning is bench-only; `prune_retention`/`prune_journal`
  now run at store open and from `runtime.rs:2748`.
- `harness-redesign.md` §1.4/§1.9 describe `fs.read` (path only) and prompt caching (none) — both
  changed: paged reads exist, Anthropic caching exists.
- `IMPLEMENTATION_PLAN.md` §9.2 says voice is "Minimal — TUI text, speech in/out missing" and fleet
  "Partial"; both are built.

---

## Part 2 — Install and deployment docs

### Errors found and corrected

| # | file | wrong instruction | reality |
|---|---|---|---|
| 1 | `docs/install.md` | the page never mentions `install.sh`; states "`cargo install` from this repository is the supported path today" | `install.sh` is the shipped server installer (service user, systemd units, tmpfiles, idempotent). Both paths are now documented, with what each does |
| 2 | `docs/install.md` | "~200 MB for the binary" | `target/release/vikram` is **41 MB** |
| 3 | `docs/install.md` | "~2 GB free disk for the build" | `target/` in a working tree of this repo measured **156 GB** (147 GB debug). Doc now says budget 10 GB and never build the workspace casually |
| 4 | `docs/install.md`, `docs/termux.md`, `docs/vm.md` | `cargo build --release` at the repo root | builds all 24 members, including the Wayland overlay and GPU voice stack. All three now say `-p vikram-cli` |
| 5 | `docs/install.md` | no mention of `vendor/wavo` | it is a committed path dependency of `crates/vikram-voice`; a build without it fails at manifest load. Added to requirements + troubleshooting |
| 6 | `docs/install.md`, `docs/termux.md` | no mention of model downloads | `models/` is gitignored; `whisper-base.en` Q8_0 (~80 MB) downloads on first utterance |
| 7 | `docs/docker.md` | `docker build -t vikram:latest .` | **does not work.** The Dockerfile copies only `Cargo.toml`, `Cargo.lock`, `crates/`; `vikram-voice` depends on `../../vendor/wavo`. Reproduced outside Docker with the same file set: cargo exits 101 with `failed to read .../vendor/wavo/Cargo.toml`. Documented the one-line fix (`COPY vendor ./vendor`) and why `.dockerignore` already allows it |
| 8 | `docs/docker.md` (and a `Dockerfile` comment I may not edit) | `docker run ... vikram chat "..."` | entrypoint is `tini -- vikram` with empty `CMD`, so repeating `vikram` runs `vikram vikram chat`. Doc now shows the correct form |
| 9 | `docs/kubernetes.md` | "The pod runs the interactive TUI. Attach with: `kubectl exec -it deploy/vikram -- vikram`" | the deployment runs `vikram daemon start --foreground`; a bare TUI would crash-loop. Rewritten: daemon, then exec for a session |
| 10 | `docs/kubernetes.md` | apply list only `namespace/configmap/pvc/deployment` | omitted the image build/load prerequisite and `kubectl apply -k k8s/`; worse, applying via kustomize includes `secret.yaml` with `OPENAI_API_KEY: REPLACE_ME`, which **overwrites a real out-of-band key**. Warning added |
| 11 | `docs/kubernetes.md` | no verification, no config-on-PVC note | added `daemon status/health`, `cat /data/vikram/config.json`, and the "ConfigMap edits do not reach a running pod" rule |
| 12 | `docs/vm.md` | `curl -fsSL https://example.invalid/vikram-install.sh -o install.sh && sudo sh install.sh` | placeholder URL, dead by construction — and a lone `install.sh` **cannot** work: it needs `packaging/systemd/` beside it and dies with `packaging/systemd not found next to this script`. Replaced with the repo-based install and `--bin` |
| 13 | `docs/vm.md` cloud-init | downloads `vikram-x86_64-unknown-linux-gnu.tar.gz` then `install -m 0644 /opt/vikram/packaging/systemd/...` | no release archives are published, and a tarball built by `install.sh --from` contains only the binary — the packaging files would not be there. Replaced with clone + `cargo build -p vikram-cli` + `install.sh --bin` |
| 14 | `docs/vm.md` | starts the service without mentioning a provider key | `systemd-tmpfiles` creates `/etc/vikram/vikram.env` empty; the daemon starts and every turn fails. Key step moved before `systemctl enable --now` |
| 15 | `docs/vm.md` | implied the shipped unit gives bubblewrap isolation | the unit sets `NoNewPrivileges=true`, `bwrap_available()` only checks `bwrap --version`, so wrapped commands fail with bwrap's own error; and Landlock is detected but **not enforced** ("no enforcing wrapper is shipped"). Documented as fail-closed breakage, with the user-service alternative |
| 16 | `docs/vm.md` | no statement that `install.sh` never builds | added: it installs, it does not compile |
| 17 | `docs/termux.md` | "the standard Rust toolchain produces a working binary" (implying a root `cargo build`) | workspace build pulls in members Android cannot use. Also added: Android is `target_os = "android"`, so the overlay and desktop helpers are absent, `install.sh` is useless there, and the unit tests were not run on a device |
| 18 | `docs/development/testing-strategy.md` | implied the §8 command set (`nextest`, `insta --check`, `clippy -D warnings`) is what runs | §0 now states the real commands, the 156 GB `target/`, the 24-member workspace, and that CI (not §8) is the gate |
| 19 | `docs/development/testing-strategy.md` | (briefed as) "workspace clippy needs `--no-deps` because `vendor/wavo` has two third-party lints" | **`--no-deps` does not exclude a workspace member.** `vendor/wavo` is a path dep inside the workspace root, so cargo reports **24** members; clippy lints it. The flag that works is `--exclude wavo`. Documented that, with `--no-deps` noted as redundant for single-package runs |
| 20 | `docs/install.md` | `vikram config init` presented as the way to configure | it exists and writes `config.json`, but does not prompt for a key. Clarified |
| 21 | all four install docs | repo URL | `git remote -v` is `HIMANSHU11827/vikram-cli` — the docs were right. `Cargo.toml`'s `repository = "https://github.com/VIKRAM-CLI/vikram"` disagrees with it; **not fixed** (Cargo.toml is outside this job's file list) |

### Constructs verified as correct (unchanged)

- `cargo install --path crates/vikram-cli --locked` — path deps and `Cargo.lock` are both present.
- `install.sh` flags: `--prefix`, `--bin`, `--from`, `--no-service`, `--dry-run`, `-h/--help`; it
  never runs `sudo`, never enables or starts a service, refuses `--prefix` containing `|`, `&`, `\`,
  and verifies `<prefix>/bin/vikram --version` after install.
- `install.sh` idempotency: binary compared with `cmp`, units compared before rewrite,
  `daemon-reload` only on change, user/group creation conditional. **No version check, no backup, no
  rollback, no state migration** — documented as such.
- `install.sh` creates no state: `/var/lib/vikram`, `/etc/vikram` and the empty env files come from
  `systemd-tmpfiles` (`packaging/systemd/vikram.tmpfiles`).
- `vikram doctor`, `vikram config init`, `vikram chat`, global `--ascii` all exist in
  `crates/vikram-cli/src/main.rs`.
- `k8s/` object names (`vikram`, `vikram-config`, `vikram-secrets`, `vikram-data`, namespace
  `vikram`), `replicas: 1`, `Recreate`, `runAsUser: 1000`, `VIKRAM_HOME=/data/vikram` and the exec
  probes all match the manifests.
- `docs/termux.md` claims are consistent with `cfg(target_os = "linux")` gating in
  `crates/vikram-cli/Cargo.toml`; PTY support on Windows really does exist (`portable_pty`).

### Could not verify

- An actual `docker build` after the one-line fix (no Docker daemon on this host). The failure mode
  was reproduced without Docker, so the *diagnosis* is observed; the *fix* is inspection only.
- Any real Termux/Android or Windows build. Both docs now say so in their status lines.
- A workspace-wide `cargo clippy` / `cargo test` run: no clippy fingerprints exist in `target/`, so
  the run would rebuild 24 crates, and another writer has uncommitted edits in this tree. Test
  counts quoted in this report are from the files' own records, not from a run here.

---

## Files changed

Plans (status block prepended, body untouched): `docs/IMPLEMENTATION_PLAN.md`,
`docs/IMPLEMENTATION_REPORT.md`, `docs/VIKRAM_COMPLETE_REPAIR_ROADMAP.md`,
`docs/plans/2026-11-22-harness-redesign.md`, `docs/plans/2026-11-22-learning-upgrade.md`,
`docs/plans/2026-11-22-voice-upgrade.md`, `docs/plans/2026-11-22-companion-upgrade-design.md`,
`docs/plans/2026-11-22-companion-upgrade-plan.md`, `docs/plans/2026-11-23-companion-build-plan.md`,
`docs/plans/2026-11-23-companion-capabilities.md`.

Install/deploy (rewritten where the page was wrong): `docs/install.md`, `docs/docker.md`,
`docs/kubernetes.md`, `docs/termux.md`, `docs/vm.md`, `docs/development/testing-strategy.md`.

Untouched: `docs/plans/2026-11-27-feel-fix.md`, `AGENTS.md`, `docs/audit/**` (except this file),
`docs/research/**`, `docs/skills/**`, every `.rs` file, `install.sh`, `Dockerfile`, `k8s/`,
`packaging/`.
