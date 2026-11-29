# Audit 02 — The tool surface

Scope: `crates/vikram-runtime/src/tools/**` (all 34 files, incl. `core.rs`, `families.rs`,
`catalogue.rs`, `verify/stack.rs`), `crates/vikram-runtime/src/{computer.rs,orchestrator.rs,spill.rs}`,
`crates/vikram-mcp/src/**`, `crates/vikram-codeindex/src/lib.rs`.
Baseline: Claude Code's ~54 tools (core + conditional), as listed in the brief.

Read-only. Every claim carries the file:line it was read from. Nothing here was executed against a
live model; "inferred" marks the two or three judgements that follow from code rather than a run.

---

## 1. The count is real: 125 builtins, and the number is pinned by a test

`crates/vikram-runtime/src/tools/core.rs:1060-1079` asserts exactly 125 registered builtins and
fails if any tool lacks a gate in `gate_for`. 112 registrations in `core.rs:516-631` plus 13 in
`computer.rs:1800-1816` = 125. The mode-gated counts are pinned too (`core.rs:1045-1056`):

| mode | schemas advertised |
|---|---|
| ask / edit-ok / allow-list / smart / yolo | 125 |
| unattended | 114 (11 interactive + destructive removed) |
| plan | 59 (read-only only) |

Then `families.rs` cuts that 125 down again for the actual request. That second cut — not the
125 — is what the model sees.

---

## 2. Three gates, in order, and only the last one bites

```
125 registered
  → gate_for(name)            core.rs:250      action/destructive/interactive per mode
  → admit(specs, facts, sticky) families.rs:292  family inference, then a 40-tool ceiling
  → the model's tool list     turn.rs:4317      specs_for_mode(mode)
```

**Gate 1 (posture).** Sound. `plan` keeps only `ActionKind::Read`; `unattended` drops tools that
need a human. Exception: any name `gate_for` does not know defaults to **Read** (`core.rs:407-409`),
so every MCP tool (`mcp.<server>.<tool>`) and every daemon-extension tool is classified read-only
and admitted in every posture, including plan.

**Gate 2 (families).** `families_for` (`families.rs:96-115`) starts from `Core` alone and adds a
family **only** for an observed fact: a build manifest or code index → `CodeIntelligence`; a
display → `Desktop`; a loaded plugin → `Plugins`; a configured gateway → `Messaging` + `Remote`;
`mpv` on PATH → `Media`. Nothing ever opens `Fs`, `Search`, `Shell`, `Memory`, `Agents`, or `Meta`.

Consequence, on this very repository (`Cargo.toml` present, desktop session): 13 core + 8 code
intelligence + 13 desktop = **34 schemas**, and *no web, no memory, no delegation, no PDF, no
delete, no git write, no PTY*. Add a configured gateway and the arithmetic breaks: 13 + 8 + 13 + 4 (messaging) + 13 (remote) = 51,
so the `DROP_ORDER` loop (`families.rs:269-318`) removes `Messaging` (47 left) and then all 13
`computer.*` tools (34 left). Turning on messaging silently costs the desktop tools — a family the
operator never asked to trade away — and `web.search` was never in the request to begin with.

**Gate 3 (ceiling).** `MAX_TOOLS = 40`, `MAX_SCHEMA_TOKENS = 4000` (`families.rs:91-92`). The loop
drops whole families in `DROP_ORDER` (`families.rs:269-281`) but **never truncates the final list**,
and `pinned()` (`families.rs:283-285`) exempts `Core`, `Meta`, sticky tools, and every *unclassified*
name. So MCP tools — which `family_of` deliberately returns `None` for (`families.rs:172`,
asserted at `families.rs:481-483`) — are always pinned. Three MCP servers advertising 60 tools puts
73 schemas in the request and the 40 ceiling silently does nothing. The ceiling is a promise the
code only keeps for the tools it wrote itself.

---

## 3. Inventory — all 125 registered tools

Legend: **D** = in the default 13-tool surface; **fam** = family from `families.rs:120-174`;
verdict is one line, judged against its Claude Code counterpart where one exists.

