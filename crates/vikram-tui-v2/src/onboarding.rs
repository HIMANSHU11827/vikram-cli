//! First-run workspace confinement onboarding TUI.

use crate::render::{fill_rect, render_half_block_logo, wrap_text};
use crate::theme::{ThemeName, ThemePalette};
use crossterm::event::{self, Event as CrosstermEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use std::io::{self, stdout};

const OPTION_COUNT: usize = 3;
const CARD_MAX_WIDTH: u16 = 76;
const PANEL_BORDER: Color = Color::Rgb(0x23, 0x28, 0x3b);

/// Workspace confinement mode selected during first-run onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinementOption {
    Sandbox,
    Docker,
    None,
}

impl ConfinementOption {
    fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Sandbox,
            1 => Self::Docker,
            _ => Self::None,
        }
    }
}

/// Interactive state for the first-run confinement onboarding screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnboardingState {
    pub selected: usize,
    pub docker_available: bool,
}

impl OnboardingState {
    /// Process a single key press and return:
    /// - `None` if onboarding should continue,
    /// - `Some(Some(option))` if the user confirmed a choice,
    /// - `Some(None)` if the user cancelled (`Esc` / `q`).
    pub fn handle_onboarding_key(&mut self, code: KeyCode) -> Option<Option<ConfinementOption>> {
        match code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => {
                let current = self.selected.min(OPTION_COUNT - 1);
                self.selected = (current + OPTION_COUNT - 1) % OPTION_COUNT;
                None
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') | KeyCode::Tab => {
                let current = self.selected.min(OPTION_COUNT - 1);
                self.selected = (current + 1) % OPTION_COUNT;
                None
            }
            KeyCode::Char('1') | KeyCode::Char('s') | KeyCode::Char('S') => {
                self.selected = 0;
                Some(Some(ConfinementOption::Sandbox))
            }
            KeyCode::Char('2') | KeyCode::Char('d') | KeyCode::Char('D') => {
                self.selected = 1;
                Some(Some(ConfinementOption::Docker))
            }
            KeyCode::Char('3') | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.selected = 2;
                Some(Some(ConfinementOption::None))
            }
            KeyCode::Enter => Some(Some(ConfinementOption::from_index(self.selected))),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => Some(None),
            _ => None,
        }
    }
}

struct OptionSpec<'a> {
    key_hint: &'a str,
    title: &'a str,
    pill: &'a str,
    pill_color: Color,
    description: &'a str,
    risk_note: Option<&'a str>,
}

