//! `rio-vt` state for one surface: feed PTY bytes, resize, and snapshot the visible grid.

use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::grid::Scroll;
use rio_vt::crosswords::grid::row::Row;
use rio_vt::crosswords::pos::Column;
use rio_vt::crosswords::square::{Extras, Square, Wide};
use rio_vt::crosswords::style::Style;
use std::sync::{Arc, Mutex};

use rio_vt::crosswords::{Crosswords, CrosswordsSize, Mode};
use rio_vt::event::{EventListener, RioEvent, TerminalDamage, WindowId};
use rio_vt::performer::handler::Processor;
use rustc_hash::FxHashMap;

/// Replies the terminal owes the application: device attributes, keyboard queries, and the
/// like. They are collected during parsing and written back to the PTY after each chunk.
#[derive(Clone, Default)]
pub struct EventBus {
    outgoing: Arc<Mutex<Vec<u8>>>,
}

impl EventBus {
    pub fn take(&self) -> Vec<u8> {
        std::mem::take(
            &mut *self
                .outgoing
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

impl EventListener for EventBus {
    fn send_event(&self, event: RioEvent, _window: WindowId) {
        if let RioEvent::PtyWrite(_, text) = event {
            self.outgoing
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .extend_from_slice(text.as_bytes());
        }
    }
}

/// One visible cell: the character, its wide state, and the resolved style.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub ch: char,
    pub wide: Wide,
    pub style: Style,
}

/// The visible grid plus cursor state at the moment it was taken.
#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    pub columns: usize,
    pub lines: usize,
    pub cells: Vec<Cell>,
    pub cursor_line: usize,
    pub cursor_column: usize,
    pub cursor_visible: bool,
    pub alternate_screen: bool,
}

impl Screen {
    pub fn cell(&self, line: usize, column: usize) -> Option<&Cell> {
        if line >= self.lines || column >= self.columns {
            return None;
        }
        self.cells.get(line * self.columns + column)
    }

    pub fn row_text(&self, line: usize) -> String {
        if line >= self.lines {
            return String::new();
        }
        let start = line * self.columns;
        self.cells[start..start + self.columns]
            .iter()
            .map(|cell| cell.ch)
            .collect()
    }

    pub fn text(&self) -> String {
        (0..self.lines)
            .map(|line| self.row_text(line).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub struct Terminal {
    term: Crosswords<EventBus>,
    events: EventBus,
    parser: Processor,
    rows: Vec<Row<Square>>,
    styles: Vec<Vec<Style>>,
    extras: FxHashMap<u16, Extras>,
    columns: usize,
    lines: usize,
}

impl Terminal {
    pub fn new(columns: usize, lines: usize, scrollback: usize) -> Self {
        let columns = columns.max(1);
        let lines = lines.max(1);
        let size = CrosswordsSize::new(columns, lines);
        let events = EventBus::default();
        let term = Crosswords::new(
            size,
            CursorShape::Block,
            events.clone(),
            WindowId::from(0),
            0,
            scrollback,
        );
        Self {
            term,
            events,
            parser: Processor::default(),
            rows: Vec::new(),
            styles: Vec::new(),
            extras: FxHashMap::default(),
            columns,
            lines,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    pub fn take_responses(&self) -> Vec<u8> {
        self.events.take()
    }

    pub fn resize(&mut self, columns: usize, lines: usize) {
        self.columns = columns.max(1);
        self.lines = lines.max(1);
        self.term
            .resize(CrosswordsSize::new(self.columns, self.lines));
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn lines(&self) -> usize {
        self.lines
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(Mode::BRACKETED_PASTE)
    }

    pub fn alternate_screen(&self) -> bool {
        self.term.mode().contains(Mode::ALT_SCREEN)
    }

    pub fn scroll_display(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn screen(&mut self) -> Screen {
        self.term.snapshot_visible(
            &TerminalDamage::Full,
            &mut self.rows,
            &mut self.styles,
            &mut self.extras,
        );
        let cursor = self.term.cursor();
        let mut cells = Vec::with_capacity(self.rows.len() * self.columns);
        for (line, row) in self.rows.iter().enumerate() {
            for column in 0..self.columns {
                let square = row[Column(column)];
                let style = self
                    .styles
                    .get(line)
                    .and_then(|styles| styles.get(column))
                    .copied()
                    .unwrap_or_default();
                cells.push(Cell {
                    ch: match square.c() {
                        '\0' => ' ',
                        character => character,
                    },
                    wide: square.wide(),
                    style,
                });
            }
        }
        Screen {
            columns: self.columns,
            lines: self.rows.len(),
            cells,
            cursor_line: cursor.pos.row.0.max(0) as usize,
            cursor_column: cursor.pos.col.0,
            cursor_visible: cursor.content != CursorShape::Hidden,
            alternate_screen: self.alternate_screen(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_lands_in_the_grid_and_the_cursor_follows() {
        let mut term = Terminal::new(20, 4, 100);
        term.feed(b"hello");
        let screen = term.screen();
        assert_eq!(screen.row_text(0).trim_end(), "hello");
        assert_eq!((screen.cursor_line, screen.cursor_column), (0, 5));
        assert!(screen.cursor_visible);
    }

    #[test]
    fn sgr_color_changes_the_cell_style() {
        let mut term = Terminal::new(20, 4, 100);
        term.feed(b"\x1b[31mR\x1b[0m");
        let screen = term.screen();
        let cell = screen.cell(0, 0).expect("cell");
        assert_eq!(cell.ch, 'R');
        assert_ne!(cell.style.fg, Style::default().fg);
    }

    #[test]
    fn alternate_screen_replaces_the_primary_grid() {
        let mut term = Terminal::new(20, 4, 100);
        term.feed(b"primary\x1b[?1049h\x1b[HALT");
        let screen = term.screen();
        assert!(screen.alternate_screen);
        assert_eq!(screen.row_text(0).trim_end(), "ALT");
    }

    #[test]
    fn resizing_updates_the_visible_dimensions() {
        let mut term = Terminal::new(20, 4, 100);
        term.resize(10, 6);
        let screen = term.screen();
        assert_eq!(screen.columns, 10);
        assert_eq!(screen.lines, 6);
    }

    #[test]
    fn device_queries_get_a_reply_for_the_pty() {
        let mut term = Terminal::new(20, 4, 0);
        term.feed(b"\x1b[c");
        let responses = term.take_responses();
        assert!(!responses.is_empty(), "DA1 must be answered");
        assert!(term.take_responses().is_empty(), "replies are drained once");
    }

    #[test]
    fn bracketed_paste_mode_is_visible_to_the_input_layer() {
        let mut term = Terminal::new(20, 4, 100);
        assert!(!term.bracketed_paste());
        term.feed(b"\x1b[?2004h");
        assert!(term.bracketed_paste());
        term.feed(b"\x1b[?2004l");
        assert!(!term.bracketed_paste());
    }
}