### Core (13) — always advertised

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `fs.read` | fs.rs:182 | ✅ | Line-numbered, paged, char-boundary-safe. No image/PDF, and a >20 KB single line is clipped mid-line with no way back (fs.rs:150-158). |
| `fs.write` | fs.rs:313 | ✅ | Diff preview (fs.rs:337) + per-session checkpoint (fs.rs:299). Refuses >4 MiB. |
| `fs.edit` | fs.rs:505 | ✅ | Best tool in the catalogue: unique-match, whitespace/CRLF-tolerant retry, "closest line" hint on failure (fs.rs:432-498). No `replace_all`, no multi-edit, rewrites the whole file. |
| `fs.list` | fs.rs:238 | ✅ | Non-recursive, lexicographic, skips only `.git`/`target`. No sizes, mtimes, or glob — this is why there is no Glob. |
| `search.text` | search.rs:24 | ✅ | Real ripgrep semantics via `ignore`: gitignore, binary skip, glob filter, context lines, char columns. Loads each ≤1 MB file whole (search.rs:155). |
| `shell.run` | shell.rs:128 | ✅ | 30 s default, **120 s hard ceiling** (shell.rs:180), no stdin, no background, stdout/stderr concatenated (not interleaved), head/tail truncation destroys the middle with no spool. |
| `update_plan` | process.rs:466 | ✅ | Whole-plan replacement, no read-back, 50-step cap (process.rs:449). |
| `ask_user` | interact.rs:10 | ✅ | A genuine blocking question: the turn parks on a oneshot and appends `User answered:` (turn.rs:3789-3811). One question at a time, choices only. |
| `verify` | verify.rs:18 | ✅ | Strongest tool here: 600 s build + 600 s test (verify/stack.rs:13-14), cargo scoped to the changed packages, structured `FAIL step=… kind=…` plus a repair instruction naming files (verify.rs:200-244). |
| `git` | shell.rs:343 | ✅ | Five read-only subcommands with fixed flags (`log -20`, `branch -a`), no path filter, revision argument hardened against injection (shell.rs:392-403). |
| `tools.search` | catalogue.rs:239 | ✅ | Discovery + sticky promotion; ranks name hits over description hits (catalogue.rs:316-360). Excludes `Core` **and `Meta`** — see the Meta table in §3. |
| `output.read` | core.rs:115 | ✅ | Reads the spool the host wrote (runtime.rs:2223). Genuinely better than Claude's file-based spill — but see the ordering bug in §6. |
| `skill.load` | skills.rs:57 | ✅ | Works because the skill catalogue is injected as a system message every turn (turn.rs:4036-4049), not because `skill.list` is reachable. |

### Fs (3)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `fs.delete` | fs.rs:654 | ❌ | Files only — `remove_file`, so no directory removal, no recursive, no confirmation of size. |
| `doc.read` | doc.rs:52 | ❌ | PDF/DOCX/XLSX → text; needs `pdftotext`/`unzip` on PATH; 16 MiB cap; no images, no page ranges for PDFs. |
| `db.backup` | db.rs:41 | ❌ | SQLite copy + `integrity_check`. Correct but niche; it is a CLI concern wearing a tool's clothes. |

### Search (3) — the entire network-research story, all hidden

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `web.search` | web.rs:75 | ❌ | Bing HTML scrape, or Brave with a key; 600 s cache. Zero results is reported as **failure**, which is right (web.rs:153-156). |
| `research` | research.rs:26 | ❌ | 3 query variants → 5 pages → 1500 chars/page → one digest, 45 s budget. The best answer to "WebFetch" in the tree, and invisible. |
| `cross_check` | cross_check.rs:22 | ❌ | Same question to a second model, refuses to pick one silently or compare a model with itself. Nice discipline, no Claude equivalent. |

### Shell (23)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `terminal` | shell.rs:191 | ❌ | Real PTY: open/write/read/resize/close/list, owned per session (shell.rs:244). The only way to drive an interactive process — and it is invisible. |
| `terminal.exec` | terminal.rs:160 | ❌ | One command in docker/ssh. Requires a configured backend. |
| `build.run` | shell.rs:422 | ❌ | Fixed `cargo build` / `npm run build` / `make`, no args, 120 s. |
| `test.run` | shell.rs:470 | ❌ | Fixed `cargo test` / `pnpm test` / `pytest`, no filter, 120 s. |
| `test_run` | verify.rs:621 | ❌ | A second `cargo test` tool, name differs by an underscore. Pure duplicate. |
| `build_check` | verify.rs:664 | ❌ | A second `cargo build` tool. Pure duplicate. |
| `process` | process.rs:11 | ❌ | `ps aux` / `kill`; refuses its own process tree (process.rs:157-189). |
| `task` | process.rs:224 | ❌ | `$VIKRAM_HOME/tasks.json` create/list/update. A third tracker (see `update_plan`, `kanban.*`). |
| `diagnostics.collect` | hive_roster.rs:584 | ❌ | Host diagnostics bundle. |
| `system.status` | system.rs:26 | ❌ | load/mem/disk — one line the prompt already carries (`machine_line`). |
| `system.threats` | threat.rs:43 | ❌ | Failed-auth count from journald/log. |
| `git.status` | git.rs:92 | ❌ | Short status + branch. |
| `git.diff` | git.rs:126 | ❌ | Working tree or `--cached`. |
| `git.log` | git.rs:173 | ❌ | Oneline. |
| `git_commit` | git.rs:215 | ❌ | `add` + `commit -m`, argv-based (no shell), refuses option-looking paths. No amend, no push. |
| `git_branch` | git.rs:296 | ❌ | Create or list. |
| `git_stash` | git.rs:349 | ❌ | push/pop/list. |
| `git_status` | git.rs:449 | ❌ | Same as `git.status`, different name (macro alias at git.rs:445). |
| `git_diff` | git.rs:467 | ❌ | Same as `git.diff`. |
| `git_log` | git.rs:484 | ❌ | Same as `git.log`. |
| `git.commit` | git.rs:397 | ❌ | Same as `git_commit`. |
| `git.branch` | git.rs:414 | ❌ | Same as `git_branch`. |
| `git.stash` | git.rs:431 | ❌ | Same as `git_stash`. |

