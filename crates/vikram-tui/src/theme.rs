//! Terminal palette and glyph set.
//!
//! Dark, minimal, orange accent. Every glyph that is not plain ASCII is exposed through the
//! `ascii` flag so a limited terminal degrades to a readable interface rather than boxes.

use ratatui::style::{Color, Modifier, Style};
use vikram_runtime::types::{BotState, NoticeLevel, RuntimeStatus, TurnState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub ascii: bool,
    pub accent: Color,
    pub accent_dim: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub border: Color,
    pub bg: Color,
    pub surface: Color,
    /// Band behind the operator's own words. Lighter than `surface`, because that one is a panel
    /// body and this one has to read as a strip of its own inside the transcript.
    pub prompt_band: Color,
    /// Body of a dialog: a step above `bg`, so an open panel reads as a surface laid over the
    /// transcript instead of a line drawn around it.
    pub panel: Color,
    /// Band behind the row the cursor is on. Far enough from `bg` to be seen on a terminal that
    /// rounds colour, which `surface` is not.
    pub selection: Color,
    pub ok: Color,
    pub warn: Color,
    pub error: Color,
    pub user: Color,
    pub tool: Color,
}

impl Theme {
    pub fn new(ascii: bool) -> Self {
        Self {
            ascii,
            ..Self::preset("vikram").unwrap_or_else(Self::default_dark)
        }
    }

    fn default_dark() -> Self {
        Self {
            ascii: false,
            accent: Color::Rgb(255, 138, 0),
            accent_dim: Color::Rgb(170, 92, 0),
            text: Color::Rgb(225, 228, 232),
            dim: Color::Rgb(150, 156, 165),
            faint: Color::Rgb(92, 99, 110),
            border: Color::Rgb(62, 68, 78),
            bg: Color::Rgb(35, 37, 40),
            surface: Color::Rgb(41, 43, 47),
            prompt_band: Color::Rgb(58, 61, 69),
            panel: Color::Rgb(35, 37, 40),
            selection: Color::Rgb(58, 60, 68),
            ok: Color::Rgb(120, 200, 140),
            warn: Color::Rgb(230, 190, 100),
            error: Color::Rgb(235, 110, 110),
            user: Color::Rgb(200, 210, 225),
            tool: Color::Rgb(130, 170, 210),
        }
    }

