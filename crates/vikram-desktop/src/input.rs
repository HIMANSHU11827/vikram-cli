//! Encode native input into the bytes a terminal application expects.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        shift: false,
        alt: false,
        ctrl: false,
    };

    fn csi(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }

    fn mouse(self) -> u8 {
        4 * u8::from(self.shift) + 8 * u8::from(self.alt) + 16 * u8::from(self.ctrl)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Esc,
    Delete,
    Insert,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Drag,
    Move,
}

pub fn encode_key(key: Key, modifiers: Modifiers) -> Vec<u8> {
    let mut out = Vec::new();
    match key {
        Key::Char(character) => {
            if modifiers.ctrl {
                match ctrl_byte(character) {
                    Some(byte) => {
                        if modifiers.alt {
                            out.push(0x1b);
                        }
                        out.push(byte);
                    }
                    None => write_char(&mut out, character, modifiers.alt),
                }
            } else {
                write_char(&mut out, character, modifiers.alt);
            }
        }
        Key::Enter => write_plain(&mut out, b"\r", modifiers.alt),
        Key::Tab => {
            if modifiers.shift {
                write_plain(&mut out, b"\x1b[Z", modifiers.alt);
            } else {
                write_plain(&mut out, b"\t", modifiers.alt);
            }
        }
        Key::Backspace => write_plain(&mut out, b"\x7f", modifiers.alt),
        Key::Esc => out.push(0x1b),
        Key::Insert => csi_tilde(&mut out, 2, modifiers),
        Key::Delete => csi_tilde(&mut out, 3, modifiers),
        Key::PageUp => csi_tilde(&mut out, 5, modifiers),
        Key::PageDown => csi_tilde(&mut out, 6, modifiers),
        Key::Up => csi_letter(&mut out, b'A', modifiers),
        Key::Down => csi_letter(&mut out, b'B', modifiers),
        Key::Right => csi_letter(&mut out, b'C', modifiers),
        Key::Left => csi_letter(&mut out, b'D', modifiers),
        Key::Home => csi_letter(&mut out, b'H', modifiers),
        Key::End => csi_letter(&mut out, b'F', modifiers),
        Key::F(number) => function_key(&mut out, number, modifiers),
    }
    out
}

pub fn encode_mouse(
    button: MouseButton,
    action: MouseAction,
    line: usize,
    column: usize,
    modifiers: Modifiers,
) -> Vec<u8> {
    let mut code = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    if matches!(action, MouseAction::Drag | MouseAction::Move) {
        code += 32;
    }
    let ending = if matches!(action, MouseAction::Release) {
        'm'
    } else {
        'M'
    };
    format!(
        "\x1b[<{};{};{}{}",
        code + modifiers.mouse(),
        column + 1,
        line + 1,
        ending
    )
    .into_bytes()
}

pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.as_bytes().to_vec()
    }
}

fn write_char(out: &mut Vec<u8>, character: char, alt: bool) {
    if alt {
        out.push(0x1b);
    }
    let mut buffer = [0u8; 4];
    out.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
}

fn write_plain(out: &mut Vec<u8>, bytes: &[u8], alt: bool) {
    if alt {
        out.push(0x1b);
    }
    out.extend_from_slice(bytes);
}

fn ctrl_byte(character: char) -> Option<u8> {
    match character {
        ' ' | '@' => Some(0),
        'a'..='z' => Some(character as u8 - b'a' + 1),
        'A'..='Z' => Some(character as u8 - b'A' + 1),
        '[' => Some(27),
        '\\' => Some(28),
        ']' => Some(29),
        '^' => Some(30),
        '_' => Some(31),
        '?' => Some(127),
        _ => None,
    }
}

fn csi_letter(out: &mut Vec<u8>, letter: u8, modifiers: Modifiers) {
    if modifiers.alt || modifiers.shift || modifiers.ctrl {
        out.extend_from_slice(format!("\x1b[1;{}{}", modifiers.csi(), letter as char).as_bytes());
    } else {
        out.extend_from_slice(b"\x1b[");
        out.push(letter);
    }
}

fn csi_tilde(out: &mut Vec<u8>, code: u8, modifiers: Modifiers) {
    if modifiers.alt || modifiers.shift || modifiers.ctrl {
        out.extend_from_slice(format!("\x1b[{code};{}~", modifiers.csi()).as_bytes());
    } else {
        out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
    }
}

fn function_key(out: &mut Vec<u8>, number: u8, modifiers: Modifiers) {
    let letter = match number {
        1 => Some(b'P'),
        2 => Some(b'Q'),
        3 => Some(b'R'),
        4 => Some(b'S'),
        _ => None,
    };
    if let Some(letter) = letter {
        if modifiers.alt || modifiers.shift || modifiers.ctrl {
            out.extend_from_slice(
                format!("\x1b[1;{}{}", modifiers.csi(), letter as char).as_bytes(),
            );
        } else {
            out.extend_from_slice(b"\x1bO");
            out.push(letter);
        }
        return;
    }
    let code = match number {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => return,
    };
    csi_tilde(out, code, modifiers);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_modified_characters() {
        assert_eq!(encode_key(Key::Char('a'), Modifiers::NONE), b"a");
        assert_eq!(
            encode_key(
                Key::Char('a'),
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            [1]
        );
        assert_eq!(
            encode_key(
                Key::Char('x'),
                Modifiers {
                    alt: true,
                    ..Default::default()
                }
            ),
            [0x1b, b'x']
        );
        assert_eq!(encode_key(Key::Char('é'), Modifiers::NONE), "é".as_bytes());
    }

    #[test]
    fn control_characters_cover_the_common_range() {
        assert_eq!(
            encode_key(
                Key::Char('c'),
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            [3]
        );
        assert_eq!(
            encode_key(
                Key::Char(' '),
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            [0]
        );
        assert_eq!(
            encode_key(
                Key::Char('['),
                Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            ),
            [27]
        );
    }

    #[test]
    fn navigation_keys_use_csi_sequences() {
        assert_eq!(encode_key(Key::Up, Modifiers::NONE), b"\x1b[A");
        assert_eq!(encode_key(Key::Home, Modifiers::NONE), b"\x1b[H");
        assert_eq!(
            encode_key(
                Key::Right,
                Modifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            b"\x1b[1;2C"
        );
        assert_eq!(
            encode_key(
                Key::Tab,
                Modifiers {
                    shift: true,
                    ..Default::default()
                }
            ),
            b"\x1b[Z"
        );
        assert_eq!(encode_key(Key::F(5), Modifiers::NONE), b"\x1b[15~");
        assert_eq!(encode_key(Key::F(1), Modifiers::NONE), b"\x1bOP");
    }

    #[test]
    fn mouse_uses_sgr_encoding() {
        assert_eq!(
            encode_mouse(MouseButton::Left, MouseAction::Press, 0, 0, Modifiers::NONE),
            b"\x1b[<0;1;1M"
        );
        assert_eq!(
            encode_mouse(
                MouseButton::Left,
                MouseAction::Release,
                4,
                9,
                Modifiers::NONE
            ),
            b"\x1b[<0;10;5m"
        );
        assert_eq!(
            encode_mouse(
                MouseButton::WheelUp,
                MouseAction::Press,
                2,
                3,
                Modifiers::NONE
            ),
            b"\x1b[<64;4;3M"
        );
    }

    #[test]
    fn paste_respects_bracketed_mode() {
        assert_eq!(encode_paste("hi", false), b"hi");
        assert_eq!(encode_paste("hi", true), b"\x1b[200~hi\x1b[201~");
    }
}