Twelve git tools, six capabilities. Both spellings are registered (`core.rs:532-544`), so the model
sees `git.status` **and** `git_status` in the same request and has to choose.

### CodeIntelligence (8) — advertised whenever a build manifest exists

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `lsp.hover` | lsp.rs:161 | ❌* | 0-based line, UTF-16 column (lsp.rs:23-27) — correct LSP semantics, easy for a model to get wrong; the schema says so. |
| `lsp.definition` | lsp.rs:184 | ❌* | Jumps to definition. |
| `lsp.references` | lsp.rs:207 | ❌* | All references, declaration included. |
| `lsp.symbols` | lsp.rs:230 | ❌* | File symbol list. |
| `lsp.diagnostics` | lsp.rs:260 | ❌* | Diagnostics for **one named file**, on demand. Nothing runs it after an edit. |
| `codeindex` | codeindex.rs:139 | ❌* | index/search/symbols/definitions/references/imports. Regex extraction for 7 languages (codeindex.rs:452-463) — no real parser, so macro-heavy Rust is partly invisible. `index` is a synchronous full-tree walk with no timeout. |
| `code_search` | codeindex.rs:398 | ❌* | `ranked_context` — a second front door onto the same index as `codeindex action=search` (codeindex.rs:189-200). |
| `code.review` | browser.rs:809 | ❌* | `git diff --stat` + diff. Belongs in git.rs, duplicates `git.diff`. |

\* advertised only when `SessionFacts.code_index` is true (a build manifest or `.vikram/codeindex.db`).

### Memory (8)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `memory.save` | memory.rs:66 | ❌ | Key/value into SQLite, scoped per bot/global. |
| `memory.search` | memory.rs:112 | ❌ | Substring search only (`MemoryStore::search`), no semantic recall. |
| `memory.list` | memory.rs:178 | ❌ | All entries in a scope. |
| `memory.delete` | memory.rs:233 | ❌ | Key delete. |
| `memory.note` | memory.rs:480 | ❌ | Append to MEMORY.md / USER.md. |
| `memory.consolidate` | memory.rs:281 | ❌ | Dedup + contradiction detection. |
| `relation` | relations.rs:64 | ❌ | People/projects/places with aliases + closeness. No Claude equivalent; genuinely novel. |
| `session.search` | session_search.rs:16 | ❌ | FTS5 over past transcripts, confined to the caller's identity (session_search.rs:66-80). The "why did we decide X" tool — invisible. |

