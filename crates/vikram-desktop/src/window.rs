//! The native window: draw the grid with egui and route input back to the PTY.

use std::sync::Arc;

use eframe::egui;
use portable_pty::CommandBuilder;
use rio_vt::config::colors::{AnsiColor, NamedColor};
use rio_vt::crosswords::style::{Style, StyleFlags};

use crate::input::{Key, Modifiers, MouseAction, MouseButton};
use crate::session::Session;
use crate::term::Screen;

const DEFAULT_BG: egui::Color32 = egui::Color32::from_rgb(24, 24, 28);
const DEFAULT_FG: egui::Color32 = egui::Color32::from_rgb(220, 220, 220);
const FONT_SIZE: f32 = 14.0;

const ANSI: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (205, 49, 49),
    (13, 188, 121),
    (229, 229, 16),
    (36, 114, 200),
    (188, 63, 188),
    (17, 168, 205),
    (229, 229, 229),
    (102, 102, 102),
    (241, 76, 76),
    (35, 209, 139),
    (245, 245, 67),
    (59, 142, 234),
    (214, 112, 214),
    (41, 184, 219),
    (255, 255, 255),
];

pub fn run(
    command: CommandBuilder,
    columns: u16,
    lines: u16,
    scrollback: usize,
) -> Result<(), String> {
    let session = Session::spawn(command, columns, lines, scrollback)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([480.0, 320.0])
            .with_title("Vikram"),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Vikram",
        options,
        Box::new(move |context| {
            configure_fonts(&context.egui_ctx);
            let repaint_ctx = context.egui_ctx.clone();
            crate::pty::set_repaint_callback(Some(Arc::new(move || {
                repaint_ctx.request_repaint();
            })));
            context.egui_ctx.request_repaint();
            Ok(Box::new(DesktopApp::new(session)))
        }),
    )
    .map_err(|error| format!("desktop window failed: {error}"))
}

fn configure_fonts(context: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    load_font(
        &mut fonts,
        "vikram-nerd",
        &[
            "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
            "/usr/share/fonts/truetype/JetBrainsMonoNerdFont-Regular.ttf",
            "/usr/local/share/fonts/JetBrainsMonoNerdFont-Regular.ttf",
            "/Library/Fonts/JetBrainsMonoNerdFont-Regular.ttf",
            "/System/Library/Fonts/JetBrainsMonoNerdFont-Regular.ttf",
        ],
        true,
    );
    load_font(
        &mut fonts,
        "vikram-symbols",
        &[
            "/usr/share/fonts/noto/NotoSansSymbols-Regular.ttf",
            "/Library/Fonts/NotoSansSymbols-Regular.ttf",
            "/System/Library/Fonts/NotoSansSymbols-Regular.ttf",
        ],
        false,
    );
    load_font(
        &mut fonts,
        "vikram-symbols2",
        &[
            "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
            "/Library/Fonts/NotoSansSymbols2-Regular.ttf",
            "/System/Library/Fonts/NotoSansSymbols2-Regular.ttf",
        ],
        false,
    );
    context.set_fonts(fonts);
}

fn load_font(fonts: &mut egui::FontDefinitions, name: &str, paths: &[&str], front_monospace: bool) {
    let Some(bytes) = paths.iter().find_map(|path| std::fs::read(path).ok()) else {
        return;
    };
    fonts
        .font_data
        .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
    let monospace = fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default();
    if front_monospace {
        monospace.insert(0, name.to_owned());
    } else {
        monospace.push(name.to_owned());
    }
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .push(name.to_owned());
}

struct DesktopApp {
    session: Session,
    font: egui::FontId,
    cell: Option<(f32, f32)>,
    size: (usize, usize),
    debug_logged: bool,
}

impl Drop for DesktopApp {
    fn drop(&mut self) {
        crate::pty::set_repaint_callback(None);
    }
}

