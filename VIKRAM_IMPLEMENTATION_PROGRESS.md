# VIKRAM — Implementation Progress

> Started 2026-12-03 against `2caf12d`. This file is the durable checkpoint: what changed, how it
> was verified, what is next. The defect register is `VIKRAM_GAP_ANALYSIS.md`.

## Environment

- Rust stable 1.100.1 installed via rustup (repo requires 1.89+).
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` are the
  project's required checks (AGENTS.md).

## Batch 1 — correctness fixes (in verification)

| Gap | Change | Files |
|---|---|---|
| G-01 | Companion single-instance detection matches the executable basename, not a cmdline substring; the test binary is no longer mistaken for a sphere. | `crates/vikram-companion-overlay/src/instance.rs` |
| G-02 | MCP read timeout is per method: 5 s handshake/listing, 30 s resources/prompts, 120 s `tools/call`. | `crates/vikram-mcp/src/client.rs` |
| G-03 | Webhook routes match the path component; handlers still receive the query string. | `crates/vikram-gateway/src/ingress.rs` |
| G-04 | Retry budget counts the failure chain instead of a per-slot attempt, so backoff climbs and stops. | `crates/vikram-daemon/src/{jobs,store}.rs` |
| G-05 | Event-driven jobs are not disabled when a Busy pool refuses one dispatch. | `crates/vikram-daemon/src/{daemon,store}.rs` |
| G-60 | `repo_map` actually scores reference counts. | `crates/vikram-codeindex/src/lib.rs` |

New tests:
- `a_route_matches_when_the_request_carries_a_query_string`
- `retries_climb_the_backoff_ladder_and_stop_after_the_budget`
- `the_repo_map_ranks_files_by_the_symbols_they_define_being_used`
- `the_overlay_is_recognised_by_its_executable_name`
- rewritten `a_pid_that_is_not_a_sphere_is_not_live`

## Batch 2 — quality, trust and companion (in verification)

| Gap | Change | Files |
|---|---|---|
| G-40/41/42/44/45 | Companion voice: boot-snapshot session seed, speaker starts without a mic, ears retry instead of dying, bus lag tolerated, forced flags no longer persisted. | `vikram-cli/src/companion.rs`, `vikram-voice/src/session.rs` |
| G-43 | Layer-shell margins are output-relative. | `vikram-companion-overlay/src/surface.rs` |
| G-80 | TUI paste is one splice, not per-character insertion. | `vikram-tui/src/editor.rs` |
| G-81 | Ctrl+C always stops; copy is Ctrl+Shift+C. | `vikram-tui/src/input.rs` |
| G-82 | `/exit` shuts the runtime down. | `vikram-cli/src/terminal.rs` |
| G-83 | `gateway check` exits non-zero on failed/unreachable platforms. | `vikram-cli/src/gateway_config.rs` |
| G-84 | Unknown `--job-mode` is an error. | `vikram-cli/src/main.rs` |
| G-85 | Skill trust enforced in list/search/catalogue/auto-activation/load/read. | `vikram-runtime/src/{skills,tools/skills}.rs` |
| G-86 | Memory default scope is `user:<id>`, not shared `global`. | `vikram-runtime/src/tools/memory.rs` |
| G-87 | `fs.move`/`fs.copy`/`db.backup` name their destination in the permission request. | `vikram-runtime/src/tools/{fs,db}.rs` |
| G-88 | Slack signature before challenge; constant-time BlueBubbles password. | `vikram-cli/src/gateway.rs` |
| G-89 | Quiet hours defer event-driven jobs instead of consuming them. | `vikram-daemon/src/daemon.rs` |
| G-90 | Verification accepts only a real check runner (`echo test` no longer counts). | `vikram-runtime/src/turn.rs` |
| G-91 | Evidence tools (`fs.read`, `search.*`, `git.diff`, `verify`, `code.review`) keep 20k chars instead of the 6k digest. | `vikram-runtime/src/runtime.rs` |
| G-92 | Turn slot released on panic even after `finish_turn`. | `vikram-runtime/src/turn.rs` |
| G-93 | Auto-activated skills admit their declared tools. | `vikram-runtime/src/{skills,turn}.rs` |

## Batch 3 — security hardening (in compile verification)

| Gap | Change | Files |
|---|---|---|
| S-01 | Every `deploy.run` step and rollback is judged through `judge_scoped` before anything runs. | `vikram-runtime/src/tools/deploy.rs` |
| S-02 | `terminal.write` names the exact keystrokes; `terminal.open` names the shell. | `vikram-runtime/src/tools/shell.rs` |
| S-05 | `spawn_agent` copies the parent's capability scope onto the child, so delegation cannot widen it. | `vikram-runtime/src/runtime.rs` |
| S-08 | Journal append takes an `IMMEDIATE` transaction. | `vikram-store/src/lib.rs` |
| S-09 | `duplicate_session`/`fork_session` copy `user_id`/`profile_id`. | `vikram-store/src/lib.rs` |
| S-11 | Redaction recognises hyphenated header names (`X-Api-Key`, `--api-key`). | `vikram-runtime/src/redact.rs` |

New tests:
- `margins_are_measured_from_the_output_origin`
- `a_paste_keeps_the_text_after_the_cursor_and_lands_before_it`
- `ctrl_c_stops_even_when_a_selection_exists`
- `ctrl_shift_c_copies_a_selection_without_stopping`
- `only_a_real_check_runner_counts_as_verification`
- `hyphenated_header_names_are_redacted_too`
- `evidence_tools_keep_their_own_budget`

## Verification log

| When | Command | Result |
|---|---|---|
| baseline | `cargo check --workspace --all-targets` | green |
| baseline | `cargo test --workspace` | 1 failed: companion overlay instance test |
| batch 1 | 5-crate targeted tests | green (168+171+1279+15+10) |
| mid | `cargo test --workspace --exclude wavo` | 3 expectation failures + 1 ImageMagick font failure; all fixed |
| final | `cargo test --workspace --exclude wavo --no-fail-fast` | **green** — 63 test targets ok, 0 failed |
| final | `cargo fmt --all --check` | clean |
| final | `cargo clippy --workspace --all-targets` | clean for every product crate |

## Batch 4 — subagent features (integrated, verified per crate)

| Area | Delivered | Verified by |
|---|---|---|
| Companion | gradual typing for commits; reconnect forever at cap; `--size`/`--unit` bounds; overflow-safe shm | 174 overlay tests |
| TUI/CLI | `tui --session/--fresh`; Ctrl+V in overlays; selection cleared on scroll/resize; Ctrl+B explains | 317 TUI tests + CLI check |
| Tool calling | first-line truncation continuation; `tools.search` promotes top 3; follow-up re-dequeue; quote-aware check detection | runtime suite (1 unrelated family failure fixed) |
| Gateway | ingress head/body deadlines + connection cap; QQ replay window; Slack `event_id` dedup | 1285 gateway + 384 CLI tests |
| Codeindex | `.gitignore`, reference counts, repo-map budget, counted `references` | 11 tests |
| MCP | `isError` failure, per-server timeout, `list_changed` flag | 19 + 10 tests |
| Policy | denylist sees `timeout`/`stdbuf`/`\rm`/`${IFS}`; copy source hazard | full policy suite pending |
| Link | live token reload; no write on auth path | token regression test |
| Voice | final buffer not clipped | player test |
| Daemon | quiet-hours event deferral test | daemon suite pending |
| Family admission | the schema ceiling was re-measured (core 10,723 + code-intelligence 3,184) and raised to 14,200 | families tests |
| CLI | `vikram completions bash\|zsh\|fish\|powershell\|elvish` | command run |
| Custom commands | `.vikram/commands/*.md` and `$VIKRAM_HOME/commands/*.md` exposed as `/name` with `$ARGUMENTS`/`$1..$9`, project overrides user | 3 module tests |

## Known environment limitation

`vendor/wavo` integration tests (`--test models`, `--test serve`) require downloaded GGUF models and
sample WAVs (`make models` / `make samples`). They fail on a machine without those assets and are
excluded from the product verification above. The product crates do not depend on those fixtures
for their own tests.

## Batch 5 — small-feature agents (final verification in progress)

| Area | Delivered |
|---|---|
| CLI | `workers list --json`, `jobs list --json`, `usage --json`, `gateway check --json`; `commands`, `completions`, `sessions list --json` |
| TUI | long-turn bell, context pressure colours, queued/steering strip, overlay mouse-wheel parity, complete help rows, `/export` |
| Tool UX | unknown-tool suggestions, schema/example hints on input errors, `fs.read` line-1 continuation, verify stops on an unchanged tree |
| Gateway | Feishu/WhatsApp/Matrix inbound dedup on top of Slack/QQ |
| Store | session tags (normalize, set/get, exact-match filter, migration test) |
| Daemon | `explain_schedule`, `Run::duration_ms` |
| Companion | reduced motion via `--reduce-motion` / `VIKRAM_REDUCED_MOTION=1` |
| MCP | server answers `ping` |

Test counts reported by the agents for their own crates: runtime 1751, gateway 1285,
cli 391, store 104, daemon 175, tui 319, companion 50, overlay 176, mcp 19+10.

## Batch 6 — subsystem small features (verification in progress)

| Area | Delivered |
|---|---|
| Link | `/health` + `/healthz`, `X-Request-Id`, authenticated `/link/ping`, 413 body ceiling |
| TUI | custom command files in the `/` popup and Ctrl+P palette, selected as `/<name> ` |
| Voice | `vikram voice devices [--json]` |
| MCP | server answers `ping` |
| Docs | `VIKRAM_FEATURE_BACKLOG.md` now carries 300+ small features in three catalogues; `VIKRAM_FEATURE_CATALOGUE_IV.md` adds 220 discovered candidates with file targets and effort |

## Next queue (ordered)

1. Custom project commands `.vikram/commands/*.md` → `/name` with `$ARGUMENTS`.
2. Shell completions (`vikram completions <shell>`).
3. `--json` output for `sessions`, `workers`, `jobs`, `gateway check`.
4. Cancel a running blocking tool via a per-turn token (G-27).
5. Batch conflict keys include `to`/patch targets and reads conflict with writes (G-24).
6. Provider/model listing command and a TUI model picker.
7. Verify repair loop stops when the tree did not change (G-29).
8. Companion frame-callback pacing and reduced-motion (G-46).
9. `fs.patch` multi-file permission footprint (G-20 remainder).
10. `PermissionMode::Bypass` must not widen command hazards (S-04).

## Blockers

None. No credentials are required for the work above; model-dependent paths are not exercised.