### Agents (20)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `spawn_worker` | orchestrator.rs:974 | ❌ | Typed brief + tool allowlist + file scope + turn budget; returns an id. |
| `worker.collect` | orchestrator.rs:438 | ❌ | Reads the stored artifact. **Non-blocking**: before the worker finishes it answers "no stored result yet (status …)" and the model has to retry blind. |
| `worker.note` | worker_note.rs:16 | ❌ | Leave a note for another worker. |
| `worker.notes` | worker_note.rs:97 | ❌ | Take notes addressed to this worker (empties the mailbox). |
| `worker.resume` | worker_note.rs:177 | ❌ | Re-launch a partial worker. |
| `hive.create` | hive_roster.rs:16 | ❌ | Shared-context group. |
| `hive.list` | hive_roster.rs:58 | ❌ | |
| `hive.show` | hive_roster.rs:111 | ❌ | |
| `hive.delegate` | hive_roster.rs:171 | ❌ | Hand a task to a hive. |
| `hive.delete` | hive_roster.rs:271 | ❌ | Destructive. |
| `bot.list` | hive_roster.rs:315 | ❌ | Saved bot profiles. |
| `bot.show` | hive_roster.rs:360 | ❌ | |
| `bot.create` | hive_roster.rs:417 | ❌ | |
| `agent.list` | hive_roster.rs:482 | ❌ | Duplicates `bot.list` with a second vocabulary. |
| `agent.show` | hive_roster.rs:527 | ❌ | Duplicates `bot.show`. |
| `kanban.create` | kanban.rs:120 | ❌ | Durable card with `depends_on`. |
| `kanban.list` | kanban.rs:210 | ❌ | Filter by status/assignee. |
| `kanban.claim` | kanban.rs:264 | ❌ | Claim a `ready` card for this session. |
| `kanban.update` | kanban.rs:331 | ❌ | Report progress / move status. |
| `kanban.show` | kanban.rs:453 | ❌ | One card in full. |

`kanban.*` is the only tracker with a state machine and ownership; it is also the least reachable.

### Messaging (4)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `message.poll` | message.rs:31 | ❌ | 2-10 option poll; answer arrives as a normal reply. |
| `message.card` | message.rs:122 | ❌ | Provider-native card JSON. |
| `message.draft` | message.rs:180 | ❌ | Preview an unsent message. |
| `message.react` | message.rs:244 | ❌ | Emoji reaction. |

All four need a configured gateway and a human at the other end (`gate_for` marks them interactive).

### Plugins (9 + N callables)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `plugin.execute` | plugins.rs:81 | ❌ | Runs a discovered plugin entry point. |
| `plugin.list` | plugins.rs:127 | ❌ | |
| `plugin.install` | plugins.rs:183 | ❌ | Copies a directory under the plugins dir. |
| `plugin.uninstall` | plugins.rs:231 | ❌ | Destructive. |
| `plugin.enable` | plugins.rs:274 | ❌ | Rewrites the manifest. |
| `plugin.disable` | plugins.rs:317 | ❌ | |
| `plugin.validate` | plugins.rs:360 | ❌ | Manifest check without installing. |
| `plugin.inspect` | plugins.rs:408 | ❌ | Manifest summary. |
| `plugin.deps` | plugins.rs:451 | ❌ | Unsatisfied dependencies. |
| `plugin.<name>` | core.rs:499-506 | ❌ | One per tool a manifest declares; gated as Execute (core.rs:383-398). |

### Media (3)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `media.play` | media.rs:498 | ❌ | YouTube search or URL → `mpv`. Needs mpv + yt-dlp; scraping breaks. |
| `media.stop` | media.rs:539 | ❌ | |
| `media.status` | media.rs:573 | ❌ | |

### Remote (13)

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `browser.fetch` | browser.rs:11 | ❌ | Plain HTTP + `scraper`; body text joined with single spaces (browser.rs:104-131) — headings, code blocks, lists all collapse into one paragraph. 10 k char default, 20 s timeout. Does **not** need a browser despite the name. |
| `browser.dom` | browser.rs:169 | ❌ | Headless Chromium `--dump-dom`, rendered text + optional raw DOM. |
| `browser.links` | browser.rs:242 | ❌ | Text + target list. |
| `browser.screenshot` | browser.rs:306 | ❌ | URL → PNG in the workspace; emits `IMAGE:` (browser.rs:347-350). |
| `browser.open` | browser.rs:377 | ❌ | Long-lived CDP session. |
| `browser.eval` | browser.rs:427 | ❌ | Arbitrary JS in the page. |
| `browser.click` | browser.rs:477 | ❌ | CSS selector. |
| `browser.type` | browser.rs:527 | ❌ | CSS selector. |
| `browser.scroll` | browser.rs:579 | ❌ | |
| `browser.text` | browser.rs:657 | ❌ | Readable text of the open session. |
| `browser.close` | browser.rs:706 | ❌ | |
| `browser.sessions` | browser.rs:766 | ❌ | |
| `deploy.run` | deploy.rs:29 | ❌ | Declared deploy steps + rollback. |

