# VIKRAM — Small-Feature Backlog

> The big pillars (tool calling, skills, MCP, permissions, journal, gateway, daemon) exist. This
> list is the long tail that makes a harness feel finished. Status is honest: `DONE` = implemented
> and tested in this tree; `NEXT` = specified, not built; `IDEA` = worth evaluating.
> Started 2026-12-03.

## Session and conversation

| Feature | Status |
|---|---|
| `vikram tui --session <id>` / `--fresh` | DONE |
| Session export to Markdown/JSON | DONE (`sessions export`) |
| Session tags and filter by tag | IDEA |
| Rename session from CLI | DONE (`sessions rename`) |
| `chat --continue` (resume the most recent session) | DONE (default routing; `--session` for an explicit id) |
| Per-session token/cost line in the status bar | IDEA |
| Session pinning (keep above the picker) | IDEA |
| Search within one session from the TUI | IDEA |

## Custom commands and prompts

| Feature | Status |
|---|---|
| Project command files `.vikram/commands/*.md` → `/name` | DONE |
| User command files `~/.vikram/commands/*.md` | DONE |
| `$ARGUMENTS` / `$1..$9` substitution in commands | DONE |
| `/` completion menu shows custom commands with descriptions | NEXT |
| Prompt templates with named placeholders | IDEA |
| `vikram commands list` / `show` | DONE (`vikram commands`, plus `/commands` in the TUI) |

## Tool calling and context

| Feature | Status |
|---|---|
| Per-tool result budgets (read/search/diff/verify keep 20k) | DONE |
| Machine-readable tool-input errors with an example | NEXT |
| `tools.search` promotes only the top matches | DONE |
| Truncation marker first with exact continuation | DONE |
| Per-server MCP `tools/call` timeout | DONE |
| `isError: true` surfaces as a failed tool call | DONE |
| `additionalProperties: false` on core tool schemas | IDEA |
| Tool result cache keyed by (tool, args, mtime) | IDEA |
| `search.text` multi-file digest in one call | IDEA |
| Cancellation token per tool call (orphan-proof) | NEXT |

## Skills

| Feature | Status |
|---|---|
| Trust enforced on list/search/catalogue/load/read | DONE |
| Auto-activated skills admit their declared tools | DONE |
| Invalid skills hidden from the catalogue | DONE |
| `/skills` TUI picker with activation feedback | IDEA |
| Skill trigger preview (`why did this activate?`) | IDEA |
| Read-before-write guard for skill patches | NEXT |

## MCP

| Feature | Status |
|---|---|
| Per-server `tools/call` timeout | DONE (config: `timeout_secs`) |
| `isError: true` surfaces as a failed tool call | DONE |
| `notifications/tools/list_changed` recorded | DONE |
| Resource subscription/polling | IDEA |
| MCP prompt picker in the TUI | IDEA |

## Companion and voice

| Feature | Status |
|---|---|
| Boot-snapshot session seed for voice | DONE |
| Speaker starts without a microphone | DONE |
| Ears survive ASR/device errors | DONE |
| Output-relative multi-monitor placement | DONE |
| Gradual typing for committed messages | DONE |
| Reconnect forever with capped backoff | DONE |
| `--size`/`--unit` bounds and overflow-safe buffers | DONE |
| Reduced-motion setting | IDEA |
| Audio-reactive sphere from real RMS | IDEA |
| Bubble/card click actions (dismiss, approve) | IDEA |

## CLI and developer experience

| Feature | Status |
|---|---|
| Non-zero exit for `gateway check` failures | DONE |
| Unknown `--job-mode` rejected | DONE |
| Shell completions (`vikram completions <shell>`) | DONE |
| `sessions export <id> --format md\|json` | NEXT |
| `vikram models` (list configured models/providers) | NEXT |
| `--json` on list commands (`sessions`, `workers`, `jobs`) | PARTIAL (`sessions list --json`) |
| `vikram doctor --json` | IDEA |
| Man pages generated from clap | IDEA |

## TUI usability

