# Audit 04 — TUI / UX : everything the human sees and touches

Read-only audit. No code changed, no `cargo` run. Every row cites `file:line` at the revision on disk.

Slice: `crates/vikram-tui/**`, `crates/vikram-cli/src/{chat,terminal}.rs`, `crates/vikram-companion{,-overlay}/**`.

Labels used throughout: **verified** = read in the code; **inferred** = deduced from an *absence*
(usually a missing crossterm call) and not run against a terminal.

---

## 0. Shape of the surface

Three surfaces ship, and only one is full-featured:

| Surface | Entry | State |
|---|---|---|
| ratatui TUI | `vikram` → `terminal::run_with` (`crates/vikram-cli/src/terminal.rs:50`) | the product |
| line REPL | `chat::run_interactive` (`crates/vikram-cli/src/chat.rs:139`) | 4 commands, `BufReader` lines, `trim()` on input, `eprintln!` for everything |
| desktop overlay | `vikram-companion-overlay` (Wayland layer-shell) | a sphere + an 11-column speech bubble + a plan card, not readable, not clickable |

TUI hierarchy: tabs (1 row) → transcript → plan strip (1 row, borrowed) → notice (1 row) → composer
(3–10 rows) → status (1 row) → shortcut hints (1 row) — `crates/vikram-tui/src/layout.rs:33-128`.

---

## 1. Key-binding inventory, and what is broken about it

### 1.1 Global (any focus) — `crates/vikram-tui/src/input.rs`