impl DesktopApp {
    fn new(session: Session) -> Self {
        Self {
            session,
            font: egui::FontId::monospace(FONT_SIZE),
            cell: None,
            size: (0, 0),
            debug_logged: false,
        }
    }

    fn cell_size(&mut self, ui: &egui::Ui) -> (f32, f32) {
        if let Some(cell) = self.cell {
            return cell;
        }
        let galley =
            ui.painter()
                .layout_no_wrap("M".to_owned(), self.font.clone(), egui::Color32::WHITE);
        let cell = (galley.size().x.max(1.0), galley.size().y.max(1.0));
        self.cell = Some(cell);
        cell
    }

    fn draw(&self, ui: &egui::Ui, screen: &Screen, rect: egui::Rect, cell: (f32, f32)) {
        let (cell_width, cell_height) = cell;
        let columns = ((rect.width() / cell_width).floor() as usize).clamp(1, screen.columns);
        let lines = ((rect.height() / cell_height).floor() as usize).clamp(1, screen.lines);
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, DEFAULT_BG);

        for line in 0..lines {
            let y = rect.top() + line as f32 * cell_height;
            let mut column = 0;
            while column < columns {
                let index = line * screen.columns + column;
                let style = screen.cells[index].style;
                let mut end = column + 1;
                while end < columns {
                    if screen.cells[line * screen.columns + end].style != style {
                        break;
                    }
                    end += 1;
                }
                let (foreground, background) = colors(style);
                let origin = egui::pos2(rect.left() + column as f32 * cell_width, y);
                if background != DEFAULT_BG {
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            origin,
                            egui::vec2((end - column) as f32 * cell_width, cell_height),
                        ),
                        0.0,
                        background,
                    );
                }
                let text: String = (column..end)
                    .map(|cell| screen.cells[line * screen.columns + cell].ch)
                    .collect();
                painter.text(
                    origin,
                    egui::Align2::LEFT_TOP,
                    text,
                    self.font.clone(),
                    foreground,
                );
                column = end;
            }
        }

        if screen.cursor_visible {
            let origin = egui::pos2(
                rect.left() + screen.cursor_column as f32 * cell_width,
                rect.top() + screen.cursor_line as f32 * cell_height,
            );
            painter.rect_filled(
                egui::Rect::from_min_size(origin, egui::vec2(cell_width, cell_height)),
                0.0,
                egui::Color32::from_white_alpha(96),
            );
        }
    }

    fn input(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        cell: (f32, f32),
        alternate_screen: bool,
    ) {
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
        if !response.has_focus() {
            response.request_focus();
        }
        let (cell_width, cell_height) = cell;
        let events = ui.input(|input| input.events.clone());
        let held = ui.input(|input| input.modifiers);
        for event in events {
            match event {
                egui::Event::Text(text) => {
                    if !(held.ctrl || held.alt) {
                        let _ = self.session.send_text(&text);
                    }
                }
                egui::Event::Paste(text) => {
                    let _ = self.session.paste(&text);
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    let modifiers = Modifiers {
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                        ctrl: modifiers.ctrl || modifiers.command,
                    };
                    if let Some(character) = text_key(key) {
                        if modifiers.ctrl || modifiers.alt {
                            let _ = self.session.send_key(Key::Char(character), modifiers);
                        }
                    } else if let Some(key) = named_key(key) {
                        let _ = self.session.send_key(key, modifiers);
                    }
                }
                _ => {}
            }
        }

        if let Some(position) = response.interact_pointer_pos() {
            let line = ((position.y - rect.top()) / cell_height).max(0.0) as usize;
            let column = ((position.x - rect.left()) / cell_width).max(0.0) as usize;
            if response.clicked() {
                let _ = self.session.send_mouse(
                    MouseButton::Left,
                    MouseAction::Press,
                    line,
                    column,
                    Modifiers::NONE,
                );
                let _ = self.session.send_mouse(
                    MouseButton::Left,
                    MouseAction::Release,
                    line,
                    column,
                    Modifiers::NONE,
                );
            } else if response.secondary_clicked() {
                let _ = self.session.send_mouse(
                    MouseButton::Right,
                    MouseAction::Press,
                    line,
                    column,
                    Modifiers::NONE,
                );
                let _ = self.session.send_mouse(
                    MouseButton::Right,
                    MouseAction::Release,
                    line,
                    column,
                    Modifiers::NONE,
                );
            } else if response.dragged() {
                let _ = self.session.send_mouse(
                    MouseButton::Left,
                    MouseAction::Drag,
                    line,
                    column,
                    Modifiers::NONE,
                );
            }
        }

        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        let pointer = ui.input(|input| {
            input
                .pointer
                .hover_pos()
                .or_else(|| input.pointer.interact_pos())
        });
        let (wheel_line, wheel_column) = pointer
            .map(|position| {
                (
                    ((position.y - rect.top()) / cell_height).max(0.0) as usize,
                    ((position.x - rect.left()) / cell_width).max(0.0) as usize,
                )
            })
            .unwrap_or((0, 0));
        let wheel_modifiers = Modifiers {
            shift: held.shift,
            alt: held.alt,
            ctrl: held.ctrl || held.command,
        };
        if let Some(action) = route_wheel_scroll(
            scroll,
            alternate_screen,
            wheel_line,
            wheel_column,
            wheel_modifiers,
        ) {
            match action {
                WheelAction::Scrollback(delta) => self.session.scroll_display(delta),
                WheelAction::SgrMouse {
                    button,
                    count,
                    line,
                    column,
                    modifiers,
                } => {
                    for _ in 0..count {
                        let _ = self.session.send_mouse(
                            button,
                            MouseAction::Press,
                            line,
                            column,
                            modifiers,
                        );
                    }
                }
            }
            ui.ctx().request_repaint();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WheelAction {
    Scrollback(i32),
    SgrMouse {
        button: MouseButton,
        count: usize,
        line: usize,
        column: usize,
        modifiers: Modifiers,
    },
}

fn route_wheel_scroll(
    scroll_y: f32,
    alternate_screen: bool,
    line: usize,
    column: usize,
    modifiers: Modifiers,
) -> Option<WheelAction> {
    if scroll_y.abs() <= 0.0 {
        return None;
    }
    let steps = (scroll_y / 20.0).round() as i32;
    if steps == 0 {
        return None;
    }
    if alternate_screen {
        let button = if steps > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        Some(WheelAction::SgrMouse {
            button,
            count: steps.unsigned_abs() as usize,
            line,
            column,
            modifiers,
        })
    } else {
        Some(WheelAction::Scrollback(-steps))
    }
}

impl eframe::App for DesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.session.pump() > 0 {
            ui.ctx().request_repaint();
        }
        let mut screen = self.session.screen();
        let rect = ui.max_rect();
        let cell = self.cell_size(ui);
        if std::env::var_os("VIKRAM_DESKTOP_DEBUG").is_some() && !self.debug_logged {
            self.debug_logged = true;
            eprintln!(
                "desktop: rect={rect:?} cell={cell:?} grid={}x{} cursor=({}, {}) alive={} text={:?}",
                screen.columns,
                screen.lines,
                screen.cursor_line,
                screen.cursor_column,
                self.session.alive(),
                screen.text().lines().take(4).collect::<Vec<_>>()
            );
        }
        let columns = ((rect.width() / cell.0).floor() as usize).max(1);
        let lines = ((rect.height() / cell.1).floor() as usize).max(1);
        if (columns, lines) != self.size {
            self.size = (columns, lines);
            if self.session.resize(columns as u16, lines as u16).is_ok() {
                let _ = self.session.pump();
                screen = self.session.screen();
            }
        }
        self.draw(ui, &screen, rect, cell);
        if self.session.alive() {
            self.input(ui, rect, cell, screen.alternate_screen);
        } else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "the terminal process exited",
                egui::FontId::proportional(18.0),
                DEFAULT_FG,
            );
        }
    }
}