| Feature | Status |
|---|---|
| Paste is linear (no O(n²) freeze) | DONE |
| Ctrl+C always stops; Ctrl+Shift+C copies | DONE |
| Ctrl+V works in overlay editors | DONE |
| Stale selection cleared on scroll/session switch | DONE |
| Ctrl+B explains why the pane cannot show | DONE |
| Bell/desktop notice when a long turn finishes | NEXT |
| Keyboard-accessible todo/plan panel | IDEA |
| Command palette (Ctrl+P) for every action | IDEA |
| Configurable keybindings file | IDEA |

## Gateway and automation

| Feature | Status |
|---|---|
| Query-string webhook routing | DONE |
| Slack signature before challenge | DONE |
| Constant-time BlueBubbles password | DONE |
| Per-connection read deadline + connection cap | DONE |
| Inbound event dedup by platform event id | DONE (Slack; other platforms next) |
| Dead-letter queue for unparseable events | IDEA |
| `vikram gateway replay <event-id>` | IDEA |

## Store and privacy

| Feature | Status |
|---|---|
| Forks/duplicates keep `user_id`/`profile_id` | DONE |
| Deleting a profile deletes its private entities | DONE |
| Journal append uses an IMMEDIATE transaction | DONE |
| Relations/workers cascaded on profile delete | DONE |
| At-rest encryption for the session DB | IDEA |
| Secret scan for memory/artifacts | IDEA |

## Verification and learning

| Feature | Status |
|---|---|
| `echo test` no longer counts as verification | DONE |
| Verify stops retrying when the tree did not change | NEXT |
| Failure taxonomy surfaced in `/status` | IDEA |
| Proposal read-before-write guard | NEXT |
| Retention/rotation for proposals and audit rows | IDEA |

## Definition of "small feature"

A feature belongs here when it is: user-visible or prevents silent wrong behaviour; implementable
inside one or two existing crates; testable without credentials, a display, or a model; and it does
not add a second abstraction for something the tree already has.

---

# Small-feature catalogue (100+)

Short, independently shippable features. Status is honest: `DONE` = implemented and tested here,
`NEXT` = specified and ready to implement, `IDEA` = needs a design decision first.

## Sessions and history

| # | Feature | Status |
|---|---|---|
| S01 | `sessions list --json` | DONE |
| S02 | `sessions export` Markdown/JSON | DONE |
| S03 | `sessions rename` | DONE |
| S04 | `sessions fork` / `duplicate` | DONE |
| S05 | `tui --session <id>` / `--fresh` | DONE |
| S06 | Session tags (`--tag`) and filter | PARTIAL (store API + tests; CLI/TUI wiring next) |
| S07 | `sessions pin <id>` / pinned first | NEXT |
| S08 | `sessions archive` separate from delete | NEXT |
| S09 | Resume the last session in `chat` by default | DONE |
| S10 | Per-session cost line in the TUI status bar | NEXT |
| S11 | Search inside one session (`/find`) | NEXT |
| S12 | `sessions prune --older-than` | NEXT |
| S13 | Duplicate a session into another project | NEXT |
| S14 | Session title auto-rename from first user line | IDEA |

## CLI and developer experience

| # | Feature | Status |
|---|---|---|
| C01 | `vikram completions <shell>` | DONE |
| C02 | `vikram commands` (list custom commands) | DONE |
| C03 | `sessions list --json` | DONE |
| C04 | `workers list --json` | DONE |
| C05 | `jobs list --json` | DONE |
| C06 | `doctor --json` | NEXT |
| C07 | `usage --json` | DONE |
| C08 | `gateway check --json` | DONE |
| C09 | `vikram models` (configured endpoint + models) | NEXT |
| C10 | `--yes` for destructive verbs (`sessions rm`, `bots rm`) | NEXT |
| C11 | Stable exit codes per command (documented table) | NEXT |
| C12 | `vikram man` / generated man page | NEXT |
| C13 | `config get <key>` dotted paths | NEXT |
| C14 | `config edit` (opens `$EDITOR`) | NEXT |
| C15 | `doctor --fix` for safe repairs | IDEA |
| C16 | `vikram version --json` | NEXT |
| C17 | `--quiet` / `--verbose` global flags | NEXT |
| C18 | `--color auto\|always\|never` | NEXT |
| C19 | `vikram init --force` and preview of writes | NEXT |
| C20 | `vikram explain <tool>` (schema + permission) | NEXT |

