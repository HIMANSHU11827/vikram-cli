# TUI — Terminal Interface

> Verified against `101895d` on 2026-11-27. Claims below were checked against the code; anything unverified was removed.

ratatui + crossterm. State, rendering, input and hit-testing live here. The UI subscribes to the
runtime event bus; changing a view never stops work.

## Layout

`layout(area, show_hive, show_bots, input_lines, show_notice)` in `src/layout.rs` returns the
regions, top to bottom:

| Region | Height | What it is |
|---|---|---|
| session tabs | 1 | One tab per live session, `+` starts another |
| main | fills | Conversation transcript, plus the HIVE and BOTS panes when shown |
| notice | 1, only when there is one | The newest notice, directly above the composer |
| input | 3–10 | The composer, `(lines + 2).clamp(3, 10)` |
| status | 1 | The status line |
| shortcuts | 1, or 0 on a compact terminal | Keys that apply right now, for the focused pane |

The side panes collapse instead of squeezing the transcript: they need 88 columns
(`BOTS_MIN_WIDTH`) and at least 4 rows of main area, and below 16 rows (`BOTS_COLLAPSE_HEIGHT`) the
terminal is "compact" and the shortcuts row is dropped. The notice row is refused entirely on a
terminal too short to spare it — `area.height.saturating_sub(fixed + 1) >= 3` — rather than
shaving the conversation.

## The notice row

Every action that has nothing to show answers here instead of returning silently: an empty
`/allow` pressed with Enter says `` `allow` has nothing to forget yet — it needs a row first ``.
The line carries the level, the text and a rule, so a warning is not mistaken for chatter.

Notices expire. `App::live_notice()` returns the newest one only while it is younger than
`NOTICE_TTL_MS` (8 s; errors get 24 s because they are the only record of why something failed).
When it ages out the row goes back to the conversation. The ticker redraws every 120 ms, so the row
disappears without the operator touching anything.

## The composer

`Tab` flips the send mode; the border title always says which mode is armed:

```
┏❯ steer …      Enter steers the running turn; Ctrl+X then Enter queues behind it
┏❯ queue …      Enter queues behind the running turn; Ctrl+X then Enter queues too
```

While a turn runs, `Enter` follows the armed mode — **steer by default**, like OpenCode — and
`Ctrl+X` then `Enter` always queues for later, whatever mode is armed. `Tab` flips the armed mode.

With work in flight the title also carries the pending text: `┏❯ steer <first 48 chars> …` for a
steer, `┏❯ queue <text or "N pending"> …` when turns are queued behind the current one. The mode
and the payload are visible at the same time, so a message cannot be sent in the wrong mode by
accident.

`Enter` sends (and, while a turn runs, steers or queues per the armed mode), `Shift+Enter`
inserts a newline, `Ctrl+Enter` steers, and `Ctrl+X` then `Enter` queues. There is no `/steer`
command: steering is a property of the composer, not a verb.

## Slash commands

Typing `/` opens the popup; `Enter` on a highlighted row runs it. There is one table
(`src/commands.rs`, `COMMANDS`) behind the popup, the palette, `/help` and the dispatcher, so a
command can never be offered by the type-ahead and then answered with "unknown command".

Three outcomes:

- **Picker** — the command cannot be answered in one word, so it opens the chooser for its kind.
- **Info** — the answer is a read-only panel of what the runtime already knows.
- **Action** — it does exactly one thing and closes.