### Desktop (13) — advertised whenever a display exists

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `computer.screenshot` | computer.rs:1291 | ❌* | Full screen → PNG + `IMAGE:` marker; the model does see the pixels. |
| `computer.click` | computer.rs:1340 | ❌* | |
| `computer.type` | computer.rs:1392 | ❌* | |
| `computer.key` | computer.rs:1426 | ❌* | |
| `computer.scroll` | computer.rs:1460 | ❌* | |
| `computer.windows` | computer.rs:1502 | ❌* | |
| `computer.status` | computer.rs:1528 | ❌* | |
| `computer.ocr` | computer.rs:1558 | ❌* | tesseract. |
| `computer.read_screen` | computer.rs:1598 | ❌* | Screenshot + OCR + `IMAGE:`. |
| `computer.look` | computer.rs:1639 | ❌* | Local vision model → **JSON text**, not the image (computer.rs:1674-1684). |
| `computer.clipboard_read` | computer.rs:1689 | ❌* | |
| `computer.clipboard_write` | computer.rs:1716 | ❌* | |
| `computer.notify` | computer.rs:1752 | ❌* | |

\* 13 schemas bought by `display_present()` (families.rs:215-225). On a desktop they crowd out
`Search`/`Memory`/`Agents` and consume a third of the 40-tool budget for a coding turn.

### Meta (5) — **never advertised, never discoverable**

| Tool | file:line | D | Verdict |
|---|---|---|---|
| `verify.status` | verify.rs:119 | ❌ | Session verification ledger + uncovered edits. |
| `permission.check` | interact.rs:65 | ❌ | Asks the real judge (`runtime.judge`) instead of guessing (interact.rs:124). |
| `skill.list` | skills.rs:12 | ❌ | |
| `skill.search` | skills.rs:101 | ❌ | |
| `skill.read` | skills.rs:150 | ❌ | Reads a skill's bundled `references/` file. |

`families_for` never adds `Meta` (families.rs:96-115), and `ToolSearch::catalogue` filters `Meta`
out of its own results (catalogue.rs:225-230) even though the module doc says discovery is "the way
in" (families.rs:45-47). Five tools that no request advertises and no search returns. They are still
*callable* by exact name — `ToolRegistry::get` promotes any successful lookup to sticky
(core.rs:655-664, tested at catalogue.rs:526-545) — so the only path is a model guessing a name it
was never shown.

---

## 4. Capability map against Claude Code

| Claude capability | Status | Vikram equivalent / evidence | Effort |
|---|---|---|---|
| Bash | present | `shell.run` (shell.rs:128). Weaker: no stdin (documented), 120 s ceiling, no background, middle of output lost. | M |
| Bash `run_in_background` + BashOutput/KillShell | **missing** | No background command tool. `terminal` PTY (shell.rs:191) can hold a process, but it is invisible and unpollable by id. | M |
| Read (numbered, offset/limit) | present | `fs.read` (fs.rs:182), line numbers + paging + absolute numbering. | — |
| Read images / PDFs | partial | `doc.read` PDF→text (doc.rs:52, needs `pdftotext`); images only via `computer.screenshot`/`browser.screenshot` `IMAGE:` marker (turn.rs:2794-2806); no tool returns an image file. User attachments exist only in the headless CLI (chat.rs:82-93, 10 MiB). | M |
| Write | present | `fs.write` (fs.rs:313) + preview + checkpoint. 4 MiB cap. | — |
| Edit exact replace | present | `fs.edit` (fs.rs:505), better failure messages than Claude's. No `replace_all`. | S |
| Glob (mtime-sorted) | **missing** | No filename discovery at all. `fs.list` is one directory (fs.rs:238); `search.text` needs content to match. | S |
| Grep (ripgrep, context) | present | `search.text` (search.rs:24) — context lines, glob, regex opt-in, gitignore. | — |
| NotebookEdit | **missing** | `grep -ri 'notebook\|ipynb'` over `crates/` → zero hits. | M |
| WebFetch | partial | `browser.fetch` (browser.rs:11) returns space-joined text with no structure; `research` (research.rs:26) is closer to Claude's fetch+summarize but hidden. | S |
| WebSearch | present | `web.search` (web.rs:75), Bing HTML / Brave key. Hidden by default. | S |
| Agent/Task (spawn) | present | `spawn_worker` (orchestrator.rs:974) with allowlist + file scope + turn budget — richer than Claude's Task. | — |
| TaskList / TaskGet / TaskStop | **missing** | No `worker.list`, no `worker.status`, no stop. `worker.collect` needs an id the model must remember; nothing enumerates running workers. | S |
| TodoWrite | present | `update_plan` (process.rs:466) — whole-list replace, rendered to the operator. | — |
| AskUserQuestion | present | `ask_user` (interact.rs:10) + real wait (turn.rs:3789). One question per call vs Claude's up-to-4. | S |
| EnterPlanMode / ExitPlanMode | **missing** | `PermissionMode::Plan` exists only as an operator posture (`/mode plan`, settings.rs:936). No tool enters or leaves it, no plan-approval gate. A model cannot propose-then-execute. | M |
| ToolSearch (deferred schemas) | present | `tools.search` (catalogue.rs:239) + sticky promotion. Broken for `Meta` (see §3, Meta). | S |
| Skill | present | `skill.load` (skills.rs:57); catalogue pre-injected (turn.rs:4042-4049). `skill.read` unreachable. | S |
| LSP hover/definition/references/diagnostics | present | 5 tools (lsp.rs:161-260), correct 0-based/UTF-16 coordinates. Diagnostics are per-file on demand; nothing runs them after an edit. | M |
| PowerShell | missing | Non-goal on this platform; `shell.run` uses `$SHELL`. | — |
| Workflow / REPL / BrowserBatch | missing | No scripted multi-step tool; each browser action is a round trip. | L |
| SendMessage / ListAgents | present | `hive.delegate`, `bot.*`, `agent.*`, `worker.note` (hive_roster.rs, worker_note.rs). | — |
| SendFile | missing | No tool hands a file to the user; the operator reads the workspace. | S |
| CronCreate | missing (in-tree) | The daemon owns a scheduler and installs tools via `install_extension` (daemon/src/tools.rs:27) — nothing in this slice. | M |
| EnterWorktree / ExitWorktree | **missing** | Only `verification.rs` mentions worktrees; no tool. | M |
| SubagentHandback | missing | No handback channel; `worker.resume` is the nearest thing. | S |
| Poll / Yield | missing | No sleep/yield; a long job must be a worker or a PTY. | S |
| SubscribePR | missing | No GitHub/PR tool anywhere in `crates/`. | L |
| MCP registry | present | `mcp.<server>.<tool>` (skills.rs:193) with per-server Private/Public (mcp.rs:76-90). Bypasses the tool ceiling (§2). | S |
| Computer / Navigate | present | 13 `computer.*` (computer.rs:1291-1763) + 12 `browser.*`. | — |