## TUI usability

| # | Feature | Status |
|---|---|---|
| T01 | Ctrl+V paste in overlays | DONE |
| T02 | Selection cleared on scroll/resize/session change | DONE |
| T03 | Ctrl+B explains why the pane cannot show | DONE |
| T04 | `/retry` last user message | DONE |
| T05 | `/commands` lists custom commands | DONE |
| T06 | Custom commands in the `/` completion popup | DONE |
| T07 | Complete help table (copy/paste/dictation/palette) | NEXT |
| T08 | Bell/desktop notice when a long turn finishes | DONE (bell >= 15 s, no pending prompt) |
| T09 | Show current model and provider in the status bar | PARTIAL (model shown) |
| T10 | Show context/token pressure with a colour band | DONE |
| T11 | Collapsible reasoning block | NEXT |
| T12 | Diff preview inline for `fs.patch` | NEXT |
| T13 | Clickable approval buttons | NEXT |
| T14 | `/find` search in the transcript | NEXT |
| T15 | `/export` current session from the TUI | DONE |
| T16 | Configurable keybindings file | IDEA |
| T17 | Command palette entries for every action | NEXT |
| T18 | Mouse wheel scroll in overlay panels | DONE |
| T19 | Show queued/steered text above the composer | DONE |
| T20 | Accessibility: reduce motion in the TUI | IDEA |

## Tool calling

| # | Feature | Status |
|---|---|---|
| R01 | 20k result budget for evidence tools | DONE |
| R02 | Truncation marker first with `output.read` handle | DONE |
| R03 | `tools.search` promotes top 3 only | DONE |
| R04 | Read/write conflict keys in a batch | DONE |
| R05 | Tool-input error includes an example | DONE |
| R06 | Unknown tool suggests the top search matches | DONE |
| R07 | Per-tool timeout in the registry | NEXT |
| R08 | Per-tool retry policy for idempotent reads | NEXT |
| R09 | Cancellation token per call | NEXT |
| R10 | `search.text` multi-file digest | NEXT |
| R11 | `fs.read` continuation hint on line 1 | DONE |
| R12 | `fs.glob` respects `.gitignore` | NEXT |
| R13 | `git.diff --staged` / `--stat` aliases | NEXT |
| R14 | `shell.run` background job id and status | NEXT |
| R15 | Tool result cache keyed by (tool,args,mtime) | IDEA |
| R16 | `verify` stops when the tree did not change | DONE |
| R17 | `test.run` failure summary extraction | NEXT |
| R18 | `fs.patch` per-file policy | DONE |

## Context and memory

| # | Feature | Status |
|---|---|---|
| M01 | User-scoped default memory shelf | DONE |
| M02 | Memory scope listing (`memory.scopes`) | NEXT |
| M03 | Memory dedup by (scope,key) | NEXT |
| M04 | Automatic consolidation schedule | NEXT |
| M05 | Memory expiry (`expires_ms`) | NEXT |
| M06 | `/memory` TUI browser with delete | NEXT |
| M07 | Context inspector shows per-section tokens | NEXT |
| M08 | Manual `/compact --now` with a preview | NEXT |
| M09 | Compaction summary includes pending tasks | NEXT |
| M10 | Project instructions reserved a floor | NEXT |

## Skills and learning

