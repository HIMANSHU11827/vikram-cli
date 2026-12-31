//! Keyboard mapping and leader-key dispatch for OpenCode v2 TUI.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::Duration;

/// Timeout window for `<leader>` (`Ctrl+X`) chord completion.
pub const LEADER_TIMEOUT: Duration = Duration::from_secs(2);

/// Timeout window for double-`Esc` interrupt confirmation.
pub const ESC_INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal context needed to resolve a terminal `KeyEvent` into an action.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyContext {
    pub leader_active: bool,
    pub dialog_open: bool,
    pub autocomplete_open: bool,
    pub permission_open: bool,
    pub permission_reject_input: bool,
    pub prompt_empty: bool,
    pub prompt_at_col0: bool,
    pub prompt_single_line: bool,
    pub shell_mode: bool,
}

/// Logical key action produced by [`map_key_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    None,
    Quit,
    EnterLeader,
    CancelLeader,
    OpenCommandPalette,
    OpenThemePicker,
    OpenSessionPicker,
    OpenProviderPicker,
    CyclePermissionPosture,
    ToggleSidebar,
    CompactNow,
    ShowModelInfo,
    ToggleThinking,
    CopyLastResponse,
    MoveToBackground,
    OpenLiveViewport,
    OpenQueue,
    NewSessionView,
    NewTab,
    CloseTab,
    ReopenTab,
    NextTab,
    PrevTab,
    NextUnreadTab,
    PrevUnreadTab,
    SelectTab(usize),
    EscPressed,
    ScrollUp(usize),
    ScrollDown(usize),
    SubmitPrompt,
    ClearPrompt,
    InsertNewline,
    EnterShellMode,
    ExitShellMode,
    InsertChar(char),
    Backspace,
    Delete,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    MoveHome,
    MoveEnd,
    PasteClipboard,
    KillToLineStart,
    KillToLineEnd,
    DeleteWordBack,
    MoveWordLeft,
    MoveWordRight,
    AcceptAutocomplete,
    CloseOverlay,
    PermissionPrevPill,
    PermissionNextPill,
    PermissionQuickPick(usize),
    PermissionConfirm,
    PermissionRejectCancel,
    PermissionRejectChar(char),
    PermissionRejectBackspace,
}