    /// Built-in themes. Names are the values `/theme <name>` and `theme.preset` accept.
    pub const PRESETS: &'static [&'static str] = &[
        "vikram", "midnight", "forest", "mono", "neon", "ocean", "rose", "solar",
    ];

    pub fn preset(name: &str) -> Option<Self> {
        let mut theme = Self::default_dark();
        let (accent, accent_dim, bg, surface) = match name {
            "vikram" => ((255, 138, 0), (170, 92, 0), (35, 37, 40), (41, 43, 47)),
            "midnight" => ((96, 165, 250), (59, 100, 170), (17, 20, 28), (24, 28, 38)),
            "forest" => ((110, 210, 150), (62, 130, 92), (18, 26, 22), (24, 34, 29)),
            "mono" => ((220, 220, 220), (130, 130, 130), (24, 24, 24), (32, 32, 32)),
            "neon" => ((255, 90, 200), (170, 50, 135), (20, 16, 28), (30, 22, 40)),
            "ocean" => ((80, 200, 220), (40, 130, 150), (14, 24, 32), (20, 32, 42)),
            "rose" => ((255, 140, 160), (180, 80, 105), (35, 24, 28), (44, 31, 36)),
            "solar" => ((255, 200, 80), (170, 130, 40), (30, 28, 20), (38, 36, 26)),
            _ => return None,
        };
        theme.accent = Color::Rgb(accent.0, accent.1, accent.2);
        theme.accent_dim = Color::Rgb(accent_dim.0, accent_dim.1, accent_dim.2);
        theme.bg = Color::Rgb(bg.0, bg.1, bg.2);
        theme.panel = theme.bg;
        theme.surface = Color::Rgb(surface.0, surface.1, surface.2);
        Some(theme)
    }

    pub fn from_preset(name: &str, ascii: bool) -> Option<Self> {
        Self::preset(name).map(|mut theme| {
            theme.ascii = ascii;
            theme
        })
    }

    /// Build the active theme: the configured preset, then every per-colour override that parses.
    pub fn from_config(config: &vikram_runtime::config::ThemeConfig, ascii: bool) -> Self {
        let mut theme = Self::preset(&config.preset).unwrap_or_else(Self::default_dark);
        theme.ascii = ascii;
        if let Some(colour) = hex(&config.background) {
            theme.bg = colour;
            theme.panel = colour;
        }
        macro_rules! over {
            ($field:ident, $value:expr) => {
                if let Some(colour) = hex($value) {
                    theme.$field = colour;
                }
            };
        }
        over!(accent, &config.accent);
        over!(text, &config.text);
        over!(dim, &config.dim);
        over!(faint, &config.faint);
        over!(border, &config.border);
        over!(surface, &config.surface);
        over!(prompt_band, &config.prompt_band);
        over!(selection, &config.selection);
        over!(ok, &config.ok);
        over!(warn, &config.warn);
        over!(error, &config.error);
        over!(user, &config.user);
        over!(tool, &config.tool);
        theme
    }

    /// of a dialog, because a panel is separated from the transcript by its frame, not by a
    /// different fill — one value keeps the two from drifting apart. Everything else the operator
    /// did not name stays as shipped.
    pub fn with_colours(mut self, background: Option<Color>, accent: Option<Color>) -> Self {
        if let Some(background) = background {
            self.bg = background;
            self.panel = background;
        }
        if let Some(accent) = accent {
            self.accent = accent;
        }
        self
    }

    pub fn title(&self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub fn body(&self) -> Style {
        Style::default().fg(self.text)
    }

    /// The fill behind the operator's own message. Derived from the window colour rather than read
    /// from the palette, so an operator colour still reads as a tint of their own background
    /// instead of a stripe from someone else's theme.
    pub fn band(&self) -> Color {
        const WHITE_TINT: f32 = 0.16;
        const BLACK_TINT: f32 = 0.03;
        let Color::Rgb(red, green, blue) = self.bg else {
            return Color::DarkGray;
        };
        let luminance =
            (0.299 * f32::from(red) + 0.587 * f32::from(green) + 0.114 * f32::from(blue)) / 255.0;
        let (target, amount) = if luminance < 0.5 {
            (255u8, WHITE_TINT)
        } else {
            (0u8, BLACK_TINT)
        };
        let mix = |channel: u8| {
            let channel = f32::from(channel);
            (channel + (f32::from(target) - channel) * amount).round() as u8
        };
        Color::Rgb(mix(red), mix(green), mix(blue))
    }

    /// The operator's own words. The band is the boundary, so the row needs no rule and no label.
    pub fn band_style(&self) -> Style {
        Style::default().bg(self.band()).fg(self.user)
    }

    pub fn secondary(&self) -> Style {
        Style::default().fg(self.dim)
    }

    pub fn muted(&self) -> Style {
        Style::default().fg(self.faint)
    }

    pub fn frame(&self) -> Style {
        Style::default().fg(self.border)
    }

    /// The body of a dialog. Every line a panel draws sits on this, so a stray line cannot punch a
    /// hole in the surface.
    pub fn dialog(&self) -> Style {
        Style::default().bg(self.panel)
    }

    /// The row the cursor is on. The band is the signal; colour alone is lost in a column of long
    /// names, and a terminal that quantises the palette can drop a subtle shade to nothing.
    pub fn selected(&self) -> Style {
        Style::default()
            .bg(self.selection)
            .fg(self.text)
            .add_modifier(Modifier::BOLD)
    }

    /// The one button look: the same filled band the open tab wears. Every control in the
    /// interface is drawn through this, so a thing you can press looks the same wherever it is.
    pub fn button(&self) -> Style {
        Style::default()
            .bg(self.selection)
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }

    pub fn status_style(&self, segment: StatusSegment) -> Style {
        match segment {
            StatusSegment::Accent => Style::default().fg(self.accent),
            StatusSegment::Value => Style::default().fg(self.text),
            StatusSegment::Label => Style::default().fg(self.faint),
        }
    }

    pub fn notice_style(&self, level: NoticeLevel) -> Style {
        match level {
            NoticeLevel::Info => Style::default().fg(self.dim),
            NoticeLevel::Warn => Style::default().fg(self.warn),
            NoticeLevel::Error => Style::default().fg(self.error),
        }
    }

    pub fn agent_style(&self, state: BotState) -> Style {
        match state {
            BotState::Running | BotState::Thinking | BotState::Waiting => {
                Style::default().fg(self.accent)
            }
            BotState::Completed => Style::default().fg(self.ok),
            BotState::Failed => Style::default().fg(self.error),
            BotState::Paused => Style::default().fg(self.warn),
            _ => Style::default().fg(self.faint),
        }
    }

    pub fn runtime_style(&self, status: &RuntimeStatus) -> Style {
        match status {
            RuntimeStatus::Active => Style::default().fg(self.accent),
            RuntimeStatus::Idle => Style::default().fg(self.dim),
            RuntimeStatus::Initializing => Style::default().fg(self.warn),
            RuntimeStatus::Stopping => Style::default().fg(self.warn),
            RuntimeStatus::Error(_) => Style::default().fg(self.error),
        }
    }

    /// The style for what the session is doing. How the last turn *went* is not here: the state
    /// cannot carry it, so a view that wants to colour a failed turn reads
    /// `SessionView::outcome` (the typed verdict) beside this.
    pub fn turn_style(&self, turn: TurnState) -> Style {
        match turn {
            TurnState::Idle => Style::default().fg(self.dim),
            TurnState::Streaming | TurnState::Tooling => Style::default().fg(self.accent),
            TurnState::WaitingApproval => Style::default().fg(self.warn),
        }
    }

    // ---- glyphs ---------------------------------------------------------

    pub fn filled_dot(&self) -> &'static str {
        if self.ascii { "*" } else { "●" }
    }

    pub fn hollow_dot(&self) -> &'static str {
        if self.ascii { "o" } else { "○" }
    }

    pub fn prompt(&self) -> &'static str {
        if self.ascii { ">" } else { "❯" }
    }

    pub fn separator(&self) -> &'static str {
        if self.ascii { "-" } else { "─" }
    }

    pub fn assistant_marker(&self) -> &'static str {
        if self.ascii { "*" } else { "✻" }
    }

    pub fn prompt_border(&self) -> &'static str {
        if self.ascii { "#" } else { "░" }
    }

    pub fn bullet(&self) -> &'static str {
        if self.ascii { "*" } else { "·" }
    }

    pub fn model_glyph(&self) -> &'static str {
        if self.ascii { "@" } else { "☤" }
    }

    pub fn tasks_glyph(&self) -> &'static str {
        if self.ascii { "B" } else { "⏵" }
    }

    pub fn mcp_glyph(&self) -> &'static str {
        if self.ascii { "M" } else { "⌘" }
    }

    pub fn plugins_glyph(&self) -> &'static str {
        if self.ascii { "P" } else { "⧉" }
    }

    pub fn subagents_glyph(&self) -> &'static str {
        if self.ascii { "<>" } else { "◇" }
    }

    pub fn check(&self) -> &'static str {
        if self.ascii { "ok" } else { "✓" }
    }

    pub fn cross(&self) -> &'static str {
        if self.ascii { "!!" } else { "✕" }
    }

    pub fn dash(&self) -> &'static str {
        if self.ascii { "-" } else { "│" }
    }

    pub fn chevron(&self) -> &'static str {
        if self.ascii { ">" } else { "›" }
    }

    /// Opens VIKRAM's own words. The spinner never draws it: a frozen answer wearing a spinner
    /// frame would read as a stalled animation.
    pub fn speaker(&self) -> &'static str {
        if self.ascii { "*" } else { "✻" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusSegment {
    Accent,
    Value,
    Label,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_colours_replace_the_window_and_the_accent_and_nothing_else() {
        let shipped = Theme::new(false);
        let themed =
            shipped.with_colours(Some(Color::Rgb(27, 28, 31)), Some(Color::Rgb(77, 163, 255)));
        assert_eq!(themed.bg, Color::Rgb(27, 28, 31));
        assert_eq!(themed.panel, Color::Rgb(27, 28, 31));
        assert_eq!(themed.accent, Color::Rgb(77, 163, 255));
        assert_eq!(themed.border, shipped.border);
        assert_eq!(themed.selection, shipped.selection);
        assert_eq!(themed.text, shipped.text);
    }

    #[test]
    fn ascii_mode_never_emits_wide_unicode_glyphs() {
        let theme = Theme::new(true);
        for glyph in [
            theme.filled_dot(),
            theme.hollow_dot(),
            theme.prompt(),
            theme.separator(),
            theme.assistant_marker(),
            theme.prompt_border(),
            theme.model_glyph(),
            theme.subagents_glyph(),
            theme.dash(),
        ] {
            assert!(glyph.is_ascii(), "`{glyph}` is not ascii");
        }
    }

    #[test]
    fn unicode_mode_uses_the_approved_glyphs() {
        let theme = Theme::new(false);
        assert_eq!(theme.filled_dot(), "●");
        assert_eq!(theme.hollow_dot(), "○");
        assert_eq!(theme.subagents_glyph(), "◇");
        assert_eq!(theme.prompt(), "❯");
    }
}

fn hex(value: &str) -> Option<Color> {
    let value = value.trim().trim_start_matches('#');
    if value.len() != 6 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |at: usize| u8::from_str_radix(&value[at..at + 2], 16).ok();
    Some(Color::Rgb(byte(0)?, byte(2)?, byte(4)?))
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod theme_preset_tests {
    use super::*;

    #[test]
    fn every_advertised_preset_resolves_and_they_are_distinct() {
        for name in Theme::PRESETS {
            assert!(
                Theme::from_preset(name, false).is_some(),
                "advertised preset `{name}` must resolve"
            );
        }
        assert_ne!(
            Theme::preset("midnight").unwrap().accent,
            Theme::preset("forest").unwrap().accent
        );
        assert!(Theme::from_preset("no-such-theme", false).is_none());
    }
}