| # | Feature | Status |
|---|---|---|
| K01 | Trust enforced on every skill surface | DONE |
| K02 | Auto-activated skills admit declared tools | DONE |
| K03 | Invalid skills hidden | DONE |
| K04 | Stopword-filtered trigger selection | DONE |
| K05 | `/skills` picker with activation reason | NEXT |
| K06 | Read-before-write guard for skill patches | NEXT |
| K07 | Skill trigger preview command | NEXT |
| K08 | Skill version pins (`version:` frontmatter) | NEXT |
| K09 | Learning proposals retention cap | NEXT |
| K10 | `learning why <id>` (decision trace) | NEXT |

## MCP and extensions

| # | Feature | Status |
|---|---|---|
| P01 | Per-server tool timeout | DONE |
| P02 | `isError` fails the call | DONE |
| P03 | `tools/list_changed` recorded | DONE |
| P04 | MCP resources listed in the TUI | NEXT |
| P05 | MCP prompt picker | NEXT |
| P06 | `mcp ping <server>` | PARTIAL (server answers `ping`; CLI next) |
| P07 | MCP server health in `doctor` | NEXT |
| P08 | Plugin permission summary command | NEXT |
| P09 | Hook dry-run (`vikram hooks test`) | NEXT |
| P10 | Module template for a custom tool | NEXT |

## Gateway and messaging

| # | Feature | Status |
|---|---|---|
| G01 | Query-string webhook routing | DONE |
| G02 | Slack signature before challenge | DONE |
| G03 | Slack `event_id` dedup | DONE |
| G04 | QQ replay window | DONE |
| G05 | Per-connection deadline and cap | DONE |
| G06 | Feishu `event_id` dedup | DONE |
| G07 | WhatsApp `message.id` dedup | DONE |
| G08 | Matrix `event_id` dedup | DONE |
| G09 | `gateway status --json` | NEXT |
| G10 | Webhook dead-letter list/replay | IDEA |
| G11 | Per-platform rate-limit headers | NEXT |
| G12 | `gateway send <platform> <chat>` test | NEXT |

## Daemon and automation

| # | Feature | Status |
|---|---|---|
| D01 | Retry budget climbs and stops | DONE |
| D02 | Event jobs survive a Busy tick | DONE |
| D03 | Quiet hours defer event fires | DONE |
| D04 | `jobs list --json` | NEXT |
| D05 | Job run duration in `jobs inspect` | NEXT |
| D06 | Cron expression explainer | NEXT |
| D07 | Missed-run policy per job (`skip`/`catch-up`) | NEXT |
| D08 | Job tags and filter | NEXT |
| D09 | `daemon status --json` | NEXT |
| D10 | One-shot `vikram run-task "..."` | NEXT |

## Companion and voice

| # | Feature | Status |
|---|---|---|
| V01 | Gradual typing for committed messages | DONE |
| V02 | Capped perpetual reconnect | DONE |
| V03 | `--size`/`--unit` bounds | DONE |
| V04 | Output-relative multi-monitor margins | DONE |
| V05 | Speaker without a microphone | DONE |
| V06 | Ears retry after device/ASR errors | DONE |
| V07 | Final audio buffer not clipped | DONE |
| V08 | Reduced-motion setting | DONE (`--reduce-motion` / `VIKRAM_REDUCED_MOTION=1`) |
| V09 | Audio-reactive sphere (real RMS) | NEXT |
| V10 | Bubble/card click actions | NEXT |
| V11 | Liveness-aware sphere (awake/dozing/asleep) | NEXT |
| V12 | Frame-callback pacing (idle CPU) | NEXT |
| V13 | Wake-word activation | IDEA |
| V14 | Barge-in while speaking | IDEA |

## Store, security and verification

| # | Feature | Status |
|---|---|---|
| X01 | Journal append `IMMEDIATE` | DONE |
| X02 | Forks keep owner ids | DONE |
| X03 | Profile deletion cascades private rows | DONE |
| X04 | Copy-source hazard detection | DONE |
| X05 | Denylist sees wrappers/IFS/backslash | DONE |
| X06 | Hyphenated secrets redacted | DONE |
| X07 | At-rest encryption for the session DB | IDEA |
| X08 | Secret scanner over memory/artifacts | IDEA |
| X09 | SQLite integrity check in `doctor` | NEXT |
| X10 | Session DB backup command | NEXT |
| X11 | Usage retention configurable | NEXT |
| X12 | Verify stops on an unchanged tree | NEXT |
| X13 | Claim ledger visible in `/status` | NEXT |
| X14 | Bypass mode cannot widen hazards | NEXT |
| X15 | macOS Seatbelt temp-profile hardening | NEXT |