| Command | Aliases | What it does |
|---|---|---|
| `/model` | | Choose the model this session runs on |
| `/mode` | | Choose the agent mode: Build, Plan or Hive |
| `/permissions` | | Approval posture, policy and saved rules (`Tab` also opens it) |
| `/allow` | | Saved allow-list rules |
| `/provider` | | Choose the endpoint this session runs on |
| `/sessions` | `/resume`, `/switch` | Switch to another conversation |
| `/rename` | | Rename this conversation |
| `/close` | | Close this conversation |
| `/tasks` | | Background tasks; choosing one stops it |
| `/queue` | `/pending` | Pending steer/queue messages: edit, delete, reorder, flip |
| `/approvals` | | What is waiting for your answer |
| `/memory` | | What the model has remembered |
| `/bot` | `/bots`, `/agents`, `/agent` | Bots in this session |
| `/hive` | `/hives`, `/team`, `/teams` | HIVE chats and their members |
| `/workers` | | Delegated workers, including the ones the last run left unfinished |
| `/skills` | | Skills discovered on this machine |
| `/tools` | | Tools this runtime can call |
| `/plugins` | | Plugins installed and loaded |
| `/mcp` | | MCP servers; choosing one flips its visibility |
| `/files` | | Reference a workspace file |
| `/status` | | Runtime and session status |
| `/usage` | | Token usage for this session |
| `/context` | | How much of the context window is in use |
| `/compact` | `/summarise`, `/summarize` | Fold this conversation's older turns into a summary now |
| `/settings` | `/prefs`, `/preferences` | Interface preferences that apply now |
| `/keys` | `/keymap`, `/shortcuts` | Every key this interface listens for |
| `/doctor` | | Check local prerequisites |
| `/diff` | | Run git diff in the workspace |
| `/test` | | Run the test suite |
| `/build` | | Build the workspace |
| `/clear` | | Clear this conversation |
| `/new` | | Start a new session |
| `/version` | | Which build this is |
| `/help` | `/?` | Browse every command |
| `/exit` | `/quit` | Quit VIKRAM |
| `/schedule` | `/cron` | Scheduled jobs and the daemon that runs them |
| `/presence` | `/liveness` | Whether the assistant is awake, dozing or asleep |
| `/sleep` | | Start no new work and hold back routine reports |
| `/doze` | | Keep working but only speak up for what matters |
| `/wake` | | Work and speak normally again |
| `/voice` | `/dictate`, `/mic` | Talk hands-free: speak, hear the answer (`Ctrl+G` dictates once) |
| `/copy` | `/copy-last`, `/copylast` | Copy the last assistant reply to the clipboard |
| `/companion` | `/sphere` | Show, hide or toggle the desktop companion |

That is 50 commands in `COMMANDS`; the table is the single source the popup, the palette, `/help`
and the dispatcher all read.

Near misses resolve: `/session` finds `/sessions`, `/ski` finds `/skills`.

`!` runs a shell command; the suggestions are `git status`, `git diff`, `git diff --stat`,
`git log --oneline -20`, `git branch --show-current`, `cargo build`, `cargo test`,
`cargo clippy --all-targets`, `cargo fmt --check` and `ls`. `@` completes a workspace path.

### Read-only panels wear no fake buttons

`/status`, `/usage`, `/context`, `/doctor` and `/version` report state, so their footer carries
`esc close` and nothing else. A panel that offered `delete` or `rename` over data it cannot change
would be a lie the operator only discovers by pressing it. Read-only panels also dismiss on a press
outside them; panels holding a pending answer do not, so a stray click can never commit a rule.

## Keys

Global:

| Key | Does |
|---|---|
| `Ctrl+C` | Close the overlay or popup; cancel the running turn, or quit when idle |
| `Ctrl+V` | Paste the system clipboard into the focused field |
| `Ctrl+N` | New session |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous session |
| `Ctrl+B` | Show or hide the bots pane |
| `Ctrl+P` | Help |
| `Ctrl+L` | Repaint the screen, history preserved |
| `Ctrl+T` | Expand or fold thinking rows |
| `Ctrl+O` | Approvals |
| `Ctrl+R` | Reverse search over this session's input |
| `Ctrl+A` | Open a bot |
| `F1` | Help |
| `F2` | Background tasks |
| `F3` | MCP servers |
| `F4` | Plugins |
| `F5` | Sub-agents |
| `F6` | Context |
| `F7` | Model |
| `F8` | Skills (scrolls: `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`, mouse wheel) |
| `?` | Help, when the composer is empty |
| `PageUp` / `PageDown` | Scroll the transcript |
| `Esc` | Leave the focused pane and give the keys back to the composer; cancel when a turn is running |

Composer:

