//! Pixel artwork is an optional layer over ordinary terminal widgets. Layout,
//! keyboard, text selection, click targets and all wallet content stay in Ratatui.
use super::{is_mono, splash, th, Color, Rect, Screen};
use crate::sixel::{self, CellSize};
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::text::Span;

mod raster;
type Rgb = (u8, u8, u8);

// One screen of charts, with a separate bound on each allocation. Very large
// terminals can still use their full width with the underlying text widgets.
const MAX_GRAPHICS: usize = 48;
const MAX_PIXELS: usize = 2_000_000;
const MAX_WIDTH: u16 = 3072;
const MAX_HEIGHT: u16 = 768;

#[derive(Default)]
pub(super) struct Renderer {
    pub enabled: bool,
    pub splash: splash::Sixel,
    previous: Vec<Graphic>,
    viewport: Rect,
}

impl Renderer {
    pub fn detect() -> Self {
        Self {
            enabled: sixel::enabled(!is_mono()),
            ..Self::default()
        }
    }

    /// Ratatui clears the screen on resize. On a layout change within the
    /// same viewport explicitly repaint retired rectangles, even blank cells
    /// identical to the previous text. Never send a graphic for a hidden plot.
    pub fn finish(&mut self, buf: &mut Buffer, mut plots: Plots, bytes: &mut Vec<u8>) {
        if self.viewport != buf.area {
            self.previous.clear();
            self.viewport = buf.area;
        }
        plots.items.retain_mut(|g| g.check_underlay(buf));
        for old in &self.previous {
            if !plots.items.iter().any(|g| g.area == old.area) {
                mark_cells(buf, old.area, CellDiffOption::AlwaysUpdate);
            }
        }
        let mut started = false;
        for graphic in &plots.items {
            if self.previous.contains(graphic) {
                mark_cells(buf, graphic.area, CellDiffOption::Skip);
                continue;
            }
            if !started {
                bytes.extend_from_slice(b"\x1b7");
                started = true;
            }
            let canvas = raster::draw(graphic);
            sixel::encode_indexed(bytes, graphic.pixels, &canvas.data, &canvas.palette);
        }
        if started {
            bytes.extend_from_slice(b"\x1b8");
        }
        self.previous = plots.items;
    }
}

