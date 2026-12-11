//! Optional pixel rendering for a local SIXEL terminal. Never query the input stream
//! for capabilities. A reply arriving late could otherwise be mistaken for a keystroke.
//! The underlying character artwork stays in place if the terminal ignores graphics.
use crossterm::terminal::{window_size, WindowSize};
use ratatui::layout::Rect;
use std::io::{self, IsTerminal, Write};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CellSize {
    pub width: u16,
    pub height: u16,
}

impl CellSize {
    pub fn measure(viewport: Rect) -> Option<Self> {
        Self::new(viewport, window_size().ok()?)
    }

    pub fn new(viewport: Rect, size: WindowSize) -> Option<Self> {
        if (size.columns, size.rows) != (viewport.width, viewport.height) || viewport.is_empty() {
            return None;
        }
        let w = size.width / size.columns;
        let h = size.height / size.rows;
        if !(2..=32).contains(&w)
            || !(6..=64).contains(&h)
            || !size.width.is_multiple_of(size.columns)
            || !size.height.is_multiple_of(size.rows)
        {
            return None;
        }
        Some(Self {
            width: w,
            height: h,
        })
    }
}

pub(crate) fn enabled(color: bool) -> bool {
    let env = |name| std::env::var(name).unwrap_or_default();
    color
        && io::stdout().is_terminal()
        && ["SSH_TTY", "SSH_CONNECTION", "TMUX", "STY"]
            .iter()
            .all(|&key| std::env::var_os(key).is_none_or(|s| s.is_empty()))
        && match env("FLUXD_TUI_SIXEL").as_str() {
            "1" => true,
            "" => match env("TERM").as_str() {
                "foot" | "foot-direct" => true,
                "xterm-256color" => foot_session(),
                _ => false,
            },
            _ => false,
        }
}

// Foot can advertise xterm-256color. Check only the program owning our local
// login session, using process names and IDs, never command lines or arguments.
#[cfg(target_os = "linux")]
fn foot_session() -> bool {
    fn field(path: &str, index: usize) -> Option<u32> {
        let stat = std::fs::read_to_string(path).ok()?;
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(index)?
            .parse()
            .ok()
    }
    field("/proc/self/stat", 3)
        .and_then(|session| field(&format!("/proc/{session}/stat"), 1))
        .and_then(|parent| std::fs::read_to_string(format!("/proc/{parent}/comm")).ok())
        .is_some_and(|name| name.trim() == "foot")
}

#[cfg(not(target_os = "linux"))]
fn foot_session() -> bool {
    false
}

const COLORS: usize = 256;

/// Encode an opaque image from color indices. Position is in terminal cells,
/// extent is in physical pixels. Every pixel in the rectangle is written,
/// including the background, so that decreasing values erase earlier peaks.
pub(crate) fn encode_indexed(
    out: &mut Vec<u8>,
    rect: Rect,
    indices: &[u8],
    palette: &[(u8, u8, u8)],
) {
    let width = usize::from(rect.width);
    let height = usize::from(rect.height);
    debug_assert_eq!(indices.len(), width * height);
    debug_assert!(palette.len() <= COLORS);
    write!(out, "\x1b[{};{}H", rect.y + 1, rect.x + 1).unwrap();
    write!(out, "\x1bP0;1q\"1;1;{width};{height}").unwrap();
    let percent = |channel: u8| (u16::from(channel) * 100 + 127) / 255;
    for (i, &(r, g, b)) in palette.iter().enumerate() {
        write!(out, "#{i};2;{};{};{}", percent(r), percent(g), percent(b)).unwrap();
    }
    // In each band one byte encodes six vertical pixels of the same color.
    let mut planes = vec![0u8; width * palette.len()];
    let mut used = Vec::new();
    let mut present = [false; COLORS];
    for band in (0..height).step_by(6) {
        if band != 0 {
            out.push(b'-');
        }
        for dy in 0..6.min(height - band) {
            let row = (band + dy) * width;
            for x in 0..width {
                let color = usize::from(indices[row + x]);
                let plane = &mut planes[color * width..(color + 1) * width];
                if !present[color] {
                    present[color] = true;
                    used.push(color);
                }
                plane[x] |= 1 << dy;
            }
        }
        for color in used.drain(..) {
            let plane = &mut planes[color * width..(color + 1) * width];
            write!(out, "$#{color}").unwrap();
            let end = plane.iter().rposition(|&v| v != 0).map_or(0, |x| x + 1);
            for run in plane[..end].chunk_by(|a, b| a == b) {
                if run.len() > 3 {
                    write!(out, "!{}", run.len()).unwrap();
                    out.push(b'?' + run[0]);
                } else {
                    out.extend(std::iter::repeat_n(b'?' + run[0], run.len()));
                }
            }
            present[color] = false;
            plane[..end].fill(0);
        }
    }
    out.extend_from_slice(b"\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(cols: u16, rows: u16, cw: u16, ch: u16) -> WindowSize {
        WindowSize {
            columns: cols,
            rows,
            width: cols * cw,
            height: rows * ch,
        }
    }

    #[test]
    fn inconsistent_or_missing_terminal_metrics_use_character_art() {
        let viewport = Rect::new(0, 0, 80, 24);
        for metrics in [
            geometry(80, 24, 0, 0),
            geometry(80, 24, 32, 80),
            geometry(79, 24, 10, 20),
            geometry(80, 23, 10, 20),
            WindowSize {
                width: 801,
                ..geometry(80, 24, 10, 20)
            },
        ] {
            assert!(CellSize::new(viewport, metrics).is_none());
        }
    }
    #[test]
    fn sixel_runs_and_partial_bands_keep_their_exact_pixel_heights() {
        let mut bytes = Vec::new();
        encode_indexed(&mut bytes, Rect::new(3, 5, 8, 7), &[0; 56], &[(0, 0, 0)]);
        assert_eq!(
            bytes,
            b"\x1b[6;4H\x1bP0;1q\"1;1;8;7#0;2;0;0;0$#0!8~-$#0!8@\x1b\\"
        );
    }
}
