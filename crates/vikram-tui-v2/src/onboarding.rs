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

/// Permission posture selected during first-run onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionOption {
    Ask,
    AcceptEdits,
    Plan,
    Auto,
    Unattended,
    Bypass,
    AllowList,
}

impl PermissionOption {
    const ALL: [Self; 7] = [
        Self::Ask,
        Self::AcceptEdits,
        Self::Plan,
        Self::Auto,
        Self::Unattended,
        Self::Bypass,
        Self::AllowList,
    ];

    fn from_index(idx: usize) -> Self {
        Self::ALL.get(idx).copied().unwrap_or(Self::AcceptEdits)
    }
}

/// Interactive state for the first-run permission posture onboarding screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionsOnboardingState {
    pub selected: usize,
    pub confirm_bypass: bool,
}

impl Default for PermissionsOnboardingState {
    fn default() -> Self {
        Self {
            selected: 1, // accept edit (recommended)
            confirm_bypass: false,
        }
    }
}

impl PermissionsOnboardingState {
    /// Process a single key press and return:
    /// - `None` if onboarding should continue,
    /// - `Some(Some(option))` if the user confirmed a choice,
    /// - `Some(None)` if the user cancelled (`Esc` / `q`).
    pub fn handle_key(&mut self, code: KeyCode) -> Option<Option<PermissionOption>> {
        if self.confirm_bypass {
            return match code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    Some(Some(PermissionOption::Bypass))
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.confirm_bypass = false;
                    None
                }
                _ => None,
            };
        }

        let count = PermissionOption::ALL.len();
        match code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => {
                self.selected = (self.selected.min(count - 1) + count - 1) % count;
                None
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') | KeyCode::Tab => {
                self.selected = (self.selected.min(count - 1) + 1) % count;
                None
            }
            KeyCode::Char(c @ '1'..='7') => {
                let idx = (c as usize) - ('1' as usize);
                self.selected = idx;
                let opt = PermissionOption::from_index(idx);
                if opt == PermissionOption::Bypass {
                    self.confirm_bypass = true;
                    None
                } else {
                    Some(Some(opt))
                }
            }
            KeyCode::Enter => {
                let opt = PermissionOption::from_index(self.selected);
                if opt == PermissionOption::Bypass {
                    self.confirm_bypass = true;
                    None
                } else {
                    Some(Some(opt))
                }
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => Some(None),
            _ => None,
        }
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