/// Render the first-run confinement onboarding screen into `area`.
pub fn render_onboarding(frame: &mut Frame, area: Rect, state: &OnboardingState) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let theme = ThemePalette::for_theme(ThemeName::OpenCodeV2Dark);
    fill_rect(
        frame,
        area,
        Style::default().fg(theme.text).bg(theme.bg_base),
    );

    let card_width = area
        .width
        .saturating_sub(4)
        .min(CARD_MAX_WIDTH)
        .max(area.width.min(40));
    let card_x = area.x + area.width.saturating_sub(card_width) / 2;
    let inner_width = card_width.saturating_sub(4) as usize;
    let desc_width = inner_width.saturating_sub(5).max(16);

    let specs = build_option_specs(state, &theme);
    let selected = state.selected.min(OPTION_COUNT - 1);

    let mut option_heights = [0u16; OPTION_COUNT];
    let mut card_inner_height = 0u16;
    for (idx, spec) in specs.iter().enumerate() {
        let desc_lines = wrap_text(spec.description, desc_width).len() as u16;
        let risk_lines = if idx == selected && spec.risk_note.is_some() {
            1
        } else {
            0
        };
        let row_h = 1 + desc_lines + risk_lines;
        option_heights[idx] = row_h;
        card_inner_height += row_h;
        if idx + 1 < OPTION_COUNT {
            card_inner_height += 1;
        }
    }

    // 2 border rows + 2 vertical padding rows inside the card.
    let card_height = (card_inner_height + 4).min(area.height.saturating_sub(4).max(6));
    let show_logo = area.height >= card_height + 9;
    let logo_height = if show_logo { 3u16 } else { 0u16 };
    let logo_gap = if show_logo { 1u16 } else { 0u16 };
    let subtitle_height = 1u16;
    let subtitle_gap = 1u16;
    let footer_gap = 1u16;
    let footer_height = 2u16;

    let total_height = logo_height
        + logo_gap
        + subtitle_height
        + subtitle_gap
        + card_height
        + footer_gap
        + footer_height;

    let mut y = area.y + area.height.saturating_sub(total_height) / 2;

    if show_logo {
        let logo_area = Rect {
            x: area.x,
            y,
            width: area.width,
            height: logo_height,
        };
        render_half_block_logo(frame, logo_area, &theme);
        y += logo_height + logo_gap;
    }

    if y < area.y + area.height {
        let subtitle_area = Rect {
            x: card_x,
            y,
            width: card_width,
            height: 1,
        };
        let os_badge = format!("bwrap · {}", std::env::consts::OS);
        let subtitle = Line::from(vec![
            Span::styled(
                "First-run workspace confinement",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ", Style::default()),
            Span::styled(
                format!("[{os_badge}]"),
                Style::default().fg(theme.primary).bg(theme.bg_element),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(subtitle)
                .alignment(Alignment::Center)
                .style(Style::default().bg(theme.bg_base)),
            subtitle_area,
        );
        y += subtitle_height + subtitle_gap;
    }

    let card_area = Rect {
        x: card_x,
        y: y.min(area.y + area.height.saturating_sub(card_height)),
        width: card_width,
        height: card_height.min(area.y + area.height - y.min(area.y + area.height)),
    };

    let card_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(PANEL_BORDER).bg(theme.bg_panel))
        .style(Style::default().bg(theme.bg_panel));
    let card_inner = card_block.inner(card_area);
    frame.render_widget(card_block, card_area);

    if card_inner.height >= 3 && card_inner.width >= 10 {
        let mut row_y = card_inner.y + 1;
        let max_y = card_inner.y + card_inner.height.saturating_sub(1);

        for (idx, spec) in specs.iter().enumerate() {
            if row_y >= max_y {
                break;
            }
            let is_selected = idx == selected;
            let row_bg = if is_selected {
                theme.action_focused_bg
            } else {
                theme.bg_panel
            };
            let accent_fg = if is_selected {
                if idx == 2 {
                    theme.warning
                } else {
                    theme.primary
                }
            } else {
                theme.bg_panel
            };
            let row_h = option_heights[idx].min(max_y.saturating_sub(row_y));
            let row_area = Rect {
                x: card_inner.x + 1,
                y: row_y,
                width: card_inner.width.saturating_sub(2),
                height: row_h,
            };
            fill_rect(frame, row_area, Style::default().bg(row_bg));

            let mut lines = Vec::with_capacity(row_h as usize);
            let gutter = if is_selected { "┃ " } else { "  " };
            let marker = if is_selected { "▸ " } else { "  " };
            let title_style = if is_selected {
                Style::default()
                    .fg(theme.text)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text).bg(row_bg)
            };

            lines.push(Line::from(vec![
                Span::styled(gutter, Style::default().fg(accent_fg).bg(row_bg)),
                Span::styled(
                    marker,
                    Style::default()
                        .fg(if is_selected {
                            accent_fg
                        } else {
                            theme.text_muted
                        })
                        .bg(row_bg),
                ),
                Span::styled(
                    format!("{} ", spec.key_hint),
                    Style::default().fg(theme.text_muted).bg(row_bg),
                ),
                Span::styled(spec.title, title_style),
                Span::styled("  ", Style::default().bg(row_bg)),
                Span::styled(
                    format!("[{}]", spec.pill),
                    Style::default().fg(spec.pill_color).bg(row_bg),
                ),
            ]));

            for desc_line in wrap_text(spec.description, desc_width) {
                lines.push(Line::from(vec![
                    Span::styled(gutter, Style::default().fg(accent_fg).bg(row_bg)),
                    Span::styled(
                        format!("    {desc_line}"),
                        Style::default().fg(theme.text_muted).bg(row_bg),
                    ),
                ]));
            }

            if is_selected && let Some(risk) = spec.risk_note {
                lines.push(Line::from(vec![
                    Span::styled(gutter, Style::default().fg(accent_fg).bg(row_bg)),
                    Span::styled(
                        format!("    ! {risk}"),
                        Style::default().fg(theme.error).bg(row_bg),
                    ),
                ]));
            }

            frame.render_widget(Paragraph::new(lines), row_area);
            row_y += row_h + 1;
        }
    }

    let footer_y = card_area.y + card_area.height + footer_gap;
    if footer_y < area.y + area.height {
        let avail_h = (area.y + area.height - footer_y).min(footer_height);
        let footer_area = Rect {
            x: card_x,
            y: footer_y,
            width: card_width,
            height: avail_h,
        };
        let footer_lines = vec![
            Line::from(Span::styled(
                "↑/↓ select · 1-3 quick pick · Enter confirm · Esc cancel",
                Style::default().fg(theme.text_muted),
            )),
            Line::from(Span::styled(
                "Change anytime: vikram config set confinement <mode>",
                Style::default().fg(theme.text_muted),
            )),
        ];
        frame.render_widget(
            Paragraph::new(footer_lines)
                .alignment(Alignment::Center)
                .style(Style::default().bg(theme.bg_base)),
            footer_area,
        );
    }
}