| Key | Action | Line | In help? |
|---|---|---|---|
| `Esc` | close overlay → return focus → cancel turn | 276-291 | ✓ |
| `Ctrl+C` | cancel turn, or quit when idle | 102-116 | ✗ |
| `Ctrl+Shift+C` | copy drag selection | 51-61 | ✗ |
| `Ctrl+Y`, `Ctrl+Shift+M/A/L`, `F9`, `F10` | copy last assistant reply | 76-92 | ✗✗ |
| `Ctrl+V` | paste from clipboard (arboard) | 95-98, 117-121 | ✗ |
| `Ctrl+N` | new session | 122-125 | ✓ |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` / `Ctrl+BackTab` | next / prev session | 126-137 | ✓ (next only) |
| `Ctrl+B` | toggle bots panel | 138-141 | ✓ |
| `Ctrl+P` | help | 142-145 | ✗ |
| `Ctrl+L` | repaint (not a clear) | 146-155 | ✗ |
| `Ctrl+J` | toggle desktop companion | 156-161 | ✓ |
| `Ctrl+G` | dictate once | 162-167 | ✗ (only `/keys`) |
| `Ctrl+T` | show/fold reasoning | 168-189 | ✓ |
| `Ctrl+O` | approvals | 222-233 | ✓ |
| `Ctrl+R` | reverse history search | 234-243 | ✓ |
| `Ctrl+A` | add-bot overlay | 244-255 | ✗ |
| `F1`, `?` (empty draft only) | help | 190-193, 256-265 | ✓ |
| `F2…F7` | background, MCP, plugins, sub-bots, context, model | 194-217 | ✓ |
| `F8` | skills browser | 218-221 | ✓ |
| `PgUp` / `PgDn` | page the transcript | 266-275 | ✓ |

### 1.2 Focus-scoped

| Focus | Keys | Line |
|---|---|---|
| Input | `Enter` send / `Shift+Enter` newline / `Ctrl+Enter` steer (`364-381`, neither modifier deliverable — see K1/§3); `Tab` queue⇄steer or `/`-autocomplete (`382-404`); `Backspace`, `Ctrl+W`, `Delete`, `Ctrl/←→`, `↑↓` (history when single-line, else move), `Home/End`, `Ctrl+Home/End`, `Ctrl+U`, `/` on empty draft, printable | 359-531 |
| Conversation | `↑↓` pick activity, `PgUp/PgDn`, `End` bottom, `Ctrl+E` expand, `Esc`, `Tab` | 533-611 |
| Bots | `↑↓`, `Enter`, `Esc/Tab`, and `a n e t o c x m p s r` chips | 619-666 |
| Suggestion popup | `↑↓ Tab Enter Esc` | 668-713 |
| Picker | `Esc Enter Tab(commands only) ↑↓ PgUp/PgDn Ctrl+D/Ctrl+U Home/End Backspace filter Ctrl+<verb>` | 1157-1249 |
| Approvals | `Esc ↑↓ Tab/BackTab/←→ Enter` + `a` `p` `d` | 1385-1467 |
| Help/Inspector/Info | `Esc Enter q ?` + scroll | 1358-1384, 1499-1519 |
| History search | type, `Backspace`, `↑↓`, `PgUp/PgDn`, `Home/End`, `Enter`, `Esc` | 1772-1879 |
| Question prompt | `Esc Enter Backspace` + chars + `Ctrl+V` | 317-357 |
| Mouse | wheel scroll, click chips/rows/tabs/close/fold-headers/suggestions, drag-select→copy, click-outside dismiss | `terminal.rs:258-456` |

### 1.3 Collisions and hazards

| # | Problem | Evidence | Severity |
|---|---|---|---|
| K1 | **`Enter` approves a tool call by default.** `approval_action` starts at `0`; `APPROVAL_ACTIONS[0] == "Approve"`; the panel **auto-opens** on `ApprovalRequested` and then swallows every keystroke except `Ctrl+C`. So a prompt arriving mid-sentence + the `Enter` you were already typing = approval. | `app.rs:1049,1854-1862`; `panels.rs:1379-1384`; `input.rs:42-44,1431-1440` | critical |
| K2 | **`Ctrl+C` copies instead of stopping when a selection exists** — the interrupt is unreachable with text highlighted. | `input.rs:65-72` | high |
| K3 | **`Tab` is overloaded three ways** and one of them silently changes what `Enter` does (queue vs steer). The mode label is only drawn on the composer's first line **when the draft is non-empty** (`ui.rs:348-359`), so `Tab` on an empty box flips an invisible mode. | `input.rs:382-404`; `ui.rs:317-366` | high |
| K4 | `Ctrl+T` = "thinking" globally, but "type a model name" inside the model picker; `Ctrl+O` = approvals but `o`/`p`/`a`/`d` mean different things in bots and approvals. Context-dependent chords, no discoverability. | `input.rs:168,222`; `picker.rs:118` area; `input.rs:646-660,1441-1464` | medium |
| K5 | **`Focus::Conversation` is mouse-only.** Keyboard path to it does not exist: in `Focus::Input` `Tab` flips send mode and never moves focus; the only assignment is a click inside `conversation_rect`. Therefore `Ctrl+E` (expand), `↑↓` activity selection and line-scroll are unreachable by keyboard. Same for `Focus::Bots` (only reachable by `Tab` out of Conversation). | `terminal.rs:408-424`; `input.rs:382-404,605-608` | high |
| K6 | `Esc` has four meanings (close overlay / give focus back / cancel turn / dismiss bot selection) with no way to know which will fire. `Esc Esc` does not exist as a chord (no rewind). | `input.rs:35-39,276-291` | medium |
| K7 | Help is **three inconsistent tables**: `HELP_ROWS` (20 rows, has `Ctrl+J`/`Ctrl+T`, no `Ctrl+G`), `/keys` (19 rows, has `Ctrl+G`, no `Ctrl+J`/`Ctrl+T`), and the 4-hint bar. None lists `Ctrl+P`, `Ctrl+A`, copy, paste, `F9/F10`, `Ctrl+E`, `Ctrl+U/W`, `Ctrl+Shift+Tab`, or mouse. | `panels.rs:33-54`; `terminal.rs:2376-2411`; `panels.rs:903-914` | medium |
| K8 | `Ctrl+Y` is bound to copy-last **and** sits next to `Ctrl+Shift+A/M/L` and `F9/F10` doing the identical thing — five undocumented aliases for one action. | `input.rs:76-92` | low |

### 1.4 Unreachable / dead paths

| Path | Why |
|---|---|
| `Event::Paste` → `input::handle_paste` (`terminal.rs:255`, `input.rs:2269`) | **never fires**: bracketed paste is never enabled. `setup_terminal` does `EnterAlternateScreen, EnableMouseCapture` and nothing else (`terminal.rs:93`). Grep: `EnableBracketedPaste` appears only in the vendored `codex/` tree. |
| `handle_paste` covered by 2 unit tests (`input.rs:2720,2773`) | tests exercise a code path the product never reaches |
| `Overlay::ReverseSearch` / `ReverseHistorySearch` | aliases of `HistorySearch`, never constructed (`app.rs:282-293`) |
| `UiCommand::Redraw` on `Ctrl+L` | clears the alternate screen and repaints from app state (`terminal.rs:157-160`) — the "history preserved" notice is true only of app state |
| `Alt+<char>` | dropped silently: `handle_input` requires `!ctrl && !alt` (`input.rs:523`) and `_ => false` (`input.rs:529`), so no Alt chord exists beyond the ones listed above |

---

## 2. Command inventory

**Slash commands: 42 (`commands.rs:42-295`), 24 aliases.** One table feeds the palette, the dispatcher
and `/help`, so a command cannot be offered and then rejected (`commands.rs:1-16`, test at `395-413`).

| Kind | Command → outcome |
|---|---|
| Choosers (25) | `model permissions allow provider sessions tasks queue approvals memory bot hive skills tools plugins mcp files status usage context settings keys doctor version help schedule` |
| Actions (17) | `rename close workers compact diff test build presence sleep doze wake clear new copy voice companion exit` |
| Aliases | `resume switch pending bots agents agent hives team teams summarise summarize prefs preferences keymap shortcuts liveness quit cron copy-last copylast dictate mic sphere ?` |

`/keys` is a two-step trap: the table declares `Picker(Keys)` (`commands.rs:187-192`), so `Enter`
on the command opens a **19-row** chooser (`terminal.rs:2376-2411`); `Enter` on *any row of that
chooser* then runs `run_action("keys")` → `Overlay::Help` (`terminal.rs:3192`, `3424`), i.e. the
**20-row** static table whose contents differ. Two key lists, neither complete, one reachable only
through the other.

Other typed syntaxes: `!cmd` shell (`input.rs:1058-1068`, 10 suggestions `commands.rs:328-339`),
`@path` file reference (`input.rs:956-1000`), `/` on an empty draft → palette (`input.rs:513-522`).

Renderer-recognised tool kinds: `Wrote Edited Read Deleted Ran Terminal Search Delegated Skill Mcp
Plugin Other` (`payload.rs:50-87`) — each gets its own label and body layout.

---

## 3. Baseline capability matrix

| Capability | Status | Evidence | Effort |
|---|---|---|---|
| Multiline input | **partial** — `Shift+Enter` bound (`input.rs:364`) but no keyboard-enhancement flags are pushed (`terminal.rs:86-97`), so xterm-family terminals send plain `\r`; **inferred**: `Shift+Enter` submits in most terminals | `input.rs:364`; `terminal.rs:93` | S |
| Bracketed paste | **missing** — no `EnableBracketedPaste` anywhere in `crates/` (`terminal.rs:93`), so `Event::Paste` (`terminal.rs:255`) and `handle_paste` (`input.rs:2269`) are dead; terminal paste arrives as keypresses, and the newline in it submits. `Ctrl+V` via arboard (`input.rs:95`) is the only working multi-line paste | `terminal.rs:93,255`; `input.rs:2269` | S |
| Huge-paste collapsing | **missing** — no size cap; `Editor::insert_str` is per-char (`editor.rs:105-110`) and each `insert_char` re-slices the line | `input.rs:2305-2308`; `editor.rs:105` | S |
| External editor (`$EDITOR`) | **missing** — no reference to `EDITOR`/`VISUAL` in `crates/vikram-tui` or `terminal.rs` | — | M |
| History search `Ctrl+R` | **present** — substring filter over this session's submitted lines; also `↑` on a single-line draft | `input.rs:234-243,1772-1879,445-458` | — |
| Persisted input history | **missing** — the editor's history lives in `SessionView.editor`; `from_snapshot` builds a fresh `Editor` | `app.rs:736-776`; `editor.rs` | S |
| Undo in the composer | **missing** — no `Ctrl+Z` | `input.rs:359-531` | S |
| Vim mode | **missing** | — | L |
| Slash command autocomplete | **partial** — palette with fuzzy ranking + alias/description keywords (`picker.rs:381-419`) and `Tab` fill (`input.rs:1170-1180`); but a **literal `Tab`** only completes via `Overlay::Autocomplete` (`input.rs:390-400`), a second, thinner list the palette otherwise replaces | `input.rs:1091-1111` | S |
| `@`-file completion | **present but synchronous** — walk on every keystroke, `300` files, depth 3, skip list lacks `vendor/` | `input.rs:859,838-888`; `commands.rs:343-374` | M |
| Completion for skills / MCP prompts after `/` | **missing** — `/` completion offers `COMMANDS` only (`commands.rs:318-324`); skills/MCP live behind `F8`/`/skills`/`/mcp` | `input.rs:390-400` | M |
| Streaming markdown | **present** — code fences, tables, lists, quotes, inline styles, 10 language families; streaming body throttled to 60 ms | `markdown.rs:37-148,532-547`; `conversation.rs:40-42,1318-1330` | — |
| Diff colouring in the transcript | **partial** — a `diff`-labelled fence has **no** language spec, so it renders monochrome; only tool *payloads* colour `-`/`+` | `markdown.rs:532-547`; `payload.rs:467-490` | S |
| Tables | **partial** — column widths are content-driven, never shrunk; a wide table wraps into mush at 40 cols | `markdown.rs:722-763` | S |
| Clickable `file:line` | **missing** — no link detection, no OSC 8 | grep: no `osc8`/`hyperlink` | M |
| Todo / plan panel | **partial** — a single row `▸ plan 2/3 · step` (`panels.rs:446-480`); the full list exists only as a 3-bullet card in the desktop overlay (`companion-overlay/src/panel.rs:223-236`) | `ui.rs:69-85` | M |
| Permission prompt with diff preview | **present** — 24-row budget, proportional split, `-`/`+` markers, command+cwd preview | `preview.rs:15,81-160`; `panels.rs:1493-1497` | — |
| …but no parameters when a preview is absent | **partial** — the panel shows `verb resource` + `reason` + optional `proposed:`; raw arguments are never shown | `panels.rs:1476-1497` | S |
| Session picker with search | **present** — fuzzy filter over title/model/count/closed/unread | `terminal.rs:1679-1713`; `picker.rs:381-419` | — |
| Session picker with preview | **missing** — no transcript preview pane anywhere in `Picker` | `picker.rs:593-843` | M |
| Statusline: model, tokens, mode | **present** — model, `ctx [██░░] 42%`, turn clock, session clock, t/s, posture, background/MCP/plugins/bots counts | `panels.rs:482-735` | — |
| Statusline: cost, branch, cwd | **missing** — no `$`, no git branch, no cwd segment | `panels.rs:482-735` | S |
| Configurable statusline | **missing** — segment set is hard-coded | `panels.rs:497-667` | M |
| Rewind (`Esc Esc`, `/rewind`), message rollback | **missing** | grep: no `rewind`/`rollback` in the slice | L |
| Notification when a long turn finishes | **missing** — no bell, no OSC 9/777, no terminal title update; the only signal is the tab glyph and the turn clock | `terminal.rs` has no `set_title`/`\x07`; `panels.rs:102-110` | S |
| Images: paste / drag-drop into the prompt | **missing** — images are *rendered* as `[image: …]` rows only; there is no input path (arboard returns text only) | `widgets/image.rs:23-57`; `clipboard.rs:17-20` | L |
| `NO_COLOR` | **missing** — 24-bit RGB always; only `--ascii`/`ascii_fallback` changes anything | `theme.rs:37-57`; `main.rs:1011` | S |
| Dumb terminal / non-tty | **errors out**, no fallback to the line REPL | `terminal.rs:88-90` | S |
| ASCII mode | **present, with leaks** — every glyph goes through `Theme`, but `·`/`—` are emitted unconditionally in payload receipts and labels | `theme.rs:196-266`; `payload.rs:239,344,354,370` | S |
| Screen-reader / high-contrast mode | **missing** — no textual alternative to the meter, spinner or fold arrows beyond ASCII | — | M |
| Scrollback after exit | **missing** — alternate screen, restored on quit, no `--no-alt-screen`, no transcript dump | `terminal.rs:93,113-121` | M |
| Copy text out | **partial** — drag-select→copy, `Ctrl+Y` copy-last, `/copy`; tool payloads cannot be copied; the copy path shells out and `wait()`s | `app.rs:1203-1300`; `terminal.rs:3482-3511` | S |

---

## 4. Does it *feel* right?

### 4.1 Does a long tool output push the answer away?
**No — this is the strongest part of the UI.** Tool results are one row per call
(`conversation.rs:1667-1750`), the payload is folded behind a `▸`, and an *expanded* payload is
capped at **12 lines** with a `(N more lines)` note (`conversation.rs:34,1956-1968`). Reasoning is a
one-row `▸ reasoning (24 lines)` door (`conversation.rs:1971-1998`). 40 tool calls cost 40 lines.

The cost of that choice: **12 lines is the maximum detail the UI can ever show.** The payload
renderer's own budgets are 20 lines for a body and 8 for a result list (`payload.rs:27,30`), so a
300-line diff, a failing test's 40-line backtrace, or a file you asked to read are all unreadable in
the product, with no pager, no "open in `$PAGER`", and no "copy this payload". That is the single
biggest reason it reads as a toy next to Claude Code.

### 4.2 Can the user see what is happening during a 60 s stream?
**Yes, and this part is well built.** The tab glyph becomes the spinner (`panels.rs:102-110`); the
turn's own header reads `✻ Working · 12.3s` in **tenths** so a stalled clock is distinguishable from
a slow one (`conversation.rs:1183-1190`); the clock is computed from local `now_ms()` on the 120 ms
tick rather than waiting for a metrics event (`app.rs:922-929`; `terminal.rs:130`); the status bar
adds `◷` and `↑ 38 t/s` (`panels.rs:610-643`); partial text renders through the throttled parse
(`conversation.rs:1318-1330`).

What is missing is the *phase*. `TurnState` exists (Streaming / Tooling / WaitingApproval /
Cancelled / Failed) but is only ever spent on a colour (`theme.rs:186-194`); nothing writes
"waiting for the provider", "running `cargo test` 40s", or "waiting for your approval". A long tool
shows one `→` row with no elapsed time until it finishes and the receipt appears
(`payload.rs:83-89`), so a 60 s build and a hung call look identical.

### 4.3 Is reasoning collapsed sanely?
**Yes.** Folded by default with a line count, `Ctrl+T` toggles all blocks and clears per-block manual
folds, a click folds one block (`app.rs:168-189,777-819`). Correct default.

### 4.4 Does a permission prompt show what will change?
**Yes for the change, no for the risk.** The diff preview is real (`preview.rs:129-145`) and the
transcript stays readable because the panel is docked and height-halved (`ui.rs:87-102`). But:
default highlighted answer is **Approve** (K1), the panel steals the keyboard, and there is no
"this call has no preview ⇒ here are its raw arguments" fallback (`panels.rs:1476-1497`).

### 4.5 Is scrollback preserved?
**Inside the app: yes** — `follow` + `scroll` per session (`app.rs:2206-2227`), wheel and `PgUp/PgDn`.
**In the terminal: no** — alternate screen (`terminal.rs:93`) with no opt-out, and nothing is printed
on exit, so the conversation is gone the moment you quit.

**And scrolling back during a live turn is impossible**: every `StreamDelta`, `UserMessage`,
`MessageCommitted` and `TurnFinished` sets `view.follow = true` (`app.rs:1672,1686,1704,1717,1828`),
so the view yanks to the bottom on the next token. There is no "you are scrolled up / N new lines"
affordance either. Reading a tool result while the model keeps talking is a fight.

### 4.6 Can the user copy text out?
Yes, three ways (`app.rs:1203-1300`, `terminal.rs:3482-3511`): drag a region on the transcript (own
selection model, redrawn as an overlay, `ui.rs:165-167`), `Ctrl+Y`/`F9`/`/copy` for the last answer,
and `Ctrl+Shift+C`/`Ctrl+C`-with-selection. The clipboard write spawns `wl-copy`/`xclip` and
**`child.wait()`s on the event thread**, then falls back to a raw OSC 52 write to stdout while
ratatui owns the screen. And because `EnableMouseCapture` is on, the terminal's own selection needs
`Shift` — a user who drags without knowing will get the app's selection, which is fine, but a tool
payload (the thing people most want to copy) has no copy action at all.

---

## 5. Where the TUI can freeze (blocking work on the draw/event thread)

The loop is **draw → drain commands → `select!`** (`terminal.rs:146-243`); every one of these runs
inside that loop, so each is a visible stall:

| # | Blocking work | Trigger | Line |
|---|---|---|---|
| F1 | **Full workspace walk per keystroke** while an `@token` is open: `workspace_files(cwd, 300)`, depth ≤ 3, skip list has no `vendor/` | typing `@a` | `input.rs:859`; `commands.rs:343-374` |
| F2 | **Full workspace walk** for the `@` picker (`cap 400`) | `/files`, bare `@` | `input.rs:1115-1131` |
| F3 | **Whole-file `read_to_string`** per `@path`, then truncated to 2000 chars *after* reading; plus a `canonicalize` per token | `Enter` on any message with `@refs` | `input.rs:956-1000` |
| F4 | `child.wait()` on `wl-copy`/`xclip` | every copy | `terminal.rs:3486-3502` |
| F5 | Daemon IPC on the event thread: `presence_status`, `sleep/doze/wake`, and `liveness()` at startup | `/presence`, `/sleep`, launch | `terminal.rs:3437-3467,59` |
| F6 | Synchronous panel construction: `memory_list_all` (sqlite), `Config::load()` + `VoiceConfig::load()` (fs), `handle.snapshot()` (whole-state clone), `skill_list`, `bot_snapshots` | opening any chooser | `terminal.rs:1776-1900,1770-1820` |
| F7 | Plugin install/uninstall (fs copy) and memory save (sqlite) inline in `execute` | `/plugins`, `/memory` | `terminal.rs:1030-1056` |
| F8 | **The whole transcript is rebuilt every frame** — `conversation_lines_with_hits` walks every message, and cached bodies are `clone()`d out of the cache (`conversation.rs:118-121`) before `Paragraph::scroll()` throws the invisible ones away. Parsing is cached; *line construction* is not. Cost grows linearly with session length at ~8 fps. | any redraw, long session | `conversation.rs:287-313,345-360` |
| F9 | `app.capture_screen(completed.buffer)` copies the entire screen into `Vec<String>` + a per-cell grapheme map, every frame | every frame | `terminal.rs:150`; `app.rs:1172-1199` |

Also worth naming: `terminal.rs:157-160` calls `terminal.clear()` on `Ctrl+L`, which empties the
alternate buffer and repaints — on a slow terminal that is a visible flash.

**What is correctly off-thread:** dictation (`terminal.rs:132-135,871-923`), voice mode
(`terminal.rs:136-138,571-751`), and the model listing (`handle.refresh_models()` is fire-and-forget,
filling the open panel when `ModelsListed` lands — `terminal.rs:1600-1608`, `app.rs:2395-2427`).

---

## 6. Width handling

Thresholds: below `24×6` the app draws a single line `terminal too small` and nothing else
(`ui.rs:40-45`). Below `30` columns the empty-state card is skipped (`ui.rs:182-184`). The bots panel
needs `88` columns and 4 rows of main area (`layout.rs:26,57-58`), so at 40 it is gone — correct.

**At 40 columns:**

| Region | Behaviour | Verdict |
|---|---|---|
| Composer | pans horizontally once `prompt+cursor` exceeds width (`ui.rs:320-323`); 3 rows minimum (`layout.rs:44`) | ok |
| Status bar | right group truncated two spans at a time, then hard-clipped mid-span (`panels.rs:697-735`) | **partial** — the `left` sentence itself is clipped mid-word with no ellipsis; `↑ 38 t/s` can become `↑ 38` |
| Shortcut hints | whole hints dropped, never clipped (`panels.rs:918-926`) — `Ctrl+C stop` disappears at 40 | ok |
| Suggestion popup | requires `anchor.width ≥ 20`, height `min(12, anchor.y-1)`, needs `y ≥ 5` (`panels.rs:757-775`) | ok |
| Pickers | width `= max(wanted+4, max(62,112)).min(area.width)` (`panels.rs:1030-1032`) — on any terminal ≤ 112 the panel is **always full width**, and `picker_body` floors at ~30 cells, so the label column collapses to 12 and details clip to `…` | **partial** |
| Transcript | `width = area.width - 2` (`conversation.rs:294`), tool rows clip their label and receipt; tables wrap into semi-readable columns (`markdown.rs:722-763`) | **partial** |
| Code blocks | wrap per-line at `width - gutter` (`markdown.rs:168-200`), no horizontal scroll | ok |
| Tabs | title capped at 22 chars (`panels.rs:25,128`) but the row is a `Paragraph` over the full width with **no overflow handling**: tabs and the `+ New` control are appended until the row ends, so on a narrow terminal the last sessions and the only "new tab" affordance are simply off-screen (`panels.rs:90-172`) | **partial** |
| Plan strip | `clip` on one line | ok |

**ASCII mode** (`Theme::ascii`, `theme.rs:196-266`) covers every glyph the theme draws and is tested
(`theme.rs:293-309`). Leaks, all single-cell so cosmetic: the tab close button `×`
(`panels.rs:149`, no ascii fallback), `payload.rs:239` (`receipt.join(" · ")`), `payload.rs:344,354`
(`{server} — {action}`), `payload.rs:370` (`{command} · {cwd}`). The companion overlay is worse: its
font table is 95 printable-ASCII glyphs only (`vikram-companion/src/font.rs:17,305-310`), so any
non-ASCII text in a bubble renders as `?`, and the bubble is 11 glyph columns wide (`panel.rs:56-60`)
— the newest ~10 words of a reply, at best.

---

## 7. The 12 things that most make it feel less capable than Claude Code

Ranked by (how often a user hits it) × (how much it costs them).

1. **The obvious paste gesture is broken.** `EnableBracketedPaste` is never called (`terminal.rs:93`), so
   `Event::Paste` never fires (`terminal.rs:255`) and a paste arrives as keypresses — *inferred*: the
   first newline lands as `Enter` and submits a half-message. The handler and its two tests
   (`input.rs:2269-2310`, `2720,2773`) are unreachable. `Ctrl+V` (arboard) is the working path, and it
   is undocumented. *S*
2. **`Enter` approves by default and the panel auto-opens** (K1: `app.rs:1854-1862`,
   `panels.rs:1379-1384`, `input.rs:1431-1440`). The fastest path through a permission prompt is
   "yes". For a product whose first security rule is permission-based, this is inverted. *S*
3. **A tool payload is capped at 12 lines forever** (`conversation.rs:34,1956-1968`) with no pager,
   no copy, no full view. You cannot read the diff you just approved. *M*
4. **Scrolling back during a live turn is impossible** — every delta resets `follow`
   (`app.rs:1704`), and there is no "new output below" marker. *S*
5. **No keyboard path to the transcript or bots panes** (K5: `terminal.rs:408-424`), so expand /
   select-activity / line-scroll are mouse-only. *S*
6. **`Shift+Enter` and `Ctrl+Enter` are not deliverable** — no keyboard-enhancement flags
   (`terminal.rs:86-97`), *inferred* from the missing `PushKeyboardEnhancementFlags`. Multiline
   typing and steer both degrade to "send". *S*
7. **No rewind / message rollback** — the one Claude Code feature people reach for after a bad turn.
   *L*
8. **No session-picker preview and no session search over content** — you pick a conversation by its
   title and message count (`terminal.rs:1679-1713`). *M*
9. **The status line omits cost, git branch and cwd** (`panels.rs:482-735`) and is not configurable;
   the model, mode and clocks are there, but not what a coding session needs to orient. *S*
10. **`@` completion and `@ref` expansion block the UI** — a filesystem walk per keystroke
    (`input.rs:859`) and a whole-file read per reference on `Enter` (`input.rs:973-982`). In this
    very repo the walk descends `vendor/`, `codex/`, `openhands2/`. *M*
11. **No completion surface for skills or MCP prompts** after `/` — 42 built-ins only
    (`commands.rs:318-324`), while the runtime carries discovered skills and configured MCP servers
    (`/skills`, `/mcp`). *M*
12. **Nothing tells you a turn finished when you looked away** — no bell, no OSC, no title change
    (`terminal.rs` has none), and the app owns the alternate screen, so the transcript dies on exit
    (`terminal.rs:93,113-121`). *S*

Near-misses that did not make the twelve: no `NO_COLOR` (`theme.rs:37`), no persisted input history,
no `file:line` linkification, three divergent help tables (`panels.rs:33` vs `terminal.rs:2376`), and
the companion bubble's 11-column text.

---

## 8. What I did not verify

- Terminal-protocol behaviour (Shift+Enter arriving as `\r`, paste arriving as keystrokes) is
  **inferred** from the absence of `PushKeyboardEnhancementFlags` and `EnableBracketedPaste`; nothing
  was run. Both are cheap to confirm: enable the two modes and the paths light up.
- The freeze costs in §5 are complexity arguments from the code, not measurements. F1/F3 are the
  two that would show up immediately on this repo (`vendor/`, 32 k-line files).
- `Config::load`, `skill_list`, `memory_list_all` and `snapshot()` are assumed to be local and
  sub-frame; if any of them takes the store lock behind a concurrent turn, F6 becomes real.
- `crates/vikram-companion-overlay/**` was read only for its text/geometry surface (`panel.rs`,
  `font.rs`, `surface.rs` head). Its drag/spring/pin behaviour and the `hypr.rs` IPC were not audited.