---

## 5. Reachability: what is genuinely useful and cannot be found

The default surface is 13 tools. Everything below is registered, works, and is invisible until the
model guesses to call `tools.search` with the right words.

| # | Tool | Why its absence hurts | Recovery path today |
|---|---|---|---|
| 1 | `web.search` + `research` | No network research at all. A question about a library version or an API change has no tool. | `shell.run curl` — no HTML extraction, no snippet ranking |
| 2 | `doc.read` | A PDF or XLSX in the workspace is unreadable; `fs.read` refuses it as binary. | none |
| 3 | `session.search` | "Why did we decide this last week" is unanswerable; the FTS index is maintained and never consulted. | none |
| 4 | `memory.*` | The memory system is invisible, so nothing is ever saved or recalled by the model. | none |
| 5 | `spawn_worker` + `worker.collect` | No delegation; a 20-file refactor stays serial. | none |
| 6 | `terminal` | No way to drive an interactive program (a REPL, a TUI, `ssh`, a password prompt). | none |
| 7 | `git_commit` / `git.branch` / `git.stash` | Only read-only git is core. The model can see changes and cannot commit them. | `shell.run git commit` (works, but the approval prompt no longer names it) |
| 8 | `skill.read` | A skill's `references/*.md` cannot be opened — and it cannot even be found through `tools.search`. | none |
| 9 | `task` / `kanban.*` | No durable multi-step board; `update_plan` is per-session and replaced wholesale. | none |
| 10 | `verify.status` | The "did anything actually get verified" ledger is unreachable and unsearchable. | none |

