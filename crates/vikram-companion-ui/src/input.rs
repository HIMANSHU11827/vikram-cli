//! Pure input primitives: unicode text editor, pointer hit testing and key mapping.

use crate::geom::Rect;
use crate::model::HitTarget;

pub const MAX_EDITOR_CHARS: usize = 8_000;

/// Keys mapped by the host (pointer coordinates are logical surface pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyInput {
    Char(char),
    Enter { shift: bool },
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Escape,
    Tab,
    CtrlC,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HitRect {
    pub rect: Rect,
    pub target: HitTarget,
}

/// Top-most hit rect containing the logical point.
pub fn hit_at(hits: &[HitRect], x: f32, y: f32) -> Option<HitTarget> {
    hits.iter()
        .rev()
        .find(|h| h.rect.contains(x, y))
        .map(|h| h.target.clone())
}

/// Unicode-safe single-line/multi-line editor storing a byte cursor on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEditor {
    text: String,
    cursor: usize,
}

impl TextEditor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn cursor_char(&self) -> usize {
        self.text[..self.cursor].chars().count()
    }

    /// Inserts a character at the cursor unless the editor already holds `max_chars` chars.
    pub fn insert_char(&mut self, ch: char, max_chars: usize) -> bool {
        if ch.is_control() && ch != '\n' {
            return false;
        }
        if self.char_len() >= max_chars {
            return false;
        }
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        true
    }

    pub fn insert_str(&mut self, s: &str, max_chars: usize) -> usize {
        let mut inserted = 0;
        for ch in s.chars() {
            if self.insert_char(ch, max_chars) {
                inserted += 1;
            } else {
                break;
            }
        }
        inserted
    }

    pub fn backspace(&mut self) -> bool {
        let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() else {
            return false;
        };
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        let Some(ch) = self.text[self.cursor..].chars().next() else {
            return false;
        };
        let end = self.cursor + ch.len_utf8();
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub fn left(&mut self) -> bool {
        let Some((prev, _)) = self.text[..self.cursor].char_indices().next_back() else {
            return false;
        };
        self.cursor = prev;
        true
    }

    pub fn right(&mut self) -> bool {
        let Some(ch) = self.text[self.cursor..].chars().next() else {
            return false;
        };
        self.cursor += ch.len_utf8();
        true
    }

    pub fn home(&mut self) -> bool {
        let moved = self.cursor != 0;
        self.cursor = 0;
        moved
    }

    pub fn end(&mut self) -> bool {
        let moved = self.cursor != self.text.len();
        self.cursor = self.text.len();
        moved
    }

    /// Applies an editing key (not Enter/Escape/Tab/CtrlC). Returns true when the text changed.
    pub fn apply_edit(&mut self, key: KeyInput, max_chars: usize) -> bool {
        match key {
            KeyInput::Char(ch) => self.insert_char(ch, max_chars),
            KeyInput::Backspace => self.backspace(),
            KeyInput::Delete => self.delete(),
            KeyInput::Left => {
                self.left();
                false
            }
            KeyInput::Right => {
                self.right();
                false
            }
            KeyInput::Home => {
                self.home();
                false
            }
            KeyInput::End => {
                self.end();
                false
            }
            KeyInput::Enter { shift: true } => self.insert_char('\n', max_chars),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_unicode_moves_cursor_by_chars() {
        let mut ed = TextEditor::new();
        for ch in "héllo 世界".chars() {
            assert!(ed.insert_char(ch, 100));
        }
        assert_eq!(ed.text(), "héllo 世界");
        assert_eq!(ed.char_len(), 8);
        assert_eq!(ed.cursor_char(), 8);
        assert!(ed.left());
        assert!(ed.left());
        assert_eq!(ed.cursor_char(), 6);
        assert!(ed.backspace());
        assert_eq!(ed.text(), "héllo世界");
        assert_eq!(ed.cursor_char(), 5);
        assert!(ed.insert_char(' ', 100));
        assert_eq!(ed.text(), "héllo 世界");
        assert_eq!(ed.cursor_char(), 6);
        assert!(ed.home());
        assert!(!ed.left());
        assert!(ed.delete());
        assert_eq!(ed.text(), "éllo 世界");
        assert!(ed.end());
        assert!(ed.backspace());
        assert_eq!(ed.text(), "éllo 世");
    }

    #[test]
    fn editor_respects_max_chars() {
        let mut ed = TextEditor::new();
        assert!(ed.insert_char('a', 3));
        assert!(ed.insert_char('b', 3));
        assert!(ed.insert_char('c', 3));
        assert!(!ed.insert_char('d', 3));
        assert_eq!(ed.text(), "abc");
        assert!(!ed.insert_char('\u{7}', 3));
        assert!(!ed.insert_char('\n', 3));
    }

    #[test]
    fn shift_enter_inserts_newline_and_plain_enter_is_not_an_edit() {
        let mut ed = TextEditor::from_text("ab");
        assert!(ed.apply_edit(KeyInput::Enter { shift: true }, 100));
        assert_eq!(ed.text(), "ab\n");
        assert!(!ed.apply_edit(KeyInput::Enter { shift: false }, 100));
        assert_eq!(ed.text(), "ab\n");
    }

    #[test]
    fn take_returns_text_and_clears() {
        let mut ed = TextEditor::from_text("hello");
        assert_eq!(ed.take(), "hello");
        assert_eq!(ed.text(), "");
        assert_eq!(ed.cursor_char(), 0);
    }

    #[test]
    fn hit_test_prefers_top_most_rect() {
        let hits = vec![
            HitRect {
                rect: Rect::new(0.0, 0.0, 100.0, 100.0),
                target: HitTarget::Presence,
            },
            HitRect {
                rect: Rect::new(10.0, 10.0, 30.0, 30.0),
                target: HitTarget::MenuButton,
            },
        ];
        assert_eq!(hit_at(&hits, 20.0, 20.0), Some(HitTarget::MenuButton));
        assert_eq!(hit_at(&hits, 80.0, 80.0), Some(HitTarget::Presence));
        assert_eq!(hit_at(&hits, 200.0, 200.0), None);
    }
}
