//! A small multiline editor.
//!
//! Deliberately owned rather than delegated to a widget crate: the terminal is the only input
//! surface, so its semantics (submit vs newline, cursor movement, paste, history) need to be
//! deterministic and testable without a real terminal.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Editor {
    lines: Vec<String>,
    row: usize,
    col: usize,
    history: Vec<String>,
    history_cursor: Option<usize>,
    /// Saved current draft when the user starts browsing history.
    stash: Option<String>,
    /// The column a run of vertical moves is trying to keep. A short line clamps the cursor, but
    /// this remembers where it wanted to be so the next line can restore it.
    preferred_col: Option<usize>,
}

impl Editor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            ..Default::default()
        }
    }

    pub fn from_text(text: &str) -> Self {
        let mut editor = Self::new();
        editor.set_text(text);
        editor
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn line(&self, index: usize) -> Option<&str> {
        self.lines.get(index).map(String::as_str)
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// Terminal cells the cursor sits at on its line: the display width of the text before it.
    /// `col` counts chars, which is not where a wide glyph (CJK, emoji) puts the cursor.
    pub fn cursor_x(&self) -> usize {
        let before: String = self.current().chars().take(self.col).collect();
        UnicodeWidthStr::width(before.as_str())
    }

    pub fn set_text(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.lines = text.split('\n').map(str::to_owned).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.current().chars().count();
        self.preferred_col = None;
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.row = 0;
        self.col = 0;
        self.history_cursor = None;
        self.stash = None;
        self.preferred_col = None;
    }

    fn current(&self) -> &String {
        &self.lines[self.row]
    }

    fn current_mut(&mut self) -> &mut String {
        &mut self.lines[self.row]
    }

    fn char_index_to_byte(s: &str, char_index: usize) -> usize {
        s.char_indices()
            .nth(char_index)
            .map(|(i, _)| i)
            .unwrap_or(s.len())
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            self.insert_newline();
            return;
        }
        let idx = Self::char_index_to_byte(self.current(), self.col);
        self.current_mut().insert(idx, ch);
        self.col += 1;
        self.history_cursor = None;
        self.preferred_col = None;
    }

    pub fn insert_str(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        let idx = Self::char_index_to_byte(self.current(), self.col);
        let head = self.current()[..idx].to_owned();
        let tail = self.current()[idx..].to_owned();
        let segments: Vec<&str> = normalized.split('\n').collect();
        let mut lines = Vec::with_capacity(segments.len());
        lines.push(format!("{head}{}", segments[0]));
        for segment in &segments[1..] {
            lines.push((*segment).to_owned());
        }
        if let Some(last) = lines.last_mut() {
            last.push_str(&tail);
        }
        // Splice once: per-character insertion called `char_indices().nth()` for
        // every byte of a paste, which froze the event loop on real log dumps.
        let original_col = self.col;
        let added_lines = segments.len() - 1;
        let last_len = segments.last().map_or(0, |segment| segment.chars().count());
        self.lines.splice(self.row..=self.row, lines);
        self.row += added_lines;
        self.col = if added_lines == 0 {
            original_col + last_len
        } else {
            last_len
        };
        self.history_cursor = None;
        self.preferred_col = None;
    }

    pub fn insert_newline(&mut self) {
        // Continuing a Markdown list is what makes Shift+Enter useful for notes: the next item
        // inherits the indent and marker, and an empty item ends the list instead of nesting.
        let continuation = Self::list_continuation(self.current());
        let idx = Self::char_index_to_byte(self.current(), self.col);
        let tail = self.current()[idx..].to_owned();
        self.current_mut().truncate(idx);
        match continuation {
            Some(prefix) => {
                self.col = prefix.chars().count();
                self.lines.insert(self.row + 1, format!("{prefix}{tail}"));
            }
            None => {
                self.lines.insert(self.row + 1, tail);
                self.col = 0;
            }
        }
        self.row += 1;
        self.history_cursor = None;
        self.preferred_col = None;
    }

    /// The prefix a newline should put in front of the next line to continue a Markdown list, or
    /// `None` when the line is not a list item or the item is empty (an empty item ends the list).
    fn list_continuation(line: &str) -> Option<String> {
        let indent_chars = line
            .chars()
            .take_while(|ch| matches!(ch, ' ' | '\t'))
            .count();
        let indent: String = line.chars().take(indent_chars).collect();
        let rest = &line[Self::char_index_to_byte(line, indent_chars)..];
        let mut chars = rest.chars();
        let first = chars.next()?;
        let (marker, source_marker_len) = if matches!(first, '-' | '*' | '+') {
            (first.to_string(), 1)
        } else if first.is_ascii_digit() {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            if rest.chars().nth(digits) != Some('.') {
                return None;
            }
            let number: u64 = rest[..digits].parse().ok()?;
            // The next number can be wider than the one on the line (`9.` → `10.`), so the
            // marker being read and the marker being written have different lengths.
            (format!("{}.", number.saturating_add(1)), digits + 1)
        } else {
            return None;
        };
        let after_marker = rest.chars().nth(source_marker_len)?;
        if !after_marker.is_whitespace() {
            return None;
        }
        let body: String = rest.chars().skip(source_marker_len + 1).collect();
        if body.trim().is_empty() {
            return None;
        }
        Some(format!("{indent}{marker} "))
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            let idx = Self::char_index_to_byte(self.current(), self.col - 1);
            self.current_mut().remove(idx);
            self.col -= 1;
        } else if self.row > 0 {
            let tail = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.current().chars().count();
            self.current_mut().push_str(&tail);
        }
        self.history_cursor = None;
        self.preferred_col = None;
    }

    pub fn delete(&mut self) {
        let len = self.current().chars().count();
        if self.col < len {
            let idx = Self::char_index_to_byte(self.current(), self.col);
            self.current_mut().remove(idx);
        } else if self.row + 1 < self.lines.len() {
            let tail = self.lines.remove(self.row + 1);
            self.current_mut().push_str(&tail);
        }
        self.history_cursor = None;
        self.preferred_col = None;
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.current().chars().count();
        }
        self.preferred_col = None;
    }

    pub fn move_right(&mut self) {
        let len = self.current().chars().count();
        if self.col < len {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
        self.preferred_col = None;
    }

    pub fn move_up(&mut self) {
        if self.row > 0 {
            // The first vertical step remembers the column it left; later steps reuse it even when
            // a short line could only place the cursor further left.
            let preferred = *self.preferred_col.get_or_insert(self.col);
            self.row -= 1;
            self.col = preferred.min(self.current().chars().count());
        }
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            let preferred = *self.preferred_col.get_or_insert(self.col);
            self.row += 1;
            self.col = preferred.min(self.current().chars().count());
        }
    }

    pub fn home(&mut self) {
        self.col = 0;
        self.preferred_col = None;
    }

    pub fn end(&mut self) {
        self.col = self.current().chars().count();
        self.preferred_col = None;
    }

    /// Start of the whole draft, not just the line — what Ctrl+Home advertises.
    pub fn doc_home(&mut self) {
        self.row = 0;
        self.col = 0;
        self.preferred_col = None;
    }

    /// End of the whole draft — what Ctrl+End advertises.
    pub fn doc_end(&mut self) {
        self.row = self.lines.len().saturating_sub(1);
        self.col = self.current().chars().count();
        self.preferred_col = None;
    }

    pub fn word_left(&mut self) {
        let chars: Vec<char> = self.current().chars().collect();
        let mut i = self.col;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.col = i;
        self.preferred_col = None;
    }

    pub fn word_right(&mut self) {
        let chars: Vec<char> = self.current().chars().collect();
        let mut i = self.col;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        self.col = i;
        self.preferred_col = None;
    }

    /// Delete from the cursor back to the start of the previous word.
    pub fn delete_word_left(&mut self) {
        if self.col == 0 {
            self.backspace();
            return;
        }
        let chars: Vec<char> = self.current().chars().collect();
        let mut start = self.col;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let start_byte = Self::char_index_to_byte(self.current(), start);
        let end_byte = Self::char_index_to_byte(self.current(), self.col);
        self.current_mut().replace_range(start_byte..end_byte, "");
        self.col = start;
        self.history_cursor = None;
        self.preferred_col = None;
    }

    /// Delete the word after the cursor, taking the whitespace in front of it with the word.
    ///
    /// At the end of a line the key joins the next line when one exists rather than doing nothing:
    /// there is no forward word left to delete on that line, and a key that silently stopped at a
    /// newline would look broken. The join stops at that one newline, so a word on the next line is
    /// never eaten by the same press.
    pub fn delete_word_right(&mut self) {
        let chars: Vec<char> = self.current().chars().collect();
        if self.col >= chars.len() {
            if self.row + 1 < self.lines.len() {
                let tail = self.lines.remove(self.row + 1);
                self.current_mut().push_str(&tail);
            }
            self.history_cursor = None;
            self.preferred_col = None;
            return;
        }
        let mut end = self.col;
        while end < chars.len() && chars[end].is_whitespace() {
            end += 1;
        }
        while end < chars.len() && !chars[end].is_whitespace() {
            end += 1;
        }
        let start = Self::char_index_to_byte(self.current(), self.col);
        let end = Self::char_index_to_byte(self.current(), end);
        self.current_mut().replace_range(start..end, "");
        self.history_cursor = None;
        self.preferred_col = None;
    }

    /// Kill from the cursor to the end of the line. Pressing it again on the now-empty tail kills
    /// the newline and joins the next line, which is how a repeated Ctrl+K flattens a paragraph.
    pub fn kill_to_end_of_line(&mut self) {
        let len = self.current().chars().count();
        if self.col < len {
            let idx = Self::char_index_to_byte(self.current(), self.col);
            self.current_mut().truncate(idx);
        } else if self.row + 1 < self.lines.len() {
            let tail = self.lines.remove(self.row + 1);
            self.current_mut().push_str(&tail);
        }
        self.history_cursor = None;
        self.preferred_col = None;
    }

    /// Remember a submitted message for Up/Down browsing.
    pub fn remember(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_owned());
            if self.history.len() > 200 {
                self.history.remove(0);
            }
        }
        self.history_cursor = None;
        self.stash = None;
    }

    pub fn history_previous(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_cursor {
            None => {
                self.stash = Some(self.text());
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next);
        let entry = self.history[next].clone();
        self.set_text(&entry);
    }

    pub fn history_next(&mut self) {
        let Some(i) = self.history_cursor else {
            return;
        };
        if i + 1 < self.history.len() {
            self.history_cursor = Some(i + 1);
            let entry = self.history[i + 1].clone();
            self.set_text(&entry);
        } else {
            self.history_cursor = None;
            let stash = self.stash.take().unwrap_or_default();
            self.set_text(&stash);
        }
    }

    /// Visual width of the text, used to size the input box.
    /// Recorded submissions, oldest first. Used to suggest recent `!` commands.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn max_line_width(&self) -> usize {
        self.lines
            .iter()
            .map(|l| l.chars().filter_map(UnicodeWidthChar::width).sum::<usize>())
            .max()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_newlines_round_trip() {
        let mut e = Editor::new();
        e.insert_str("hello");
        e.insert_newline();
        e.insert_str("world");
        assert_eq!(e.text(), "hello\nworld");
        assert_eq!(e.line_count(), 2);
        assert_eq!(e.cursor(), (1, 5));
    }

    #[test]
    fn backspace_joins_lines_at_a_boundary() {
        let mut e = Editor::from_text("ab\ncd");
        e.move_up();
        e.end();
        e.delete();
        assert_eq!(e.text(), "abcd");
    }

    #[test]
    fn vertical_movement_clamps_to_the_shorter_line() {
        let mut e = Editor::from_text("longer line\nx");
        e.move_up();
        e.end();
        e.move_down();
        assert_eq!(e.cursor(), (1, 1));
    }

    #[test]
    fn paste_of_multiline_text_preserves_structure() {
        let mut e = Editor::new();
        e.insert_str("a\r\nb\rc");
        assert_eq!(e.text(), "a\nb\nc");
    }

    #[test]
    fn a_paste_keeps_the_text_after_the_cursor_and_lands_before_it() {
        let mut e = Editor::from_text("ab");
        e.insert_str("c\nd");
        assert_eq!(e.text(), "abc\nd");
        assert_eq!(e.cursor(), (1, 1));

        // A large paste is one splice, not one `String::insert` per character.
        let mut e = Editor::new();
        let bulk = "x".repeat(200_000);
        e.insert_str(&bulk);
        assert_eq!(e.text().len(), 200_000);
        assert_eq!(e.cursor(), (0, 200_000));
    }

    #[test]
    fn a_single_line_paste_keeps_the_cursor_after_the_inserted_text() {
        let mut e = Editor::from_text("ab");
        e.move_left();
        e.insert_str("X");
        assert_eq!(e.text(), "aXb");
        assert_eq!(e.cursor(), (0, 2));

        let mut e = Editor::from_text("ab");
        e.insert_str("c");
        assert_eq!(e.text(), "abc");
        assert_eq!(e.cursor(), (0, 3));
    }

    #[test]
    fn history_walks_backwards_and_restores_the_draft() {
        let mut e = Editor::new();
        e.remember("first");
        e.remember("second");
        e.insert_str("draft");
        e.history_previous();
        assert_eq!(e.text(), "second");
        e.history_previous();
        assert_eq!(e.text(), "first");
        e.history_next();
        e.history_next();
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn unicode_cursor_movement_is_char_based_not_byte_based() {
        let mut e = Editor::from_text("héllo→");
        assert_eq!(e.cursor(), (0, 6));
        e.word_left();
        assert_eq!(e.cursor(), (0, 0));
    }

    #[test]
    fn ctrl_backspace_removes_the_previous_word_and_the_space_before_it() {
        let mut e = Editor::from_text("alpha   beta gamma");
        for _ in 0..5 {
            e.move_left();
        }
        assert_eq!(e.cursor(), (0, 13));
        e.delete_word_left();
        assert_eq!(e.text(), "alpha   gamma");
        assert_eq!(e.cursor(), (0, 8));
    }

    #[test]
    fn ctrl_delete_takes_the_next_word_and_the_space_before_it() {
        let mut e = Editor::from_text("alpha   beta gamma");
        e.doc_home();
        for _ in 0..5 {
            e.move_right();
        }
        assert_eq!(e.cursor(), (0, 5));
        e.delete_word_right();
        assert_eq!(e.text(), "alpha gamma");
        assert_eq!(e.cursor(), (0, 5));
    }

    #[test]
    fn ctrl_delete_at_the_end_of_a_line_joins_the_next_line() {
        let mut e = Editor::from_text("ab\ncd");
        e.move_up();
        e.end();
        e.delete_word_right();
        assert_eq!(e.text(), "abcd");
        assert_eq!(e.cursor(), (0, 2));

        // A lone line has nothing to join and stays put.
        let mut e = Editor::from_text("solo");
        e.delete_word_right();
        assert_eq!(e.text(), "solo");
    }

    #[test]
    fn ctrl_k_kills_to_the_end_then_the_next_press_joins_the_line() {
        let mut e = Editor::from_text("hello world\nsecond");
        e.move_up();
        assert_eq!(e.cursor(), (0, 6));
        e.kill_to_end_of_line();
        assert_eq!(e.text(), "hello \nsecond");
        assert_eq!(e.cursor(), (0, 6));
        e.kill_to_end_of_line();
        assert_eq!(e.text(), "hello second");
    }

    #[test]
    fn vertical_moves_restore_the_preferred_column_through_a_short_line() {
        let mut e = Editor::from_text("long\nx\nlong");
        e.doc_home();
        e.move_right();
        e.move_right();
        assert_eq!(e.cursor(), (0, 2));
        e.move_down();
        assert_eq!(e.cursor(), (1, 1), "the short line clamps the cursor");
        e.move_down();
        assert_eq!(
            e.cursor(),
            (2, 2),
            "the column the run started in comes back"
        );
    }

    #[test]
    fn shift_enter_continues_an_unordered_markdown_list() {
        let mut e = Editor::from_text("- item");
        e.insert_newline();
        assert_eq!(e.text(), "- item\n- ");
        assert_eq!(e.cursor(), (1, 2));
    }

    #[test]
    fn shift_enter_increments_an_ordered_markdown_list() {
        let mut e = Editor::from_text("3. step");
        e.insert_newline();
        assert_eq!(e.text(), "3. step\n4. ");
        assert_eq!(e.cursor(), (1, 3));
    }

    #[test]
    fn shift_enter_continues_an_ordered_list_across_a_digit_boundary() {
        let mut e = Editor::from_text("9. step");
        e.insert_newline();
        assert_eq!(e.text(), "9. step\n10. ");
        assert_eq!(e.cursor(), (1, 4));
    }

    #[test]
    fn shift_enter_keeps_a_nested_markdown_list_indented() {
        let mut e = Editor::from_text("  * nested");
        e.insert_newline();
        assert_eq!(e.text(), "  * nested\n  * ");
        assert_eq!(e.cursor(), (1, 4));
    }

    #[test]
    fn shift_enter_on_an_empty_item_ends_the_markdown_list() {
        let mut e = Editor::from_text("- ");
        e.insert_newline();
        assert_eq!(e.text(), "- \n");
        assert_eq!(e.line(1), Some(""));
        assert_eq!(e.cursor(), (1, 0));
    }
}