---

# Catalogue II (next 100)

## Agents, delegation and workers (A)

| # | Feature | Status |
|---|---|---|
| A01 | `worker.status --json` line in the TUI | NEXT |
| A02 | Worker result includes changed-file list | NEXT |
| A03 | `spawn_worker` accepts a role preset (`explore`, `review`, `test`) | NEXT |
| A04 | Role presets ship as Markdown under `$VIKRAM_HOME/roles/` | NEXT |
| A05 | Delegation brief names the acceptance criteria | NEXT |
| A06 | Worker failure retries once with the error appended | NEXT |
| A07 | `worker.cancel` on a completed worker says so without error | NEXT |
| A08 | Orchestrator shows a live team tree in the TUI | NEXT |
| A09 | `vikram graph --json` | NEXT |
| A10 | Delegation depth shown in the worker record | NEXT |
| A11 | A worker may not spawn more than N children (config) | NEXT |
| A12 | `bot.show` lists the bot's recent tickets | NEXT |
| A13 | Ticket assignment ordering is visible in `tickets show` | NEXT |
| A14 | Worker notes have a size cap at post time | NEXT |
| A15 | `hive.delegate` refuses an empty roster | NEXT |
| A16 | Agent model routing explains the chosen model | NEXT |
| A17 | Cost budget per delegation chain | IDEA |
| A18 | `vikram workers prune` for finished records | NEXT |
| A19 | Worker status includes elapsed time | NEXT |
| A20 | Delegation brief includes the parent's plan items | NEXT |

## Providers and models (B)

| # | Feature | Status |
|---|---|---|
| B01 | `vikram models` lists the endpoint's models | NEXT |
| B02 | `/model` picker shows context window per model | NEXT |
| B03 | Provider health line in `doctor` | NEXT |
| B04 | Retry-after honoured on 429 | NEXT |
| B05 | Streaming timeout distinct from connect timeout | NEXT |
| B06 | `provider.fallback` tried on 5xx, not only before first token | IDEA |
| B07 | Usage record includes provider id | NEXT |
| B08 | Cost estimate per model in config | NEXT |
| B09 | `chat --model <id>` one-shot override | NEXT |
| B10 | Structured-output capability flag | NEXT |
| B11 | Tool-call support detection per model | NEXT |
| B12 | Model list cached with an mtime | NEXT |
| B13 | `vikram models --refresh` | NEXT |
| B14 | Ollama local endpoint preset | NEXT |
| B15 | OpenAI-compatible base URL validation | NEXT |
| B16 | API key missing names the env var | NEXT |
| B17 | Per-provider max output tokens | NEXT |
| B18 | Request id recorded in the journal | NEXT |
| B19 | Tokenizer approximation labelled as such | NEXT |
| B20 | Context-limit warning before submit | NEXT |

## Git and workspace (C)

| # | Feature | Status |
|---|---|---|
| C01 | `git tag` list/create | NEXT |
| C02 | `git checkout -b` | NEXT |
| C03 | `git worktree add/list/remove` | NEXT |
| C04 | `git log --oneline -n` tool option | NEXT |
| C05 | `git blame` for a line range | NEXT |
| C06 | `git stash push/pop` with confirmation | NEXT |
| C07 | `git.diff` supports `--staged` | NEXT |
| C08 | Pre-edit `git status` snapshot in the journal | NEXT |
| C09 | `/undo` last file edit | IDEA |
| C10 | Dirty-tree warning before a big change | NEXT |
| C11 | `fs.read` understands `.gitignore` | NEXT |
| C12 | `search.text` excludes build dirs | NEXT |
| C13 | Workspace roots listed in `workspace show` | NEXT |
| C14 | `workspace add-root` | NEXT |
| C15 | Project config layered under `.vikram/config.json` | NEXT |