fn mark_cells(buf: &mut Buffer, area: Rect, diff: CellDiffOption) {
    for pos in area.positions() {
        buf[pos].set_diff_option(diff);
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Icon {
    Tab(Screen),
    Mobile,
    Vault,
}

#[derive(PartialEq)]
struct Graphic {
    area: Rect,
    // Same origin in cells, but dimensions in pixels for the SIXEL encoder.
    pixels: Rect,
    background: Rgb,
    kind: Kind,
}

// Keep only geometry and public chart values between frames. No frame
// snapshots, user-supplied labels, QR payloads or wallet data are retained.
#[derive(PartialEq)]
enum Kind {
    Brand,
    Icon(Icon, Rgb),
    Meter {
        end: u16,
        ink: Rgb,
        large: bool,
    },
    Shares(Vec<(u16, Rgb)>),
    Wave {
        values: Vec<f64>,
        max: f64,
        ink: Rgb,
    },
    Bars {
        values: Vec<(u64, bool)>,
        max: u64,
        target: Option<u64>,
        ink: Rgb,
    },
}

impl Graphic {
    // A clipped label, notification or any later text wins over graphics.
    // Only replace the explicitly reserved non-text portion of each widget.
    fn check_underlay(&mut self, buf: &Buffer) -> bool {
        if self.area.intersection(buf.area) != self.area {
            return false;
        }
        let first = &buf[(self.area.x, self.area.y)];
        let Some(bg) = rgb(first.bg) else {
            return false;
        };
        self.background = match self.kind {
            // A filled quadrant can have a gradient as its text background.
            Kind::Wave { .. } if self.area.height > 1 => rgb(th().panel).unwrap_or(bg),
            _ => bg,
        };
        if let Kind::Icon(_, ink) = &mut self.kind {
            let foreground = if first.fg == th().text {
                th().muted
            } else {
                first.fg
            };
            let Some(color) = rgb(foreground) else {
                return false;
            };
            *ink = color;
        }
        self.area.positions().all(|pos| {
            let cell = &buf[pos];
            let s = cell.symbol();
            match self.kind {
                Kind::Brand => matches!(s, " " | "◆"),
                Kind::Icon(..) => s == " ",
                Kind::Meter { .. } | Kind::Shares(_) => matches!(
                    s,
                    "─" | "━" | "╸" | "█" | "▏" | "▎" | "▍" | "▌" | "▋" | "▊" | "▉"
                ),
                Kind::Wave { .. } | Kind::Bars { .. } => {
                    matches!(s, " " | "·")
                        || s.chars()
                            .next()
                            .is_some_and(|c| ('\u{2580}'..='\u{259f}').contains(&c))
                }
            }
        })
    }
}

fn rgb(color: Color) -> Option<Rgb> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Indexed(i @ 16..=231) => {
            let v = usize::from(i - 16);
            let steps = super::ANSI_CUBE_STEPS;
            Some((steps[v / 36], steps[(v / 6) % 6], steps[v % 6]))
        }
        Color::Indexed(i @ 232..=255) => {
            let v = 8 + (i - 232) * 10;
            Some((v, v, v))
        }
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Plots {
    cell: Option<CellSize>,
    items: Vec<Graphic>,
    used_pixels: usize,
}

pub(super) fn row(area: Rect, line: usize, offset: usize, len: usize) -> Rect {
    if line >= usize::from(area.height) || offset.saturating_add(len) > usize::from(area.width) {
        return Rect::default();
    }
    Rect::new(area.x + offset as u16, area.y + line as u16, len as u16, 1)
}

impl Plots {
    pub fn new(cell: Option<CellSize>) -> Self {
        Self {
            cell,
            ..Self::default()
        }
    }

    fn push(&mut self, area: Rect, make: impl FnOnce(u16) -> Kind) {
        let Some(cell) = self.cell else { return };
        let w = area.width.saturating_mul(cell.width);
        let h = area.height.saturating_mul(cell.height);
        if !(6..=MAX_WIDTH).contains(&w)
            || !(6..=MAX_HEIGHT).contains(&h)
            || self.items.len() >= MAX_GRAPHICS
        {
            return;
        }
        let count = usize::from(w) * usize::from(h);
        if self.used_pixels + count > MAX_PIXELS
            || self.items.iter().any(|g| g.area.intersects(area))
        {
            return;
        }
        self.used_pixels += count;
        self.items.push(Graphic {
            area,
            pixels: Rect::new(area.x, area.y, w, h),
            background: (0, 0, 0),
            kind: make(w),
        });
    }

    pub fn exclude(&mut self, area: Rect) {
        self.items.retain(|g| !g.area.intersects(area));
    }

    pub fn brand(&mut self, area: Rect) {
        self.push(area, |_| Kind::Brand);
    }

    pub fn has_pixels(&self) -> bool {
        self.cell.is_some()
    }

    pub fn icon(&mut self, area: Rect, icon: Icon) {
        self.push(area, |_| Kind::Icon(icon, (0, 0, 0)));
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    // Construct both representations from the same area and measurement.
    pub fn meter(&mut self, area: Rect, ratio: f64, color: Color) -> Vec<Span<'static>> {
        self.track(area, ratio, color, false);
        super::render_meter_spans(ratio, area.width as usize, color)
    }

    pub fn gauge(&mut self, area: Rect, ratio: f64, color: Color) -> Vec<Span<'static>> {
        self.track(area, ratio, color, true);
        super::render_block_gauge(ratio, area.width as usize, color)
    }

    fn track(&mut self, area: Rect, ratio: f64, color: Color, large: bool) {
        if let Some(ink) = rgb(color) {
            self.push(area, |w| Kind::Meter {
                end: fraction(ratio, w),
                ink,
                large,
            });
        }
    }

    pub fn shares(&mut self, area: Rect, shares: &[(f64, Color)]) {
        // Peer directions and supply pools have at most three color ramps.
        if shares.len() > 3 || shares.iter().any(|(v, _)| !v.is_finite()) {
            return;
        }
        self.push(area, |w| {
            let mut sum = 0.;
            let total: f64 = shares.iter().map(|(v, _)| v.max(0.)).sum();
            Kind::Shares(
                shares
                    .iter()
                    .filter_map(|&(value, color)| {
                        if value <= 0. {
                            return None;
                        }
                        sum += value;
                        Some((fraction(sum / total, w), rgb(color)?))
                    })
                    .collect(),
            )
        });
    }

    pub fn throughput(
        &mut self,
        area: Rect,
        points: &[(f64, f64)],
        start: f64,
        span: f64,
        max: f64,
        ink: Rgb,
    ) {
        // Sample the source history at display resolution. Upscaling the text
        // chart would discard short peaks and shift the current reading.
        self.push(area, |w| {
            let mut values = super::resample_window_smooth(points, start, span, usize::from(w));
            if let (Some(last), Some(&(_, now))) = (values.last_mut(), points.last()) {
                *last = now;
            }
            Kind::Wave { values, max, ink }
        });
    }

    pub fn spark(&mut self, area: Rect, values: &[f64]) -> Vec<Span<'static>> {
        let ink = (92, 255, 206);
        let max = values.iter().copied().fold(0.0_f64, f64::max);
        self.push(area, |_| Kind::Wave {
            values: values
                .iter()
                .map(|v| if v.is_finite() { v.max(0.) } else { 0. })
                .collect(),
            max: max.max(1e-9),
            ink,
        });
        crate::tui_visuals::render_mini_braille_spark(
            values,
            area.width as usize,
            (14, 126, 94),
            ink,
            th().border,
            is_mono(),
            super::rgb,
        )
    }

    pub fn bars(
        &mut self,
        area: Rect,
        items: &[super::GradientBarItem],
        max: u64,
        target: Option<u64>,
        ink: Rgb,
    ) {
        if items.is_empty()
            || crate::tui_visuals::bar_columns(items.len() - 1).end > usize::from(area.width)
        {
            return;
        }
        self.push(area, |_| Kind::Bars {
            values: items.iter().map(|v| (v.value, v.outlier)).collect(),
            max: max.max(1),
            target,
            ink,
        });
    }
}

fn fraction(ratio: f64, width: u16) -> u16 {
    if !ratio.is_finite() || ratio <= 0. {
        0
    } else {
        (ratio.min(1.) * f64::from(width)).round().max(1.) as u16
    }
}

#[cfg(test)]
mod tests;
