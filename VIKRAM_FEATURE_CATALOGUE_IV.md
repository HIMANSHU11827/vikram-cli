# VIKRAM — Feature Catalogue IV (220 discovered features)

> Produced 2026-12-03 by four read-only discovery agents scanning the tree and de-duplicating
> `VIKRAM_FEATURE_BACKLOG.md`. Effort: S <= half a day, M <= two days, L larger. Every item names
> the crate/path it would touch. Status is `NEXT` until implemented and tested.

## A. Agent loop and turn control (60 items, part 1)

| # | Feature | Where | Effort |
|---|---|---|---|
| 1 | Journal the live plan and rehydrate it on session open | runtime/process.rs, turn.rs | M |
| 2 | Optional plan-first gate before the first tree edit | runtime/turn.rs, config.rs | S |
| 3 | Write a handoff note for cancelled/deadline/truncated turns | runtime/turn.rs | M |
| 4 | One automatic continuation when an answer hits the output limit | runtime/turn.rs | M |
| 5 | Token/cost ceiling for interactive turns | runtime/turn.rs, session.rs | M |
| 6 | Stop-after-current-step without aborting the tool | runtime/turn.rs | M |
| 7 | Per-turn work receipt (tools, files, verdict) | runtime/turn.rs | M |
| 8 | Deadline notices at 50% and 90% | runtime/turn.rs | S |
| 9 | Denial result names the deciding tier and rule | runtime/turn.rs, policy | S |
| 10 | Per-turn tool-call ceiling inside a provider round | runtime/turn.rs | M |

## B. Tool calling (items 11-25)

| # | Feature | Where | Effort |
|---|---|---|---|
| 11 | `fs.edit replace_all` for intentional multi-site edits | tools/fs.rs | S |
| 12 | `fs.read` tail mode (last N lines) | tools/fs.rs | S |
| 13 | `fs.write if_exists: create\|overwrite\|append` | tools/fs.rs | S |
| 14 | `search.text files_only` mode | tools/search.rs | S |
| 15 | `search.text` pagination past 500 matches | tools/search.rs | S |
| 16 | `output.read find` greps a spooled log | tools/core.rs, spill.rs | S |
| 17 | `output.list` enumerates spooled handles | tools/core.rs, spill.rs | S |
| 18 | `fs.stat` (type, size, mtime, lines, symlink) | tools/fs.rs | S |
| 19 | Directory-delete preview with entry count | tools/fs.rs | S |
| 20 | Batch approval preflight for a whole round | runtime/turn.rs | M |
| 21 | `.vikram/verify.json` custom verification plan | tools/verify.rs | M |
| 22 | `verify` step selector (build only / tests only) | tools/verify.rs | S |
| 23 | `shell.run cwd` inside the workspace and scope | tools/shell.rs | M |
| 24 | `fs.patch reverse` | tools/fs_patch.rs | M |
| 25 | `fs.glob` type/depth filters | tools/fs.rs | S |

## C. Context and compaction (items 26-35)

| # | Feature | Where | Effort |
|---|---|---|---|
| 26 | Prune reasoning outside the recent window | compaction.rs | M |
| 27 | Evict old images to a one-line marker | compaction.rs | M |
| 28 | Operator-pinned transcript messages survive folds | session.rs, compaction.rs | M |
| 29 | Validate a model-written fold summary, repair or replace | compaction.rs | S |
| 30 | Keep the newest user instruction verbatim in the fold head | compaction.rs | S |
| 31 | Collapse duplicate tool results to a pointer | compaction.rs | M |
| 32 | Error-preserving digest for build/test logs | compaction.rs | M |
| 33 | Reset token calibration when the model changes | session.rs, runtime.rs | S |
| 34 | Per-session toggle for code-index context | config.rs, turn.rs | S |
| 35 | Put the last verification verdict in the volatile suffix | turn.rs, context.rs | S |

## D. Memory (items 36-45)

| # | Feature | Where | Effort |
|---|---|---|---|
| 36 | `memory.search` uses hybrid ranking | tools/memory.rs, memory.rs | S |
| 37 | `memory.explain` shows score components | tools/memory.rs | S |
| 38 | `memory.stats` (active/superseded/expired) | tools/memory.rs | S |
| 39 | `memory.history` for a key's lineage | tools/memory.rs | S |
| 40 | Save-time superseded lineage instead of overwrite | memory.rs | S |
| 41 | `memory.save` batch | tools/memory.rs | S |
| 42 | `memory.pin` / importance flag | tools/memory.rs | S |
| 43 | `memory.note` update/remove by substring | tools/memory.rs | S |
| 44 | Recall access tracking in ranking and pruning | memory.rs | M |
| 45 | `memory.export` / `memory.import` | tools/memory.rs | M |