## Context and compaction (D)

| # | Feature | Status |
|---|---|---|
| D01 | Context inspector per-section tokens | NEXT |
| D02 | Compaction summary keeps pending plan items | NEXT |
| D03 | Manual `/compact --preview` | NEXT |
| D04 | Compaction marker in the transcript | NEXT |
| D05 | Skill catalogue budget degrades before memory | NEXT |
| D06 | Tool schemas excluded from the token estimate twice | NEXT |
| D07 | System prompt hash in logs | NEXT |
| D08 | `/context` shows the largest sections | NEXT |
| D09 | Instruction ladder names dropped files | NEXT |
| D10 | Warm-fold transcript GC | NEXT |

## Verification and quality (E)

| # | Feature | Status |
|---|---|---|
| E01 | `verify` stops when the tree did not change | DONE |
| E02 | Verify report names the exact rerun command | NEXT |
| E03 | `fmt.check` as a named verification step | NEXT |
| E04 | `clippy` summary extraction (first error) | NEXT |
| E05 | Test failure names the first failing test | NEXT |
| E06 | Claim ledger shown by `/status` | NEXT |
| E07 | Strict mode requires an expectation | DONE |
| E08 | Benchmark suite selector `--suite` | NEXT |
| E09 | `vikram bench --json` | NEXT |
| E10 | Regression check compares baseline | IDEA |

## Security (F)

| # | Feature | Status |
|---|---|---|
| F01 | Bypass cannot widen command hazards | NEXT |
| F02 | Path-scope denial explains the scope | NEXT |
| F03 | `vikram policy explain <verb> <path>` | NEXT |
| F04 | Rules file validated on load | NEXT |
| F05 | MCP server env allowlist shown in `mcp show` | NEXT |
| F06 | Plugin install prints the permissions it requests | NEXT |
| F07 | Secret scan for memory/artifacts | IDEA |
| F08 | At-rest DB encryption | IDEA |
| F09 | Session export redacts secrets by default | NEXT |
| F10 | `doctor` flags world-readable state files | NEXT |

## Extensibility (G)

| # | Feature | Status |
|---|---|---|
| G01 | Hook dry-run (`hooks test`) | NEXT |
| G02 | Module template for a custom tool | NEXT |
| G03 | Plugin permission summary | NEXT |
| G04 | Skill lint command | NEXT |
| G05 | Skill install from a local path | NEXT |
| G06 | MCP prompt picker in the TUI | NEXT |
| G07 | Custom command frontmatter `model:` override | NEXT |
| G08 | Custom command frontmatter `permission:` requirement | IDEA |
| G09 | Custom tool manifest validation | NEXT |
| G10 | Transform preview (`config show-transforms`) | NEXT |
| G11 | Preset export/import | NEXT |
| G12 | `vikram registry doctor` JSON | NEXT |
| G13 | Module dependency check | NEXT |
| G14 | Plugin update from a git source | IDEA |
| G15 | WASM plugin capability report | NEXT |

## Platform and UX (H)

| # | Feature | Status |
|---|---|---|
| H01 | Windows sandbox honestly reported in `doctor` | NEXT |
| H02 | Termux install notes in `doctor` | NEXT |
| H03 | Docker image healthcheck | NEXT |
| H04 | `vikram serve` health endpoint | NEXT |
| H05 | Kubernetes readiness probe | NEXT |
| H06 | Shell completion for custom commands | IDEA |
| H07 | `--profile` global flag | NEXT |
| H08 | `--user` global flag | NEXT |
| H09 | Locale-aware dates in lists | NEXT |
| H10 | `NO_COLOR` respected everywhere | NEXT |
| H11 | Truncated tables say how many rows were hidden | NEXT |
| H12 | `--limit 0` means unlimited | NEXT |
| H13 | Consistent `-n` shorthand for limits | NEXT |
| H14 | Error messages name the config key | NEXT |
| H15 | `vikram help <topic>` long-form pages | NEXT |