fn text_key(key: egui::Key) -> Option<char> {
    use egui::Key as K;
    Some(match key {
        K::A => 'a',
        K::B => 'b',
        K::C => 'c',
        K::D => 'd',
        K::E => 'e',
        K::F => 'f',
        K::G => 'g',
        K::H => 'h',
        K::I => 'i',
        K::J => 'j',
        K::K => 'k',
        K::L => 'l',
        K::M => 'm',
        K::N => 'n',
        K::O => 'o',
        K::P => 'p',
        K::Q => 'q',
        K::R => 'r',
        K::S => 's',
        K::T => 't',
        K::U => 'u',
        K::V => 'v',
        K::W => 'w',
        K::X => 'x',
        K::Y => 'y',
        K::Z => 'z',
        K::Num0 => '0',
        K::Num1 => '1',
        K::Num2 => '2',
        K::Num3 => '3',
        K::Num4 => '4',
        K::Num5 => '5',
        K::Num6 => '6',
        K::Num7 => '7',
        K::Num8 => '8',
        K::Num9 => '9',
        _ => return None,
    })
}

fn named_key(key: egui::Key) -> Option<Key> {
    use egui::Key as K;
    Some(match key {
        K::Enter => Key::Enter,
        K::Tab => Key::Tab,
        K::Backspace => Key::Backspace,
        K::Escape => Key::Esc,
        K::Delete => Key::Delete,
        K::Insert => Key::Insert,
        K::ArrowUp => Key::Up,
        K::ArrowDown => Key::Down,
        K::ArrowLeft => Key::Left,
        K::ArrowRight => Key::Right,
        K::Home => Key::Home,
        K::End => Key::End,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::F1 => Key::F(1),
        K::F2 => Key::F(2),
        K::F3 => Key::F(3),
        K::F4 => Key::F(4),
        K::F5 => Key::F(5),
        K::F6 => Key::F(6),
        K::F7 => Key::F(7),
        K::F8 => Key::F(8),
        K::F9 => Key::F(9),
        K::F10 => Key::F(10),
        K::F11 => Key::F(11),
        K::F12 => Key::F(12),
        _ => return None,
    })
}