Honourable mentions: `fs.delete` (a model that wants to remove a file must shell out), `process`,
`build.run`/`test.run`, `system.status`, `message.*` (gateway-gated, correctly), `plugin.list`
(hidden, so a plugin's existence is only learnable from the prompt), `permission.check`,
`computer.*` (reachable on a desktop, which is the wrong half of the deal).

`tools.search` itself is a decent bridge — full schemas back, sticky for the process lifetime,
name-before-description ranking (catalogue.rs:316-360) — but it fails at the two moments that
matter: a model that does not know a capability exists does not search for it, and `Meta` is
excluded from its own answer.

---

## 6. Quality kills — tools that are traps

| # | Trap | Evidence | Effect |
|---|---|---|---|
| 1 | **Truncation happens before spilling, and the spool then lies about it** | 78 `truncated()` call sites across 26 tool files cut results to head 15 000 + tail 4 000 first (core.rs:17-19, 774-788). Only afterwards does `spool_output` (runtime.rs:2209-2232) digest to the 6 000-char `tool_output_ceiling` (config.rs:585) and spool — and the pointer it appends says *"full text spooled as output `{id}`"* (spill.rs:88). | For `shell.run`, `git.diff`, `search.text`, `verify` and `doc.read` the middle of the original was already destroyed, so `output.read` returns the truncated 19 KB and calls it the full text. The model is told the data is recoverable when it is not. |
| 2 | **`shell.run` cannot finish a real build** | `timeout_ms` clamped to 1 000..120 000 (shell.rs:180); wall clock 600 s is what `verify` uses (verify/stack.rs:13). | `cargo test --workspace` on this repo dies at 2 min, `ok=false`, partial output, and the process is killed so the next attempt starts cold. |
| 3 | **No stdin, no background, no interleaving** | shell.rs:38-99 concatenates stdout then stderr with a `[stderr]` marker; no stdin pipe. | A prompt-taking command hangs to its timeout; interleaved output loses its ordering, which is exactly what a compiler error needs. |
| 4 | **`fs.read` clips a long line mid-line** | fs.rs:150-158: one line over the 20 KB budget is truncated and the remainder is unreachable — there is no byte offset, only `offset` (lines). | A minified JS/JSON/SVG file, or a file with one enormous line, cannot be read past the first 20 KB. |
| 5 | **`fs.read` cannot say "this is a binary, here is what it is"** | fs.rs:220-229: `read_to_string` error → `cannot read … stream did not contain valid UTF-8`. | No size, no MIME guess, no image/PDF fallback, no pointer to `doc.read` or `computer.look`. |
| 6 | **`fs.write`/`fs.edit` refuse anything over 4 MiB** | fs.rs:9, fs.rs:358, fs.rs:611. | A model generating a 5 MB file gets a refusal with no path forward (no chunk-append mode, no `fs.append`). |
| 7 | **`fs.delete` cannot delete a directory** | fs.rs:703 `remove_file`. | `rm -rf` via shell is the only route, which is the destructive path the policy tier was built to catch. |
| 8 | **Twelve git tools for six capabilities** | git.rs:92-489; both `git.status` and `git_status` registered (core.rs:532-544). | Schema tokens spent twice and two names for one verb in the same request; the model has to guess which spelling this build prefers. |
| 9 | **Three trackers, one truth** | `update_plan` (process.rs:466, Core), `task` (process.rs:224, Shell/hidden), `kanban.*` (Agents/hidden). | The model updates a plan the operator watches, while the durable board says something else. Nothing reconciles them. |
| 10 | **`Meta` is undiscoverable by construction** | families.rs:96-115 never opens `Meta`; catalogue.rs:225-230 filters it from search. | 5 tools reachable only by guessing an exact name — including `skill.read`, which `skill.load` implicitly needs. |
| 11 | **The ceiling is not enforced** | `admit` (families.rs:292-318) never truncates; `pinned()` exempts unclassified names. MCP tools are unclassified by design (families.rs:481-483). | 40-tool promise silently broken by any MCP server; context blow-up with no diagnostic. |
| 12 | **Sticky is process-global, not per-session** | `ToolRegistry.sticky` (core.rs:452) lives on the registry, not the session. | In a daemon, one session's `tools.search` widens every other session's tool list for the life of the process. |
| 13 | **`worker.collect` reads as a failure while work is in flight** | orchestrator.rs:474-480: "no stored result yet (status …)", `ok=false`. | The model is told its delegation failed; with no `worker.list`/status tool it can only retry the same id blindly. |
| 14 | **Duplicate alias macro block** | verify.rs:617-690 instantiates `TestRunTool/TestRunner/TestRunCommand/TestCommand/RunTests/RunTest` (all `test_run`) and `BuildCheck/BuildCheckTool/BuildChecker/BuildValidation` (all `build_check`); only two are registered. | Eight dead type definitions that make the catalogue look bigger than it is. |
| 15 | **`codeindex index` is a synchronous full-tree walk** | codeindex.rs:176-196 (`idx.index(&[])`), no timeout, no progress, no cancellation check. | Indexing a 330 k-line repo blocks the turn with no way to abort. |
| 16 | **`ask_user` blocks the turn with no timeout** | turn.rs:3796-3811 waits on a oneshot until answered or cancelled (`wait_for_answer`, turn.rs:4917-4929). | Correct for a watched session, but a human who walks away parks the turn indefinitely; the only exit is operator cancellation, and the model never learns the question timed out. |
| 17 | **`web.search` reads a scraped Bing page** | web.rs:76, `crate::search`. | Layout change on the provider breaks search with an HTTP-200-but-garbage class of failure; the empty-result branch is at least honest (web.rs:153). |
| 18 | **`browser.fetch` collapses structure** | browser.rs:104-131: `join(" ")` over all body text, then whitespace collapse. | Docs pages, tables and code blocks arrive as one paragraph; the model cannot tell a heading from a caption. |

---

## 7. Missing outright

1. **Glob / file discovery.** No tool answers "which files match `**/*.test.ts`". `fs.list` is one
   directory (fs.rs:238); `search.text` requires a content match. This is the single most-used
   Claude tool with no Vikram counterpart.
2. **Notebook editing.** No `.ipynb` handling anywhere.
3. **Plan mode as a mode the model drives.** `PermissionMode::Plan` is an operator posture
   (settings.rs:936, `/mode plan`); no enter/exit tool, no plan-approval gate.
4. **Background shell + output/kill.** `shell.run` is synchronous with a 2-min cap; `terminal` PTY
   is the only async process story and it is invisible.
5. **Worker enumeration and control.** No `worker.list`, `worker.status`, `worker.stop`.
6. **LSP diagnostics in the edit loop.** `lsp.diagnostics` exists per file (lsp.rs:260); nothing
   runs it after `fs.edit`, so a broken build is discovered only by `verify`.
7. **Image reading as a tool.** `ToolOutput` is `{content: String, ok: bool}` (core.rs:21-25) — a
   tool cannot return a block. Images reach the model only through the `IMAGE:` text marker, which
   the turn loop honours for exactly four tool names (turn.rs:2798-2806).
8. **Worktrees.** No enter/exit; a parallel task must share the working tree.
9. **PR subscription / GitHub.** Nothing in `crates/`.
10. **Poll/yield.** No way to wait for something without burning a turn.
11. **SendFile.** No artifact handoff to the operator (the `IMAGE:` marker is the only one).
12. **File move/copy/rename.** `fs.*` has read/write/edit/delete/list only.
13. **`fs.append`.** Long outputs must be one `fs.write` under 4 MiB.

---

## 8. Ranked gaps — top 15 by impact

| # | Gap | Why it is first-order | Effort |
|---|---|---|---|
| 1 | Default surface is 13 tools: no web, no memory, no delegation, no PDF, no delete, no git write | Every coding session silently loses half the harness; the model cannot miss what it never saw | M |
| 2 | `Meta` family never admitted **and** filtered out of `tools.search` | 5 tools with no route in, including `skill.read`; contradicts the module's own doc | S |
| 3 | Tool-level `truncated()` runs before `spool_output`, so the middle of big output is unrecoverable | `output.read` exists and cannot help; long logs are the normal case | S |
| 4 | No Glob / filename discovery | Forces `shell.run find`, i.e. the exact imitation `tools.search`'s description warns against | S |
| 5 | `shell.run` 120 s ceiling, no background, no stdin | A real `cargo test --workspace` cannot complete; the process is killed, not detached | M |
| 6 | No image input at tool level (`ToolOutput` is text-only) | Screenshots work by convention; reading a user's PNG/PDF page does not | M |
| 7 | Plan mode is operator-only; no enter/exit tool | The propose-then-execute discipline Claude relies on cannot be expressed | M |
| 8 | No worker list/status/stop; `collect` reports failure while running | Multi-agent orchestration degrades to fire-and-hope after one id | S |
| 9 | `WebFetch` returns space-joined text | Docs reading is the most common research act and the output is structurally lossy | S |
| 10 | Twelve git tools for six verbs, plus `test_run`/`build_check`/`code.review`/`code_search` duplicates | ~10 % of the catalogue is a second name for something already there; costs tokens twice | S |
| 11 | Three overlapping trackers (`update_plan`, `task`, `kanban.*`) | Split source of truth for "what is left" | S |
| 12 | `fs.delete` cannot remove a directory; no move/copy/rename | Pushes routine fs work into `shell.run`, where the destructive detector is the only guard | S |
| 13 | MCP tools bypass `MAX_TOOLS` and are classified Read for gating | Context blow-up with no warning; MCP tools admitted in plan mode and refused at call time | S |
| 14 | No notebook editing | Blocks a whole class of data/ML work | M |
| 15 | LSP diagnostics never run automatically after edits | The fastest feedback loop in the harness is manual and invisible (`CodeIntelligence` needs a manifest) | M |

Lower-ranked but real: worktrees (M), PR subscription (L), poll/yield (S), SendFile (S), cron tool
in-tree (M), REPL/Workflow batch (L), `fs.append` (S), process-global sticky (S), `codeindex index`
without timeout/cancellation (S).
