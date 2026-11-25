//! A hand-drawn 5×7 face, one LED per font pixel.
//!
//! A bubble at the LED pitch holds eight to fifteen glyphs a row, so the face has to be tiny:
//! five pixels wide with one pixel of spacing, seven tall. Rows are bit masks with the leftmost
//! pixel in bit 4, which keeps each glyph readable as a picture in the source.

use crate::grid::Grid;

/// Glyph width in cells.
pub(crate) const GLYPH_W: i32 = 5;
/// Glyph height in cells.
pub(crate) const GLYPH_H: i32 = 7;
/// Pen step from one glyph to the next: the glyph plus its one-cell gap.
pub(crate) const ADVANCE: i32 = GLYPH_W + 1;

/// Printable ASCII, `0x20..=0x7e`, in order. Anything else draws as a space.
const FONT: [[u8; GLYPH_H as usize]; 95] = [
    [
        0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000,
    ], // space
    [
        0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100,
    ], // !
    [
        0b01010, 0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000,
    ], // "
    [
        0b01010, 0b01010, 0b11111, 0b01010, 0b11111, 0b01010, 0b01010,
    ], // #
    [
        0b00100, 0b01111, 0b10100, 0b01110, 0b00101, 0b11110, 0b00100,
    ], // $
    [
        0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011,
    ], // %
    [
        0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101,
    ], // &
    [
        0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000,
    ], // '
    [
        0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
    ], // (
    [
        0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
    ], // )
    [
        0b00000, 0b10101, 0b01110, 0b11111, 0b01110, 0b10101, 0b00000,
    ], // *
    [
        0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
    ], // +
    [
        0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
    ], // ,
    [
        0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
    ], // -
    [
        0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110,
    ], // .
    [
        0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
    ], // /
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ], // 0
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // 1
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
    ], // 2
    [
        0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110,
    ], // 3
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ], // 4
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ], // 5
    [
        0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
    ], // 6
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ], // 7
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ], // 8
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
    ], // 9
    [
        0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000,
    ], // :
    [
        0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00100, 0b01000,
    ], // ;
    [
        0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010,
    ], // <
    [
        0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000,
    ], // =
    [
        0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000,
    ], // >
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b00100, 0b00000, 0b00100,
    ], // ?
    [
        0b01110, 0b10001, 0b00001, 0b01101, 0b10101, 0b10101, 0b01110,
    ], // @
    [
        0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
    ], // A
    [
        0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
    ], // B
    [
        0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
    ], // C
    [
        0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
    ], // D
    [
        0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
    ], // E
    [
        0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
    ], // F
    [
        0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
    ], // G
    [
        0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
    ], // H
    [
        0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // I
    [
        0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
    ], // J
    [
        0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
    ], // K
    [
        0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
    ], // L
    [
        0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
    ], // M
    [
        0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
    ], // N
    [
        0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
    ], // O
    [
        0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
    ], // P
    [
        0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
    ], // Q
    [
        0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
    ], // R
    [
        0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
    ], // S
    [
        0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
    ], // T
    [
        0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
    ], // U
    [
        0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
    ], // V
    [
        0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
    ], // W
    [
        0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
    ], // X
    [
        0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
    ], // Y
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
    ], // Z
    [
        0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
    ], // [
    [
        0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001,
    ], // \
    [
        0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
    ], // ]
    [
        0b00100, 0b01010, 0b10001, 0b00000, 0b00000, 0b00000, 0b00000,
    ], // ^
    [
        0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
    ], // _
    [
        0b01000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000,
    ], // `
    [
        0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111,
    ], // a
    [
        0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110,
    ], // b
    [
        0b00000, 0b00000, 0b01111, 0b10000, 0b10000, 0b10000, 0b01111,
    ], // c
    [
        0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111,
    ], // d
    [
        0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110,
    ], // e
    [
        0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000,
    ], // f
    [
        0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110,
    ], // g
    [
        0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001,
    ], // h
    [
        0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // i
    [
        0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100,
    ], // j
    [
        0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010,
    ], // k
    [
        0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ], // l
    [
        0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001,
    ], // m
    [
        0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001,
    ], // n
    [
        0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110,
    ], // o
    [
        0b00000, 0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000,
    ], // p
    [
        0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001,
    ], // q
    [
        0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000,
    ], // r
    [
        0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110,
    ], // s
    [
        0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110,
    ], // t
    [
        0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101,
    ], // u
    [
        0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
    ], // v
    [
        0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010,
    ], // w
    [
        0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001,
    ], // x
    [
        0b00000, 0b10001, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110,
    ], // y
    [
        0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111,
    ], // z
    [
        0b00010, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00010,
    ], // {
    [
        0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
    ], // |
    [
        0b01000, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01000,
    ], // }
    [
        0b00000, 0b00000, 0b01000, 0b10101, 0b00010, 0b00000, 0b00000,
    ], // ~
];

/// The rows of one glyph; anything outside printable ASCII is a blank.
pub(crate) fn glyph(character: char) -> &'static [u8; GLYPH_H as usize] {
    let index = (character as u32).wrapping_sub(0x20) as usize;
    FONT.get(index).unwrap_or(&FONT[0])
}

/// The pen width of a string without its trailing gap, in cells.
pub(crate) fn width(text: &str, scale: i32) -> i32 {
    let scale = scale.max(1);
    let count = text.chars().count() as i32;
    if count == 0 {
        0
    } else {
        count * ADVANCE * scale - scale
    }
}

/// Greedy word wrap at `columns` glyphs, with a hard split for a word too long to fit a row. A
/// blank paragraph is one empty row, so a bubble that has not started typing still has a line.
pub(crate) fn wrap(text: &str, columns: i32) -> Vec<String> {
    let columns = columns.max(1) as usize;
    let mut rows = Vec::new();
    for paragraph in text.split('\n') {
        let mut row = String::new();
        let mut used = 0usize;
        for word in paragraph.split(' ').filter(|word| !word.is_empty()) {
            let length = word.chars().count();
            if used > 0 && used + 1 + length > columns {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if length > columns {
                for character in word.chars() {
                    if used == columns {
                        rows.push(std::mem::take(&mut row));
                        used = 0;
                    }
                    row.push(character);
                    used += 1;
                }
                continue;
            }
            if used > 0 {
                row.push(' ');
                used += 1;
            }
            row.push_str(word);
            used += length;
        }
        rows.push(row);
    }
    rows
}

/// Draw `text` with its pen at `(x, y)`, one cell per font pixel times `scale`. Cells at or past
/// `max_x` are dropped, which is how a long line clips at the frame's padding.
pub(crate) fn draw(
    grid: &mut Grid,
    x: i32,
    y: i32,
    text: &str,
    level: f32,
    scale: i32,
    max_x: i32,
) {
    let scale = scale.max(1);
    let mut pen = x;
    for character in text.chars() {
        if pen >= max_x {
            break;
        }
        let rows = glyph(character);
        for (row, mask) in rows.iter().enumerate() {
            for column in 0..GLYPH_W {
                if mask & (1 << (GLYPH_W - 1 - column)) == 0 {
                    continue;
                }
                for step_x in 0..scale {
                    let cell_x = pen + column * scale + step_x;
                    if cell_x >= max_x {
                        continue;
                    }
                    for step_y in 0..scale {
                        grid.put(cell_x, y + row as i32 * scale + step_y, level);
                    }
                }
            }
        }
        pen += ADVANCE * scale;
    }
}