fn colors(style: Style) -> (egui::Color32, egui::Color32) {
    let bold = style.flags.contains(StyleFlags::BOLD);
    let mut foreground = resolve(style.fg, bold);
    let mut background = resolve(style.bg, false);
    if style.flags.contains(StyleFlags::HIDDEN) {
        foreground = background;
    }
    if style.flags.contains(StyleFlags::INVERSE) {
        std::mem::swap(&mut foreground, &mut background);
    }
    (foreground, background)
}

fn resolve(color: AnsiColor, bold: bool) -> egui::Color32 {
    match color {
        AnsiColor::Spec(rgb) => egui::Color32::from_rgb(rgb.r, rgb.g, rgb.b),
        AnsiColor::Indexed(index) => indexed(index, bold),
        AnsiColor::Named(name) => named(name, bold),
    }
}

fn indexed(index: u8, bold: bool) -> egui::Color32 {
    if index < 16 {
        let index = if bold && index < 8 { index + 8 } else { index };
        let (red, green, blue) = ANSI[index as usize];
        return egui::Color32::from_rgb(red, green, blue);
    }
    if index >= 232 {
        let value = 8 + (index - 232) * 10;
        return egui::Color32::from_rgb(value, value, value);
    }
    let cube = index - 16;
    let step = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
    egui::Color32::from_rgb(step(cube / 36), step((cube % 36) / 6), step(cube % 6))
}