/// Render the centered Ratatui permission posture onboarding screen.
pub fn render_permissions_onboarding(
    frame: &mut Frame,
    area: Rect,
    state: &PermissionsOnboardingState,
) {
    let theme = ThemePalette::for_theme(ThemeName::OpenCodeV2Dark);
    fill_rect(frame, area, Style::default().bg(theme.bg_base));
    if area.width < 20 || area.height < 12 {
        return;
    }

    let specs: [(&str, &str, &str, Color, &str); 7] = [
        (
            "1",
            "ask",
            "",
            theme.text_muted,
            "Reads run freely. Everything else waits for your decision.",
        ),
        (
            "2",
            "accept edit",
            "recommended",
            theme.primary,
            "File edits run without asking; commands & sub-agents still ask.",
        ),
        (
            "3",
            "plan",
            "read-only",
            theme.text_muted,
            "Read-only: edits and commands are refused outright.",
        ),
        (
            "4",
            "auto",
            "",
            theme.text_muted,
            "Nothing asks — except destructive commands (rm -rf, git push).",
        ),
        (
            "5",
            "unattended",
            "cron / CI",
            theme.text_muted,
            "For cron and CI: anything needing a human is refused.",
        ),
        (
            "6",
            "bypass",
            "throwaway",
            theme.error,
            "Never ask, destructive commands included. Hardline floor only.",
        ),
        (
            "7",
            "allow list",
            "",
            theme.text_muted,
            "Ask for everything until a saved allow-rule covers it.",
        ),
    ];

    let card_width = area.width.saturating_sub(4).clamp(24, CARD_MAX_WIDTH);
    let inner_width = card_width.saturating_sub(4);
    let logo_height = 4u16;

    let mut row_heights = [2u16; 7];
    let mut total_rows_h = 0u16;
    for (i, (_, _, _, _, desc)) in specs.iter().enumerate() {
        let wrapped = wrap_text(desc, inner_width.saturating_sub(5).max(12).into());
        let h = 1 + wrapped.len().min(2) as u16;
        row_heights[i] = h;
        total_rows_h += h;
    }
    let confirm_h = if state.confirm_bypass { 2u16 } else { 0u16 };
    let card_height =
        (4 + total_rows_h + confirm_h).min(area.height.saturating_sub(logo_height + 4));
    let total_h = logo_height + 1 + card_height + 3;
    let start_y = area.y + area.height.saturating_sub(total_h) / 2;
    let card_x = area.x + area.width.saturating_sub(card_width) / 2;

    let logo_area = Rect {
        x: area.x,
        y: start_y,
        width: area.width,
        height: logo_height.min(area.height.saturating_sub(start_y - area.y)),
    };
    render_half_block_logo(frame, logo_area, &theme);

    let card_y = (start_y + logo_height + 1).min(area.y + area.height.saturating_sub(card_height));
    let card_area = Rect {
        x: card_x,
        y: card_y,
        width: card_width,
        height: card_height,
    };
    fill_rect(frame, card_area, Style::default().bg(theme.bg_panel));
    let card_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(PANEL_BORDER).bg(theme.bg_panel))
        .style(Style::default().bg(theme.bg_panel));
    let inner = card_block.inner(card_area);
    frame.render_widget(card_block, card_area);

    if inner.height >= 2 && inner.width >= 10 {
        let header_area = Rect {
            x: inner.x + 1,
            y: inner.y,
            width: inner.width.saturating_sub(2),
            height: 2,
        };
        let header = Paragraph::new(vec![
            Line::from(Span::styled(
                "Permission Posture",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Choose how often Vikram asks before edits, commands, or delegation:",
                Style::default().fg(theme.text_muted),
            )),
        ])
        .style(Style::default().bg(theme.bg_panel));
        frame.render_widget(header, header_area);

        let mut row_y = inner.y + 2;
        let selected_idx = state.selected.min(specs.len() - 1);
        for (i, (hint, title, pill, pill_color, desc)) in specs.iter().enumerate() {
            let row_h = row_heights[i];
            if row_y + row_h > inner.y + inner.height {
                break;
            }
            let is_selected = i == selected_idx;
            let row_bg = if is_selected {
                theme.action_focused_bg
            } else {
                theme.bg_panel
            };
            let row_area = Rect {
                x: inner.x + 1,
                y: row_y,
                width: inner.width.saturating_sub(2),
                height: row_h,
            };
            fill_rect(frame, row_area, Style::default().bg(row_bg));

            let gutter = if is_selected { "▎ " } else { "  " };
            let accent_fg = if is_selected {
                theme.primary
            } else {
                theme.text_muted
            };
            let title_style = if is_selected {
                Style::default()
                    .fg(theme.text)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text).bg(row_bg)
            };

            let mut title_spans = vec![
                Span::styled(gutter, Style::default().fg(accent_fg).bg(row_bg)),
                Span::styled(
                    format!("[{hint}] "),
                    Style::default().fg(accent_fg).bg(row_bg),
                ),
                Span::styled(*title, title_style),
            ];
            if !pill.is_empty() {
                title_spans.push(Span::styled(
                    format!("  [{pill}]"),
                    Style::default().fg(*pill_color).bg(row_bg),
                ));
            }
            let mut lines = vec![Line::from(title_spans)];
            for desc_line in wrap_text(desc, row_area.width.saturating_sub(5).max(8).into())
                .into_iter()
                .take(2)
            {
                lines.push(Line::from(vec![
                    Span::styled(gutter, Style::default().fg(accent_fg).bg(row_bg)),
                    Span::styled(
                        format!("    {desc_line}"),
                        Style::default().fg(theme.text_muted).bg(row_bg),
                    ),
                ]));
            }
            frame.render_widget(Paragraph::new(lines), row_area);
            row_y += row_h;
        }

        if state.confirm_bypass && row_y + 1 < inner.y + inner.height {
            let warn_area = Rect {
                x: inner.x + 1,
                y: row_y,
                width: inner.width.saturating_sub(2),
                height: 2,
            };
            frame.render_widget(
                Paragraph::new(vec![Line::from(Span::styled(
                    "Confirm `bypass`? Press Enter or `y` to confirm, Esc/`n` to go back.",
                    Style::default()
                        .fg(theme.error)
                        .bg(theme.bg_panel)
                        .add_modifier(Modifier::BOLD),
                ))]),
                warn_area,
            );
        }
    }

    let footer_y = card_area.y + card_area.height + 1;
    if footer_y < area.y + area.height {
        let footer_area = Rect {
            x: card_x,
            y: footer_y,
            width: card_width,
            height: (area.y + area.height - footer_y).min(2),
        };
        let footer = Paragraph::new(vec![
            Line::from(Span::styled(
                "↑/↓ select · 1-7 quick pick · Enter confirm · Esc cancel",
                Style::default().fg(theme.text_muted),
            )),
            Line::from(Span::styled(
                "Change anytime: vikram config set permissions <posture>",
                Style::default().fg(theme.text_muted),
            )),
        ])
        .alignment(Alignment::Center)
        .style(Style::default().bg(theme.bg_base));
        frame.render_widget(footer, footer_area);
    }
}

/// Run the interactive first-run permission posture onboarding TUI and return the chosen posture,
/// or `None` if the user cancelled (`Esc`, `q`, or `Ctrl+C`).
pub fn run_permissions_onboarding_tui() -> io::Result<Option<PermissionOption>> {
    let _guard = OnboardingTerminalGuard::enter()?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut state = PermissionsOnboardingState::default();

    loop {
        terminal.draw(|frame| render_permissions_onboarding(frame, frame.area(), &state))?;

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
                if let Some(choice) = state.handle_key(key.code) {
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

    #[test]
    fn permissions_onboarding_defaults_to_accept_edits_and_confirms_bypass() {
        let mut state = PermissionsOnboardingState::default();
        assert_eq!(state.selected, 1);

        assert_eq!(state.handle_key(KeyCode::Char('6')), None);
        assert!(state.confirm_bypass);
        assert_eq!(state.handle_key(KeyCode::Char('n')), None);
        assert!(!state.confirm_bypass);

        assert_eq!(
            state.handle_key(KeyCode::Char('2')),
            Some(Some(PermissionOption::AcceptEdits))
        );
        assert_eq!(state.handle_key(KeyCode::Esc), Some(None));
    }
}
