//! Compact Flux lettering. The paths share a 10 by 12 grid with clipped corners.
//! Supersampling each quadrant softens the diagonals without widening the stems.
use super::*;

type Path = &'static [(u8, u8)];
const F: Path = &[
    (0, 0),
    (10, 0),
    (10, 2),
    (2, 2),
    (2, 4),
    (8, 4),
    (8, 6),
    (2, 6),
    (2, 12),
    (0, 12),
];
const L: Path = &[(0, 0), (2, 0), (2, 10), (10, 10), (10, 12), (0, 12)];
const U: Path = &[
    (0, 0),
    (2, 0),
    (2, 9),
    (3, 10),
    (7, 10),
    (8, 9),
    (8, 0),
    (10, 0),
    (10, 10),
    (8, 12),
    (2, 12),
    (0, 10),
];
const X: Path = &[
    (0, 0),
    (3, 0),
    (5, 4),
    (7, 0),
    (10, 0),
    (6, 6),
    (10, 12),
    (7, 12),
    (5, 8),
    (3, 12),
    (0, 12),
    (4, 6),
];
const D: Path = &[
    (0, 0),
    (7, 0),
    (10, 3),
    (10, 9),
    (7, 12),
    (0, 12),
    (0, 0),
    (2, 2),
    (2, 10),
    (6, 10),
    (8, 8),
    (8, 4),
    (6, 2),
    (2, 2),
];
const DASH: Path = &[(1, 6), (9, 6), (9, 8), (1, 8)];
const R: Path = &[
    (0, 0),
    (8, 0),
    (10, 2),
    (10, 6),
    (8, 8),
    (7, 8),
    (10, 12),
    (7, 12),
    (4, 8),
    (2, 8),
    (2, 12),
    (0, 12),
    (0, 0),
    (2, 2),
    (2, 6),
    (7, 6),
    (8, 5),
    (8, 3),
    (7, 2),
    (2, 2),
];
const S: Path = &[
    (2, 0),
    (10, 0),
    (10, 2),
    (3, 2),
    (2, 3),
    (2, 4),
    (3, 5),
    (8, 5),
    (10, 7),
    (10, 10),
    (8, 12),
    (0, 12),
    (0, 10),
    (7, 10),
    (8, 9),
    (8, 8),
    (7, 7),
    (2, 7),
    (0, 5),
    (0, 2),
];
const T: Path = &[
    (0, 0),
    (10, 0),
    (10, 2),
    (6, 2),
    (6, 12),
    (4, 12),
    (4, 2),
    (0, 2),
];
const LETTERS: [Path; 10] = [F, L, U, X, D, DASH, R, U, S, T];
pub(super) const WIDTH: u16 = LETTERS.len() as u16 * 6 - 1;
pub(super) const HEIGHT: u16 = 3;

fn inside(path: Path, x: f32, y: f32) -> bool {
    let mut hit = false;
    let mut prev = path[path.len() - 1];
    for &next in path {
        let (ax, ay) = (prev.0 as f32, prev.1 as f32);
        let (bx, by) = (next.0 as f32, next.1 as f32);
        if (ay > y) != (by > y) && x < ax + (bx - ax) * (y - ay) / (by - ay) {
            hit = !hit;
        }
        prev = next;
    }
    hit
}

// Two subcolumns by four subrows per terminal cell, with two samples across each.
fn coverage() -> &'static [[[f32; 4]; WIDTH as usize]; HEIGHT as usize] {
    static MASK: std::sync::OnceLock<[[[f32; 4]; WIDTH as usize]; HEIGHT as usize]> =
        std::sync::OnceLock::new();
    MASK.get_or_init(|| {
        std::array::from_fn(|row| {
            std::array::from_fn(|col| {
                std::array::from_fn(|q| {
                    let x = (col % 6 * 2 + q % 2) as f32;
                    let y = (row * 4 + (q / 2) * 2) as f32;
                    let mut samples = 0.;
                    for dx in [0.25, 0.75] {
                        for dy in [0.5, 1.5] {
                            if inside(LETTERS[col / 6], x + dx, y + dy) {
                                samples += 0.25;
                            }
                        }
                    }
                    samples
                })
            })
        })
    })
}

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, params: &SplashRenderParams<'_>) {
    let buf = frame.buffer_mut();
    let p = if params.pixels.is_some() {
        1.
    } else {
        params.progress as f32
    };
    for (row, cells) in coverage().iter().enumerate() {
        for (col, samples) in cells.iter().enumerate() {
            let pos = (col + row * 2) as f32 / (WIDTH + 4) as f32;
            let base = ink(col / 6, row as f32 / 2.);
            let sheen = (1. - ((p - 0.6 - pos * 0.29) / 0.08).abs()).max(0.);
            let light = 0.42 + 0.58 * smoothstep_f32(0., 0.25, p - pos * 0.13);
            let ink = add_rgb(
                lerp_rgb(CANVAS_BG, base, light),
                [112., 80., 88.],
                sheen * sheen,
            );
            let [tl, tr, bl, br] = samples.map(|amount| {
                let [r, g, b] = lerp_rgb(CANVAS_BG, ink, if amount >= 0.5 { 1. } else { 0. });
                (r as u8, g as u8, b as u8)
            });
            let cell = &mut buf[(area.x + col as u16, area.y + row as u16)];
            if params.mode == SplashPaletteMode::Mono {
                cell.set_symbol(mono_quadrant_block(tl, tr, bl, br));
            } else {
                let (symbol, fg, bg) = best_quadrant_cell(tl, tr, bl, br);
                cell.set_symbol(symbol)
                    .set_fg((params.map_rgb)(fg.0, fg.1, fg.2))
                    .set_bg((params.map_rgb)(bg.0, bg.1, bg.2));
            }
        }
    }
}

fn ink(letter: usize, level: f32) -> [f32; 3] {
    if letter < 5 {
        lerp_rgb([232., 244., 242.], [170., 209., 205.], level)
    } else {
        lerp_rgb([100., 255., 208.], [28., 198., 144.], level)
    }
}

pub(super) fn pixel(x: usize, y: usize, w: usize, h: usize) -> (u8, u8, u8) {
    let sx = f32::from(WIDTH) * 2. / w as f32;
    let sy = 12. / h as f32;
    let letter = (x as f32 * sx / 12.) as usize;
    let mut amount = 0.;
    for dx in [0.25, 0.75] {
        for dy in [0.25, 0.75] {
            let u = (x as f32 + dx) * sx - (letter * 12) as f32;
            let v = (y as f32 + dy) * sy;
            if inside(LETTERS[letter], u, v) {
                amount += 0.25;
            }
        }
    }
    let [r, g, b] = lerp_rgb(CANVAS_BG, ink(letter, y as f32 / h as f32), amount);
    (r as u8, g as u8, b as u8)
}
