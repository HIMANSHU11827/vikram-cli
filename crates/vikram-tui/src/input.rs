//! Keyboard and paste handling.
//!
//! One rule drives this module: a key never reaches the runtime directly. It edits view state or
//! queues a [`UiCommand`], which keeps the input loop testable and keeps a UI concern (for example
//! a hidden panel) from cancelling runtime work.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use vikram_contracts::BotId;

use crate::app::{
    App, BotAction, BotClick, Focus, InspectorKind, Overlay, PromptAction, Suggestion,
    SuggestionPopup, UiCommand,
};
use crate::commands;
use crate::layout::BOTS_MIN_WIDTH;
use crate::widgets::{Picker, PickerItem, PickerKind};

pub fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    // A pending question owns the keyboard: the runtime is blocked until it is answered or the
    // turn is cancelled, so characters belong to the answer field rather than the draft. Ctrl+C
    // falls through to the global handler so cancelling stays available.
    let ctrl_held = key.modifiers.contains(KeyModifiers::CONTROL);
    if app.pending_question.is_some() && !(ctrl_held && key.code == KeyCode::Char('c')) {
        return handle_question(app, key);
    }
    // Suggestions yield to overlays and to modified chords: Ctrl+Tab must still cycle sessions,
    // Ctrl+Enter must still steer, and Esc must close the overlay before it dismisses the popup.
    let bare = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
    if app.overlay.is_none() && bare && app.suggestions.is_some() && handle_suggestion_key(app, key)
    {
        return true;
    }
    if key.code == KeyCode::Esc && app.selected_bot.is_some() {
        // Leaving a bot's chat puts another transcript on screen, so a drag selection built from
        // the old rows no longer names anything the operator can see.
        app.selected_bot = None;
        app.selection = None;
        app.focus = Focus::Input;
        return true;
    }
    // Ctrl+C is the operator's stop, not the panel's key: a menu that traps it is a menu you
    // cannot leave in a hurry. Panels get every other key.
    if app.overlay.is_some() && !(ctrl_held && key.code == KeyCode::Char('c')) {
        return handle_overlay(app, key);
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Copy comes before stop: `Ctrl+Shift+C` with a drag on screen is the operator taking the text,
    // and a stop here would throw the turn away instead.
    if ctrl && shift && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        if app.selection.is_some_and(|s| !s.is_click()) {
            app.copy_selection();
        } else {
            app.push_notice(
                vikram_runtime::types::NoticeLevel::Info,
                "drag to select text first",
            );
        }
        return true;
    }

    // Copy the last assistant reply on demand, so a finished answer can be grabbed without
    // dragging over it first.
    if ctrl
        && (matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'))
            || (key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(
                    key.code,
                    KeyCode::Char('m')
                        | KeyCode::Char('M')
                        | KeyCode::Char('a')
                        | KeyCode::Char('A')
                        | KeyCode::Char('l')
                        | KeyCode::Char('L')
                )))
        || matches!(key.code, KeyCode::F(9) | KeyCode::F(10))
    {
        app.copy_last_assistant_message();
        return true;
    }

    // Paste from the system clipboard into whatever field has focus.
    if ctrl && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
        let _ = app.paste_from_clipboard();
        return true;
    }

    // ---- global shortcuts ------------------------------------------------
    match key.code {
        KeyCode::Char('c') if ctrl => {
            app.overlay = None;
            app.suggestions = None;
            if app.display_session().is_some_and(|s| s.is_busy()) {
                if let Some(session) = app.display_session() {
                    app.commands.push(UiCommand::Cancel {
                        session: session.id.clone(),
                    });
                }
            } else {
                app.commands.push(UiCommand::Quit);
                app.should_quit = true;
            }
            return true;
        }
        KeyCode::Char('v') if ctrl => {
            // Consumed above; kept here so the key is never inserted as text.
            let _ = app.paste_from_clipboard();
            return true;
        }
        KeyCode::Char('n') if ctrl => {
            app.commands.push(UiCommand::NewSession);
            return true;
        }
        KeyCode::Tab if ctrl && shift => {
            app.cycle_session(false);
            return true;
        }
        KeyCode::BackTab if ctrl => {
            app.cycle_session(false);
            return true;
        }
        KeyCode::Tab if ctrl => {
            app.cycle_session(true);
            return true;
        }
        KeyCode::Char('b') if ctrl => {
            // Turning the pane on is what needs an answer: a state that draws nothing is the
            // silence the notice exists to break. Turning it off is always meaningful.
            if !app.show_bots
                && let Some(reason) = bots_pane_blocked(app)
            {
                app.push_notice(vikram_runtime::types::NoticeLevel::Info, reason);
                return true;
            }
            app.show_bots = !app.show_bots;
            return true;
        }
        // The transcript pane's own keys (↑/↓ to pick an activity, Ctrl+E to expand, line scroll)
        // existed but nothing put focus there. One chord hands the
        // keyboard over. Pressed again inside the pane, Ctrl+E stays the pane's expand.
        KeyCode::Char('e') if ctrl && app.focus != Focus::Conversation => {
            app.focus = Focus::Conversation;
            return true;
        }
        // The BOTS pane had the same problem as the transcript, one step further down: Tab out of
        // the transcript was its only keyboard road. A bare Alt chord is delivered as an ESC
        // prefix by every terminal, so it needs no enhancement flags to work.
        KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) && !ctrl => {
            if let Some(reason) = bots_pane_blocked(app) {
                app.push_notice(vikram_runtime::types::NoticeLevel::Info, reason);
                return true;
            }
            app.show_bots = true;
            app.focus = Focus::Bots;
            return true;
        }
        KeyCode::Char('p') if ctrl => {
            open_palette(app);
            return true;
        }
        KeyCode::Char('l') if ctrl => {
            // Clearing the screen is the host's job — the interface owns no terminal handle — so
            // the key asks for a repaint instead of only saying one happened.
            app.commands.push(UiCommand::Redraw);
            app.push_notice(
                vikram_runtime::types::NoticeLevel::Info,
                "screen repainted; history preserved",
            );
            return true;
        }
        KeyCode::Char('j') if ctrl => {
            // The companion is a process the host owns, so the key asks for the switch rather than
            // reaching for the desktop itself.
            app.commands.push(UiCommand::ToggleCompanion);
            return true;
        }
        KeyCode::Char('g') if ctrl => {
            // Push-to-talk: the host owns the microphone, so the interface only asks for one
            // utterance and shows what came back.
            app.commands.push(UiCommand::VoiceDictate);
            return true;
        }
        KeyCode::Char('t') | KeyCode::Char('T') if ctrl && shift => {
            // One chord for the whole transcript: fold every open tool payload, and press again
            // to put back exactly the rows that were open. Per-row clicks keep working either
            // way, because they write their own key into the same map.
            let Some(session) = app.display_session_mut() else {
                app.push_notice(
                    vikram_runtime::types::NoticeLevel::Info,
                    "no session to fold tool rows in",
                );
                return true;
            };
            let state = if session.toggle_all_tools() {
                "tool payloads folded"
            } else {
                "tool payloads restored"
            };
            app.push_notice(vikram_runtime::types::NoticeLevel::Info, state);
            return true;
        }
        KeyCode::Char('t') if ctrl => {
            // Thinking is folded by default because a reasoning stream is the longest thing a
            // model emits and it should not push the answer off the screen.
            let Some(session) = app.display_session_mut() else {
                app.push_notice(
                    vikram_runtime::types::NoticeLevel::Info,
                    "no session to show thinking in",
                );
                return true;
            };
            session.expanded_thought = !session.expanded_thought;
            // A block the operator folded by hand keeps its own answer only until the session-wide
            // toggle is asked for; then every block follows the one switch again.
            session.thought_folds.clear();
            let state = if session.expanded_thought {
                "thinking shown"
            } else {
                "thinking folded"
            };
            app.push_notice(vikram_runtime::types::NoticeLevel::Info, state);
            return true;
        }
        KeyCode::F(1) => {
            app.overlay = Some(Overlay::Help { scroll: 0 });
            return true;
        }
        KeyCode::F(2) => {
            open_inspector(app, InspectorKind::Background);
            return true;
        }
        KeyCode::F(3) => {
            open_inspector(app, InspectorKind::Mcp);
            return true;
        }
        KeyCode::F(4) => {
            open_inspector(app, InspectorKind::Plugins);
            return true;
        }
        KeyCode::F(5) => {
            open_inspector(app, InspectorKind::SubAgents);
            return true;
        }
        KeyCode::F(6) => {
            open_inspector(app, InspectorKind::Context);
            return true;
        }
        KeyCode::F(7) => {
            open_inspector(app, InspectorKind::Model);
            return true;
        }
        KeyCode::F(8) => {
            app.overlay = Some(Overlay::Skills { scroll: 0 });
            return true;
        }
        KeyCode::Char('o') if ctrl => {
            if app.approvals.is_empty() {
                app.push_notice(
                    vikram_runtime::types::NoticeLevel::Info,
                    "no tool is waiting for approval",
                );
            } else {
                app.approval_selection = 0;
                // Re-opening starts on Deny too: a stale Approve left on the cursor would undo
                // the safe default the request arrived with.
                app.approval_action = crate::app::APPROVAL_ACTION_DENY;
                app.overlay = Some(Overlay::Approvals { scroll: 0 });
            }
            return true;
        }
        KeyCode::Char('r') if ctrl => {
            // Reverse (Ctrl+R) search over this session's submitted input history. The session's
            // own draft is left untouched until a match is accepted.
            app.overlay = Some(Overlay::HistorySearch {
                query: String::new(),
                selected: 0,
                scroll: 0,
            });
            return true;
        }
        KeyCode::Char('a') if ctrl => {
            if app.bots.is_empty() {
                app.push_notice(
                    vikram_runtime::types::NoticeLevel::Info,
                    "no bots exist yet; spawn one with `vikram bots`",
                );
            } else {
                app.bot_selection = 0;
                app.overlay = Some(Overlay::AddBot { selected: 0 });
            }
            return true;
        }
        KeyCode::Char('?') => {
            let empty = app
                .display_session()
                .map(|s| s.editor.is_empty())
                .unwrap_or(true);
            if empty {
                app.overlay = Some(Overlay::Help { scroll: 0 });
                return true;
            }
        }
        KeyCode::PageUp => {
            let page = app.page_lines();
            app.scroll_up(page);
            return true;
        }
        KeyCode::PageDown => {
            let page = app.page_lines();
            app.scroll_down(page);
            return true;
        }
        KeyCode::Esc => {
            // A side pane that has the keys gives them back before anything else: Esc in the bots
            // list means "leave this pane", and cancelling a turn from there would be a surprise.
            if app.focus != Focus::Input {
                app.focus = Focus::Input;
                return true;
            }
            if app.display_session().is_some_and(|s| s.is_busy())
                && let Some(session) = app.display_session()
            {
                app.commands.push(UiCommand::Cancel {
                    session: session.id.clone(),
                });
            }
            return true;
        }
        _ => {}
    }

    let handled = match app.focus {
        Focus::Input => handle_input(app, key),
        Focus::Conversation => handle_conversation(app, key),
        Focus::Bots => handle_bots(app, key),
    };
    // Typing has to reach the draft from wherever focus happens to be. A pane takes the keyboard
    // with Ctrl+E (transcript) or Alt+B (bots) and gives it back with Esc, but a pane that has
    // focus must never be a place where keystrokes vanish: anything the pane does not claim puts
    // the cursor back in the input and is applied there.
    if !handled && app.focus != Focus::Input {
        app.focus = Focus::Input;
        return handle_input(app, key);
    }
    if app.focus == Focus::Input && app.pending_question.is_none() {
        refresh_suggestions(app);
    }
    handled
}

/// Why the BOTS pane cannot be drawn, if it cannot: no bots to list, or a window too narrow for
/// the split. Shared by Ctrl+B and Alt+B so one key can never answer in silence while the other
/// explains — a hidden pane is fine, a pane that claims to be on and draws nothing is not.
///
/// The last frame is the source of truth for the width: `conversation_rect` spans the whole main
/// area while the panel is collapsed. Before the first draw there is nothing measured yet, so the
/// key is allowed through rather than refusing on a guess.
fn bots_pane_blocked(app: &App) -> Option<String> {
    if app.bots.is_empty() {
        return Some("no bots exist yet; spawn one with `vikram bots`".to_owned());
    }
    // Already drawn (a resize may not have reached the layout yet): the pane is available.
    if app.bots_rect.is_some() {
        return None;
    }
    let width = app.conversation_rect?.2;
    (width < BOTS_MIN_WIDTH).then(|| {
        format!("the window is too narrow for the bots pane ({width} columns; it needs {BOTS_MIN_WIDTH})")
    })
}

/// The question prompt is a one-line text field: characters edit it, Enter hands the answer to
/// [`App::submit_answer`], and Esc drops the prompt. Every key is consumed here so nothing leaks
/// into the draft while the runtime is blocked on an answer.
fn handle_question(app: &mut App, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            app.dismiss_question();
            true
        }
        KeyCode::Enter => {
            let answer = app
                .pending_question
                .as_ref()
                .map(|pending| pending.input.trim().to_owned())
                .unwrap_or_default();
            // An empty answer is not an answer: keep the prompt up instead of inventing one.
            if !answer.is_empty() {
                app.submit_answer(answer);
            }
            true
        }
        KeyCode::Backspace => {
            if let Some(pending) = app.pending_question.as_mut() {
                pending.input.pop();
            }
            true
        }
        KeyCode::Char(ch)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            if let Some(pending) = app.pending_question.as_mut() {
                pending.input.push(ch);
            }
            true
        }
        KeyCode::Char('v') if ctrl => {
            let _ = app.paste_from_clipboard();
            true
        }
        _ => true,
    }
}

fn handle_input(app: &mut App, key: KeyEvent) -> bool {
    // A key that changes the draft text is the operator typing over a live voice partial:
    // stop draft injection for the rest of that utterance (see `App::apply_voice_partial`).
    // Cursor-only keys change nothing and leave the partial flowing.
    let before = app.display_session().map(|session| session.editor.text());
    let handled = handle_input_inner(app, key);
    if handled
        && before.is_some_and(|before| {
            app.display_session()
                .is_some_and(|session| session.editor.text() != before)
        })
    {
        app.mark_voice_partial_blocked();
    }
    handled
}