## E. Skills and learning (items 46-55)

| # | Feature | Where | Effort |
|---|---|---|---|
| 46 | Enforce skill `min_vikram` and `requires` | skills/loader.rs, runtime/skills.rs | M |
| 47 | Role-tagged skills activate for the matching agent role | runtime/skills.rs | S |
| 48 | Pass the workspace into skill selection | runtime/skills.rs | S |
| 49 | Activation journal and `skill.stats` | runtime/turn.rs, tools/skills.rs | M |
| 50 | `triggers:` skill frontmatter | skills/metadata.rs, activation.rs | S |
| 51 | `not_when:` skill suppression | skills/activation.rs | S |
| 52 | Check declared skill permissions against policy | skills/trust.rs | M |
| 53 | `skill.history` / `skill.rollback` tools | skills/history.rs, tools/skills.rs | S |
| 54 | Session skill pin | runtime/skills.rs, tools/skills.rs | S |
| 55 | Content-hash dedup for learning proposals | runtime/learning.rs | S |

## F. Code intelligence (items 56-60)

| # | Feature | Where | Effort |
|---|---|---|---|
| 56 | `codeindex status` (age, counts, stale?) | codeindex, tools/codeindex.rs | S |
| 57 | Stale-index notice on search | codeindex, tools/codeindex.rs | S |
| 58 | Unreferenced-symbol report | codeindex | M |
| 59 | Symbol-kind filter and per-file outline | codeindex, tools/codeindex.rs | S |
| 60 | Reference locations (file:line:col) | codeindex | M |

## G. CLI and commands (items 61-70)

| # | Feature | Where | Effort |
|---|---|---|---|
| 61 | `sessions show --json` | cli/main.rs | S |
| 62 | `sessions list --sort updated\|created\|title` | cli/main.rs, store | S |
| 63 | `sessions list --project <path>` | cli/main.rs | S |
| 64 | `sessions unarchive <id>` | cli/main.rs | S |
| 65 | `sessions rm --keep-workspace` | cli/main.rs | S |
| 66 | `sessions export --latest` | cli/main.rs | S |
| 67 | `usage --by-model` | cli/usage.rs | S |
| 68 | `usage --since 24h` | cli/usage.rs | M |
| 69 | `vikram commands --json` | cli/main.rs | S |
| 70 | `vikram config validate <path>` | cli/main.rs | S |

## H. Sessions and history in the TUI (items 71-80)

| # | Feature | Where | Effort |
|---|---|---|---|
| 71 | Persist composer history per session | tui/editor.rs, cli/terminal.rs | M |
| 72 | Persist unsent drafts per session | tui/app.rs, cli/terminal.rs | M |
| 73 | Accept unique session-id prefixes | cli/main.rs, terminal.rs | M |
| 74 | Dot marker on tabs with unsent drafts | tui/panels.rs | S |
| 75 | `Alt+1..9` jumps to a tab | tui/input.rs | S |
| 76 | Confirm closing a session that is working | tui/input.rs, cli/terminal.rs | S |
| 77 | Session picker opens on the current session | cli/terminal.rs | S |
| 78 | History search shows `match / total` | tui/panels.rs | S |
| 79 | Duplicate verb in the session picker | tui/picker.rs, terminal.rs | M |
| 80 | Blank rename explains itself | tui/input.rs | S |

## I. Composer and editor (items 81-90)

| # | Feature | Where | Effort |
|---|---|---|---|
| 81 | Undo/redo (`Ctrl+Z`, `Ctrl+Shift+Z`) | tui/editor.rs, input.rs | M |
| 82 | `Ctrl+Delete` deletes the next word | tui/editor.rs | S |
| 83 | `Ctrl+K` kills to end of line | tui/editor.rs | S |
| 84 | Keep the preferred column on vertical moves | tui/editor.rs | S |
| 85 | Continue Markdown lists on newline | tui/editor.rs | S |
| 86 | History at the draft's first/last line | tui/input.rs | S |
| 87 | Draft word/character count | tui/ui.rs | S |
| 88 | Scroll long drafts keeping the caret visible | tui/ui.rs, app.rs | M |
| 89 | Restore a draft refused by Submit/Queue/Steer | cli/terminal.rs | S |
| 90 | Click the composer to place the caret | tui/ui.rs, terminal.rs | M |

