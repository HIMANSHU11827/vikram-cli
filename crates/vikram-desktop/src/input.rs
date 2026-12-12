use std::sync::Arc;

use gpui::{App, Context, FocusHandle, Focusable, KeyDownEvent, Window, div, prelude::*, px};

use crate::theme::Theme;

pub type SubmitHandler = Arc<dyn Fn(String) + Send + Sync>;

fn clamp_offset(content: &str, mut offset: usize) -> usize {
    if offset > content.len() {
        offset = content.len();
    }
    while offset > 0 && !content.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Start of the char before `offset` (0 at the start).
pub fn previous_boundary(content: &str, offset: usize) -> usize {
    let offset = clamp_offset(content, offset);
    content[..offset]
        .char_indices()
        .next_back()
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// End of the char at `offset` (`len` at the end).
pub fn next_boundary(content: &str, offset: usize) -> usize {
    let offset = clamp_offset(content, offset);
    content[offset..]
        .char_indices()
        .nth(1)
        .map(|(index, _)| offset + index)
        .unwrap_or(content.len())
}

/// Minimal multiline composer.
///
/// Editing arrives via `on_key_down` (`key_char` for printable text, named
/// keys for editing). Hermes-level IME composition needs the custom-element
/// input-handler path from GPUI's input example; that is tracked as a phase-2
/// item in docs/hermes-desktop-port.md. Enter submits, Shift+Enter newlines.
pub struct Composer {
    focus_handle: FocusHandle,
    content: String,
    cursor: usize,
    placeholder: String,
    on_submit: Option<SubmitHandler>,
    theme: Theme,
}

impl Composer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: String::new(),
            cursor: 0,
            placeholder: "What's on your mind?".to_owned(),
            on_submit: None,
            theme: Theme::new("midnight", crate::theme::ColorMode::Dark, true),
        }
    }

    pub fn set_on_submit(&mut self, handler: SubmitHandler) {
        self.on_submit = Some(handler);
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    pub fn set_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.content = text;
        self.cursor = self.content.len();
        cx.notify();
    }

    pub fn set_placeholder(&mut self, text: impl Into<String>) {
        self.placeholder = text.into();
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn clear(&mut self) {
        self.content.clear();
        self.cursor = 0;
    }

    fn clamp(&self, offset: usize) -> usize {
        clamp_offset(&self.content, offset)
    }

    fn insert(&mut self, text: &str) {
        let at = self.clamp(self.cursor);
        self.content.insert_str(at, text);
        self.cursor = at + text.len();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        previous_boundary(&self.content, offset)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        next_boundary(&self.content, offset)
    }

    fn submit(&mut self) {
        let text = self.content.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.clear();
        if let Some(handler) = &self.on_submit {
            handler(text);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = &keystroke.modifiers;
        match keystroke.key.as_str() {
            "backspace" => {
                let from = self.previous_boundary(self.cursor);
                if from != self.cursor {
                    self.content.replace_range(from..self.cursor, "");
                    self.cursor = from;
                }
            }
            "delete" => {
                let to = self.next_boundary(self.cursor);
                if to != self.cursor {
                    self.content.replace_range(self.cursor..to, "");
                }
            }
            "left" => self.cursor = self.previous_boundary(self.cursor),
            "right" => self.cursor = self.next_boundary(self.cursor),
            "home" => self.cursor = 0,
            "end" => self.cursor = self.content.len(),
            "enter" => {
                if modifiers.shift || modifiers.control || modifiers.platform {
                    self.insert("\n");
                } else {
                    self.submit();
                }
            }
            "tab" => self.insert("    "),
            _ => {
                if modifiers.control || modifiers.platform || modifiers.alt {
                    return;
                }
                if let Some(text) = &keystroke.key_char
                    && !text.is_empty()
                    && text.chars().all(|ch| !ch.is_control())
                {
                    self.insert(text);
                }
            }
        }
        cx.notify();
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Composer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let row = div()
            .key_context("Composer")
            .track_focus(&self.focus_handle(cx))
            .on_key_down(cx.listener(Self::on_key_down))
            .flex()
            .flex_col()
            .w_full()
            .text_size(px(14.0))
            .line_height(px(20.0));
        let mut row = row
            .rounded_md()
            .border_1()
            .border_color(theme.border())
            .bg(theme.input())
            .px_3()
            .py_2();

        if self.content.is_empty() {
            row = row.child(
                div()
                    .whitespace_nowrap()
                    .text_color(theme.muted_foreground())
                    .child(self.placeholder.clone()),
            );
        } else {
            let at = self.clamp(self.cursor);
            let (before, after) = self.content.split_at(at);
            row = row.child(
                div()
                    .text_color(theme.foreground())
                    .child(format!("{before}▌{after}")),
            );
        }
        row
    }
}

#[cfg(test)]
mod tests {
    use super::{next_boundary, previous_boundary};

    #[test]
    fn utf8_boundaries() {
        // "héllo": h=0..1, é=1..3, l=3..4 — backspace at 3 deletes only é.
        assert_eq!(previous_boundary("héllo", 3), 1);
        assert_eq!(next_boundary("héllo", 3), 4);
        assert_eq!(previous_boundary("abc", 0), 0);
        assert_eq!(next_boundary("abc", 0), 1);
        assert_eq!(previous_boundary("abc", 3), 2);
        assert_eq!(next_boundary("abc", 3), 3);
        // Mid-char offsets clamp down to the boundary first.
        assert_eq!(previous_boundary("héllo", 2), 0);
    }
}