fn handle_input_inner(app: &mut App, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    // The Ctrl+X leader is spent by the next key handled here: only a plain Enter right after
    // it queues (OpenCode's `<leader>Enter`); anything else disarms it and runs normally.
    let leader_queue = app.queue_leader;
    app.queue_leader = false;

    match key.code {
        KeyCode::Enter if shift => {
            if let Some(session) = app.display_session_mut() {
                session.editor.insert_newline();
            }
            true
        }
        KeyCode::Enter if ctrl => {
            if app
                .display_session()
                .is_some_and(|session| session.is_busy())
            {
                steer(app);
            } else {
                submit(app);
            }
            true
        }
        KeyCode::Enter => {
            if leader_queue {
                queue(app);
            } else {
                let steer_armed = app.display_session().is_some_and(|session| {
                    session.is_busy() && session.send_mode == crate::app::SendMode::Steer
                });
                if steer_armed {
                    steer(app);
                } else {
                    submit(app);
                }
            }
            true
        }
        KeyCode::Char('x') if ctrl => {
            app.queue_leader = true;
            true
        }
        KeyCode::Tab => {
            let text = app
                .display_session()
                .map(|s| s.editor.text())
                .unwrap_or_default();
            if text.trim().starts_with('/') {
                // Tab completes from the same table the palette and the dispatcher read, so it can
                // never offer a command that would be answered with "unknown command".
                let candidates: Vec<String> = crate::commands::starting_with(&text)
                    .into_iter()
                    .map(|command| format!("/{}", command.name))
                    .collect();
                if !candidates.is_empty() {
                    app.overlay = Some(Overlay::Autocomplete {
                        candidates,
                        selected: 0,
                    });
                    return true;
                }
            }
            if let Some(session) = app.display_session_mut() {
                session.send_mode = session.send_mode.other();
            }
            true
        }
        KeyCode::Backspace => {
            if let Some(session) = app.display_session_mut() {
                if ctrl {
                    session.editor.delete_word_left();
                } else {
                    session.editor.backspace();
                }
            }
            true
        }
        KeyCode::Delete => {
            if let Some(session) = app.display_session_mut() {
                if ctrl {
                    session.editor.delete_word_right();
                } else {
                    session.editor.delete();
                }
            }
            true
        }
        KeyCode::Left if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.word_left();
            }
            true
        }
        KeyCode::Right if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.word_right();
            }
            true
        }
        KeyCode::Left => {
            if let Some(session) = app.display_session_mut() {
                session.editor.move_left();
            }
            true
        }
        KeyCode::Right => {
            if let Some(session) = app.display_session_mut() {
                session.editor.move_right();
            }
            true
        }
        KeyCode::Up => {
            let single = app
                .display_session()
                .map(|s| s.editor.line_count() == 1)
                .unwrap_or(true);
            if let Some(session) = app.display_session_mut() {
                if single {
                    session.editor.history_previous();
                } else {
                    session.editor.move_up();
                }
            }
            true
        }
        KeyCode::Down => {
            let single = app
                .display_session()
                .map(|s| s.editor.line_count() == 1)
                .unwrap_or(true);
            if let Some(session) = app.display_session_mut() {
                if single {
                    session.editor.history_next();
                } else {
                    session.editor.move_down();
                }
            }
            true
        }
        KeyCode::Home if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.doc_home();
            }
            true
        }
        KeyCode::End if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.doc_end();
            }
            true
        }
        KeyCode::Home => {
            if let Some(session) = app.display_session_mut() {
                session.editor.home();
            }
            true
        }
        KeyCode::End => {
            if let Some(session) = app.display_session_mut() {
                session.editor.end();
            }
            true
        }
        KeyCode::Char('u') if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.clear();
            }
            true
        }
        KeyCode::Char('w') if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.word_left();
                session.editor.delete();
            }
            true
        }
        KeyCode::Char('k') if ctrl => {
            if let Some(session) = app.display_session_mut() {
                session.editor.kill_to_end_of_line();
            }
            true
        }
        // `/` on an empty line is the command palette, not text: it opens the same searchable
        // picker `/model` uses, and the following keys filter it instead of being typed into the
        // draft. A `/` anywhere else is still an ordinary character.
        KeyCode::Char('/')
            if !ctrl
                && !key.modifiers.contains(KeyModifiers::ALT)
                && app
                    .display_session()
                    .is_none_or(|session| session.editor.is_empty()) =>
        {
            open_palette(app);
            true
        }
        KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            match app.display_session_mut() {
                Some(session) => session.editor.insert_char(ch),
                None => {
                    // No session yet: typing starts one, the way OpenCode does. The text is
                    // held until the host's `NewSession` round trip returns an id.
                    app.pending_input.push(ch);
                    if app.pending_input.len() == 1 {
                        app.commands.push(UiCommand::NewSession);
                    }
                }
            }
            true
        }
        _ => false,
    }
}

fn handle_conversation(app: &mut App, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Up => {
            if let Some(session) = app.display_session_mut() {
                if !session.activity.is_empty() {
                    let last = session.activity.len() - 1;
                    let cur = session.selected_activity.unwrap_or(last);
                    // At the top of the list the key belongs to the transcript again: a
                    // selection that can never leave index 0 would trap every Up press.
                    if cur == 0 {
                        app.scroll_up(1);
                    } else {
                        session.selected_activity = Some(cur - 1);
                    }
                } else {
                    app.scroll_up(1);
                }
            }
            true
        }
        KeyCode::Down => {
            if let Some(session) = app.display_session_mut() {
                if !session.activity.is_empty() {
                    let last = session.activity.len() - 1;
                    let cur = session.selected_activity.unwrap_or(0);
                    if cur >= last {
                        app.scroll_down(1);
                    } else {
                        session.selected_activity = Some(cur + 1);
                    }
                } else {
                    app.scroll_down(1);
                }
            }
            true
        }
        KeyCode::PageUp => {
            let page = app.page_lines();
            app.scroll_up(page);
            true
        }
        KeyCode::PageDown => {
            let page = app.page_lines();
            app.scroll_down(page);
            true
        }
        KeyCode::Home => {
            app.scroll_to_top();
            true
        }
        KeyCode::End => {
            app.scroll_to_bottom();
            true
        }
        // Expanding an activity is a pane action, so it must not eat printable keys: while the
        // transcript has focus, every character still belongs to the draft. Ctrl+E expands the
        // selected activity; a plain click on the header does the same.
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(session) = app.display_session_mut()
                && !session.activity.is_empty()
            {
                let idx = session
                    .selected_activity
                    .unwrap_or(session.activity.len() - 1)
                    .min(session.activity.len() - 1);
                session.selected_activity = Some(idx);
                // A second press opens the payload behind the row: the first one unrolls the row,
                // the second one the body it was hiding, so a diff stays one keypress away.
                let fold = session
                    .activity
                    .get(idx)
                    .and_then(|activity| activity.call.as_ref())
                    .map(crate::widgets::conversation::payload_fold_key);
                let open = session
                    .activity
                    .get(idx)
                    .is_some_and(|activity| activity.expanded);
                if open && let Some(fold) = fold {
                    session.toggle_tool(fold);
                } else if let Some(activity) = session.activity.get_mut(idx) {
                    activity.expanded = !activity.expanded;
                }
            }
            true
        }
        KeyCode::Esc => {
            app.focus = Focus::Input;
            true
        }
        KeyCode::Tab => {
            app.focus = Focus::Bots;
            true
        }
        _ => false,
    }
}