## Reliability (I)

| # | Feature | Status |
|---|---|---|
| I01 | Stale `attempting` delivery reclaimed sooner | NEXT |
| I02 | Gateway dead-letter queue | IDEA |
| I03 | Link server request rate limit | NEXT |
| I04 | Link token last-seen written lazily | NEXT |
| I05 | SQLite integrity check in doctor | NEXT |
| I06 | DB backup command | NEXT |
| I07 | Session prune by age | NEXT |
| I08 | Orphan session-directory sweep on boot | NEXT |
| I09 | Worker record pruning | NEXT |
| I10 | Event table retention config | NEXT |

---

# Catalogue III — 100 more, by subsystem

## Observability and diagnostics (O)

| # | Feature | Status |
|---|---|---|
| O01 | Turn latency in `/status` | NEXT |
| O02 | Tool latency histogram in `usage` | NEXT |
| O03 | Provider failure counter in `doctor` | NEXT |
| O04 | Journal append failures surfaced in `/status` | NEXT |
| O05 | Context assembly time logged per turn | NEXT |
| O06 | `vikram trace <session>` prints the turn timeline | NEXT |
| O07 | Structured logs (`--log-json`) | NEXT |
| O08 | Request id on every provider call | NEXT |
| O09 | Tool call id in the transcript | NEXT |
| O10 | `doctor --timings` | NEXT |
| O11 | DB size and row counts in `doctor` | NEXT |
| O12 | Open file descriptors count | IDEA |
| O13 | Background queue depths in `daemon status` | NEXT |
| O14 | `vikram metrics` one-shot snapshot | NEXT |
| O15 | Slow-query log for SQLite | IDEA |

## Performance (P)

| # | Feature | Status |
|---|---|---|
| P01 | Cache rendered image blocks in the TUI | NEXT |
| P02 | Overlay frame-callback pacing | NEXT |
| P03 | Cursor poll at 2 Hz when events are live | NEXT |
| P04 | Context loader content hash instead of mtime | NEXT |
| P05 | Code index incremental refs by changed files | NEXT |
| P06 | Batch token estimate without cloning | NEXT |
| P07 | Reuse `MemoryStore` instead of opening per call | NEXT |
| P08 | Bounded event bus with lag notice | DONE |
| P09 | Parallel read-only tool lanes above 8 | NEXT |
| P10 | Avoid double JSON parse in MCP | NEXT |
| P11 | Streaming TTS buffer reuse | NEXT |
| P12 | `bench --profile` output | NEXT |
| P13 | Startup time budget test | NEXT |
| P14 | Lazy-load skill bodies | DONE |
| P15 | Config file cache keyed by mtime | NEXT |

## Accessibility and i18n (A)

| # | Feature | Status |
|---|---|---|
| A01 | `--no-color` / `NO_COLOR` everywhere | NEXT |
| A02 | ASCII glyph mode respected by every panel | PARTIAL |
| A03 | Screen-reader-friendly plain transcript export | NEXT |
| A04 | Locale-aware timestamps | NEXT |
| A05 | Right-to-left text width handling | IDEA |
| A06 | Reduced motion in the TUI | NEXT |
| A07 | High-contrast theme | NEXT |
| A08 | Font-size-independent layout tests | NEXT |
| A09 | Keys remappable without editing source | IDEA |
| A10 | Error messages avoid unexplained abbreviations | NEXT |

## Documentation and help (D)

| # | Feature | Status |
|---|---|---|
| D01 | `vikram help tool <name>` | NEXT |
| D02 | Man pages from clap | NEXT |
| D03 | `docs/` examples checked by a test | NEXT |
| D04 | Config reference generated from serde | IDEA |
| D05 | `/help <command>` long form | NEXT |
| D06 | Troubleshooting index in `doctor` | NEXT |
| D07 | Changelog entries per command | NEXT |
| D08 | Architecture map generated from crates | IDEA |
| D09 | Inline `--help` examples for every command | NEXT |
| D10 | Security model one-pager linked from errors | NEXT |