## J. Transcript and panels (items 91-100)

| # | Feature | Where | Effort |
|---|---|---|---|
| 91 | `Home` jumps to the transcript top | tui/input.rs, app.rs | S |
| 92 | `Alt+Up/Down` jumps between user turns | tui/input.rs, app.rs | M |
| 93 | `/copy-code` copies the last fenced block | tui/commands.rs, terminal.rs | S |
| 94 | Render Markdown task-list checkboxes | tui/markdown.rs | S |
| 95 | Tool rows show their duration | tui/conversation.rs | S |
| 96 | Fold/unfold every tool row at once | tui/input.rs, app.rs | S |
| 97 | First Esc clears the picker filter | tui/input.rs | S |
| 98 | Cycle to the next failed tool call | tui/input.rs, conversation.rs | S |
| 99 | Click the "new output below" notice | tui/conversation.rs | S |
| 100 | Copy a read-only panel's body | tui/panels.rs, input.rs | S |

## K. Status, help and onboarding (items 101-110)

| # | Feature | Where | Effort |
|---|---|---|---|
| 101 | Approvals-waiting badge in the status bar | tui/panels.rs | S |
| 102 | Degraded-worker badge until acknowledged | tui/panels.rs | S |
| 103 | Compaction count segment `⟳ N` | tui/panels.rs | S |
| 104 | Bench footer names the slowest row | bench/main.rs | S |
| 105 | Git branch segment in the status bar | tui/app.rs, panels.rs | M |
| 106 | Session id and cwd in `/status` | cli/terminal.rs | S |
| 107 | Queue/steer counts in `/status` | cli/terminal.rs | S |
| 108 | Flag interrupted sessions in `sessions list` | cli/main.rs | S |
| 109 | Doctor prints ok/warn/fail counts | cli/doctor.rs | S |
| 110 | Daemon heartbeat in `/status` | cli/terminal.rs | S |

## L. Help and docs (items 111-120)

| # | Feature | Where | Effort |
|---|---|---|---|
| 111 | Filterable F1 help overlay | tui/input.rs, app.rs | M |
| 112 | Show command aliases in the palette | tui/commands.rs | S |
| 113 | Show each command's shortcut | tui/commands.rs, panels.rs | S |
| 114 | Show argument syntax for commands with args | tui/commands.rs | S |
| 115 | Scrollable custom-command browser | cli/terminal.rs, tui/panels.rs | S |
| 116 | Config-aware empty screen (missing key) | tui/ui.rs | S |
| 117 | `vikram init` prints next steps | cli/main.rs | S |
| 118 | First-run `doctor` hint | cli/main.rs | S |
| 119 | Command-index drift test for `docs/cli.md` | cli tests, docs/cli.md | S |
| 120 | Doctor names the config file it loaded | cli/doctor.rs | S |

## M. Gateway adapters (items 121-135)

| # | Feature | Where | Effort |
|---|---|---|---|
| 121 | Feishu card edit/finalize for streamed answers | gateway/feishu.rs | M |
| 122 | Mattermost emoji reactions | gateway/mattermost.rs | S |
| 123 | Google Chat reactions | gateway/google_chat.rs | S |
| 124 | Discord native polls | gateway/discord.rs | S |
| 125 | WhatsApp reactions + read marking | gateway/whatsapp_cloud.rs | M |
| 126 | Signal reaction lifecycle | gateway/signal.rs | M |
| 127 | Host typing/status lifecycle around handlers | gateway/host.rs | M |
| 128 | Slack assistant thread status | gateway/slack.rs | M |
| 129 | BlueBubbles tapbacks + typing | gateway/bluebubbles.rs | M |
| 130 | WeCom template cards | gateway/wecom.rs | M |
| 131 | QQ message recall | gateway/qqbot.rs | S |
| 132 | DingTalk message recall | gateway/dingtalk.rs | S |
| 133 | Matrix polls | gateway/matrix.rs | S |
| 134 | ntfy Click/Actions headers | gateway/ntfy.rs | S |
| 135 | A2A `message/stream` | gateway/a2a.rs | L |

## N. Inbound reliability (items 136-145)

