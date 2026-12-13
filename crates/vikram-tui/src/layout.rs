//! Responsive geometry.
//!
//! The four approved regions map onto the terminal's actual size. The input grows with its
//! content, the BOTS panel collapses before it can squeeze the conversation, and very short
//! terminals drop decoration rather than rows of content.

use ratatui::layout::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regions {
    pub tabs: Rect,
    pub main: Rect,
    pub conversation: Rect,
    /// `None` when the panel is collapsed or no teams.
    pub hive: Option<Rect>,
    /// `None` when the panel is collapsed or no bots.
    pub bots: Option<Rect>,
    /// The session details column (context, MCP, token usage). `None` on the landing screen,
    /// when panels are hidden, or when hive/bots already own the column.
    pub details: Option<Rect>,
    /// One line of feedback directly above the input. `None` when nothing is happening.
    pub notice: Option<Rect>,
    pub input: Rect,
    pub status: Rect,
    pub shortcuts: Option<Rect>,
    pub compact: bool,
}

pub const BOTS_MIN_WIDTH: u16 = 88;
pub const BOTS_COLLAPSE_HEIGHT: u16 = 16;

pub fn bots_width(total: u16) -> u16 {
    (total / 3).clamp(24, 40)
}

/// Operator layout preferences. The defaults are the focus screen: one column, the way a
/// conversation is read.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LayoutPrefs {
    pub preset: String,
    /// `right`, `left` or `hidden`.
    pub panels: String,
    pub tabs: bool,
    pub status: bool,
    pub shortcuts: bool,
    /// `comfortable` or `compact`.
    pub density: String,
}

impl Default for LayoutPrefs {
    fn default() -> Self {
        Self {
            preset: "focus".into(),
            // Single column by default, the way OpenCode draws a session: the transcript and the
            // composer own the screen, and the details panel is one `/layout` away. A permanent
            // sidebar on a 120-column terminal costs a third of every answer.
            panels: "hidden".into(),
            tabs: true,
            status: true,
            shortcuts: false,
            density: "comfortable".into(),
        }
    }
}

impl LayoutPrefs {
    pub const PRESETS: &'static [&'static str] =
        &["classic", "focus", "left", "minimal", "zen", "compact"];

    pub fn for_preset(name: &str) -> Option<Self> {
        let mut prefs = Self {
            preset: name.to_owned(),
            ..Self::default()
        };
        match name {
            "classic" => prefs.panels = "right".into(),
            "focus" => prefs.panels = "hidden".into(),
            "left" => prefs.panels = "left".into(),
            "minimal" => {
                prefs.panels = "hidden".into();
                prefs.status = false;
                prefs.shortcuts = false;
            }
            "zen" => {
                prefs.panels = "hidden".into();
                prefs.tabs = false;
                prefs.status = false;
                prefs.shortcuts = false;
                prefs.density = "compact".into();
            }
            "compact" => prefs.density = "compact".into(),
            _ => return None,
        }
        Some(prefs)
    }

    pub fn compact(&self) -> bool {
        self.density == "compact"
    }

    /// Resolve the config section, falling back to the classic screen on an unknown preset.
    pub fn from_config(config: &vikram_runtime::config::LayoutConfig) -> Self {
        let mut prefs = Self::for_preset(&config.preset).unwrap_or_default();
        prefs.preset = config.preset.clone();
        if matches!(config.panels.as_str(), "right" | "left" | "hidden") {
            prefs.panels = config.panels.clone();
        }
        if matches!(config.density.as_str(), "comfortable" | "compact") {
            prefs.density = config.density.clone();
        }
        prefs.tabs = config.tabs;
        prefs.status = config.status;
        prefs.shortcuts = config.shortcuts;
        prefs
    }
}

pub fn layout(
    area: Rect,
    prefs: &LayoutPrefs,
    show_hive: bool,
    show_bots: bool,
    input_lines: usize,
    show_notice: bool,
) -> Regions {
    layout_with_details(
        area,
        prefs,
        show_hive,
        show_bots,
        false,
        input_lines,
        show_notice,
    )
}

