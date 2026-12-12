use gpui::{div, prelude::*, px};

use crate::theme::Theme;

/// Read-only tool-output box, after Hermes' `terminal-output.tsx` primitive:
/// monospace, non-wrapping, capped height, both scroll directions. This is
/// tool *output* (already received over the wire) — never a live shell.
pub fn terminal_output(id: gpui::ElementId, text: &str, theme: &Theme) -> impl IntoElement {
    terminal_output_h(id, text, theme, 112.0)
}

pub fn terminal_output_h(
    id: gpui::ElementId,
    text: &str,
    theme: &Theme,
    height: f32,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(height))
        .w_full()
        .overflow_y_scroll()
        .overflow_x_scroll()
        .rounded_md()
        .bg(theme.muted())
        .p_2()
        .child(
            div()
                .whitespace_nowrap()
                .font_family("monospace")
                .text_size(px(11.0))
                .line_height(px(15.0))
                .text_color(theme.muted_foreground())
                .child(text.to_owned()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::cap_output;

    #[test]
    fn caps_huge_output() {
        let huge = "x".repeat(70_000);
        let capped = cap_output(&huge);
        assert!(capped.chars().count() <= 65_536 + 32);
        assert!(capped.ends_with("(output truncated)"));
    }

    #[test]
    fn theme_has_muted() {
        let theme = Theme::new("midnight", crate::theme::ColorMode::Dark, true);
        let _ = terminal_output("t".into(), "hi", &theme);
    }
}