| # | Feature | Where | Effort |
|---|---|---|---|
| 136 | Durable inbound dedup across restarts | cli/gateway.rs, gateway/delivery.rs | M |
| 137 | Durable inbound inbox before ack | gateway/ingress.rs | L |
| 138 | Queue-full backpressure with `Retry-After` | gateway/ingress.rs | S |
| 139 | LINE redelivery dedup | cli/gateway.rs | S |
| 140 | Google Chat message dedup | cli/gateway.rs | S |
| 141 | Teams activity dedup | cli/gateway.rs | S |
| 142 | Inbound `X-Request-Id` correlation | gateway/ingress.rs, event.rs | S |
| 143 | 415 for wrong Content-Type | gateway/ingress.rs | S |
| 144 | Attachment-skip notice in the session | cli/gateway.rs | S |
| 145 | Handler time budget with 503 | gateway/ingress.rs | S |

## O. Scheduler and jobs (items 146-155)

| # | Feature | Where | Effort |
|---|---|---|---|
| 146 | Deliver a job result to `gateway:<platform>:<chat>` | daemon/notify.rs, gateway/delivery.rs | M |
| 147 | `cron show --upcoming N` | daemon/cli.rs, cron.rs | S |
| 148 | Per-job concurrency key | daemon/jobs.rs, daemon.rs | M |
| 149 | Auto-pause after repeated failures | daemon/daemon.rs | S |
| 150 | Retry only transient failures | daemon/jobs.rs | S |
| 151 | Job dependency gate `--after <job>` | daemon/jobs.rs, daemon.rs | M |
| 152 | `on job.failed:<name>` trigger | daemon/triggers.rs | S |
| 153 | Script job env (`--env K=V`) | daemon/jobs.rs, runner.rs | S |
| 154 | Job output file (`--output-file`) | daemon/runner.rs | S |
| 155 | Webhook delivery retry with backoff | daemon/notify.rs | M |

## P. Link and ACP (items 156-170)

| # | Feature | Where | Effort |
|---|---|---|---|
| 156 | `GET /sessions/{id}` transcript tail | link/server.rs | M |
| 157 | `POST /sessions` create | link/server.rs | M |
| 158 | `POST /sessions/{id}/cancel` | link/server.rs | S |
| 159 | Submit `Idempotency-Key` | link/server.rs | S |
| 160 | Approval expiry + countdown | link/server.rs, wire.rs | M |
| 161 | WebSocket ping/pong liveness | link/server.rs | S |
| 162 | Audit query filters | link/server.rs, audit.rs | S |
| 163 | Sessions pagination cursor | link/server.rs | S |
| 164 | ACP `session/load` | acp/lib.rs, cli/acp.rs | M |
| 165 | ACP image prompt blocks | acp/lib.rs | M |
| 166 | Typed `stopReason` | acp/lib.rs | S |
| 167 | Typed `session/update` projection | acp/lib.rs | M |
| 168 | Typed permission option kinds | acp/lib.rs | S |
| 169 | Terminal idle reaping | acp/lib.rs | S |
| 170 | Offer `allow_always` only when persistable | cli/acp.rs | S |

## Q. Store and data lifecycle (items 171-180)

| # | Feature | Where | Effort |
|---|---|---|---|
| 171 | `files verify` detects vanished/changed artifacts | store/lib.rs, cli | S |
| 172 | Artifact checksum dedupe | store/lib.rs | S |
| 173 | Session export bundle (journal+artifacts+changes) | store/lib.rs | M |
| 174 | `sessions list --sort` | store/lib.rs | S |
| 175 | Idempotent usage recording by request id | store/lib.rs | S/M |
| 176 | Read-only store open for reports | store/lib.rs | S |
| 177 | `workspace gc` for old checkpoints | store/lib.rs | M |
| 178 | `projects check` for moved/vanished dirs | store/lib.rs, cli | S |
| 179 | `store audit` for cross-table orphans | store/lib.rs | M |
| 180 | Journal payload size cap | store/lib.rs | S |

## R. Voice (items 181-190)

