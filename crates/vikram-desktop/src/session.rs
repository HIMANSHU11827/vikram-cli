//! A PTY child and the terminal state fed by it.

use portable_pty::CommandBuilder;

use crate::input::{Key, Modifiers, MouseAction, MouseButton, encode_key, encode_mouse};
use crate::pty::Pty;
use crate::term::{Screen, Terminal};

pub struct Session {
    pty: Pty,
    terminal: Terminal,
}

impl Session {
    pub fn spawn(
        command: CommandBuilder,
        columns: u16,
        lines: u16,
        scrollback: usize,
    ) -> Result<Self, String> {
        let pty = Pty::spawn(command, columns, lines)?;
        let terminal = Terminal::new(columns as usize, lines as usize, scrollback);
        Ok(Self { pty, terminal })
    }

    pub fn pump(&mut self) -> usize {
        let chunks = self.pty.drain();
        let mut bytes = 0;
        for chunk in chunks {
            bytes += chunk.len();
            self.terminal.feed(&chunk);
            let responses = self.terminal.take_responses();
            if !responses.is_empty() {
                let _ = self.pty.write(&responses);
            }
        }
        bytes
    }

    pub fn screen(&mut self) -> Screen {
        self.terminal.screen()
    }

    pub fn send_key(&self, key: Key, modifiers: Modifiers) -> Result<(), String> {
        self.pty.write(&encode_key(key, modifiers))
    }

    pub fn send_text(&self, text: &str) -> Result<(), String> {
        self.pty.write(text.as_bytes())
    }

    pub fn paste(&self, text: &str) -> Result<(), String> {
        self.pty.write(&crate::input::encode_paste(
            text,
            self.terminal.bracketed_paste(),
        ))
    }

    pub fn send_mouse(
        &self,
        button: MouseButton,
        action: MouseAction,
        line: usize,
        column: usize,
        modifiers: Modifiers,
    ) -> Result<(), String> {
        self.pty
            .write(&encode_mouse(button, action, line, column, modifiers))
    }

    pub fn resize(&mut self, columns: u16, lines: u16) -> Result<(), String> {
        self.pty.resize(columns, lines)?;
        self.terminal.resize(columns as usize, lines as usize);
        Ok(())
    }

    pub fn scroll_display(&mut self, lines: i32) {
        self.terminal.scroll_display(lines);
    }

    pub fn alive(&self) -> bool {
        self.pty.alive()
    }

    pub fn kill(&self) {
        self.pty.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[cfg(unix)]
    fn a_pty_child_feeds_the_grid() {
        let mut command = CommandBuilder::new("sh");
        command.arg("-c");
        command.arg("printf 'hi from the pty'");
        let mut session = Session::spawn(command, 40, 6, 100).expect("session");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            session.pump();
            if session.screen().text().contains("hi from the pty") {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "child output never reached the grid: {:?}",
            session.screen().text()
        );
    }
}