fn named(name: NamedColor, bold: bool) -> egui::Color32 {
    let base = match name {
        NamedColor::Black => 0,
        NamedColor::Red => 1,
        NamedColor::Green => 2,
        NamedColor::Yellow => 3,
        NamedColor::Blue => 4,
        NamedColor::Magenta => 5,
        NamedColor::Cyan => 6,
        NamedColor::White => 7,
        NamedColor::LightBlack => 8,
        NamedColor::LightRed => 9,
        NamedColor::LightGreen => 10,
        NamedColor::LightYellow => 11,
        NamedColor::LightBlue => 12,
        NamedColor::LightMagenta => 13,
        NamedColor::LightCyan => 14,
        NamedColor::LightWhite => 15,
        NamedColor::Foreground | NamedColor::LightForeground => return DEFAULT_FG,
        NamedColor::Background => return DEFAULT_BG,
        NamedColor::Cursor => return egui::Color32::WHITE,
        NamedColor::DimBlack => return dim(ANSI[0]),
        NamedColor::DimRed => return dim(ANSI[1]),
        NamedColor::DimGreen => return dim(ANSI[2]),
        NamedColor::DimYellow => return dim(ANSI[3]),
        NamedColor::DimBlue => return dim(ANSI[4]),
        NamedColor::DimMagenta => return dim(ANSI[5]),
        NamedColor::DimCyan => return dim(ANSI[6]),
        NamedColor::DimWhite => return dim(ANSI[7]),
        NamedColor::DimForeground => return dim_color(DEFAULT_FG),
    };
    let base = if bold && base < 8 { base + 8 } else { base };
    let (red, green, blue) = ANSI[base as usize];
    egui::Color32::from_rgb(red, green, blue)
}

fn dim((red, green, blue): (u8, u8, u8)) -> egui::Color32 {
    egui::Color32::from_rgb(
        (red as f32 * 0.66) as u8,
        (green as f32 * 0.66) as u8,
        (blue as f32 * 0.66) as u8,
    )
}

fn dim_color(color: egui::Color32) -> egui::Color32 {
    egui::Color32::from_rgb(
        (color.r() as f32 * 0.66) as u8,
        (color.g() as f32 * 0.66) as u8,
        (color.b() as f32 * 0.66) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::encode_mouse;

    #[test]
    fn wheel_scroll_uses_scrollback_on_primary_screen() {
        assert_eq!(
            route_wheel_scroll(40.0, false, 3, 5, Modifiers::NONE),
            Some(WheelAction::Scrollback(-2))
        );
        assert_eq!(
            route_wheel_scroll(-20.0, false, 3, 5, Modifiers::NONE),
            Some(WheelAction::Scrollback(1))
        );
        assert_eq!(route_wheel_scroll(0.0, false, 3, 5, Modifiers::NONE), None);
    }

    #[test]
    fn wheel_scroll_forwards_sgr_sequences_on_alternate_screen() {
        let up = route_wheel_scroll(40.0, true, 4, 9, Modifiers::NONE);
        assert_eq!(
            up,
            Some(WheelAction::SgrMouse {
                button: MouseButton::WheelUp,
                count: 2,
                line: 4,
                column: 9,
                modifiers: Modifiers::NONE,
            })
        );
        assert_eq!(
            encode_mouse(
                MouseButton::WheelUp,
                MouseAction::Press,
                4,
                9,
                Modifiers::NONE
            ),
            b"\x1b[<64;10;5M"
        );

        let down = route_wheel_scroll(-20.0, true, 2, 3, Modifiers::NONE);
        assert_eq!(
            down,
            Some(WheelAction::SgrMouse {
                button: MouseButton::WheelDown,
                count: 1,
                line: 2,
                column: 3,
                modifiers: Modifiers::NONE,
            })
        );
        assert_eq!(
            encode_mouse(
                MouseButton::WheelDown,
                MouseAction::Press,
                2,
                3,
                Modifiers::NONE
            ),
            b"\x1b[<65;4;3M"
        );
    }
}