| # | Feature | Where | Effort |
|---|---|---|---|
| 181 | `transcribe --json` with token timings | voice/asr.rs, cli/voice.rs | S |
| 182 | `transcribe --srt/--vtt` | voice/asr.rs | S |
| 183 | `transcribe --segment <secs>` for long audio | voice/asr.rs | M |
| 184 | `say --wav <path>` | voice/session.rs, cli/voice.rs | S |
| 185 | `say --dry-run` prints argv | voice/session.rs | S |
| 186 | `voice vad calibrate` | voice/vad.rs | M |
| 187 | `voice speak-preview` | voice/session.rs | S |
| 188 | `tts_replacements` config | voice/lib.rs | M |
| 189 | TTS clip cache | voice/session.rs | M |
| 190 | `transcribe --compare a,b` | cli/voice.rs, voice/asr.rs | M |

## S. Companion (items 191-200)

| # | Feature | Where | Effort |
|---|---|---|---|
| 191 | `--dump-frame <path.ppm>` | companion/lib.rs, overlay | S |
| 192 | Preview flags (`--preview-mood`, level) | overlay/args.rs | S |
| 193 | `--idle-secs` configurable auto-hide | overlay/presence.rs | S |
| 194 | `--margin` / `--gap` placement | overlay/layout.rs | S |
| 195 | Pin binds an output + fallback | overlay/pin.rs, surface.rs | M |
| 196 | `companion --status` | cli/companion.rs | S |
| 197 | Plan progress styling | companion/card.rs | S |
| 198 | `--hold-ms` bubble hold | overlay/stream.rs | S |
| 199 | Feed-lost glyph | overlay/bridge.rs | S |
| 200 | `--no-text` private mode | overlay/panel.rs | S |

## T. Sandbox, MCP, evolution, performance (items 201-220)

| # | Feature | Where | Effort |
|---|---|---|---|
| 201 | Read-only `Review` sandbox profile | sandbox/lib.rs | M |
| 202 | `sandbox rules --json` | sandbox/lib.rs, cli | S |
| 203 | VCS write guard (`.git/hooks`, `.git/config`) | sandbox/lib.rs | S |
| 204 | `sandbox env` audit (names, redacted values) | sandbox/lib.rs | S |
| 205 | Symlink-aware sandbox path checks | sandbox/lib.rs | M |
| 206 | Resource limits (rlimit) for sandboxed commands | sandbox/lib.rs | M |
| 207 | bwrap capability probe with missing-flag name | sandbox/lib.rs | S |
| 208 | Denial escalation budget | sandbox/lib.rs, runtime | S |
| 209 | `mcp tools` with annotations | mcp/client.rs, cli | S |
| 210 | MCP pagination cursors | mcp/client.rs | M |
| 211 | Per-server stderr log + `mcp logs` | mcp/client.rs | M |
| 212 | MCP schema pre-validation | mcp/client.rs | M |
| 213 | MCP result size cap | mcp/client.rs | S |
| 214 | Reconnect a dead server on demand | mcp/client.rs | M |
| 215 | Show `initialize.instructions` | mcp/client.rs | S |
| 216 | `evolution feedback <id> good\|bad` | evolution/store.rs | S |
| 217 | `evolution curate --dry-run` | evolution/curator.rs | M |
| 218 | `evolution experiences --outcome/--since` | evolution/store.rs | S |
| 219 | Session indexes + `PRAGMA optimize` | store/lib.rs | S |
| 220 | GPU fused screenshot preprocessing | gpu/lib.rs | M |


## Implemented from this catalogue

- 61-63, 69-70: sessions show/list JSON+sort+project, commands JSON, config validate path (397 CLI tests).
- 181: `voice transcribe --json` (token timings when wavo exposes them).
- 191: companion overlay `--dump-frame <path.ppm>`.
- 213: MCP tool-result cap at 64 KiB with an explicit marker.
- 139-141: LINE / Google Chat / Teams inbound dedup.
- 143: 415 for non-JSON webhook bodies on JSON routes.
- 149: auto-pause after repeated job failures, with one `job.paused` audit row.
- 11,12,14,18,25: fs.edit replace_all, fs.read tail, search files_only, fs.stat (registered, 160 tools), fs.glob kind/depth.
- 171,172,176,180,219: artifact verify, checksum dedupe, read-only open, journal cap, session indexes.
- 82-85,91: Ctrl+Delete, Ctrl+K, preferred column, Markdown list continuation, transcript Home.
- 210,212,214,215: MCP pagination, shallow schema validation, dead-child reconnect, initialize instructions.
- 202,203,204,207: sandbox rules/env JSON, VCS write guards, bwrap capability probe.
- 93,94,96,97: /copy-code, task-list checkboxes, fold-all tool rows, Esc-clears-filter.