pub fn layout_with_details(
    area: Rect,
    prefs: &LayoutPrefs,
    show_hive: bool,
    show_bots: bool,
    show_details: bool,
    input_lines: usize,
    show_notice: bool,
) -> Regions {
    let compact = area.height < BOTS_COLLAPSE_HEIGHT;
    let max_input: usize = if prefs.compact() { 8 } else { 14 };
    let input_height = (input_lines.max(1).saturating_add(3)).clamp(4, max_input) as u16;
    let tabs_height: u16 = u16::from(prefs.tabs);
    // The hint row is gone: the one action that matters is drawn in the status row. The pref is
    // kept for config compatibility, but a saved `shortcuts = true` no longer resurrects the row.
    let shortcuts_height: u16 = 0;
    let mut status_height: u16 = u16::from(prefs.status);
    // Very short terminals drop the status row before they drop the last conversation row: the
    // transcript is content, the bar is decoration.
    if area.height < tabs_height + input_height + status_height + shortcuts_height + 1 {
        status_height = 0;
    }
    let fixed = tabs_height + input_height + status_height + shortcuts_height;

    // The notice line is owed whenever the app has something to say, but it must never cost the
    // conversation its last rows: on a short terminal the message is what gets dropped.
    let show_notice = show_notice && area.height.saturating_sub(fixed + 1) >= 3;
    let fixed = fixed + u16::from(show_notice);

    let main_height = area.height.saturating_sub(fixed);
    let tabs = Rect::new(area.x, area.y, area.width, tabs_height);
    let main = Rect::new(
        area.x,
        area.y.saturating_add(tabs_height),
        area.width,
        main_height,
    );

    let show_details = show_details
        && prefs.panels != "hidden"
        && !show_hive
        && !show_bots
        && area.width >= 100
        && main_height >= 8;
    let panel_visible = prefs.panels != "hidden"
        && (show_hive || show_bots || show_details)
        && area.width >= BOTS_MIN_WIDTH
        && main_height >= 4;
    let (conversation, panel) = if panel_visible {
        let width = bots_width(area.width).min(area.width.saturating_sub(30));
        if prefs.panels == "left" {
            (
                Rect::new(
                    main.x + width,
                    main.y,
                    main.width.saturating_sub(width),
                    main.height,
                ),
                Some(Rect::new(main.x, main.y, width, main.height)),
            )
        } else {
            (
                Rect::new(
                    main.x,
                    main.y,
                    main.width.saturating_sub(width),
                    main.height,
                ),
                Some(Rect::new(
                    main.x + main.width.saturating_sub(width),
                    main.y,
                    width,
                    main.height,
                )),
            )
        }
    } else {
        (main, None)
    };
    // Split the column between hive and bots, or hand the whole column to the session details.
    let (hive, bots, details) = if let Some(p) = panel {
        if show_details {
            (None, None, Some(p))
        } else if show_hive && show_bots {
            let hive_height = (p.height / 2).max(3).min(p.height.saturating_sub(3));
            let bots_height = p.height.saturating_sub(hive_height);
            (
                Some(Rect::new(p.x, p.y, p.width, hive_height)),
                Some(Rect::new(p.x, p.y + hive_height, p.width, bots_height)),
                None,
            )
        } else if show_hive {
            (Some(p), None, None)
        } else if show_bots {
            (None, Some(p), None)
        } else {
            (None, None, None)
        }
    } else {
        (None, None, None)
    };

    let mut y = area.y + tabs_height + main_height;
    let notice = if show_notice {
        let rect = Rect::new(area.x, y, area.width, 1);
        y += 1;
        Some(rect)
    } else {
        None
    };
    let input = Rect::new(area.x, y, area.width, input_height);
    y += input_height;
    let status = Rect::new(area.x, y, area.width, status_height);
    y += status_height;
    let shortcuts = if shortcuts_height > 0 {
        Some(Rect::new(area.x, y, area.width, 1))
    } else {
        None
    };

    Regions {
        tabs,
        main,
        conversation,
        hive,
        bots,
        details,
        notice,
        input,
        status,
        shortcuts,
        compact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_terminal_shows_the_bots_panel() {
        let regions = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::for_preset("classic").unwrap(),
            true,
            true,
            1,
            false,
        );
        assert!(regions.bots.is_some());
        assert!(regions.details.is_none());
        let bots = regions.bots.unwrap();
        assert!(bots.width >= 24 && bots.width <= 40);
        assert_eq!(regions.conversation.width + bots.width, 120);
    }

    #[test]
    fn a_wide_session_gets_the_details_column() {
        let regions = layout_with_details(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::for_preset("classic").unwrap(),
            false,
            false,
            true,
            1,
            false,
        );
        let details = regions.details.expect("details");
        assert!(details.width >= 24 && details.width <= 40);
        assert_eq!(regions.conversation.width + details.width, 120);
        assert!(regions.hive.is_none());
        assert!(regions.bots.is_none());
    }

    #[test]
    fn a_narrow_terminal_collapses_bots_without_losing_the_conversation() {
        let regions = layout(
            Rect::new(0, 0, 70, 30),
            &LayoutPrefs::default(),
            true,
            true,
            1,
            false,
        );
        assert!(regions.bots.is_none());
        assert_eq!(regions.conversation.width, 70);
    }

    #[test]
    fn a_short_terminal_drops_the_shortcut_bar_but_keeps_the_input() {
        let regions = layout(
            Rect::new(0, 0, 100, 14),
            &LayoutPrefs::default(),
            true,
            true,
            1,
            false,
        );
        assert!(regions.compact);
        assert!(regions.shortcuts.is_none());
        assert!(regions.input.height >= 1);
        assert!(regions.conversation.height > 0);
    }

    #[test]
    fn the_notice_line_sits_directly_above_the_input() {
        let regions = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::default(),
            true,
            true,
            1,
            true,
        );
        let notice = regions.notice.expect("a notice was asked for");
        assert_eq!(notice.height, 1);
        assert_eq!(notice.y + 1, regions.input.y);
        assert_eq!(notice.width, 120);
        assert_eq!(
            regions.main.height,
            layout(
                Rect::new(0, 0, 120, 40),
                &LayoutPrefs::default(),
                true,
                true,
                1,
                false
            )
            .main
            .height
                - 1
        );
    }

    #[test]
    fn a_short_terminal_refuses_to_spend_a_row_on_the_notice() {
        let regions = layout(
            Rect::new(0, 0, 100, 6),
            &LayoutPrefs::default(),
            true,
            true,
            1,
            true,
        );
        assert!(regions.notice.is_none());
        assert!(regions.conversation.height >= 1);
    }

    #[test]
    fn the_regions_never_overlap_or_overflow() {
        for width in [40, 70, 88, 120, 200] {
            for height in [10, 14, 24, 50] {
                for show_notice in [false, true] {
                    let area = Rect::new(0, 0, width, height);
                    let r = layout(area, &LayoutPrefs::default(), true, true, 3, show_notice);
                    assert!(r.tabs.height <= area.height);
                    assert!(r.status.y >= r.input.y + r.input.height);
                    if let Some(notice) = r.notice {
                        assert!(notice.y + notice.height <= r.input.y);
                    }
                    if let Some(shortcuts) = r.shortcuts {
                        assert!(shortcuts.y + shortcuts.height <= area.height);
                    }
                }
            }
        }
    }

    #[test]
    fn input_grows_with_content_up_to_a_cap() {
        let one = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::default(),
            true,
            true,
            1,
            false,
        )
        .input
        .height;
        let five = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::default(),
            true,
            true,
            5,
            false,
        )
        .input
        .height;
        let fifty = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::default(),
            true,
            true,
            50,
            false,
        )
        .input
        .height;
        assert_eq!(one, 4);
        assert_eq!(five, 8);
        assert_eq!(fifty, 14);
    }

    #[test]
    fn a_paste_taller_than_u16_still_lands_on_the_input_cap() {
        let regions = layout(
            Rect::new(0, 0, 120, 40),
            &LayoutPrefs::default(),
            true,
            true,
            usize::MAX,
            false,
        );
        assert_eq!(regions.input.height, 14);
    }
}