| Key | Does |
|---|---|
| `Enter` | Send |
| `Shift+Enter` | Newline |
| `Ctrl+Enter` | Steer the running turn |
| `Ctrl+X` then `Enter` | Queue behind the running turn |
| `Tab` | Flip send mode (queue ↔ steer) |
| `Ctrl+U` | Clear the line |
| `Ctrl+W` | Delete the previous word |
| `Ctrl+Home` / `Ctrl+End` | Start / end of the draft |
| `Home` / `End` | Start / end of the line |
| `Left` / `Right` | Move a character (`Ctrl` moves a word) |
| `Up` / `Down` | Move a line |
| `Backspace` / `Delete` | Delete before / after the cursor |

Bots pane: `Up`/`Down` select, `Enter` open that bot, `Esc`/`Tab` back to the composer. Every chip
has a key — `a` agent, `n` new bot, `e` rename, `t` tag, `o` soul, `c` new chat, `x` remove,
`m` mode, `p` pause, `s` stop, `r` resume — all routed through the same handler the mouse uses.

Approvals: `Up`/`Down` pick the request (when several wait), `Tab`/`Left`/`Right` move between
the answers, `Enter` gives the selected answer, `a` approve once, `p` approve and remember,
`d` deny, `Esc` close.

Picker: `Esc` close, `Enter` commit the selection, `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`
move, `Backspace` clears the filter. `Ctrl+D`/`Ctrl+U` half-page only when the panel's footer does
not bind `d`/`u`; any `Ctrl+<letter>` first consults the footer verb for that letter, so a panel
that prints `ctrl+x close` really answers to it.

Popup: `Up`/`Down` move, `Tab` completes, `Enter` completes and runs a command (a half-typed
`@path` is only completed), `Esc` dismisses.

## Mouse

Every chip and every footer band is a hit target, not decoration. The rectangle a widget paints is
the rectangle the mouse answers to, recorded during draw:

- footer verbs → `app.picker_verbs`, answered through the same `commit_verb` the chords use
- dialog chips → `app.overlay_clicks`
- session tabs → `app.tab_hits` (click the label to switch, the `×` to close)
- the `+` tab → `app.new_session_x`
- bot rows and controls → `app.bot_hits`
- foldable activity rows → `app.thought_hits` / `fold_at`
- picker rows → `app.picker_x` / `picker_rows`
- suggestion rows → `app.suggestion_rows` (accept like Tab)
- autocomplete candidates, history-search matches, approval request rows → `app.overlay_clicks`
- bots pane / transcript bodies → `app.bots_rect` / `app.conversation_rect` (a press focuses the pane)
- overlay bounds → `app.overlay_rect`, used to dismiss a read-only panel on an outside press

Scroll wheel scrolls the transcript, or the picker list when one is open. Clicking inside the
bots pane or the transcript hands it the keyboard (`Esc`/`Tab` or any unhandled key returns to
the composer), which is what makes the pane keys below reachable.

A press that lands on a band whose panel is empty does not vanish: it raises the same notice the
keyboard does.

## Files

- `crates/vikram-tui/src/app.rs` — `App`, snapshot folding, notices, hit rectangles
- `crates/vikram-tui/src/commands.rs` — the one slash-command table
- `crates/vikram-tui/src/input.rs` — keys, popup, picker commits
- `crates/vikram-tui/src/layout.rs` — regions
- `crates/vikram-tui/src/theme.rs` — palette, glyphs, `--ascii` fallback
- `crates/vikram-tui/src/widgets/*` — transcript, composer, panels, picker
- `crates/vikram-cli/src/terminal.rs` — event loop, mouse dispatch, host actions

## Notes

The palette is fixed ink, not a colour scheme: one accent (`255,138,0`) marks focus and the armed
verb, everything else is grayscale. No rounded corners, no fills except the selection band.

Panel geometry is derived, never hardcoded per view: the BOTS pane needs
`BOTS_MIN_WIDTH = 88` columns and `BOTS_COLLAPSE_HEIGHT = 16` rows, and collapses below that.

Standing rule for this crate: if a control is drawn it must work, and the keyboard must be able to
do everything the mouse can. A drawn label with no handler is worse than a missing feature,
because the operator spends a minute finding out.