/// A bare character press: Ctrl/Alt turn `p` into a chord, not the pause chip.
fn plain_key(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn handle_bots(app: &mut App, key: KeyEvent) -> bool {
    if app.bots.is_empty() {
        return false;
    }
    let last = app.bots.len() - 1;
    match key.code {
        KeyCode::Up => {
            app.bot_selection = app.bot_selection.saturating_sub(1);
            true
        }
        KeyCode::Down => {
            app.bot_selection = (app.bot_selection + 1).min(last);
            true
        }
        // Enter on a row is the same press as clicking it: the row owns a conversation, so the
        // command opens (or creates) that bot's chat — including one with no session yet.
        KeyCode::Enter => {
            run_bot_click(app, BotClick::Row(app.bot_selection));
            app.focus = Focus::Input;
            true
        }
        KeyCode::Esc | KeyCode::Tab => {
            app.focus = Focus::Input;
            true
        }
        // Every chip the pane draws gets a key, routed through the same `run_bot_click` the
        // mouse uses — a drawn control with no keyboard path is a mouse-only feature.
        KeyCode::Char(ch) if plain_key(key) => {
            let click = match ch {
                'a' => BotClick::Spawn,
                'n' => BotClick::NewBot,
                'e' => BotClick::Rename,
                't' => BotClick::Tag,
                'o' => BotClick::Soul,
                'c' => BotClick::NewChat,
                'x' => BotClick::Remove,
                'm' => BotClick::Mode,
                'p' => BotClick::Pause,
                's' => BotClick::Stop,
                'r' => BotClick::Resume,
                _ => return false,
            };
            run_bot_click(app, click);
            true
        }
        _ => false,
    }
}

fn handle_suggestion_key(app: &mut App, key: KeyEvent) -> bool {
    let Some(popup) = app.suggestions.as_ref() else {
        return false;
    };
    let len = popup.items.len();
    match key.code {
        KeyCode::Up => {
            if let Some(p) = app.suggestions.as_mut() {
                p.selected = p.selected.saturating_sub(1);
            }
            true
        }
        KeyCode::Down => {
            if let Some(p) = app.suggestions.as_mut() {
                p.selected = (p.selected + 1).min(len.saturating_sub(1));
            }
            true
        }
        KeyCode::Tab => {
            accept_suggestion(app);
            true
        }
        KeyCode::Enter => {
            // Enter takes what is highlighted. A bare prefix (`@`, `!`) still opens its panel,
            // and a half-typed `@path` is only filled in, because the mention is part of a
            // sentence the operator is still writing. Commands do not come through here: they
            // are the picker's rows, and its Enter runs the command.
            let token = app.display_session().and_then(|session| {
                let text = session.editor.text();
                let (_, col) = session.editor.cursor();
                current_token(&text, col)
            });
            let Some(token) = token.filter(|token| !token.query.is_empty()) else {
                app.suggestions = None;
                return false;
            };
            accept_suggestion(app);
            token.kind == PrefixKind::At
        }
        KeyCode::Esc => {
            app.suggestions = None;
            true
        }
        _ => false,
    }
}

/// The token being completed: its prefix, the query after it, and the char span it occupies.
struct Token {
    kind: PrefixKind,
    query: String,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefixKind {
    Slash,
    Shell,
    At,
}

fn current_token(text: &str, cursor: usize) -> Option<Token> {
    if text.contains('\n') {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    if chars.first() == Some(&'/') {
        let end = chars
            .iter()
            .position(|c| c.is_whitespace())
            .unwrap_or(cursor);
        if cursor > end {
            return None;
        }
        return Some(Token {
            kind: PrefixKind::Slash,
            query: chars[1..end].iter().collect(),
            start: 0,
            end,
        });
    }
    if chars.first() == Some(&'!') {
        let end = chars
            .iter()
            .position(|c| c.is_whitespace())
            .unwrap_or(cursor);
        if cursor > end {
            return None;
        }
        return Some(Token {
            kind: PrefixKind::Shell,
            query: chars[1..end].iter().collect(),
            start: 0,
            end,
        });
    }
    // @token: the last '@' before the cursor with no whitespace after it.
    let mut at = None;
    for i in (0..cursor).rev() {
        let c = chars[i];
        if c.is_whitespace() {
            break;
        }
        if c == '@' {
            at = Some(i);
            break;
        }
    }
    let at = at?;
    Some(Token {
        kind: PrefixKind::At,
        query: chars[at + 1..cursor].iter().collect(),
        start: at,
        end: cursor,
    })
}

fn refresh_suggestions(app: &mut App) {
    let Some(session) = app.display_session() else {
        app.suggestions = None;
        return;
    };
    let text = session.editor.text();
    let (_, col) = session.editor.cursor();
    let Some(token) = current_token(&text, col) else {
        app.suggestions = None;
        return;
    };
    let query = token.query.to_lowercase();
    let mut items: Vec<Suggestion> = Vec::new();
    match token.kind {
        // On an empty line `/` opens the full searchable palette; a slash token that already sits
        // in the composer still gets this inline list, because it is filling a word the operator
        // started rather than opening a panel.
        PrefixKind::Slash => {
            // Built-ins keep their table order, then the command files the runtime discovered.
            for entry in commands::starting_with_any(&query, &app.custom_commands) {
                let description = if entry.custom {
                    if entry.description.is_empty() {
                        "custom".to_owned()
                    } else {
                        format!("{} (custom)", entry.description)
                    }
                } else {
                    entry.description
                };
                items.push(Suggestion {
                    text: format!("/{}", entry.name),
                    description,
                    category: if entry.custom {
                        "custom".to_owned()
                    } else {
                        "command".to_owned()
                    },
                });
            }
        }
        PrefixKind::Shell => {
            // Recent `!` commands from this session's input history first, then common commands.
            for entry in session.editor.history() {
                if let Some(cmd) = entry.trim().strip_prefix('!') {
                    let cmd = cmd.trim();
                    if !cmd.is_empty()
                        && (query.is_empty() || cmd.to_lowercase().contains(&query))
                        && !items.iter().any(|i| i.text == cmd)
                    {
                        items.push(Suggestion {
                            text: cmd.to_owned(),
                            description: "recent".to_owned(),
                            category: "shell".to_owned(),
                        });
                    }
                }
            }
            for cmd in crate::commands::SHELL_COMMANDS {
                if (query.is_empty() || cmd.to_lowercase().contains(&query))
                    && !items.iter().any(|i| i.text == *cmd)
                {
                    items.push(Suggestion {
                        text: (*cmd).to_owned(),
                        description: "shell".to_owned(),
                        category: "shell".to_owned(),
                    });
                }
            }
        }
        PrefixKind::At => {
            // References: bots, then workspace files.
            for agent in &app.bots {
                if query.is_empty() || agent.profile.name.to_lowercase().contains(&query) {
                    items.push(Suggestion {
                        text: agent.profile.name.clone(),
                        description: format!("bot · {}", agent.profile.role),
                        category: "bot".to_owned(),
                    });
                }
            }
            for name in [
                "main", "history", "context", "skills", "hive", "mcp", "terminal",
            ] {
                if query.is_empty() || name.contains(&query) {
                    items.push(Suggestion {
                        text: name.to_owned(),
                        description: "reference".to_owned(),
                        category: "reference".to_owned(),
                    });
                }
            }
            let files = crate::commands::workspace_files(&session.cwd, 300);
            let mut scored: Vec<(u8, String)> = Vec::new();
            for file in files {
                let lower = file.to_lowercase();
                let name = lower.rsplit('/').next().unwrap_or(&lower);
                let score = if query.is_empty() {
                    2
                } else if name.starts_with(&query) {
                    0
                } else if lower.starts_with(&query) {
                    1
                } else if lower.contains(&query) {
                    2
                } else {
                    continue;
                };
                scored.push((score, file));
            }
            scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, file) in scored {
                items.push(Suggestion {
                    text: file,
                    description: "file".to_owned(),
                    category: "file".to_owned(),
                });
                if items.len() >= 60 {
                    break;
                }
            }
        }
    }
    items.truncate(40);
    if items.is_empty() {
        app.suggestions = None;
    } else {
        let selected = app
            .suggestions
            .as_ref()
            .map(|p| p.selected.min(items.len().saturating_sub(1)))
            .unwrap_or(0);
        app.suggestions = Some(SuggestionPopup { items, selected });
    }
}

/// Accept the suggestion at `index` — what a click on a popup row does. Out-of-range clicks are
/// ignored rather than clamped, so a press beside the list cannot pick a row nobody saw.
pub fn accept_suggestion_at(app: &mut App, index: usize) {
    let Some(popup) = app.suggestions.as_mut() else {
        return;
    };
    if index >= popup.items.len() {
        return;
    }
    popup.selected = index;
    accept_suggestion(app);
}

fn accept_suggestion(app: &mut App) {
    let Some(popup) = app.suggestions.take() else {
        return;
    };
    let Some(item) = popup.items.get(popup.selected) else {
        return;
    };
    let item = item.clone();
    let Some(session) = app.display_session_mut() else {
        return;
    };
    let text = session.editor.text();
    let (_, col) = session.editor.cursor();
    let Some(token) = current_token(&text, col) else {
        session.editor.set_text(&item.text);
        return;
    };
    let chars: Vec<char> = text.chars().collect();
    match token.kind {
        PrefixKind::Slash => {
            session.editor.set_text(&format!("{} ", item.text));
        }
        PrefixKind::Shell => {
            session.editor.set_text(&format!("!{}", item.text));
        }
        PrefixKind::At => {
            let mut out: String = chars[..token.start + 1].iter().collect();
            out.push_str(&item.text);
            out.extend(chars[token.end..].iter());
            session.editor.set_text(&out);
        }
    }
}

/// Walk the workspace for `@` file completion. Skips heavy/vendored directories and caps the walk.
/// Resolve @path references in text by reading file content and appending as context.
///
/// The session cwd is the boundary: `@` must never read outside the workspace, or `@../.env`
/// would inline secrets into the prompt. Canonicalizing resolves `..` and symlinks, so a link
/// pointing out of the tree is refused the same as an escape spelled with slashes.
fn resolve_references(text: &str, cwd: std::path::PathBuf) -> String {
    let mut result = text.to_owned();
    let Ok(root) = cwd.canonicalize() else {
        return result;
    };
    // Find @path tokens
    let mut replacements = Vec::new();
    for token in text.split_whitespace() {
        if let Some(path) = token.strip_prefix('@') {
            let path = path.trim_matches(|c: char| c == ',' || c == '.' || c == ':');
            if path.is_empty() {
                continue;
            }
            let full = cwd.join(path);
            let Ok(canonical) = full.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(&root) {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&canonical) {
                let snippet = if content.chars().count() > 2000 {
                    let truncated: String = content.chars().take(2000).collect();
                    format!("{}... (truncated)", truncated)
                } else {
                    content
                };
                replacements.push((
                    format!("@{}", path),
                    format!(
                        "@{} (content below)
```
{}
```",
                        path, snippet
                    ),
                ));
            }
        }
    }
    for (from, to) in replacements {
        result = result.replace(&from, &to);
    }
    result
}

/// Ctrl+Enter: steer the running turn with this text instead of queueing behind it.
fn steer(app: &mut App) {
    let Some(session) = app.display_session_mut() else {
        return;
    };
    let text = session.editor.text();
    if text.trim().is_empty() {
        return;
    }
    let trimmed = text.trim().to_owned();
    let id = session.id.clone();
    session.editor.remember(&text);
    session.editor.clear();
    let resolved = resolve_references(&trimmed, session.cwd.clone());
    app.commands.push(UiCommand::Steer {
        session: id,
        text: resolved,
    });
}

/// Ctrl+X then Enter: queue behind the running turn (OpenCode's `<leader>Enter`), whatever the
/// armed send mode is. On an idle session there is nothing to wait behind, so it submits.
fn queue(app: &mut App) {
    if !app
        .display_session()
        .is_some_and(|session| session.is_busy())
    {
        submit(app);
        return;
    }
    let Some(session) = app.display_session_mut() else {
        return;
    };
    let text = session.editor.text();
    if text.trim().is_empty() {
        return;
    }
    let trimmed = text.trim().to_owned();
    let id = session.id.clone();
    session.editor.remember(&text);
    session.editor.clear();
    let resolved = resolve_references(&trimmed, session.cwd.clone());
    app.commands.push(UiCommand::Queue {
        session: id,
        text: resolved,
    });
}

fn submit(app: &mut App) {
    let Some(session) = app.display_session_mut() else {
        return;
    };
    let text = session.editor.text();
    if text.trim().is_empty() {
        return;
    }
    let trimmed = text.trim().to_owned();
    let busy = session.is_busy();
    let id = session.id.clone();
    session.editor.remember(&text);
    session.editor.clear();

    // Intercept /, @, ! prefixes. A bare prefix opens the panel for what it introduces; anything
    // after it is an instruction and goes to the host, which turns a command into its chooser
    // rather than answering with text.
    if let Some(rest) = trimmed.strip_prefix('/') {
        if rest.trim().is_empty() {
            open_palette(app);
            return;
        }
        let mut parts = rest.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_owned();
        let args = parts.next().unwrap_or("").trim().to_owned();
        app.commands.push(UiCommand::SlashCommand {
            session: id,
            command: cmd,
            args,
        });
        return;
    }
    if trimmed == "@" {
        open_file_picker(app);
        return;
    }
    if let Some(cmd) = trimmed.strip_prefix('!') {
        if cmd.trim().is_empty() {
            open_shell_picker(app);
            return;
        }
        app.commands.push(UiCommand::RunShell {
            session: id,
            command: cmd.trim().to_owned(),
        });
        return;
    }

    // Resolve @file references: read file content and append as context.
    let resolved = resolve_references(&trimmed, session.cwd.clone());

    // An idle session is a submit: the host marks the turn working the moment Enter lands,
    // so the clock and spinner start with the keystroke rather than the first token. A busy
    // one queues behind the running turn, which `Queue` says honestly.
    if busy {
        app.commands.push(UiCommand::Queue {
            session: id,
            text: resolved,
        });
    } else {
        app.commands.push(UiCommand::Submit {
            session: id,
            text: resolved,
        });
    }
}

/// The palette: the built-in table in its order, then the command files the runtime discovered.
/// A built-in row still runs on Enter; a custom row fills the composer so its arguments can be
/// typed before the command is expanded.
pub fn open_palette(app: &mut App) {
    let items: Vec<PickerItem> = commands::entries(&app.custom_commands)
        .into_iter()
        .map(|entry| {
            let detail = if entry.custom {
                if entry.description.is_empty() {
                    "custom command file".to_owned()
                } else {
                    format!("{} (custom)", entry.description)
                }
            } else {
                entry.description.clone()
            };
            // Aliases and the description are searchable but never printed: `/resume` has to find
            // `/sessions`, and someone who remembers "conversation" but not the command name has
            // to find it too. A custom row is searchable by its name and description.
            let keywords = if entry.custom {
                format!("custom {} {}", entry.name, entry.description)
            } else {
                commands::find(&entry.name)
                    .map(|command| format!("{} {}", command.aliases.join(" "), command.description))
                    .unwrap_or_default()
            };
            PickerItem::new(format!("/{}", entry.name), detail, entry.name).with_keywords(keywords)
        })
        .collect();
    app.open_picker(Picker::new(PickerKind::Command, "Commands", items));
}

/// Workspace files as references. Choosing one inserts `@path` — what the operator would have
/// typed — and the file is not read until the message is sent.
pub fn open_file_picker(app: &mut App) {
    let Some(cwd) = app.display_session().map(|session| session.cwd.clone()) else {
        return;
    };
    let paths = commands::workspace_files(&cwd, 400);
    let empty = paths.is_empty();
    let items: Vec<PickerItem> = paths
        .into_iter()
        .map(|path| PickerItem::new(path.clone(), String::new(), path))
        .collect();
    let picker = Picker::new(PickerKind::File, "Reference a file", items);
    app.open_picker(if empty {
        picker.with_note("no files under this workspace")
    } else {
        picker
    });
}

/// Shell commands offered after `!`: this session's recent ones first, then the common list. The
/// `!` line still runs anything typed, so this is a shortcut, not a ceiling.
pub fn open_shell_picker(app: &mut App) {
    let mut items: Vec<PickerItem> = Vec::new();
    if let Some(session) = app.display_session() {
        for entry in session.editor.history() {
            if let Some(command) = entry.trim().strip_prefix('!') {
                let command = command.trim();
                if !command.is_empty() && !items.iter().any(|item| item.value == command) {
                    items.push(PickerItem::new(command, "recent", command));
                }
            }
        }
    }
    for command in commands::SHELL_COMMANDS {
        if !items.iter().any(|item| item.value == *command) {
            items.push(PickerItem::new(*command, "shell", *command));
        }
    }
    app.open_picker(Picker::new(PickerKind::Shell, "Run a shell command", items));
}

/// The picker's keys. Filter, move, choose; an empty result cannot be chosen, and Esc always
/// leaves the input exactly as it was.
fn handle_picker_overlay(app: &mut App, mut picker: Picker, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            if picker.query.is_empty() {
                app.overlay = None;
            } else {
                // Esc means "undo the filter" before it means "leave": the first press clears
                // the search, the second closes a panel that is already unfiltered.
                picker.query.clear();
                picker.selected = 0;
                app.overlay = Some(Overlay::Picker(picker));
            }
            true
        }
        KeyCode::Enter => {
            commit_verb(app, &picker, picker.kind.primary_verb());
            true
        }
        // Tab fills the highlighted command into the draft instead of running it, so an argument
        // can still be typed after the name: `/model` + Tab leaves `/model ` in the input.
        KeyCode::Tab if picker.kind == PickerKind::Command => {
            if let Some(item) = picker.selected_item() {
                let text = format!("/{} ", item.value);
                if let Some(session) = app.display_session_mut() {
                    session.editor.set_text(&text);
                }
                app.overlay = None;
                app.focus = Focus::Input;
            }
            true
        }
        KeyCode::Up => {
            picker.move_by(-1);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::Down => {
            picker.move_by(1);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::PageUp => {
            picker.move_by(-5);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::PageDown => {
            picker.move_by(5);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        // A panel's own verb wins over the page-scroll shortcut, otherwise a declared key such as
        // the memory panel's `Ctrl+D` could never reach the host.
        KeyCode::Char('d') if ctrl && picker.kind.verb_for_key('d').is_none() => {
            picker.move_by(5);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::Char('u') if ctrl && picker.kind.verb_for_key('u').is_none() => {
            picker.move_by(-5);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::Home => {
            picker.selected = 0;
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::End => {
            picker.selected = picker.visible().len().saturating_sub(1);
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::Backspace => {
            picker.backspace();
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        KeyCode::Char(c) if ctrl => {
            match picker.kind.verb_for_key(c) {
                Some(verb) => {
                    commit_verb(app, &picker, verb);
                }
                // A Ctrl key this panel does not declare belongs to nobody: swallowing it would
                // hide a typo, so the panel is simply re-drawn.
                None => app.overlay = Some(Overlay::Picker(picker)),
            }
            true
        }
        KeyCode::Char(c) => {
            picker.type_str(&c.to_string());
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
        _ => {
            app.overlay = Some(Overlay::Picker(picker));
            true
        }
    }
}

/// Hand the row under the cursor to the host with the verb that was pressed. A verb on an empty
/// list does nothing unless it names the panel itself: creating the first bot has to work before
/// one exists, or the panel can never be used to create it.
fn commit_verb(app: &mut App, picker: &Picker, verb: crate::widgets::Verb) {
    // A command row is an instruction to run, with the tail of the filter as its argument. That is
    // exactly what typing the command would have sent, so the palette and the dispatcher cannot
    // disagree about what `/model gpt-5.2` means. A command file is the one row Enter does not run:
    // it usually wants arguments, so it fills the line first.
    if picker.kind == PickerKind::Command && verb == crate::widgets::Verb::Choose {
        let Some(item) = picker.selected_item() else {
            // No match is already explained by the panel's own "nothing matches" line; a notice on
            // top of it would just say the same thing twice.
            return;
        };
        // A command file is a prompt that usually takes arguments, so choosing it fills the line
        // instead of submitting it with none. The built-ins keep their Enter-runs-it behaviour.
        if commands::find(&item.value).is_none() {
            let text = format!("/{} ", item.value);
            if let Some(session) = app.display_session_mut() {
                session.editor.set_text(&text);
            }
            app.overlay = None;
            app.focus = Focus::Input;
            return;
        }
        let Some(session) = app.display_session() else {
            return;
        };
        app.commands.push(UiCommand::SlashCommand {
            session: session.id.clone(),
            command: item.value.clone(),
            args: picker.command_args(),
        });
        app.overlay = None;
        return;
    }
    let value = match picker.selected_item() {
        Some(item) => item.value.clone(),
        None if picker.kind.panel_verb(verb) => String::new(),
        None => {
            // The footer drew a button, so pressing it owes an answer even when the list is empty.
            // Returning in silence is what makes a panel feel broken: the click lands, nothing
            // happens, and nothing says why.
            // Quote the words the footer actually printed, not the internal verb name: a person who
            // clicked `forget` should not be answered about `remove`.
            let label = picker
                .kind
                .verbs()
                .iter()
                .find(|(candidate, _, _)| *candidate == verb)
                .map(|(_, _, label)| *label)
                .unwrap_or("use");
            app.push_notice(
                vikram_runtime::types::NoticeLevel::Warn,
                format!(
                    "`{}` has nothing to {label} yet — it needs a row first",
                    picker.kind.as_str()
                ),
            );
            return;
        }
    };
    let Some(session) = app.display_session() else {
        return;
    };
    app.commands.push(UiCommand::Act {
        kind: picker.kind,
        verb,
        value,
        session: session.id.clone(),
    });
    app.overlay = None;
}

/// The scroll a page key asks for. `arrows` decides whether ↑/↓ move the window too — panels
/// whose arrows already pick something (approvals, history search) leave them out.
fn scrolled(scroll: usize, key: &KeyEvent, arrows: bool) -> usize {
    match key.code {
        KeyCode::PageUp => scroll.saturating_sub(10),
        KeyCode::PageDown => scroll.saturating_add(10),
        KeyCode::Home => 0,
        KeyCode::End => usize::MAX,
        KeyCode::Up if arrows => scroll.saturating_sub(1),
        KeyCode::Down if arrows => scroll.saturating_add(1),
        _ => scroll,
    }
}

/// Write a new scroll offset into whichever scrollable overlay is open.
fn set_overlay_scroll(app: &mut App, scroll: usize) {
    if let Some(slot) = app.overlay.as_mut().and_then(Overlay::scroll_offset_mut) {
        *slot = scroll;
    }
}

/// How many body lines the open panel can show, from the rect the last frame drew. The frame
/// costs three rows (two borders, one padding line); before the first frame, assume a small window.
fn overlay_view_lines(app: &App) -> usize {
    app.overlay_rect
        .map(|(_, _, _, height)| usize::from(height).saturating_sub(3))
        .filter(|lines| *lines > 0)
        .unwrap_or(8)
}

/// The smallest change that keeps content `line` inside the `view`-line window starting at
/// `scroll`; unchanged when the line is already visible.
fn scroll_to_reveal(scroll: usize, line: usize, view: usize) -> usize {
    if view == 0 {
        return scroll;
    }
    if line < scroll {
        line
    } else if line >= scroll.saturating_add(view) {
        line.saturating_add(1).saturating_sub(view)
    } else {
        scroll
    }
}

fn handle_overlay(app: &mut App, key: KeyEvent) -> bool {
    let Some(overlay) = app.overlay.clone() else {
        return false;
    };
    match overlay {
        Overlay::Help { scroll } | Overlay::Inspector { scroll, .. } => {
            // These panels have no keys of their own besides dismiss, so every scroll key is free.
            let next = scrolled(scroll, &key, true);
            if next != scroll {
                set_overlay_scroll(app, next);
            }
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    app.overlay = None;
                }
                // `q`/`?` are answers, not chords: Ctrl+Q must not close the panel it was aimed at.
                KeyCode::Char('q') | KeyCode::Char('?')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.overlay = None;
                }
                _ => {}
            }
            true
        }
        Overlay::Approvals { scroll } => {
            if app.approvals.is_empty() {
                app.overlay = None;
                return true;
            }
            // ↑/↓ already pick the request or the answer, so only the page keys scroll.
            let next = scrolled(scroll, &key, false);
            if next != scroll {
                set_overlay_scroll(app, next);
            }
            let last = app.approvals.len() - 1;
            let actions = crate::widgets::APPROVAL_ACTIONS.len();
            match key.code {
                KeyCode::Esc => {
                    app.overlay = None;
                    true
                }
                // One request means the arrows belong to the answers; several mean they pick
                // which request to answer, and tab moves between the answers.
                KeyCode::Up if app.approvals.len() > 1 => {
                    app.approval_selection = app.approval_selection.saturating_sub(1);
                    true
                }
                KeyCode::Down if app.approvals.len() > 1 => {
                    app.approval_selection = (app.approval_selection + 1).min(last);
                    true
                }
                KeyCode::Up => {
                    app.approval_action = (app.approval_action + actions - 1) % actions;
                    true
                }
                KeyCode::Down | KeyCode::Tab => {
                    app.approval_action = (app.approval_action + 1) % actions;
                    true
                }
                KeyCode::BackTab | KeyCode::Right => {
                    app.approval_action = (app.approval_action + 1) % actions;
                    true
                }
                KeyCode::Left => {
                    app.approval_action = (app.approval_action + actions - 1) % actions;
                    true
                }
                // The answers line up with `APPROVAL_ACTIONS`: approve, deny, remember without
                // running it, and approve while remembering. A chord like Ctrl+A is a global
                // shortcut, not an answer — without the guard it approved and persisted.
                KeyCode::Enter => {
                    let (allow, persist) = match app.approval_action {
                        1 => (false, false),
                        2 => (false, true),
                        3 => (true, true),
                        _ => (true, false),
                    };
                    answer_approval(app, allow, persist);
                    true
                }
                KeyCode::Char('a')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    answer_approval(app, true, false);
                    true
                }
                KeyCode::Char('p')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    answer_approval(app, true, true);
                    true
                }
                KeyCode::Char('d')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    answer_approval(app, false, false);
                    true
                }
                _ => true,
            }
        }
        Overlay::AddBot { selected } => {
            let last = app.bots.len().saturating_sub(1);
            match key.code {
                KeyCode::Esc => {
                    app.overlay = None;
                    true
                }
                KeyCode::Up => {
                    app.overlay = Some(Overlay::AddBot {
                        selected: selected.saturating_sub(1),
                    });
                    true
                }
                KeyCode::Down => {
                    app.overlay = Some(Overlay::AddBot {
                        selected: (selected + 1).min(last),
                    });
                    true
                }
                KeyCode::Enter => {
                    spawn_agent(app, selected);
                    true
                }
                _ => true,
            }
        }
        Overlay::Autocomplete {
            candidates,
            selected,
        } => handle_autocomplete_overlay(app, candidates, selected, key),
        Overlay::Picker(picker) => handle_picker_overlay(app, picker, key),
        Overlay::Info { scroll, .. } => {
            let next = scrolled(scroll, &key, true);
            if next != scroll {
                set_overlay_scroll(app, next);
            }
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    app.overlay = None;
                    true
                }
                KeyCode::Char('q') | KeyCode::Char('?')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.overlay = None;
                    true
                }
                _ => true,
            }
        }
        Overlay::Prompt {
            title,
            hint,
            mut editor,
            action,
        } => {
            let session_id = app.display_session().map(|view| view.id.clone());
            match key.code {
                KeyCode::Esc => {
                    app.overlay = None;
                    true
                }
                KeyCode::Enter => {
                    let text = editor.text().trim().to_owned();
                    if text.is_empty() {
                        // An empty line commits nothing: the panel stays up with its hint.
                        app.overlay = Some(Overlay::Prompt {
                            title,
                            hint: "type something first".to_owned(),
                            editor,
                            action,
                        });
                        return true;
                    }
                    let owner = action.owner_panel();
                    // Most prompts name the session on screen; the rest — a URL, a bot, a
                    // memory key — commit whether or not one is open. Only the first group
                    // can come back `None`, and then the draft stays: closing on the text
                    // would lose it without a word.
                    let command = match action.clone() {
                        PromptAction::SetModel => {
                            session_id.map(|session| UiCommand::SlashCommand {
                                session,
                                command: "model".to_owned(),
                                args: text,
                            })
                        }
                        PromptAction::SetEndpoint => {
                            Some(UiCommand::SetEndpoint { base_url: text })
                        }
                        PromptAction::SetApiKey { env } => {
                            Some(UiCommand::SetApiKey { env, key: text })
                        }
                        PromptAction::AddAllowRule => {
                            session_id.map(|session| UiCommand::AllowRule {
                                session,
                                rule: text,
                            })
                        }
                        PromptAction::CreateSkill => {
                            session_id.map(|session| UiCommand::CreateSkill { session, text })
                        }
                        PromptAction::ImportSkill => {
                            session_id.map(|session| UiCommand::ImportSkill {
                                session,
                                path: text,
                            })
                        }
                        PromptAction::CreateHiveRoster => {
                            Some(UiCommand::CreateHiveRoster { name: text })
                        }
                        PromptAction::EditPending { session: s, target } => {
                            Some(UiCommand::EditPending {
                                session: s,
                                target,
                                text,
                            })
                        }
                        PromptAction::CreateBot => {
                            let mut parts = text.splitn(3, ':');
                            let name = parts.next().unwrap_or("").trim().to_owned();
                            let role = parts.next().unwrap_or("").trim().to_owned();
                            let description = parts.next().unwrap_or("").trim().to_owned();
                            Some(UiCommand::CreateBot {
                                name,
                                // No invented tag. This used to write `assistant` into every
                                // profile, so a bot announced a role nobody gave it — the tag
                                // is the operator's word or nothing at all.
                                role,
                                description,
                            })
                        }
                        PromptAction::SetBotTag { bot } => Some(UiCommand::SetBotRole {
                            bot,
                            role: text.trim().to_owned(),
                        }),
                        PromptAction::SetBotSoul { bot } => Some(UiCommand::SetBotSoul {
                            bot,
                            soul: text.trim().to_owned(),
                        }),
                        PromptAction::RenameBot { bot } => Some(UiCommand::RenameBot {
                            bot,
                            name: text.trim().to_owned(),
                        }),
                        PromptAction::RenameSkill { skill } => Some(UiCommand::RenameSkill {
                            skill,
                            new_name: text.trim().to_owned(),
                        }),
                        PromptAction::InstallPlugin => Some(UiCommand::InstallPlugin {
                            path: text.trim().to_owned(),
                        }),
                        PromptAction::SaveMemory => {
                            let (key, value) = text
                                .split_once(':')
                                .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
                                .unwrap_or_else(|| (text.trim().to_owned(), String::new()));
                            Some(UiCommand::SaveMemory { key, value })
                        }
                    };
                    match command {
                        Some(command) => {
                            app.commands.push(command);
                            // The list the operator was working in comes back, so the row
                            // they just added is on screen instead of a notice over an empty
                            // terminal.
                            if let Some(kind) = owner {
                                app.commands.push(UiCommand::OpenPicker { kind });
                            }
                            app.overlay = None;
                        }
                        None => {
                            app.push_notice(
                                vikram_runtime::types::NoticeLevel::Warn,
                                "no session is open — the draft stays in the panel",
                            );
                            app.overlay = Some(Overlay::Prompt {
                                title,
                                hint,
                                editor,
                                action,
                            });
                        }
                    }
                    true
                }
                KeyCode::Backspace => {
                    editor.backspace();
                    app.overlay = Some(Overlay::Prompt {
                        title,
                        hint,
                        editor,
                        action,
                    });
                    true
                }
                KeyCode::Left => {
                    editor.move_left();
                    app.overlay = Some(Overlay::Prompt {
                        title,
                        hint,
                        editor,
                        action,
                    });
                    true
                }
                KeyCode::Right => {
                    editor.move_right();
                    app.overlay = Some(Overlay::Prompt {
                        title,
                        hint,
                        editor,
                        action,
                    });
                    true
                }
                // Ctrl+V is a paste, not a character: the field on screen is the one that receives
                // it, exactly as `handle_paste` does for a bracketed paste.
                KeyCode::Char('v') | KeyCode::Char('V')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    let _ = app.paste_from_clipboard();
                    true
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    editor.insert_str(&c.to_string());
                    app.overlay = Some(Overlay::Prompt {
                        title,
                        hint,
                        editor,
                        action,
                    });
                    true
                }
                _ => {
                    app.overlay = Some(Overlay::Prompt {
                        title,
                        hint,
                        editor,
                        action,
                    });
                    true
                }
            }
        }
        Overlay::Confirm { yes, scroll, .. } => {
            let next = scrolled(scroll, &key, true);
            if next != scroll {
                set_overlay_scroll(app, next);
            }
            match key.code {
                KeyCode::Enter => {
                    app.commands.push(*yes);
                    app.overlay = None;
                    true
                }
                // `y` commits and `n`/`q` decline — plain letters only, so Ctrl+N cannot decline a
                // dialog it was never aimed at and Ctrl+Y cannot commit one.
                KeyCode::Char('y')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.commands.push(*yes);
                    app.overlay = None;
                    true
                }
                KeyCode::Esc => {
                    app.overlay = None;
                    true
                }
                KeyCode::Char('n') | KeyCode::Char('q')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.overlay = None;
                    true
                }
                _ => true,
            }
        }
        Overlay::Skills { scroll } => {
            // The panel prints "F8 to close" and treats Enter as confirm, so the keys that leave
            // it are the keys it advertises. A panel that names a key it ignores is a dead button.
            // The list is longer than the screen, so the page keys move the window; the render
            // clamps `scroll` to what actually fits.
            let next = match key.code {
                KeyCode::PageUp => scroll.saturating_sub(10),
                KeyCode::Up => scroll.saturating_sub(1),
                KeyCode::PageDown => scroll.saturating_add(10),
                KeyCode::Down => scroll.saturating_add(1),
                KeyCode::Home => 0,
                KeyCode::End => usize::MAX,
                _ => scroll,
            };
            if next != scroll {
                app.overlay = Some(Overlay::Skills { scroll: next });
            }
            match key.code {
                KeyCode::Esc | KeyCode::F(8) | KeyCode::Enter => {
                    app.overlay = None;
                }
                KeyCode::Char('q')
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    app.overlay = None;
                }
                _ => {}
            }
            true
        }
        Overlay::HistorySearch {
            query,
            selected,
            scroll,
        } => {
            let matches = history_matches(app, &query);
            let selected = selected.min(matches.len().saturating_sub(1));
            match key.code {
                KeyCode::Esc => {
                    if query.is_empty() {
                        app.overlay = None;
                    } else {
                        // Same rule as the picker: clear the filter first, close on the next Esc.
                        app.overlay = Some(Overlay::HistorySearch {
                            query: String::new(),
                            selected: 0,
                            scroll: 0,
                        });
                    }
                    true
                }
                KeyCode::Enter => {
                    if let Some(chosen) = matches.get(selected).cloned()
                        && let Some(session) = app.display_session_mut()
                    {
                        session.editor.set_text(&chosen);
                    }
                    app.overlay = None;
                    true
                }
                KeyCode::Up => {
                    let len = matches.len();
                    let next = if len == 0 {
                        0
                    } else {
                        selected.saturating_sub(1)
                    };
                    // ↑/↓ pick the match, so the window follows the pick until the row is on
                    // screen; the page keys below move the window on their own.
                    let scroll = scroll_to_reveal(scroll, next + 1, overlay_view_lines(app));
                    app.overlay = Some(Overlay::HistorySearch {
                        query: query.clone(),
                        selected: next,
                        scroll,
                    });
                    true
                }
                KeyCode::Down => {
                    let len = matches.len();
                    let next = if len == 0 {
                        0
                    } else {
                        (selected + 1).min(len - 1)
                    };
                    let scroll = scroll_to_reveal(scroll, next + 1, overlay_view_lines(app));
                    app.overlay = Some(Overlay::HistorySearch {
                        query: query.clone(),
                        selected: next,
                        scroll,
                    });
                    true
                }
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
                    let scroll = scrolled(scroll, &key, false);
                    app.overlay = Some(Overlay::HistorySearch {
                        query: query.clone(),
                        selected,
                        scroll,
                    });
                    true
                }
                KeyCode::Backspace => {
                    let mut query = query.clone();
                    query.pop();
                    // A new query is a new list: the window starts at the top again.
                    app.overlay = Some(Overlay::HistorySearch {
                        query,
                        selected: 0,
                        scroll: 0,
                    });
                    true
                }
                // Pasting into the search field is a filter edit like typing, and lands in the
                // query rather than the composer behind the panel.
                KeyCode::Char('v') | KeyCode::Char('V')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    let _ = app.paste_from_clipboard();
                    true
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    let mut query = query.clone();
                    query.push(ch);
                    app.overlay = Some(Overlay::HistorySearch {
                        query,
                        selected: 0,
                        scroll: 0,
                    });
                    true
                }
                _ => {
                    app.overlay = Some(Overlay::HistorySearch {
                        query: query.clone(),
                        selected,
                        scroll,
                    });
                    true
                }
            }
        }
        Overlay::RenameSession {
            session: rename_target,
            mut editor,
        } => match key.code {
            KeyCode::Esc => {
                app.overlay = None;
                true
            }
            KeyCode::Enter => {
                let title = editor.text().trim().to_owned();
                if !title.is_empty() {
                    app.commands.push(UiCommand::RenameSession {
                        session: rename_target.clone(),
                        title,
                    });
                }
                app.overlay = None;
                true
            }
            KeyCode::Backspace => {
                editor.backspace();
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            KeyCode::Left => {
                editor.move_left();
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            KeyCode::Right => {
                editor.move_right();
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            KeyCode::Home => {
                editor.home();
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            KeyCode::End => {
                editor.end();
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            // Ctrl+V pastes into the title field. Without this arm the overlay dispatch returned
            // before the global paste branch, so the chord was dead inside the dialog.
            KeyCode::Char('v') | KeyCode::Char('V')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let _ = app.paste_from_clipboard();
                true
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                editor.insert_char(ch);
                app.overlay = Some(Overlay::RenameSession {
                    session: rename_target.clone(),
                    editor,
                });
                true
            }
            _ => true,
        },
    }
}

fn answer_approval(app: &mut App, allow: bool, persist: bool) {
    let index = app
        .approval_selection
        .min(app.approvals.len().saturating_sub(1));
    let Some(approval) = app
        .approvals
        .get(index)
        .map(|prompt| prompt.approval.clone())
    else {
        app.overlay = None;
        return;
    };
    app.commands.push(UiCommand::AnswerApproval {
        approval: approval.clone(),
        allow,
        persist,
    });
    // The answer is in flight: leave the row in place and a second Enter re-sends for the same
    // request before `ApprovalResolved` lands. Drop it now — a refused answer is restored by the
    // next snapshot resync, and `ApprovalResolved`'s retain becomes a no-op.
    app.approvals.retain(|prompt| prompt.approval != approval);
    // One answer leaves the panel open for the rest. Closing it here used to hide every other
    // pending request, so the operator had to remember they existed and open the panel again.
    let remaining = app.approvals.len();
    if remaining == 0 {
        app.overlay = None;
        return;
    }
    app.approval_selection = index.min(remaining - 1);
    app.push_notice(
        vikram_runtime::types::NoticeLevel::Info,
        format!("answered — {remaining} more waiting"),
    );
}

/// Answer a click on a chip inside a dialog. Each chip stands for a key the dialog already handles,
/// so the click sends that key: one implementation, and the mouse can never answer differently
/// from the keyboard sitting beside it.
/// Answer a click on a chooser's footer button exactly as the chord printed beside it would. The
/// buttons and the keyboard therefore cannot drift: both land in `commit_verb`.
pub fn run_picker_verb(app: &mut App, verb: crate::widgets::Verb) {
    let Some(Overlay::Picker(picker)) = app.overlay.clone() else {
        return;
    };
    commit_verb(app, &picker, verb);
}

pub fn run_overlay_click(app: &mut App, click: crate::widgets::OverlayClick) {
    use crate::widgets::OverlayClick;
    match click {
        // A row is a selection, not an answer: the list stays up with that row under the cursor.
        OverlayClick::AddBotRow(index) => {
            if app.overlay.is_some() {
                app.overlay = Some(Overlay::AddBot { selected: index });
            }
        }
        // A request row is a selection, not an answer: the panel stays up with that request
        // under the cursor, ready for an answer button or a chord.
        OverlayClick::ApprovalRequest(index) => {
            if app.approvals.len() > index {
                app.approval_selection = index;
            }
        }
        OverlayClick::ApprovalAction(index) => {
            app.approval_action = index;
            handle_overlay(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        OverlayClick::AutocompleteRow(index) => {
            if let Some(Overlay::Autocomplete { selected, .. }) = &mut app.overlay {
                *selected = index;
            }
            handle_overlay(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        OverlayClick::HistoryMatch(index) => {
            // Enter accepts the row exactly as it would for the highlighted one.
            match &mut app.overlay {
                Some(Overlay::HistorySearch { selected, .. }) => *selected = index,
                _ => return,
            }
            handle_overlay(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        OverlayClick::AddBotSpawn | OverlayClick::PromptSubmit | OverlayClick::ConfirmYes => {
            handle_overlay(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        OverlayClick::PromptCancel | OverlayClick::ConfirmNo => {
            handle_overlay(app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
    }
}

/// Answer a click on the Bots panel: a row selects an agent, a chip runs a command the keyboard can
/// also produce. The mouse is a shortcut here, never the only way through.
pub fn run_bot_click(app: &mut App, click: BotClick) {
    let selected = app
        .bots
        .get(app.bot_selection)
        .map(|agent| agent.profile.id.clone());

    // Most of these chips act on the bot the pane has selected. With none selected the press used
    // to return without a word — the same silence the empty panels had. It now names the chip, says
    // what is missing, and points at the one chip that fixes it, so the answer is a next step.
    if selected.is_none()
        && let Some(chip) = chip_needs_bot(&click)
    {
        app.push_notice(
            vikram_runtime::types::NoticeLevel::Warn,
            format!("`{chip}` needs a bot — none is selected; `new bot` makes one"),
        );
        return;
    }

    match click {
        // The row arm was answered by an early `if let` that returned before the match, which left
        // this arm as dead code that could never run. The body lives here now, where it is read.
        BotClick::Row(index) => {
            let Some(agent) = app.bots.get(index) else {
                return;
            };
            // A row is a conversation, not a checkbox. The operator pressed the agent, so the click
            // hands them the chat that agent owns — the same tab the keyboard would switch to, and one
            // created for a bot that has never run. It never asks a question first: a spawn prompt in
            // the way of "open my chat" is the wrong answer to a click. Neither path takes the
            // keyboard: `bot_selection` alone decides what the chips act on.
            let bot = agent.profile.id.clone();
            app.bot_selection = index;
            app.commands.push(UiCommand::OpenBotChat { bot });
        }
        BotClick::Spawn => {
            app.overlay = Some(Overlay::AddBot {
                selected: app.bot_selection,
            })
        }
        BotClick::NewBot => app.open_prompt(
            "New bot",
            "name: role: description — e.g. `reviewer: code review: reads diffs and reports`",
            PromptAction::CreateBot,
        ),
        BotClick::Rename => {
            if let Some(bot) = selected {
                app.open_prompt(
                    "Rename bot",
                    "the new name, then press Enter",
                    PromptAction::RenameBot { bot },
                );
            }
        }
        BotClick::Tag => {
            if let Some(bot) = selected {
                // Opened with the tags the bot already wears, so an edit is an edit and not a
                // retype. `selected` is the id, so the current list comes from the row itself.
                let current = app
                    .bots
                    .iter()
                    .find(|agent| agent.profile.id == bot)
                    .map(|agent| agent.profile.role.clone())
                    .unwrap_or_default();
                app.open_prompt_with(
                    "Bot tags",
                    "comma separated. Empty takes them all away",
                    &current,
                    PromptAction::SetBotTag { bot },
                );
            }
        }
        BotClick::Soul => {
            if let Some(bot) = selected {
                // Opened with what the bot already carries, so an edit is an edit. This text is the
                // bot's own brief: it rides in the system preamble of every turn in its session.
                let current = app
                    .bots
                    .iter()
                    .find(|agent| agent.profile.id == bot)
                    .map(|agent| agent.profile.soul.clone())
                    .unwrap_or_default();
                app.open_prompt_with(
                    "Bot soul",
                    "what this bot is for — its standing instructions. Empty clears them",
                    &current,
                    PromptAction::SetBotSoul { bot },
                );
            }
        }
        BotClick::NewChat => {
            if let Some(bot) = selected {
                // A clean conversation with this bot. The one it already had is left where it is:
                // history is not deleted to make room for a fresh page.
                app.commands.push(UiCommand::NewBotChat { bot });
            }
        }
        BotClick::Pause => {
            if let Some(bot) = selected {
                app.commands.push(UiCommand::BotControl {
                    bot,
                    action: BotAction::Pause,
                });
            }
        }
        BotClick::Resume => {
            if let Some(bot) = selected {
                app.commands.push(UiCommand::BotControl {
                    bot,
                    action: BotAction::Resume,
                });
            }
        }
        BotClick::Stop => {
            if let Some(bot) = selected {
                app.commands.push(UiCommand::BotControl {
                    bot,
                    action: BotAction::Stop,
                });
            }
        }
        BotClick::Remove => {
            if let Some(bot) = selected {
                // A profile cannot be brought back, so the chip asks first — the same confirmation
                // the picker's delete verb shows, instead of one door being guarded and this one not.
                let name = app
                    .bots
                    .iter()
                    .find(|agent| agent.profile.id == bot)
                    .map(|agent| agent.profile.name.clone())
                    .unwrap_or_else(|| bot.to_string());
                app.open_confirm(
                    "Delete a bot",
                    vec![
                        name,
                        "! the profile is removed from the store and cannot be undone".to_owned(),
                    ],
                    UiCommand::DeleteBot { bot },
                );
            }
        }
        BotClick::Mode => app.commands.push(UiCommand::OpenPicker {
            kind: PickerKind::Mode,
        }),
    }
}

/// The chips that cannot do anything without a selected bot.
///
/// `Row` names its own bot, `Spawn` and `NewBot` create one, and `Mode` is a setting, so none of
/// those belongs here — a press on them is already meaningful with an empty pane.
fn chip_needs_bot(click: &BotClick) -> Option<&'static str> {
    match click {
        BotClick::Rename => Some("rename"),
        BotClick::Tag => Some("tag"),
        BotClick::Soul => Some("soul"),
        BotClick::NewChat => Some("new chat"),
        BotClick::Pause => Some("pause"),
        BotClick::Resume => Some("resume"),
        BotClick::Stop => Some("stop"),
        BotClick::Remove => Some("remove"),
        BotClick::Row(_) | BotClick::Spawn | BotClick::NewBot | BotClick::Mode => None,
    }
}

fn spawn_agent(app: &mut App, selected: usize) {
    let Some(agent) = app.bots.get(selected) else {
        app.overlay = None;
        return;
    };
    // `Spawn a bot` used to hand the bot a task nobody wrote — "Awaiting assignment" — in a fresh
    // delegated session, which also seeded the tab with a delegation brief and a "Live objective"
    // block the operator never asked for. Pressing a bot means "talk to it", so the chooser opens
    // the chat the bot owns and nothing is invented on the way.
    let bot: BotId = agent.profile.id.clone();
    app.bot_selection = selected;
    app.commands.push(UiCommand::OpenBotChat { bot });
    app.overlay = None;
}

fn handle_autocomplete_overlay(
    app: &mut App,
    candidates: Vec<String>,
    selected: usize,
    key: KeyEvent,
) -> bool {
    let last = candidates.len().saturating_sub(1);
    match key.code {
        KeyCode::Esc => {
            app.overlay = None;
            true
        }
        KeyCode::Up => {
            app.overlay = Some(Overlay::Autocomplete {
                candidates: candidates.clone(),
                selected: selected.saturating_sub(1),
            });
            true
        }
        KeyCode::Down => {
            app.overlay = Some(Overlay::Autocomplete {
                candidates: candidates.clone(),
                selected: (selected + 1).min(last),
            });
            true
        }
        KeyCode::Enter | KeyCode::Tab => {
            if let Some(chosen) = candidates.get(selected).cloned()
                && let Some(session) = app.display_session_mut()
            {
                session.editor.clear();
                session.editor.insert_str(&chosen);
            }
            app.overlay = None;
            true
        }
        _ => true,
    }
}

pub fn handle_paste(app: &mut App, text: &str) -> bool {
    if let Some(pending) = app.pending_question.as_mut() {
        pending.input.push_str(text);
        return true;
    }
    if let Some(Overlay::RenameSession { editor, .. }) = &mut app.overlay {
        editor.insert_str(text);
        return true;
    }
    if let Some(Overlay::HistorySearch { query, .. }) = &mut app.overlay {
        query.push_str(text);
        return true;
    }
    // A prompt is a text field like any other: without this arm a paste landed in the composer
    // draft hidden behind the dialog.
    if let Some(Overlay::Prompt { editor, .. }) = &mut app.overlay {
        editor.insert_str(text);
        return true;
    }
    if let Some(Overlay::Picker(picker)) = &mut app.overlay {
        picker.type_str(text);
        return true;
    }
    // Any other open panel has no text field: swallowing the paste is the honest answer, since
    // inserting it into the composer draft behind the dialog writes where nobody can see it.
    if app.overlay.is_some() {
        return true;
    }
    if let Some(session) = app.display_session_mut() {
        session.editor.insert_str(text);
        // A paste is manual editing like a keystroke: a live voice partial must not
        // overwrite or follow text that landed from the clipboard mid-utterance.
        app.mark_voice_partial_blocked();
        return true;
    }
    false
}

/// Open the inspectors that the status bar advertises.
pub fn open_inspector(app: &mut App, kind: InspectorKind) {
    app.overlay = Some(Overlay::Inspector { kind, scroll: 0 });
}

/// Filter a session's submitted input history by `query` (case-insensitive substring), newest first.
pub(crate) fn history_matches(app: &App, query: &str) -> Vec<String> {
    let Some(session) = app.display_session() else {
        return Vec::new();
    };
    let needle = query.to_lowercase();
    let mut matches: Vec<String> = session
        .editor
        .history()
        .iter()
        .rev()
        .filter(|line| needle.is_empty() || line.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    matches.dedup();
    matches
}
#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn app_with_session() -> App {
        use crate::app::SessionView;
        use vikram_runtime::types::SessionSnapshot;
        let mut app = App::new(false);
        app.sessions
            .push(SessionView::from_snapshot(SessionSnapshot {
                id: vikram_contracts::SessionId::generate(),
                title: "Session 1".into(),
                cwd: "/work".into(),
                model: None,
                messages: Vec::new(),
                turn: vikram_runtime::types::TurnState::Idle,
                outcome: None,
                tokens: Default::default(),
                created_ms: 0,
                updated_ms: 0,
                bot: None,
                queued: 0,
                queue: Vec::new(),
                steer_text: None,
                queue_text: None,
                project_id: None,
                status: "active".to_owned(),
                title_source: "generic".to_owned(),
                title_status: "pending".to_owned(),
                turn_times: Vec::new(),
            }));
        app
    }

    #[test]
    fn the_permission_chip_asks_for_the_permission_method_picker() {
        let mut app = App::new(false);
        run_bot_click(&mut app, BotClick::Mode);
        assert!(
            app.commands.iter().any(|command| matches!(
                command,
                UiCommand::OpenPicker {
                    kind: PickerKind::Mode
                }
            )),
            "the permission chip must open the permission method list"
        );
    }

    #[test]
    fn the_soul_chip_opens_the_instructions_prompt_with_what_the_bot_already_carries() {
        let mut app = App::new(false);
        let id = BotId::generate();
        app.bots.push(vikram_runtime::types::BotSnapshot {
            profile: vikram_runtime::types::BotProfile {
                id: id.clone(),
                name: "bot-one".into(),
                role: "tag-one".into(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: "the standing line this bot carries".into(),
            },
            state: vikram_runtime::types::BotState::Idle,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        });
        app.bot_selection = 0;
        run_bot_click(&mut app, BotClick::Soul);
        match &app.overlay {
            Some(Overlay::Prompt {
                title,
                editor,
                action,
                ..
            }) => {
                assert_eq!(title, "Bot soul");
                assert_eq!(
                    editor.text(),
                    "the standing line this bot carries",
                    "the prompt must open with the instructions the bot already carries"
                );
                assert_eq!(*action, PromptAction::SetBotSoul { bot: id });
            }
            other => panic!("the soul chip must open a prompt, got {other:?}"),
        }
    }

    #[test]
    fn the_new_chat_chip_asks_for_a_fresh_conversation_and_opens_no_prompt() {
        let mut app = App::new(false);
        let id = BotId::generate();
        app.bots.push(vikram_runtime::types::BotSnapshot {
            profile: vikram_runtime::types::BotProfile {
                id: id.clone(),
                name: "bot-one".into(),
                role: String::new(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state: vikram_runtime::types::BotState::Idle,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        });
        app.bot_selection = 0;
        run_bot_click(&mut app, BotClick::NewChat);
        assert!(
            app.commands
                .iter()
                .any(|command| matches!(command, UiCommand::NewBotChat { bot } if *bot == id)),
            "the new chat chip must start a fresh conversation with the selected bot"
        );
        assert!(
            app.overlay.is_none(),
            "starting a chat is not a question — no prompt may open"
        );
    }

    #[test]
    fn clicking_a_bot_row_opens_the_chat_that_bot_owns() {
        let mut app = app_with_session();
        let session = app.sessions[0].id.clone();
        let id = BotId::generate();
        app.bots.push(vikram_runtime::types::BotSnapshot {
            profile: vikram_runtime::types::BotProfile {
                id: id.clone(),
                name: "helper".into(),
                role: String::new(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state: vikram_runtime::types::BotState::Idle,
            current_task: None,
            progress: None,
            session: Some(session.clone()),
            unread: 0,
        });

        run_bot_click(&mut app, BotClick::Row(0));

        assert!(
            app.commands.iter().any(|command| matches!(
                command,
                UiCommand::OpenBotChat { bot } if *bot == id
            )),
            "a press on a bot must open that bot's conversation, not just mark the row: {:?}",
            app.commands
        );
        assert_eq!(app.bot_selection, 0);
    }

    #[test]
    fn clicking_a_bot_row_with_no_chat_yet_offers_to_spawn_it() {
        let mut app = App::new(false);
        let id = BotId::generate();
        app.bots.push(vikram_runtime::types::BotSnapshot {
            profile: vikram_runtime::types::BotProfile {
                id: id.clone(),
                name: "helper".into(),
                role: String::new(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state: vikram_runtime::types::BotState::Idle,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        });

        run_bot_click(&mut app, BotClick::Row(0));

        assert!(
            app.commands.iter().any(|command| matches!(
                command,
                UiCommand::OpenBotChat { bot } if *bot == id
            )),
            "a bot with no conversation yet must still open one, not ask a question: {:?}",
            app.commands
        );
        assert!(
            app.overlay.is_none(),
            "a press on a bot must never stop at a prompt, got {:?}",
            app.overlay
        );
    }

    #[test]
    fn a_click_on_a_chooser_button_sends_the_verb_the_chord_would() {
        let mut app = app_with_session();
        app.overlay = Some(Overlay::Picker(crate::widgets::Picker::new(
            crate::widgets::PickerKind::Bot,
            "Bots",
            Vec::new(),
        )));
        run_picker_verb(&mut app, crate::widgets::Verb::New);
        assert!(
            app.commands.iter().any(|command| matches!(
                command,
                UiCommand::Act {
                    verb: crate::widgets::Verb::New,
                    ..
                }
            )),
            "the spawn button must reach the runtime without a keypress"
        );
        assert!(
            app.overlay.is_none(),
            "answering a button closes the chooser"
        );
    }

    #[test]
    fn typing_edits_the_draft_and_enter_emits_one_submit_command() {
        let mut app = app_with_session();
        for ch in "hello".chars() {
            assert!(handle_key(&mut app, key(KeyCode::Char(ch))));
        }
        assert_eq!(app.display_session().unwrap().editor.text(), "hello");
        handle_key(&mut app, key(KeyCode::Enter));
        let commands = app.take_commands();
        assert_eq!(commands.len(), 1);
        assert!(
            matches!(commands[0], UiCommand::Submit { .. }),
            "an idle session submits: the turn clock starts with the keystroke"
        );
        assert!(app.display_session().unwrap().editor.is_empty());
    }

    #[test]
    fn enter_while_a_turn_runs_emits_queue_instead_of_submit() {
        let mut app = app_with_session();
        app.sessions[0].send_mode = crate::app::SendMode::Queue;
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        for ch in "later".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        let commands = app.take_commands();
        assert_eq!(commands.len(), 1);
        assert!(matches!(commands[0], UiCommand::Queue { .. }));
    }

    #[test]
    fn ctrl_x_then_enter_queues_even_in_steer_mode() {
        let mut app = app_with_session();
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        assert_eq!(app.sessions[0].send_mode, crate::app::SendMode::Steer);
        for ch in "later".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, ctrl(KeyCode::Char('x')));
        handle_key(&mut app, key(KeyCode::Enter));
        let commands = app.take_commands();
        assert_eq!(commands.len(), 1);
        assert!(
            matches!(commands[0], UiCommand::Queue { .. }),
            "Ctrl+X then Enter queues behind the running turn, like OpenCode's <leader>Enter"
        );
        assert!(!app.queue_leader, "the leader is spent by the Enter");
    }

    #[test]
    fn enter_in_steer_mode_submits_when_the_session_is_idle() {
        let mut app = app_with_session();
        app.sessions[0].send_mode = crate::app::SendMode::Steer;
        for ch in "hello".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(app.take_commands().as_slice(), [UiCommand::Submit { .. }]),
            "an idle session has nothing to steer; Enter must submit"
        );
    }

    #[test]
    fn enter_in_steer_mode_steers_while_a_turn_runs() {
        let mut app = app_with_session();
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        app.sessions[0].send_mode = crate::app::SendMode::Steer;
        for ch in "focus".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(app.take_commands().as_slice(), [UiCommand::Steer { .. }]),
            "a running turn is where steer belongs"
        );
    }

    #[test]
    fn ctrl_enter_submits_when_nothing_is_running() {
        let mut app = app_with_session();
        for ch in "hello".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, ctrl(KeyCode::Enter));
        assert!(
            matches!(app.take_commands().as_slice(), [UiCommand::Submit { .. }]),
            "Ctrl+Enter cannot steer an idle session"
        );
    }

    #[test]
    fn tab_flips_the_send_mode_and_typing_still_reaches_the_input() {
        let mut app = app_with_session();
        assert_eq!(app.sessions[0].send_mode, crate::app::SendMode::Steer);
        handle_key(&mut app, key(KeyCode::Tab));
        assert_eq!(app.sessions[0].send_mode, crate::app::SendMode::Queue);
        handle_key(&mut app, key(KeyCode::Tab));
        assert_eq!(app.sessions[0].send_mode, crate::app::SendMode::Steer);

        for ch in "hi".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(app.display_session().unwrap().editor.text(), "hi");
    }

    #[test]
    fn enter_sends_steer_when_the_mode_is_armed() {
        let mut app = app_with_session();
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        app.sessions[0].send_mode = crate::app::SendMode::Steer;
        handle_key(&mut app, key(KeyCode::Char('x')));
        handle_key(&mut app, key(KeyCode::Enter));
        let commands = app.take_commands();
        assert!(matches!(commands[0], UiCommand::Steer { .. }));
    }

    #[test]
    fn shift_enter_inserts_a_newline_instead_of_submitting() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('a')));
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        handle_key(&mut app, shift_enter);
        assert_eq!(app.display_session().unwrap().editor.text(), "a\n");
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn ctrl_delete_removes_the_word_after_the_caret() {
        let mut app = app_with_session();
        for ch in "one two".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        for _ in 0..4 {
            handle_key(&mut app, key(KeyCode::Left));
        }
        handle_key(&mut app, ctrl(KeyCode::Delete));
        assert_eq!(app.display_session().unwrap().editor.text(), "one");
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn ctrl_k_kills_to_the_end_then_joins_the_next_line() {
        let mut app = app_with_session();
        {
            let view = app.display_session_mut().unwrap();
            view.editor.set_text("keep\ndrop");
            view.editor.doc_home();
        }
        handle_key(&mut app, ctrl(KeyCode::Char('k')));
        assert_eq!(app.display_session().unwrap().editor.text(), "\ndrop");
        handle_key(&mut app, ctrl(KeyCode::Char('k')));
        assert_eq!(app.display_session().unwrap().editor.text(), "drop");
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn home_in_the_focused_transcript_jumps_to_the_oldest_row() {
        let mut app = app_with_session();
        app.focus = Focus::Conversation;
        {
            let view = app.display_session_mut().unwrap();
            view.scroll = 4;
            view.follow = true;
        }
        assert!(handle_key(&mut app, key(KeyCode::Home)));
        let view = app.display_session().unwrap();
        assert_eq!(
            view.scroll,
            usize::MAX,
            "the render clamps this overshoot to the oldest row"
        );
        assert!(!view.follow);
    }

    #[test]
    fn home_in_the_draft_moves_the_caret_and_leaves_the_transcript_alone() {
        let mut app = app_with_session();
        for ch in "ab".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        {
            let view = app.display_session_mut().unwrap();
            view.scroll = 3;
            view.follow = false;
        }
        handle_key(&mut app, key(KeyCode::Home));
        let view = app.display_session().unwrap();
        assert_eq!(view.editor.cursor(), (0, 0));
        assert_eq!(view.scroll, 3);
    }

    #[test]
    fn tab_toggles_send_mode_without_sending_the_draft() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('x')));
        handle_key(&mut app, key(KeyCode::Tab));
        assert_eq!(app.sessions[0].send_mode, crate::app::SendMode::Queue);
        assert!(
            app.take_commands().is_empty(),
            "Tab flips queue/steer; it must not send the draft"
        );
        assert_eq!(app.display_session().unwrap().editor.text(), "x");
    }

    #[test]
    fn typing_with_no_session_starts_one_and_keeps_the_text() {
        let mut app = crate::app::App::new(false);
        handle_key(&mut app, key(KeyCode::Char('h')));
        handle_key(&mut app, key(KeyCode::Char('i')));
        assert_eq!(app.pending_input, "hi");
        assert!(matches!(
            app.take_commands().as_slice(),
            [UiCommand::NewSession]
        ));
    }

    #[test]
    fn ctrl_c_quits_when_idle_and_interrupts_when_busy() {
        let mut app = app_with_session();
        handle_key(&mut app, ctrl(KeyCode::Char('c')));
        assert!(app.should_quit);

        let mut app = app_with_session();
        app.sessions[0].turn = vikram_runtime::types::TurnState::Streaming;
        handle_key(&mut app, ctrl(KeyCode::Char('c')));
        assert!(!app.should_quit);
        assert!(matches!(app.take_commands()[0], UiCommand::Cancel { .. }));
    }

    #[test]
    fn ctrl_c_stops_even_when_a_selection_exists() {
        let mut app = app_with_session();
        app.screen = vec!["hello world".to_owned()];
        app.selection = Some(crate::app::Selection {
            anchor: (6, 0),
            cursor: (10, 0),
        });
        handle_key(&mut app, ctrl(KeyCode::Char('c')));
        assert!(
            app.should_quit,
            "Ctrl+C is the advertised stop, selection or not"
        );
        assert_eq!(app.take_clipboard(), None);
    }

    #[test]
    fn escape_out_of_a_bot_chat_drops_the_selection_built_from_its_rows() {
        let mut app = app_with_session();
        app.selected_bot = Some(BotId::generate());
        app.selection = Some(crate::app::Selection::new((1, 1)));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.selected_bot.is_none());
        assert!(
            app.selection.is_none(),
            "the transcript that replaces the bot's chat does not own those cells"
        );
    }

    #[test]
    fn ctrl_shift_c_copies_a_selection_without_stopping() {
        let mut app = app_with_session();
        app.screen = vec!["hello world".to_owned()];
        app.selection = Some(crate::app::Selection {
            anchor: (6, 0),
            cursor: (10, 0),
        });
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        );
        assert!(!app.should_quit);
        assert_eq!(app.take_clipboard().as_deref(), Some("world"));
    }

    #[test]
    fn question_mark_opens_help_only_from_an_empty_draft() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('?')));
        assert!(matches!(app.overlay, Some(Overlay::Help { .. })));
    }

    #[test]
    fn ctrl_b_toggles_the_bots_panel() {
        let mut app = app_with_session();
        assert!(app.show_bots);
        handle_key(&mut app, ctrl(KeyCode::Char('b')));
        assert!(!app.show_bots);
    }

    #[test]
    fn ctrl_b_with_no_bots_says_why_instead_of_toggling_a_pane_that_cannot_draw() {
        let mut app = app_with_session();
        app.show_bots = false;
        handle_key(&mut app, ctrl(KeyCode::Char('b')));
        assert!(
            !app.show_bots,
            "turning the pane on with nothing to list draws nothing"
        );
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.text.contains("no bots")),
            "the chord has to name the reason, like Alt+B does"
        );
    }

    #[test]
    fn ctrl_b_on_a_narrow_window_explains_the_width_it_needs() {
        let mut app = app_with_session();
        app.show_bots = false;
        app.bots.push(bot_snapshot());
        app.conversation_rect = Some((0, 1, 80, 20));
        handle_key(&mut app, ctrl(KeyCode::Char('b')));
        assert!(!app.show_bots);
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.text.contains("too narrow") && notice.text.contains("88")),
            "a hidden pane owes the operator the number it cannot fit: {:?}",
            app.notices
        );
    }

    #[test]
    fn ctrl_b_still_opens_the_pane_when_it_can_be_drawn() {
        let mut app = app_with_session();
        app.show_bots = false;
        app.bots.push(bot_snapshot());
        app.conversation_rect = Some((0, 1, 120, 30));
        handle_key(&mut app, ctrl(KeyCode::Char('b')));
        assert!(app.show_bots, "a window wide enough gets its pane");
    }

    #[test]
    fn alt_b_on_a_narrow_window_explains_instead_of_focusing_a_hidden_pane() {
        let mut app = app_with_session();
        app.bots.push(bot_snapshot());
        app.conversation_rect = Some((0, 1, 80, 20));
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert_eq!(
            app.focus,
            Focus::Input,
            "focusing a pane that is not on screen points at nothing"
        );
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.text.contains("too narrow")),
            "Alt+B answers with the same reason as Ctrl+B"
        );
    }

    #[test]
    fn ctrl_r_reverse_searches_history_and_enter_accepts_a_match() {
        let mut app = app_with_session();
        {
            let session = app.display_session_mut().unwrap();
            session.editor.remember("first command");
            session.editor.remember("second command");
        }
        handle_key(&mut app, ctrl(KeyCode::Char('r')));
        assert!(app.overlay.is_some());

        for ch in "second".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.overlay.is_none());
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "second command"
        );
    }

    #[test]
    fn ctrl_r_escape_cancels_without_changing_the_draft() {
        let mut app = app_with_session();
        {
            let session = app.display_session_mut().unwrap();
            session.editor.remember("remembered");
            session.editor.insert_str("draft");
        }
        handle_key(&mut app, ctrl(KeyCode::Char('r')));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.overlay.is_none());
        assert_eq!(app.display_session().unwrap().editor.text(), "draft");
    }
    #[test]
    fn paste_into_a_draft_preserves_newlines() {
        let mut app = app_with_session();
        handle_paste(&mut app, "a\nb");
        assert_eq!(app.display_session().unwrap().editor.text(), "a\nb");
    }

    fn app_with_question() -> App {
        let mut app = app_with_session();
        app.pending_question = Some(crate::app::PendingQuestion {
            request_id: "ask-1-0".into(),
            question: "Which file?".into(),
            choices: vec!["a".into(), "b".into()],
            input: String::new(),
        });
        app
    }

    #[test]
    fn a_pending_question_owns_the_keyboard_until_it_is_answered() {
        let mut app = app_with_question();
        handle_key(&mut app, key(KeyCode::Char('a')));
        handle_key(&mut app, key(KeyCode::Char('b')));
        handle_key(&mut app, key(KeyCode::Backspace));
        // Nothing leaks into the draft and no submit command is emitted while answering.
        assert_eq!(app.display_session().unwrap().editor.text(), "");
        assert!(app.take_commands().is_empty());

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.pending_question.is_none());
        assert_eq!(
            app.take_answers(),
            vec![("ask-1-0".to_owned(), "a".to_owned())]
        );
    }

    #[test]
    fn escape_drops_a_pending_question_without_answering_it() {
        let mut app = app_with_question();
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.pending_question.is_none());
        assert!(app.take_answers().is_empty());
        assert!(!app.should_quit);
    }

    #[test]
    fn an_empty_answer_keeps_the_prompt_up() {
        let mut app = app_with_question();
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.pending_question.is_some());
        assert!(app.take_answers().is_empty());
    }

    #[test]
    fn a_key_prompt_commits_the_key_to_the_variable_it_names() {
        let mut app = app_with_session();
        app.open_prompt(
            "API key",
            "saved to $VIKRAM_HOME/.env",
            PromptAction::SetApiKey {
                env: "NVIDIA_API_KEY".into(),
            },
        );
        handle_paste(&mut app, "nvapi-test");
        handle_key(&mut app, key(KeyCode::Enter));

        assert_eq!(
            app.take_commands(),
            vec![UiCommand::SetApiKey {
                env: "NVIDIA_API_KEY".into(),
                key: "nvapi-test".into(),
            }]
        );
    }

    #[test]
    fn paste_goes_to_the_question_prompt_when_one_is_pending() {
        let mut app = app_with_question();
        handle_paste(&mut app, "src/main.rs");
        assert_eq!(
            app.pending_question.as_ref().map(|q| q.input.as_str()),
            Some("src/main.rs")
        );
        assert!(app.display_session().unwrap().editor.is_empty());
    }

    fn overlay_text(app: &App) -> String {
        match app.overlay.as_ref() {
            Some(Overlay::Prompt { editor, .. }) | Some(Overlay::RenameSession { editor, .. }) => {
                editor.text()
            }
            Some(Overlay::HistorySearch { query, .. }) => query.clone(),
            other => panic!("expected a text field, got {other:?}"),
        }
    }

    #[test]
    fn ctrl_v_pastes_into_the_prompt_overlay_and_a_bare_v_still_types() {
        let mut app = app_with_session();
        app.overlay = Some(Overlay::Prompt {
            title: "Name".into(),
            hint: String::new(),
            editor: crate::editor::Editor::from_text(""),
            action: PromptAction::CreateHiveRoster,
        });
        assert!(
            handle_key(&mut app, ctrl(KeyCode::Char('v'))),
            "the chord must be consumed by the field, not fall through the dialog"
        );
        assert!(
            matches!(app.overlay, Some(Overlay::Prompt { .. })),
            "a paste never closes the dialog it was typed into"
        );
        assert!(
            app.display_session().unwrap().editor.is_empty(),
            "the composer behind the dialog is not the field on screen"
        );

        handle_paste(&mut app, "pasted");
        assert!(overlay_text(&app).contains("pasted"));
        assert!(app.display_session().unwrap().editor.is_empty());

        handle_key(&mut app, key(KeyCode::Char('v')));
        assert!(
            overlay_text(&app).contains('v'),
            "typing `v` without Ctrl is still the letter"
        );
    }

    #[test]
    fn ctrl_v_pastes_into_the_rename_session_overlay_and_a_bare_v_still_types() {
        let mut app = app_with_session();
        let id = app.sessions[0].id.clone();
        app.overlay = Some(Overlay::RenameSession {
            session: id,
            editor: crate::editor::Editor::from_text(""),
        });
        assert!(handle_key(&mut app, ctrl(KeyCode::Char('v'))));
        assert!(matches!(app.overlay, Some(Overlay::RenameSession { .. })));
        assert!(app.display_session().unwrap().editor.is_empty());

        handle_paste(&mut app, "renamed");
        assert!(overlay_text(&app).contains("renamed"));
        assert!(app.display_session().unwrap().editor.is_empty());

        handle_key(&mut app, key(KeyCode::Char('v')));
        assert!(overlay_text(&app).contains('v'));
    }

    #[test]
    fn ctrl_v_pastes_into_the_history_search_overlay_and_a_bare_v_still_types() {
        let mut app = app_with_session();
        app.overlay = Some(Overlay::HistorySearch {
            query: String::new(),
            selected: 0,
            scroll: 0,
        });
        assert!(handle_key(&mut app, ctrl(KeyCode::Char('v'))));
        assert!(matches!(app.overlay, Some(Overlay::HistorySearch { .. })));
        assert!(app.display_session().unwrap().editor.is_empty());

        handle_paste(&mut app, "filter");
        assert!(overlay_text(&app).contains("filter"));
        assert!(app.display_session().unwrap().editor.is_empty());

        handle_key(&mut app, key(KeyCode::Char('v')));
        assert!(overlay_text(&app).contains('v'));
    }

    #[test]
    fn current_token_recognises_slash_shell_and_at() {
        let t = current_token("/bo", 3).expect("slash token");
        assert_eq!(t.kind, PrefixKind::Slash);
        assert_eq!(t.query, "bo");
        let t = current_token("!git", 4).expect("shell token");
        assert_eq!(t.kind, PrefixKind::Shell);
        assert_eq!(t.query, "git");
        let t = current_token("Review @src/ma", 14).expect("at token");
        assert_eq!(t.kind, PrefixKind::At);
        assert_eq!(t.query, "src/ma");
        assert!(current_token("plain text", 10).is_none());
    }

    #[test]
    fn typing_slash_opens_the_picker_and_tab_fills_the_highlighted_name() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        assert!(
            matches!(app.overlay, Some(Overlay::Picker(_))),
            "`/` opens the palette itself, not a thinner list"
        );
        assert!(app.suggestions.is_none(), "no second list under the input");
        handle_key(&mut app, key(KeyCode::Char('h')));
        handle_key(&mut app, key(KeyCode::Char('e')));
        assert_eq!(picker_of(&app).selected_item().unwrap().value, "help");
        handle_key(&mut app, key(KeyCode::Tab));
        assert!(app.overlay.is_none());
        assert_eq!(app.display_session().unwrap().editor.text(), "/help ");
    }

    #[test]
    fn enter_runs_the_highlighted_command_instead_of_making_you_type_it() {
        let mut app = app_with_session();
        for ch in "/cl".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).selected_item().unwrap().value, "close");
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.overlay.is_none());
        assert_eq!(app.display_session().unwrap().editor.text(), "");
        assert!(
            matches!(
                app.take_commands().as_slice(),
                [UiCommand::SlashCommand { command, .. }] if command == "close"
            ),
            "a half-typed command has to run the completion, not fail as unknown"
        );
    }

    #[test]
    fn an_alias_narrows_the_palette_to_the_command_it_names() {
        let mut app = app_with_session();
        for ch in "/resume".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker_of(&app).selected_item().unwrap().value,
            "sessions",
            "`resume` is an alias of `/sessions`, not a command of its own"
        );
    }

    #[test]
    fn a_word_from_the_description_narrows_the_palette_too() {
        let mut app = app_with_session();
        for ch in "/conversation".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).selected_item().unwrap().value, "sessions");
    }

    #[test]
    fn arrows_never_leave_the_filtered_list() {
        let mut app = app_with_session();
        for ch in "/model".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).selected, 0);
        handle_key(&mut app, key(KeyCode::Up));
        let len = picker_of(&app).visible().len();
        assert_eq!(
            picker_of(&app).selected,
            len - 1,
            "up from the first row lands on the last visible one"
        );
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(picker_of(&app).selected, 0);
    }

    #[test]
    fn an_argument_typed_after_the_command_name_rides_along() {
        let mut app = app_with_session();
        for ch in "/model gpt-5.2".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker_of(&app).selected_item().unwrap().value,
            "model",
            "the argument must not filter the command out"
        );
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(
                app.take_commands().as_slice(),
                [UiCommand::SlashCommand { command, args, .. }]
                    if command == "model" && args == "gpt-5.2"
            ),
            "the palette sends what typing `/model gpt-5.2` would have sent"
        );
    }

    #[test]
    fn typing_a_whole_command_and_pressing_enter_runs_it_once() {
        let mut app = app_with_session();
        for ch in "/model".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(
                app.take_commands().as_slice(),
                [UiCommand::SlashCommand { command, .. }] if command == "model"
            ),
            "a spelled-out command runs on one Enter, and only once"
        );
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "",
            "the line is spent once it has been run"
        );
    }

    #[test]
    fn enter_on_a_reference_fills_the_mention_and_keeps_the_draft() {
        let mut app = app_with_session();
        for ch in "tell me about @mai".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.suggestions.is_none());
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "tell me about @main"
        );
        assert!(
            app.take_commands().is_empty(),
            "@ fills the path, it does not send"
        );
    }

    #[test]
    fn a_command_that_matches_nothing_leaves_the_palette_open_and_empty() {
        let mut app = app_with_session();
        for ch in ['/', 'z', 'z', 'z'] {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert!(app.suggestions.is_none(), "the old popup never comes back");
        let picker = picker_of(&app);
        assert!(picker.visible().is_empty());
        assert!(picker.selected_item().is_none());
    }

    #[test]
    fn typing_bang_opens_shell_suggestions() {
        let mut app = app_with_session();
        for ch in ['!', 'g', 'i', 't'] {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        let popup = app.suggestions.as_ref().expect("shell popup");
        assert!(popup.items.iter().any(|i| i.text.starts_with("git")));
    }

    #[test]
    fn escape_clears_the_palette_filter_before_it_closes_without_running_anything() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        handle_key(&mut app, key(KeyCode::Char('m')));
        assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(
            matches!(app.overlay, Some(Overlay::Picker(_))),
            "the first Esc clears the filter rather than closing"
        );
        assert_eq!(picker_of(&app).query, "");
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.overlay.is_none());
        assert!(app.take_commands().is_empty());
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "",
            "the filter never becomes a draft"
        );
    }

    fn picker_of(app: &App) -> &Picker {
        match app.overlay.as_ref() {
            Some(Overlay::Picker(picker)) => picker,
            other => panic!("expected a picker, got {other:?}"),
        }
    }

    #[test]
    fn a_lone_slash_opens_the_palette_naming_every_command_in_the_table() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        let picker = picker_of(&app);
        assert_eq!(picker.kind, PickerKind::Command);
        assert_eq!(picker.items.len(), commands::COMMANDS.len());
        assert!(
            picker.items.iter().any(|item| item.value == "model"),
            "the palette has to reach /model"
        );
        assert!(app.take_commands().is_empty(), "/ alone is not a message");
    }

    #[test]
    fn the_palette_lists_custom_commands_after_the_builtins_and_labels_them() {
        let mut app = app_with_session();
        app.set_custom_commands(vec![
            ("model".to_owned(), "must lose to the built-in".to_owned()),
            ("deploy".to_owned(), "Ship the build".to_owned()),
        ]);
        handle_key(&mut app, key(KeyCode::Char('/')));
        let picker = picker_of(&app);
        assert_eq!(picker.items.len(), commands::COMMANDS.len() + 1);
        assert!(
            picker.items[..commands::COMMANDS.len()]
                .iter()
                .all(|item| item.value != "deploy"),
            "custom rows follow every built-in"
        );
        let custom = picker.items.last().expect("the custom row");
        assert_eq!(custom.value, "deploy");
        assert_eq!(custom.label, "/deploy");
        assert!(custom.detail.contains("Ship the build"));
        assert!(custom.detail.contains("(custom)"));
    }

    #[test]
    fn the_command_popup_filters_custom_names_and_choosing_one_fills_the_editor() {
        let mut app = app_with_session();
        app.set_custom_commands(vec![("deploy".to_owned(), "Ship the build".to_owned())]);
        app.display_session_mut().unwrap().editor.set_text("/dep");
        refresh_suggestions(&mut app);

        let popup = app.suggestions.as_ref().expect("a command popup");
        assert_eq!(popup.items.len(), 1, "the custom name is the only match");
        assert_eq!(popup.items[0].text, "/deploy");
        assert!(popup.items[0].description.contains("(custom)"));

        accept_suggestion_at(&mut app, 0);
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "/deploy ",
            "choosing a command file leaves room for its arguments"
        );
        assert!(
            app.take_commands().is_empty(),
            "choosing a command file must not run it with no arguments"
        );
    }

    #[test]
    fn choosing_a_custom_command_in_the_palette_fills_the_line_instead_of_running_it() {
        let mut app = app_with_session();
        app.set_custom_commands(vec![("deploy".to_owned(), "Ship the build".to_owned())]);
        handle_key(&mut app, key(KeyCode::Char('/')));
        for ch in "deploy".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).selected_item().unwrap().value, "deploy");

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.overlay.is_none());
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "/deploy ",
            "a command file is chosen with room for its arguments"
        );
        assert!(
            app.take_commands().is_empty(),
            "the built-in rows still run on Enter; the custom row does not"
        );
    }

    #[test]
    fn ctrl_p_opens_the_command_palette_with_the_custom_rows_too() {
        let mut app = app_with_session();
        app.set_custom_commands(vec![("deploy".to_owned(), "Ship the build".to_owned())]);
        handle_key(&mut app, ctrl(KeyCode::Char('p')));
        let picker = picker_of(&app);
        assert_eq!(picker.kind, PickerKind::Command);
        assert_eq!(picker.items.last().unwrap().value, "deploy");
    }

    #[test]
    fn a_palette_without_custom_commands_is_still_exactly_the_builtin_table() {
        let mut app = app_with_session();
        app.set_custom_commands(Vec::new());
        handle_key(&mut app, key(KeyCode::Char('/')));
        assert_eq!(picker_of(&app).items.len(), commands::COMMANDS.len());
    }

    #[test]
    fn typing_in_the_palette_filters_and_enter_emits_the_choice_not_the_text() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        for ch in "mdl".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).selected_item().unwrap().value, "model");
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.overlay.is_none());
        let commands = app.take_commands();
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            UiCommand::SlashCommand { command, .. } if command == "model"
        ));
    }

    #[test]
    fn escape_leaves_the_chooser_without_choosing_anything() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.overlay.is_none());
        assert!(app.take_commands().is_empty());
    }

    #[test]
    fn escape_clears_a_picker_filter_before_it_closes_the_panel() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        for ch in "mdl".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(picker_of(&app).query, "mdl");

        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
        assert_eq!(picker_of(&app).query, "");
        assert_eq!(picker_of(&app).selected, 0);
        assert!(app.take_commands().is_empty());

        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.overlay.is_none(), "the second Esc closes it");
    }

    #[test]
    fn a_filter_that_matches_nothing_cannot_be_chosen() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        for ch in "zzz".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.take_commands().is_empty(), "no row, no instruction");
        assert!(
            matches!(app.overlay, Some(Overlay::Picker(_))),
            "the panel stays up"
        );
    }

    #[test]
    fn a_lone_at_opens_the_file_chooser_and_choosing_inserts_a_reference() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        let mut app = app_with_session();
        app.sessions[0].cwd = dir.path().to_path_buf();
        handle_key(&mut app, key(KeyCode::Char('@')));
        handle_key(&mut app, key(KeyCode::Enter));
        let picker = picker_of(&app);
        assert_eq!(picker.kind, PickerKind::File);
        assert!(picker.items.iter().any(|item| item.value == "main.rs"));
        handle_key(&mut app, key(KeyCode::Enter));
        let command = app
            .take_commands()
            .pop()
            .expect("a file choice is a command");
        assert!(matches!(
            command,
            UiCommand::Act { kind: PickerKind::File, ref value, .. } if value == "main.rs"
        ));
    }

    #[test]
    fn a_lone_bang_opens_the_shell_chooser_with_the_common_commands() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('!')));
        handle_key(&mut app, key(KeyCode::Enter));
        let picker = picker_of(&app);
        assert_eq!(picker.kind, PickerKind::Shell);
        assert!(picker.items.iter().any(|item| item.value == "git status"));
    }

    #[test]
    fn filtering_for_permissions_does_not_put_model_on_the_cursor() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        for ch in "permis".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        assert_eq!(
            picker_of(&app).selected_item().unwrap().value,
            "permissions"
        );
        handle_key(&mut app, key(KeyCode::Enter));
        let command = app.take_commands().pop().expect("a choice");
        assert!(matches!(
            command,
            UiCommand::SlashCommand { ref command, .. } if command == "permissions"
        ));
    }

    #[test]
    fn ctrl_c_leaves_a_panel_and_stops_instead_of_being_swallowed_by_it() {
        let mut app = app_with_session();
        handle_key(&mut app, key(KeyCode::Char('/')));
        assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
        handle_key(&mut app, ctrl(KeyCode::Char('c')));
        assert!(app.overlay.is_none(), "a panel must not trap the stop key");
        assert!(app.should_quit);
        assert!(matches!(app.take_commands().pop(), Some(UiCommand::Quit)));
    }

    fn panel(kind: PickerKind, rows: &[(&str, &str)]) -> Overlay {
        let items = rows
            .iter()
            .map(|(label, value)| PickerItem::new(*label, String::new(), *value))
            .collect();
        Overlay::Picker(Picker::new(kind, "test", items))
    }

    fn act_of(app: &mut App) -> Option<(PickerKind, crate::widgets::Verb, String)> {
        match app.take_commands().pop() {
            Some(UiCommand::Act {
                kind, verb, value, ..
            }) => Some((kind, verb, value)),
            other => {
                assert!(other.is_none(), "expected no command, got {other:?}");
                None
            }
        }
    }

    #[test]
    fn each_panel_answers_its_own_verbs_and_only_those() {
        use crate::widgets::Verb;
        let cases = [
            (PickerKind::Model, 't', Verb::Prompt),
            (PickerKind::Allow, 'a', Verb::Prompt),
            (PickerKind::Bot, 'n', Verb::New),
            (PickerKind::Session, 'r', Verb::Rename),
            (PickerKind::Session, 'x', Verb::Close),
            (PickerKind::Memory, 'd', Verb::Remove),
            (PickerKind::HiveRoster, 'n', Verb::New),
            (PickerKind::HiveRoster, 'd', Verb::Remove),
            (PickerKind::HiveRoster, 'x', Verb::Close),
        ];
        for (kind, key, verb) in cases {
            let mut app = app_with_session();
            app.overlay = Some(panel(kind, &[("row", "value")]));
            handle_key(&mut app, ctrl(KeyCode::Char(key)));
            let got = act_of(&mut app)
                .unwrap_or_else(|| panic!("ctrl+{key} on {} reached nobody", kind.as_str()));
            assert_eq!(got.0, kind, "ctrl+{key} on {}", kind.as_str());
            assert_eq!(got.1, verb, "ctrl+{key} on {}", kind.as_str());
        }
    }

    #[test]
    fn a_letter_the_panel_does_not_declare_still_types_into_the_filter() {
        use crate::widgets::Verb;
        let mut app = app_with_session();
        app.overlay = Some(panel(PickerKind::Model, &[("gpt-5.2", "gpt-5.2")]));
        handle_key(&mut app, key(KeyCode::Char('x')));
        assert!(act_of(&mut app).is_none(), "`x` is not a model verb");
        let Overlay::Picker(picker) = app.overlay.as_ref().unwrap() else {
            panic!("panel closed");
        };
        assert_eq!(picker.query, "x");
        assert_eq!(PickerKind::Model.primary_verb(), Verb::Choose);
    }

    #[test]
    fn the_team_panel_still_opens_its_row_on_enter() {
        use crate::widgets::Verb;
        // The new verbs are additions beside Enter, not a replacement for it: the roster's first
        // key has to stay "open", because Enter is what the operator reaches for before reading
        // the footer.
        assert_eq!(PickerKind::HiveRoster.primary_verb(), Verb::Choose);
    }

    #[test]
    fn a_verb_with_no_row_to_act_on_does_nothing_at_all() {
        let mut app = app_with_session();
        app.overlay = Some(panel(PickerKind::Session, &[]));
        handle_key(&mut app, ctrl(KeyCode::Char('x')));
        assert!(act_of(&mut app).is_none(), "no row, no instruction");
        assert!(
            matches!(app.overlay, Some(Overlay::Picker(_))),
            "panel stays open"
        );
    }

    #[test]
    fn the_wheel_and_page_keys_move_through_a_long_panel() {
        let rows: Vec<(String, String)> = (0..30)
            .map(|i| (format!("row-{i:02}"), format!("row-{i:02}")))
            .collect();
        let items = rows
            .iter()
            .map(|(label, value)| PickerItem::new(label.clone(), String::new(), value.clone()))
            .collect();
        let mut app = app_with_session();
        app.overlay = Some(Overlay::Picker(Picker::new(
            PickerKind::Command,
            "test",
            items,
        )));
        for _ in 0..5 {
            handle_key(&mut app, key(KeyCode::PageDown));
        }
        let Overlay::Picker(picker) = app.overlay.as_ref().unwrap() else {
            panic!("panel closed");
        };
        assert_eq!(picker.selected, 25, "five pages of five rows");
        handle_key(&mut app, key(KeyCode::Home));
        let Overlay::Picker(picker) = app.overlay.as_ref().unwrap() else {
            panic!("panel closed");
        };
        assert_eq!(picker.selected, 0);
        handle_key(&mut app, key(KeyCode::End));
        let Overlay::Picker(picker) = app.overlay.as_ref().unwrap() else {
            panic!("panel closed");
        };
        assert_eq!(picker.selected, 29, "End lands on the last row");
    }

    #[test]
    fn every_command_in_the_table_reaches_the_host_instead_of_being_rejected() {
        for command in commands::COMMANDS {
            let mut app = app_with_session();
            for ch in format!("/{}", command.name).chars() {
                handle_key(&mut app, key(KeyCode::Char(ch)));
            }
            handle_key(&mut app, key(KeyCode::Enter));
            let sent = app.take_commands();
            assert_eq!(sent.len(), 1, "/{} sent {sent:?}", command.name);
            assert!(
                matches!(&sent[0], UiCommand::SlashCommand { command: sent_name, .. } if sent_name == command.name),
                "/{} sent {sent:?}",
                command.name
            );
        }
    }

    #[test]
    fn tab_completes_only_to_a_command_the_dispatcher_accepts() {
        let mut app = app_with_session();
        for ch in "/mo".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Tab));
        let text = app.display_session().unwrap().editor.text();
        let word = text.trim().trim_start_matches('/');
        assert!(
            commands::find(word).is_some(),
            "Tab produced `{text}`, which is not a command"
        );
    }

    #[test]
    fn the_completion_list_is_the_command_table_and_never_offers_a_ghost() {
        let candidates: Vec<String> = commands::starting_with("m")
            .into_iter()
            .map(|command| format!("/{}", command.name))
            .collect();
        assert_eq!(
            candidates,
            vec!["/model".to_owned(), "/memory".to_owned(), "/mcp".to_owned()]
        );
        for candidate in &candidates {
            assert!(
                commands::find(candidate).is_some(),
                "{candidate} is offered"
            );
        }
    }

    fn app_with_approvals(count: usize) -> App {
        use vikram_runtime::types::ApprovalPrompt;
        let mut app = app_with_session();
        let session = app.sessions[0].id.clone();
        for n in 0..count {
            app.approvals.push(ApprovalPrompt {
                approval: vikram_contracts::ApprovalId::generate(),
                session: session.clone(),
                verb: "fs.write".to_owned(),
                resource: format!("/etc/hosts{n}"),
                reason: "outside the workspace".to_owned(),
                amendment: None,
                preview: None,
            });
        }
        app.overlay = Some(Overlay::Approvals { scroll: 0 });
        app.approval_selection = 0;
        app
    }

    fn answered(app: &App) -> (bool, bool) {
        match app.commands.as_slice() {
            [UiCommand::AnswerApproval { allow, persist, .. }] => (*allow, *persist),
            other => panic!("expected one answer, got {other:?}"),
        }
    }

    #[test]
    fn the_arrows_pick_a_different_answer_and_enter_gives_it() {
        let mut app = app_with_approvals(1);
        assert!(handle_overlay(&mut app, key(KeyCode::Down)));
        assert_eq!(app.approval_action, 2);
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert_eq!(
            answered(&app),
            (false, true),
            "adding the rule without running this call still refuses this call"
        );
        assert!(app.overlay.is_none());

        let mut app = app_with_approvals(1);
        assert!(handle_overlay(&mut app, key(KeyCode::Down)));
        assert!(handle_overlay(&mut app, key(KeyCode::Down)));
        assert_eq!(app.approval_action, 3);
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert_eq!(
            answered(&app),
            (true, true),
            "the fourth approves and keeps"
        );

        let mut app = app_with_approvals(1);
        assert!(handle_overlay(&mut app, key(KeyCode::Up)));
        assert_eq!(app.approval_action, 0);
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert_eq!(answered(&app), (true, false), "the first approves once");
    }

    #[test]
    fn enter_on_a_freshly_opened_panel_denies_instead_of_approving() {
        let mut app = app_with_approvals(1);
        assert_eq!(
            app.approval_action, 1,
            "a panel that opens on Approve turns the Enter the operator was already typing into a yes"
        );
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert_eq!(answered(&app), (false, false), "deny once, nothing kept");
    }

    #[test]
    fn approving_takes_a_deliberate_move_off_the_deny_default() {
        let mut app = app_with_approvals(1);
        assert!(handle_overlay(&mut app, key(KeyCode::Up)));
        assert_eq!(app.approval_action, 0, "up moved onto Approve");
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert_eq!(answered(&app), (true, false), "allow once, nothing kept");
    }

    #[test]
    fn the_arrows_pick_the_request_when_more_than_one_waits() {
        let mut app = app_with_approvals(2);
        assert!(handle_overlay(&mut app, key(KeyCode::Down)));
        assert_eq!(app.approval_selection, 1, "down moved the request");
        assert_eq!(app.approval_action, 1, "not the answer");
        assert!(handle_overlay(&mut app, key(KeyCode::Tab)));
        assert_eq!(app.approval_action, 2, "tab still moves the answer");
    }

    #[test]
    fn answering_one_of_several_keeps_the_panel_open_for_the_rest() {
        let mut app = app_with_approvals(2);
        assert!(handle_overlay(&mut app, key(KeyCode::Enter)));
        assert!(
            matches!(app.overlay, Some(Overlay::Approvals { .. })),
            "the second request is still reachable"
        );
        assert_eq!(app.approval_selection, 0);
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.text.contains("1 more waiting")),
            "the notice counts what is left"
        );
    }

    #[test]
    fn a_terminal_without_keyboard_enhancement_still_sends_on_plain_enter() {
        // Without the enhancement flags a terminal reports a modified Enter as a bare Enter.
        // The plain path is the fallback: it must still submit, never stall waiting for a
        // modifier the terminal never sends.
        let mut app = app_with_session();
        for ch in "hi".chars() {
            handle_key(&mut app, key(KeyCode::Char(ch)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            matches!(app.take_commands().as_slice(), [UiCommand::Submit { .. }]),
            "a bare Enter is the whole message path on an unenhanced terminal"
        );
    }

    fn bot_snapshot() -> vikram_runtime::types::BotSnapshot {
        vikram_runtime::types::BotSnapshot {
            profile: vikram_runtime::types::BotProfile {
                id: BotId::generate(),
                name: "bot-one".into(),
                role: "tag-one".into(),
                description: String::new(),
                icon: None,
                created_ms: 0,
                soul: String::new(),
            },
            state: vikram_runtime::types::BotState::Idle,
            current_task: None,
            progress: None,
            session: None,
            unread: 0,
        }
    }

    #[test]
    fn ctrl_e_hands_the_transcript_the_keyboard_and_tab_goes_on_to_the_bots() {
        let mut app = app_with_session();
        assert_eq!(app.focus, Focus::Input);
        assert!(handle_key(&mut app, ctrl(KeyCode::Char('e'))));
        assert_eq!(
            app.focus,
            Focus::Conversation,
            "the transcript pane's keys were mouse-only until a chord could reach it"
        );
        assert!(handle_key(&mut app, key(KeyCode::Tab)));
        assert_eq!(app.focus, Focus::Bots);
    }

    #[test]
    fn ctrl_e_inside_the_transcript_still_expands_a_block() {
        let mut app = app_with_session();
        app.focus = Focus::Conversation;
        assert!(handle_key(&mut app, ctrl(KeyCode::Char('e'))));
        assert_eq!(
            app.focus,
            Focus::Conversation,
            "the second press is the pane's own expand, not a focus jump"
        );
    }

    #[test]
    fn alt_b_hands_the_bots_pane_the_keyboard() {
        let mut app = app_with_session();
        app.bots.push(bot_snapshot());
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert!(
            app.show_bots,
            "focusing a hidden pane would point at nothing"
        );
        assert_eq!(app.focus, Focus::Bots);
    }

    #[test]
    fn alt_b_with_no_bots_says_so_and_never_types_the_letter() {
        let mut app = app_with_session();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
        );
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(app.display_session().unwrap().editor.text(), "");
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.text.contains("no bots")),
            "the key explains why the pane cannot open"
        );
    }

    #[test]
    fn a_bracketed_paste_fills_the_draft_without_submitting_it() {
        let mut app = app_with_session();
        assert!(handle_paste(&mut app, "fn main() {\n    run();\n}"));
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "fn main() {\n    run();\n}"
        );
        assert!(
            app.take_commands().is_empty(),
            "a paste is text, never a send"
        );
    }

    #[test]
    fn at_reference_inlines_a_file_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello workspace").unwrap();
        let resolved = resolve_references("look at @notes.txt please", dir.path().to_path_buf());
        assert!(resolved.contains("hello workspace"), "{resolved}");
        assert!(
            resolved.contains("@notes.txt (content below)"),
            "{resolved}"
        );
    }

    #[test]
    fn at_reference_refuses_a_parent_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "top secret").unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        // An absolute path is one spelling of the escape; a relative one is the other.
        for token in [
            format!("@{}", outside.display()),
            "@../secret.txt".to_owned(),
            "@sub/../../secret.txt".to_owned(),
        ] {
            let resolved = resolve_references(&format!("read {token}"), inner.clone());
            assert!(
                !resolved.contains("top secret"),
                "{token} must not inline the file: {resolved}"
            );
            assert!(resolved.contains(&token), "the literal stays: {resolved}");
        }
    }

    #[test]
    fn at_reference_refuses_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_references("read @nope.txt", dir.path().to_path_buf());
        assert_eq!(resolved, "read @nope.txt");
    }

    #[test]
    fn typing_over_a_voice_partial_stops_live_injection_for_the_utterance() {
        let mut app = app_with_session();
        assert!(app.apply_voice_partial("hello"));
        // A cursor move is not an edit: the partial keeps flowing.
        handle_key(&mut app, key(KeyCode::Left));
        assert!(app.apply_voice_partial("hello vikram"));
        assert_eq!(app.display_session().unwrap().editor.text(), "hello vikram");
        // Typing is: the next partial must not replace or extend the operator's text.
        handle_key(&mut app, key(KeyCode::Char('!')));
        assert!(app.apply_voice_partial("hello vikram again"));
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "hello vikram!",
            "the blocked partial left the typed draft exactly as it stood"
        );
        assert_eq!(
            app.finish_voice_partial("hello vikram again"),
            "hello vikram again"
        );
        assert_eq!(
            app.display_session().unwrap().editor.text(),
            "hello vikram!"
        );
    }

    #[test]
    fn a_paste_over_a_voice_partial_also_stops_injection() {
        let mut app = app_with_session();
        assert!(app.apply_voice_partial("hello"));
        assert!(handle_paste(&mut app, " pasted"));
        assert!(app.apply_voice_partial("hello vikram"));
        assert_eq!(app.display_session().unwrap().editor.text(), "hello pasted");
    }
}