fn build_option_specs<'a>(
    state: &OnboardingState,
    theme: &ThemePalette,
) -> [OptionSpec<'a>; OPTION_COUNT] {
    let (docker_pill, docker_color) = if state.docker_available {
        ("ready", theme.accent)
    } else {
        ("unavailable", theme.text_muted)
    };

    [
        OptionSpec {
            key_hint: "1",
            title: "Sandbox",
            pill: "recommended",
            pill_color: theme.accent,
            description: "Kernel-enforced workspace isolation via bubblewrap (bwrap). Read-only host, network off by default.",
            risk_note: None,
        },
        OptionSpec {
            key_hint: "2",
            title: "Docker",
            pill: docker_pill,
            pill_color: docker_color,
            description: "Isolated container rootfs, dropped capabilities, no host Docker socket.",
            risk_note: None,
        },
        OptionSpec {
            key_hint: "3",
            title: "None",
            pill: "unconfined",
            pill_color: theme.warning,
            description: "Full user privileges (~/.ssh, cloud credentials, entire filesystem).",
            risk_note: Some("Agent commands run directly as your user with no isolation."),
        },
    ]
}

struct OnboardingTerminalGuard;

impl OnboardingTerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self)
    }
}

impl Drop for OnboardingTerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

/// Run the interactive first-run confinement onboarding TUI and return the chosen mode,
/// or `None` if the user cancelled (`Esc`, `q`, or `Ctrl+C`).
pub fn run_confinement_onboarding_tui(
    docker_available: bool,
) -> io::Result<Option<ConfinementOption>> {
    let _guard = OnboardingTerminalGuard::enter()?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut state = OnboardingState {
        selected: 0,
        docker_available,
    };

    loop {
        terminal.draw(|frame| render_onboarding(frame, frame.area(), &state))?;

        match event::read()? {
            CrosstermEvent::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                {
                    return Ok(None);
                }
                if let Some(choice) = state.handle_onboarding_key(key.code) {
                    return Ok(choice);
                }
            }
            CrosstermEvent::Resize(_, _) => {}
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn render_onboarding_100x32_shows_all_options_and_hints() {
        let backend = TestBackend::new(100, 32);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let state = OnboardingState::default();

        terminal
            .draw(|frame| render_onboarding(frame, frame.area(), &state))
            .expect("draw onboarding 100x32");

        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("First-run workspace confinement"));
        assert!(rendered.contains("Sandbox"));
        assert!(rendered.contains("recommended"));
        assert!(rendered.contains("Docker"));
        assert!(rendered.contains("unavailable"));
        assert!(rendered.contains("None"));
        assert!(rendered.contains("unconfined"));
        assert!(rendered.contains("↑/↓ select · 1-3 quick pick · Enter confirm · Esc cancel"));
        assert!(rendered.contains("vikram config set confinement <mode>"));
    }

    #[test]
    fn render_onboarding_72x24_fits_cleanly_without_panicking() {
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let state = OnboardingState {
            selected: 2,
            docker_available: true,
        };

        terminal
            .draw(|frame| render_onboarding(frame, frame.area(), &state))
            .expect("draw onboarding 72x24");

        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("Sandbox"));
        assert!(rendered.contains("recommended"));
        assert!(rendered.contains("Docker"));
        assert!(rendered.contains("ready"));
        assert!(rendered.contains("None"));
        assert!(rendered.contains("Agent commands run directly as your user"));
        assert!(rendered.contains("Enter confirm"));
    }

    #[test]
    fn handle_onboarding_key_navigation_quick_pick_confirm_and_cancel() {
        let mut state = OnboardingState::default();
        assert_eq!(state.selected, 0);

        assert_eq!(state.handle_onboarding_key(KeyCode::Down), None);
        assert_eq!(state.selected, 1);

        assert_eq!(state.handle_onboarding_key(KeyCode::Down), None);
        assert_eq!(state.selected, 2);

        assert_eq!(state.handle_onboarding_key(KeyCode::Down), None);
        assert_eq!(state.selected, 0);

        assert_eq!(state.handle_onboarding_key(KeyCode::Up), None);
        assert_eq!(state.selected, 2);

        assert_eq!(
            state.handle_onboarding_key(KeyCode::Enter),
            Some(Some(ConfinementOption::None))
        );

        assert_eq!(
            state.handle_onboarding_key(KeyCode::Char('1')),
            Some(Some(ConfinementOption::Sandbox))
        );
        assert_eq!(state.selected, 0);

        assert_eq!(
            state.handle_onboarding_key(KeyCode::Char('2')),
            Some(Some(ConfinementOption::Docker))
        );
        assert_eq!(state.selected, 1);

        assert_eq!(
            state.handle_onboarding_key(KeyCode::Char('3')),
            Some(Some(ConfinementOption::None))
        );
        assert_eq!(state.selected, 2);

        assert_eq!(state.handle_onboarding_key(KeyCode::Esc), Some(None));
    }
}