## Link and remote surfaces (L)

| # | Feature | Status |
|---|---|---|
| L01 | `/health` endpoint on the link server | DONE |
| L02 | Per-token request rate limit | NEXT |
| L03 | Request id echoed in responses | DONE |
| L04 | Max body size per route | PARTIAL (route check; reader cap 1 MiB) |
| L05 | Token list as JSON | NEXT |
| L06 | Revocation reload | DONE |
| L07 | TLS required warning off-loopback | NEXT |
| L08 | WebSocket resume cursor | IDEA |
| L09 | `link ping` CLI | PARTIAL (server endpoint `/link/ping`; CLI next) |
| L10 | Link audit includes remote address | NEXT |

## ACP (C)

| # | Feature | Status |
|---|---|---|
| C01 | `session/list` pagination cursor | NEXT |
| C02 | Capability negotiation record | NEXT |
| C03 | `terminal/*` server support | NEXT |
| C04 | Request batch support | NEXT |
| C05 | Timeout on `terminal/wait_for_exit` | NEXT |
| C06 | Error codes documented | NEXT |
| C07 | `acp doctor` | NEXT |
| C08 | Client passes `mcpServers` | NEXT |
| C09 | Session resume cwd validation | NEXT |
| C10 | JSON-RPC id type preserved | NEXT |

## Sandbox and platform (S)

| # | Feature | Status |
|---|---|---|
| S01 | Windows JobObjects honestly reported | NEXT |
| S02 | Landlock applied when present | IDEA |
| S03 | macOS temp profile hardening | NEXT |
| S04 | Sandbox policy diff in `doctor` | NEXT |
| S05 | `sandbox test` command | NEXT |
| S06 | Termux notes in install output | NEXT |
| S07 | Docker image healthcheck | NEXT |
| S08 | K8s readiness probe | NEXT |
| S09 | `--no-sandbox` warning at boot | NEXT |
| S10 | Sandbox denied-path explanation | NEXT |

## Plugins, hooks and transforms (X)

| # | Feature | Status |
|---|---|---|
| X01 | `hooks test` dry-run | NEXT |
| X02 | Hook latency in logs | NEXT |
| X03 | Plugin permission summary | NEXT |
| X04 | Transform preview | NEXT |
| X05 | Plugin version constraint check | NEXT |
| X06 | Hook ordering documentation | NEXT |
| X07 | Plugin uninstall leaves state note | NEXT |
| X08 | Signed bundle verify command | NEXT |
| X09 | Registry search by tag | NEXT |
| X10 | Module template generator | NEXT |

## Data lifecycle (Y)

| # | Feature | Status |
|---|---|---|
| Y01 | Session prune by age | NEXT |
| Y02 | Orphan session-directory sweep | NEXT |
| Y03 | Usage retention configurable | NEXT |
| Y04 | Event table retention | NEXT |
| Y05 | Worker record pruning | NEXT |
| Y06 | Activity log rotation | NEXT |
| Y07 | DB backup command | NEXT |
| Y08 | SQLite integrity check | NEXT |
| Y09 | Export/import a user profile | NEXT |
| Y10 | At-rest encryption | IDEA |

## Testing and CI (Z)

| # | Feature | Status |
|---|---|---|
| Z01 | Doc example compile test | NEXT |
| Z02 | CLI snapshot tests for `--help` | NEXT |
| Z03 | Fake provider integration test | NEXT |
| Z04 | Property test for policy scope | IDEA |
| Z05 | Fuzz the patch parser | IDEA |
| Z06 | Fuzz the webhook parser | IDEA |
| Z07 | Benchmark regression gate | NEXT |
| Z08 | Windows/macOS CI matrix | NEXT |
| Z09 | Clippy `-D warnings` in CI | NEXT |
| Z10 | Coverage report artifact | NEXT |
