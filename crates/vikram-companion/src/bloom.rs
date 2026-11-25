//! Bloom: a quarter-resolution copy of the LED grid, box-blurred and added back.
//!
//! The buffer is a quarter of the *cell* grid in each direction — one bloom texel per 4×4 cells,
//! the reference's `ceil(gw / 4) × ceil(gh / 4)` canvas — so the glow spreads over LED cells, not
//! device pixels, and stays the same size relative to the body at every UI scale. A 3×3 box blur
//! stands in for the browser's bilinear smoothing of that canvas.
//!
//! The copy is added at alpha 0.55 in *level* space and re-quantised to a palette index, so the
//! effect can only pick a neighbouring LED level and never a colour outside the palette.

use crate::grid::quantise;
use crate::grid::{Grid, TRANSPARENT};

/// Composite weight of the blurred copy. The reference's `glow`.
const ALPHA: f32 = 0.55;
/// Bloom texels per axis: one sample per 4×4 cells.
const STEP: i32 = 4;
/// How bright a neighbourhood must be before it lights a cell that no dot touched. Without the
/// gate every gap would glow and the transparent background would fill in.
const LIT_GATE: f32 = 0.5;

pub(crate) fn apply(grid: &mut Grid) {
    let (first_x, first_y, columns, rows) = grid.cell_bounds();
    if columns < STEP || rows < STEP {
        return;
    }
    // Ceil, not floor: the composite below samples texel `(columns - 1) / STEP`, so a cell count
    // that is not a multiple of STEP needs one more texel or the last row indexes past the end.
    // (Signed integers have no stable `div_ceil`, so the ceil is spelled out.)
    let texels_x = ((columns + STEP - 1) / STEP) as usize;
    let texels_y = ((rows + STEP - 1) / STEP) as usize;
    let top = crate::grid::TOP_LEVEL as f32;

    // Mean level of each 4×4 cell block, normalised to 0..1. Cells no dot touched count as zero,
    // so the glow is diluted by the surrounding gap as a real bloom over black would be.
    let mut small = vec![0.0f32; texels_x * texels_y];
    for texel_y in 0..texels_y {
        for texel_x in 0..texels_x {
            let mut sum = 0.0f32;
            for dy in 0..STEP {
                for dx in 0..STEP {
                    let level = grid.cell_level(
                        first_x + texel_x as i32 * STEP + dx,
                        first_y + texel_y as i32 * STEP + dy,
                    );
                    if level != TRANSPARENT {
                        sum += f32::from(level);
                    }
                }
            }
            small[texel_y * texels_x + texel_x] = sum / (STEP * STEP) as f32 / top;
        }
    }

    let mut blurred = vec![0.0f32; texels_x * texels_y];
    for texel_y in 0..texels_y {
        for texel_x in 0..texels_x {
            let mut sum = 0.0f32;
            let mut count = 0.0f32;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let sx = texel_x as i32 + dx;
                    let sy = texel_y as i32 + dy;
                    if sx < 0 || sy < 0 || sx >= texels_x as i32 || sy >= texels_y as i32 {
                        continue;
                    }
                    sum += small[sy as usize * texels_x + sx as usize];
                    count += 1.0;
                }
            }
            blurred[texel_y * texels_x + texel_x] = sum / count;
        }
    }

    for row in 0..rows {
        for column in 0..columns {
            let texel_x = (column / STEP) as usize;
            let texel_y = (row / STEP) as usize;
            let glow = blurred[texel_y * texels_x + texel_x] * ALPHA;
            let cell_x = first_x + column;
            let cell_y = first_y + row;
            let level = grid.cell_level(cell_x, cell_y);
            if level == TRANSPARENT {
                if glow >= LIT_GATE {
                    grid.write_cell(cell_x, cell_y, quantise(glow).max(1) as f32);
                }
            } else {
                grid.write_cell(cell_x, cell_y, f32::from(level) + glow);
            }
        }
    }
}