/// Translate a crossterm `KeyEvent` into a [`KeyAction`] given the active UI context.
pub fn map_key_event(key: KeyEvent, ctx: &KeyContext) -> KeyAction {
    if key.kind == KeyEventKind::Release {
        return KeyAction::None;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Leader chord resolution (`Ctrl+X` followed by the listed action keys).
    if ctx.leader_active {
        return match key.code {
            KeyCode::Char(c) if !ctrl && !alt => match c.to_ascii_lowercase() {
                'b' => KeyAction::ToggleSidebar,
                'c' => KeyAction::CompactNow,
                't' => KeyAction::OpenThemePicker,
                'm' => KeyAction::ShowModelInfo,
                'h' => KeyAction::ToggleThinking,
                'y' => KeyAction::CopyLastResponse,
                'z' => KeyAction::MoveToBackground,
                'l' => KeyAction::OpenLiveViewport,
                'k' => KeyAction::OpenQueue,
                'n' => KeyAction::NewTab,
                'w' => KeyAction::CloseTab,
                'u' => KeyAction::ReopenTab,
                's' => KeyAction::OpenSessionPicker,
                'p' => KeyAction::OpenProviderPicker,
                ']' => KeyAction::NextTab,
                '[' => KeyAction::PrevTab,
                '1'..='9' => KeyAction::SelectTab((c as u8 - b'1') as usize),
                '0' => KeyAction::SelectTab(9),
                'q' => KeyAction::Quit,
                _ => KeyAction::CancelLeader,
            },
            _ => KeyAction::CancelLeader,
        };
    }

    if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'x')) {
        return KeyAction::EnterLeader;
    }

    if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'p')) {
        return KeyAction::OpenCommandPalette;
    }

    if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'t')) {
        if shift {
            return KeyAction::ReopenTab;
        }
        return KeyAction::NewTab;
    }

    if ctrl && matches!(key.code, KeyCode::Tab) {
        return if shift {
            KeyAction::PrevTab
        } else {
            KeyAction::NextTab
        };
    }
    if ctrl && matches!(key.code, KeyCode::BackTab) {
        return KeyAction::PrevTab;
    }

    if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'l')) {
        return KeyAction::OpenLiveViewport;
    }

    if !ctx.dialog_open && !ctx.permission_open && !ctx.autocomplete_open {
        if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'o')) {
            return KeyAction::ToggleThinking;
        }
        if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'b')) {
            return KeyAction::MoveToBackground;
        }
        if ctrl && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'w')) {
            return KeyAction::CloseTab;
        }
        if (ctrl && !alt || alt && !ctrl)
            && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'v'))
        {
            return KeyAction::PasteClipboard;
        }
        if alt && !ctrl {
            match key.code {
                KeyCode::Down if shift => return KeyAction::NextUnreadTab,
                KeyCode::Up if shift => return KeyAction::PrevUnreadTab,
                KeyCode::Down => return KeyAction::NextTab,
                KeyCode::Up => return KeyAction::PrevTab,
                KeyCode::Char(c) => {
                    if let Some(d) = c.to_digit(10)
                        && (1..=9).contains(&d)
                    {
                        return KeyAction::SelectTab((d - 1) as usize);
                    }
                    if c == ']' {
                        return KeyAction::NextTab;
                    }
                    if c == '[' {
                        return KeyAction::PrevTab;
                    }
                }
                _ => {}
            }
        }
        if ctrl
            && !alt
            && let KeyCode::Char(c) = key.code
            && let Some(d) = c.to_digit(10)
        {
            return KeyAction::SelectTab(if d == 0 { 9 } else { (d - 1) as usize });
        }
        if ctrl && !alt && ctx.prompt_empty {
            match key.code {
                KeyCode::Right => return KeyAction::NextTab,
                KeyCode::Left => return KeyAction::PrevTab,
                _ => {}
            }
        }
    }

    // Modal dialog captures input when open.
    if ctx.dialog_open {
        return match key.code {
            KeyCode::Esc => KeyAction::CloseOverlay,
            KeyCode::Up => KeyAction::MoveUp,
            KeyCode::Down => KeyAction::MoveDown,
            KeyCode::Left => KeyAction::MoveLeft,
            KeyCode::Right => KeyAction::MoveRight,
            KeyCode::PageUp => KeyAction::ScrollUp(5),
            KeyCode::PageDown => KeyAction::ScrollDown(5),
            KeyCode::Enter => KeyAction::SubmitPrompt,
            KeyCode::Backspace => KeyAction::Backspace,
            KeyCode::Char(c)
                if ctrl
                    && !alt
                    && (c.eq_ignore_ascii_case(&'c') || c.eq_ignore_ascii_case(&'d')) =>
            {
                KeyAction::CloseOverlay
            }
            KeyCode::Char(c) if !ctrl && !alt => KeyAction::InsertChar(c),
            _ => KeyAction::None,
        };
    }

    // Inline permission prompt replaces composer when awaiting approval.
    if ctx.permission_open {
        if ctx.permission_reject_input {
            return match key.code {
                KeyCode::Esc => KeyAction::CloseOverlay,
                KeyCode::Enter => KeyAction::PermissionConfirm,
                KeyCode::Backspace => KeyAction::PermissionRejectBackspace,
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'c') => {
                    KeyAction::PermissionRejectCancel
                }
                KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'d') => {
                    KeyAction::CloseOverlay
                }
                KeyCode::Char(c) if !ctrl && !alt => KeyAction::PermissionRejectChar(c),
                _ => KeyAction::None,
            };
        }
        return match key.code {
            KeyCode::Char(c)
                if ctrl
                    && !alt
                    && (c.eq_ignore_ascii_case(&'c') || c.eq_ignore_ascii_case(&'d')) =>
            {
                KeyAction::PermissionQuickPick(2)
            }
            KeyCode::Left | KeyCode::BackTab => KeyAction::PermissionPrevPill,
            KeyCode::Right | KeyCode::Tab => KeyAction::PermissionNextPill,
            KeyCode::Char('h') if !ctrl && !alt => KeyAction::PermissionPrevPill,
            KeyCode::Char('l') if !ctrl && !alt => KeyAction::PermissionNextPill,
            KeyCode::Char('1') | KeyCode::Char('y') if !ctrl && !alt => {
                KeyAction::PermissionQuickPick(0)
            }
            KeyCode::Char('2') | KeyCode::Char('a') if !ctrl && !alt => {
                KeyAction::PermissionQuickPick(1)
            }
            KeyCode::Char('3') | KeyCode::Char('n') if !ctrl && !alt => {
                KeyAction::PermissionQuickPick(2)
            }
            KeyCode::Char('4') | KeyCode::Char('w') if !ctrl && !alt => {
                KeyAction::PermissionQuickPick(3)
            }
            KeyCode::Enter => KeyAction::PermissionConfirm,
            KeyCode::Esc => KeyAction::EscPressed,
            _ => KeyAction::None,
        };
    }

    // Autocomplete popup intercepts navigation/accept/close keys.
    if ctx.autocomplete_open {
        match key.code {
            KeyCode::Esc => return KeyAction::CloseOverlay,
            KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'c') => {
                return KeyAction::CloseOverlay;
            }
            KeyCode::Up => return KeyAction::MoveUp,
            KeyCode::Down => return KeyAction::MoveDown,
            KeyCode::Tab | KeyCode::Enter if !shift && !alt && !ctrl => {
                return KeyAction::AcceptAutocomplete;
            }
            _ => {}
        }
    }

    // `Tab` and `Shift+Tab` cycle through all permission postures.
    if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && !ctrl && !alt {
        return KeyAction::CyclePermissionPosture;
    }

    match key.code {
        KeyCode::Esc => KeyAction::EscPressed,
        KeyCode::PageUp => KeyAction::ScrollUp(10),
        KeyCode::PageDown => KeyAction::ScrollDown(10),
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'c') => {
            if ctx.prompt_empty {
                KeyAction::Quit
            } else {
                KeyAction::ClearPrompt
            }
        }
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'d') => {
            if ctx.prompt_empty {
                KeyAction::Quit
            } else {
                KeyAction::Delete
            }
        }
        KeyCode::Enter if shift || alt => KeyAction::InsertNewline,
        KeyCode::Char(c) if ctrl && c.eq_ignore_ascii_case(&'j') => KeyAction::InsertNewline,
        KeyCode::Enter => KeyAction::SubmitPrompt,
        KeyCode::Char('!')
            if !ctrl && !alt && !ctx.shell_mode && ctx.prompt_at_col0 && ctx.prompt_empty =>
        {
            KeyAction::EnterShellMode
        }
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'u') => {
            KeyAction::KillToLineStart
        }
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'k') => {
            KeyAction::KillToLineEnd
        }
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'a') => KeyAction::MoveHome,
        KeyCode::Char(c) if ctrl && !alt && c.eq_ignore_ascii_case(&'e') => KeyAction::MoveEnd,
        KeyCode::Backspace if alt && !ctrl => KeyAction::DeleteWordBack,
        KeyCode::Backspace if ctx.shell_mode && ctx.prompt_empty => KeyAction::ExitShellMode,
        KeyCode::Backspace => KeyAction::Backspace,
        KeyCode::Delete => KeyAction::Delete,
        KeyCode::Left if alt && !ctrl => KeyAction::MoveWordLeft,
        KeyCode::Left => KeyAction::MoveLeft,
        KeyCode::Right if alt && !ctrl => KeyAction::MoveWordRight,
        KeyCode::Right => KeyAction::MoveRight,
        KeyCode::Home => KeyAction::MoveHome,
        KeyCode::End => KeyAction::MoveEnd,
        KeyCode::Up => {
            if ctx.prompt_single_line {
                KeyAction::ScrollUp(1)
            } else {
                KeyAction::MoveUp
            }
        }
        KeyCode::Down => {
            if ctx.prompt_single_line {
                KeyAction::ScrollDown(1)
            } else {
                KeyAction::MoveDown
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => KeyAction::InsertChar(c),
        _ => KeyAction::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn plain(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn dialog_ctrl_c_and_ctrl_d_dismiss_instead_of_quitting() {
        let ctx = KeyContext {
            dialog_open: true,
            prompt_empty: true,
            ..Default::default()
        };
        assert_eq!(map_key_event(ctrl('c'), &ctx), KeyAction::CloseOverlay);
        assert_eq!(map_key_event(ctrl('d'), &ctx), KeyAction::CloseOverlay);
    }

    #[test]
    fn permission_pills_ctrl_c_and_ctrl_d_reject_instead_of_quitting() {
        let ctx = KeyContext {
            permission_open: true,
            ..Default::default()
        };
        assert_eq!(
            map_key_event(ctrl('c'), &ctx),
            KeyAction::PermissionQuickPick(2)
        );
        assert_eq!(
            map_key_event(ctrl('d'), &ctx),
            KeyAction::PermissionQuickPick(2)
        );
    }

    #[test]
    fn permission_reject_input_ctrl_c_cancels_and_ctrl_d_closes() {
        let ctx = KeyContext {
            permission_open: true,
            permission_reject_input: true,
            ..Default::default()
        };
        assert_eq!(
            map_key_event(ctrl('c'), &ctx),
            KeyAction::PermissionRejectCancel
        );
        assert_eq!(map_key_event(ctrl('d'), &ctx), KeyAction::CloseOverlay);
    }

    #[test]
    fn autocomplete_ctrl_c_closes_and_ctrl_d_falls_through() {
        let ctx = KeyContext {
            autocomplete_open: true,
            prompt_empty: false,
            ..Default::default()
        };
        assert_eq!(map_key_event(ctrl('c'), &ctx), KeyAction::CloseOverlay);
        assert_eq!(map_key_event(ctrl('d'), &ctx), KeyAction::Delete);
    }

    #[test]
    fn composer_quit_clear_and_delete_bindings() {
        let empty = KeyContext {
            prompt_empty: true,
            ..Default::default()
        };
        assert_eq!(map_key_event(ctrl('c'), &empty), KeyAction::Quit);
        assert_eq!(map_key_event(ctrl('d'), &empty), KeyAction::Quit);

        let non_empty = KeyContext {
            prompt_empty: false,
            ..Default::default()
        };
        assert_eq!(map_key_event(ctrl('c'), &non_empty), KeyAction::ClearPrompt);
        assert_eq!(map_key_event(ctrl('d'), &non_empty), KeyAction::Delete);
    }

    #[test]
    fn leader_ctrl_c_and_ctrl_d_do_not_bypass_leader_handling() {
        let ctx = KeyContext {
            leader_active: true,
            prompt_empty: true,
            ..Default::default()
        };
        assert_eq!(map_key_event(ctrl('c'), &ctx), KeyAction::CancelLeader);
        assert_eq!(map_key_event(ctrl('d'), &ctx), KeyAction::CancelLeader);
        assert_eq!(map_key_event(plain('q'), &ctx), KeyAction::Quit);
    }
}
