//! High-resolution Emerald-Obsidian visual widgets for the `fluxd-rust` TUI.
//!
//! Provides pure-Rust, zero-dependency charts, gradients, and mouse-reactive KPI tiles:
//! - 1/8th-block horizontal gradient gauges with luminous mint tips
//! - 2x4 Unicode Braille subpixel area/line waveform charts (8x Sparkline resolution)
//! - Single-row inline Braille mini-sparklines for KPI cards and the telemetry rail
//! - 1/8th vertical sub-block gradient bar charts with PoN target lines and outlier coloring
//! - Multi-segment stacked proportion bars for storage, peer mesh, and supply breakdowns

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use ratatui::Frame;

const H_PARTIALS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
const V_PARTIALS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// Standard Unicode 2x2 Quadrant glyphs indexed by bitmask `(TL=1 | TR=2 | BL=4 | BR=8)`.
/// Provides 4 flush zero-gap micro-pixels per terminal cell.
const QUADRANT_GLYPHS: [&str; 16] = [
    " ", "▘", "▝", "▀", "▖", "▌", "▞", "▛", "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█",
];

/// Linear RGB interpolation returning a color mapped through `map_rgb`.
#[inline]
pub(crate) fn lerp_color(
    low: (u8, u8, u8),
    high: (u8, u8, u8),
    t: f64,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Color {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let r = (f64::from(low.0) + (f64::from(high.0) - f64::from(low.0)) * t).round() as u8;
    let g = (f64::from(low.1) + (f64::from(high.1) - f64::from(low.1)) * t).round() as u8;
    let b = (f64::from(low.2) + (f64::from(high.2) - f64::from(low.2)) * t).round() as u8;
    map_rgb(r, g, b)
}

/// Smooth 1/8th-block horizontal gradient gauge with a luminous leading tip over a recessed track.
pub(crate) fn render_gradient_gauge(
    ratio: f64,
    width: usize,
    low_rgb: (u8, u8, u8),
    high_rgb: (u8, u8, u8),
    tip_rgb: (u8, u8, u8),
    track_fg: Color,
    track_bg: Color,
    mono: bool,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let eighths = (clamped * (width * 8) as f64).round() as usize;
    let full = (eighths / 8).min(width);
    let rem = if full < width { eighths % 8 } else { 0 };

    if mono {
        let mut spans = Vec::with_capacity(3);
        if full > 0 {
            spans.push(Span::raw("█".repeat(full)));
        }
        let mut used = full;
        if rem > 0 {
            spans.push(Span::raw(H_PARTIALS[rem]));
            used += 1;
        }
        if used < width {
            spans.push(Span::styled(
                "─".repeat(width - used),
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        return spans;
    }

    let mut spans = Vec::with_capacity(width);
    for col in 0..width {
        let frac = if width > 1 {
            col as f64 / (width - 1) as f64
        } else {
            1.0
        };
        if col < full {
            let is_tip = col + 1 == full && rem == 0;
            let color = if is_tip {
                map_rgb(tip_rgb.0, tip_rgb.1, tip_rgb.2)
            } else {
                lerp_color(low_rgb, high_rgb, frac, map_rgb)
            };
            spans.push(Span::styled("█", Style::default().fg(color)));
        } else if col == full && rem > 0 {
            let color = map_rgb(tip_rgb.0, tip_rgb.1, tip_rgb.2);
            spans.push(Span::styled(
                H_PARTIALS[rem],
                Style::default().fg(color).bg(track_bg),
            ));
        } else {
            spans.push(Span::styled("━", Style::default().fg(track_fg)));
        }
    }
    spans
}

/// Multi-segment colored horizontal proportion bar (`━━━`).
pub(crate) fn render_stacked_bar(
    segments: &[(f64, Color)],
    width: usize,
    track_fg: Color,
    mono: bool,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let total: f64 = segments
        .iter()
        .map(|(v, _)| if v.is_finite() { v.max(0.0) } else { 0.0 })
        .sum();
    if total <= 0.0 {
        return vec![Span::styled(
            "─".repeat(width),
            if mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(track_fg)
            },
        )];
    }

    let mut spans = Vec::with_capacity(segments.len() + 1);
    let mut used = 0usize;
    let mono_glyphs = ["█", "▓", "▒", "░"];
    for (idx, &(val, color)) in segments.iter().enumerate() {
        if val <= 0.0 || used >= width {
            continue;
        }
        let is_last_positive = segments[idx + 1..].iter().all(|(v, _)| *v <= 0.0);
        let cells = if is_last_positive {
            width.saturating_sub(used)
        } else {
            ((val / total) * width as f64)
                .round()
                .max(1.0)
                .min((width.saturating_sub(used)) as f64) as usize
        };
        if cells == 0 {
            continue;
        }
        if mono {
            let g = mono_glyphs[idx % mono_glyphs.len()];
            spans.push(Span::raw(g.repeat(cells)));
        } else {
            spans.push(Span::styled("█".repeat(cells), Style::default().fg(color)));
        }
        used += cells;
    }
    if used < width {
        spans.push(Span::styled(
            "━".repeat(width - used),
            if mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(track_fg)
            },
        ));
    }
    spans
}

/// Single-row high-density zero-gap gradient sparkline using flush 1/8th vertical sub-blocks
/// (`▁▂▃▄▅▆▇█`), giving 8 vertical levels per row with zero gaps between adjacent pixels.
pub(crate) fn render_mini_braille_spark(
    values: &[f64],
    width: usize,
    low_rgb: (u8, u8, u8),
    high_rgb: (u8, u8, u8),
    faint: Color,
    mono: bool,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if values.is_empty() {
        return vec![Span::styled(
            "▁".repeat(width),
            if mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(faint)
            },
        )];
    }

    let sampled = resample_linear(values, width);
    let max_val = sampled
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .fold(0.0_f64, f64::max)
        .max(1e-9);

    let mut spans = Vec::with_capacity(width);
    for (cell_x, &raw) in sampled.iter().enumerate() {
        let v = raw.max(0.0);
        let norm = (v / max_val).clamp(0.0, 1.0);
        let level = if v <= 0.0 {
            0usize
        } else {
            ((norm * 8.0).round() as usize).clamp(1, 8)
        };
        if level == 0 {
            spans.push(Span::styled(
                "▁",
                if mono {
                    Style::default().add_modifier(Modifier::DIM)
                } else {
                    Style::default().fg(faint)
                },
            ));
        } else if mono {
            spans.push(Span::raw(V_PARTIALS[level]));
        } else {
            let color = lerp_color(low_rgb, high_rgb, norm, map_rgb);
            let style = if cell_x + 1 == width {
                Style::default().fg(color).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color)
            };
            spans.push(Span::styled(V_PARTIALS[level], style));
        }
    }
    spans
}

/// Renders a zero-gap high-density 2x2 sub-pixel quadrant + dual-row truecolor (`▀`) area waveform.
///
/// Every terminal cell maps to 2 horizontal x 2 vertical flush micro-pixels with zero gaps:
/// - Full interior cells draw `▀` with independent top and bottom truecolor gradient bands
///   (doubling vertical gradient smoothness with zero striping).
/// - Curve boundary cells render crisp 2x2 Unicode quadrant sub-pixels (`▖▗▘▝▙▚▛▜▞▟▀▄▌▐`)
///   in a luminous crest color over the obsidian surface.
pub(crate) fn render_braille_area_chart(
    frame: &mut Frame<'_>,
    area: Rect,
    values: &[f64],
    display_max: f64,
    low_rgb: (u8, u8, u8),
    high_rgb: (u8, u8, u8),
    ridge_rgb: (u8, u8, u8),
    grid_color: Color,
    surface_bg: Color,
    mono: bool,
    map_rgb: fn(u8, u8, u8) -> Color,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width as usize;
    let h = area.height as usize;
    let sub_w = w * 2;
    let sub_h = h * 2;
    let max_val = display_max.max(1e-9);
    let sampled = resample_linear(values, sub_w);

    // Precompute 2x-vertical subpixel height per half-column (`0..=sub_h`).
    let heights: Vec<usize> = sampled
        .iter()
        .map(|&v| {
            let norm = (v.max(0.0) / max_val).clamp(0.0, 1.0);
            if v <= 0.0 {
                0
            } else {
                ((norm * sub_h as f64).round() as usize).clamp(1, sub_h)
            }
        })
        .collect();

    // Deep recessed base tint just above panel obsidian so the filled wave glows upward smoothly.
    let floor_rgb = (low_rgb.0 / 3 + 4, low_rgb.1 / 3 + 6, low_rgb.2 / 3 + 6);
    let fill_color = |sub_y_from_bottom: usize| -> Color {
        let t = if sub_h > 1 {
            sub_y_from_bottom as f64 / (sub_h - 1) as f64
        } else {
            1.0
        };
        if t < 0.45 {
            lerp_color(floor_rgb, low_rgb, t / 0.45, map_rgb)
        } else {
            lerp_color(low_rgb, high_rgb, (t - 0.45) / 0.55, map_rgb)
        }
    };

    let mid_row = h / 2;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);
    for cell_y in 0..h {
        let row_from_bottom = h - 1 - cell_y;
        let bot_y = row_from_bottom * 2;
        let top_y = bot_y + 1;
        let row_t = if h > 1 {
            row_from_bottom as f64 / (h - 1) as f64
        } else {
            1.0
        };
        let top_fill = fill_color(top_y);
        let bot_fill = fill_color(bot_y);
        let crest_color = lerp_color(high_rgb, ridge_rgb, 0.55 + 0.45 * row_t, map_rgb);

        let mut spans: Vec<Span<'static>> = Vec::with_capacity(w);
        for cell_x in 0..w {
            let hl = heights[cell_x * 2];
            let hr = heights[cell_x * 2 + 1];
            let tl = hl > top_y;
            let tr = hr > top_y;
            let bl = hl > bot_y;
            let br = hr > bot_y;
            let bits = usize::from(tl)
                | (usize::from(tr) << 1)
                | (usize::from(bl) << 2)
                | (usize::from(br) << 3);

            if bits == 0 {
                let guide = if cell_y == mid_row && cell_x % 2 == 0 {
                    "·"
                } else {
                    " "
                };
                spans.push(Span::styled(
                    guide,
                    if mono {
                        Style::default().add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(grid_color).bg(surface_bg)
                    },
                ));
            } else if mono {
                let st = if bits != 0x0F {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                spans.push(Span::styled(QUADRANT_GLYPHS[bits], st));
            } else if bits == 0x0F {
                // Full solid cell: dual-subrow `▀` truecolor gradient, with luminous crest if the
                // curve top sits right on this cell's upper half-pixel.
                let is_top_crest = hl == top_y + 1 || hr == top_y + 1;
                let fg_col = if is_top_crest { crest_color } else { top_fill };
                spans.push(Span::styled("▀", Style::default().fg(fg_col).bg(bot_fill)));
            } else if bits == 0x0C {
                // Flat bottom-half edge (`▄`): luminous 1-subpixel crest over clean obsidian surface.
                spans.push(Span::styled(
                    "▄",
                    Style::default().fg(crest_color).bg(surface_bg),
                ));
            } else {
                // Crisp asymmetric 2x2 quadrant silhouette (`▖▗▘▝▙▚▛▜▞▟▌▐`) along sloped ridges.
                spans.push(Span::styled(
                    QUADRANT_GLYPHS[bits],
                    Style::default().fg(crest_color).bg(surface_bg),
                ));
            }
        }
        lines.push(Line::from(spans));
    }

    let bg_style = if mono {
        Style::default()
    } else {
        Style::default().bg(surface_bg)
    };
    frame.render_widget(Paragraph::new(lines).style(bg_style), area);
}

/// One column item for `render_gradient_bars`.
pub(crate) struct GradientBarItem {
    pub value: u64,
    pub label: String,
    pub badge: String,
    pub outlier: bool,
}

/// High-craft vertical bar chart using 1/8th vertical sub-blocks (`▁▂▃▄▅▆▇█`),
/// smooth bottom-to-top emerald/mint or emerald/violet gradient shading, optional outlier
/// amber highlighting, crisp value badges, and an optional dashed horizontal target guide.
pub(crate) fn render_gradient_bars(
    frame: &mut Frame<'_>,
    area: Rect,
    items: &[GradientBarItem],
    max_value: u64,
    target_value: Option<u64>,
    low_rgb: (u8, u8, u8),
    high_rgb: (u8, u8, u8),
    outlier_low_rgb: (u8, u8, u8),
    outlier_high_rgb: (u8, u8, u8),
    text_color: Color,
    faint_color: Color,
    surface_bg: Color,
    mono: bool,
    map_rgb: fn(u8, u8, u8) -> Color,
) {
    if area.width < 4 || area.height < 3 || items.is_empty() {
        return;
    }

    const BAR_W: usize = 2;
    const GAP_W: usize = 1;
    let stride = BAR_W + GAP_W;
    let capacity = ((area.width as usize + GAP_W) / stride).max(1);
    let shown = &items[items.len().saturating_sub(capacity)..];
    let max_val = max_value.max(1) as f64;

    // Reserve 1 bottom row for x labels and 1 top row for crisp numeric value badges when tall enough.
    let show_badges = area.height >= 4;
    let plot_rows = (area.height as usize).saturating_sub(1 + usize::from(show_badges));
    if plot_rows == 0 {
        return;
    }
    let plot_eighths = plot_rows * 8;
    let sub_rows = (plot_rows * 2).max(1);
    let target_row = target_value.and_then(|tv| {
        let ratio = (tv as f64 / max_val).clamp(0.0, 1.0);
        let row_from_bottom = ((ratio * plot_rows as f64).round() as usize).saturating_sub(1);
        if row_from_bottom < plot_rows {
            Some(plot_rows - 1 - row_from_bottom)
        } else {
            None
        }
    });

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(area.height as usize);

    // Optional top numeric badge row (uses full 3-cell stride so 2- and 3-digit values stay crisp).
    if show_badges {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(shown.len());
        for (idx, item) in shown.iter().enumerate() {
            let short: String = item.badge.chars().take(3).collect();
            let is_last = idx + 1 == shown.len();
            let txt = if is_last {
                format!("{short:^2}")
            } else if short.chars().count() >= 3 {
                short
            } else {
                format!("{short:>2} ")
            };
            let style = if mono {
                Style::default().add_modifier(Modifier::BOLD)
            } else if item.outlier {
                Style::default()
                    .fg(map_rgb(
                        outlier_high_rgb.0,
                        outlier_high_rgb.1,
                        outlier_high_rgb.2,
                    ))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(text_color)
            };
            spans.push(Span::styled(txt, style));
        }
        lines.push(Line::from(spans));
    }

    // Plot rows (top-to-bottom), using dual-row `▀` truecolor shading on full cells for
    // 2x vertical gradient smoothness with zero striping.
    for row in 0..plot_rows {
        let row_from_bottom = plot_rows - 1 - row;
        let row_base_eighths = row_from_bottom * 8;
        let bot_t = if sub_rows > 1 {
            (row_from_bottom * 2) as f64 / (sub_rows - 1) as f64
        } else {
            1.0
        };
        let top_t = if sub_rows > 1 {
            (row_from_bottom * 2 + 1) as f64 / (sub_rows - 1) as f64
        } else {
            1.0
        };
        let is_target_row = target_row == Some(row);

        let mut spans: Vec<Span<'static>> = Vec::with_capacity(shown.len() * 2);
        for (idx, item) in shown.iter().enumerate() {
            if idx > 0 {
                let gap = if is_target_row { "·" } else { " " };
                spans.push(Span::styled(
                    gap,
                    if mono {
                        Style::default().add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(faint_color)
                    },
                ));
            }
            let ratio = (item.value as f64 / max_val).clamp(0.0, 1.0);
            let total_e = if item.value == 0 {
                0
            } else {
                ((ratio * plot_eighths as f64).round() as usize).clamp(1, plot_eighths)
            };
            let cell_e = total_e.saturating_sub(row_base_eighths).min(8);
            if cell_e == 0 {
                let empty = if is_target_row { "··" } else { "  " };
                spans.push(Span::styled(
                    empty,
                    if mono {
                        Style::default().add_modifier(Modifier::DIM)
                    } else {
                        Style::default().fg(faint_color)
                    },
                ));
            } else if mono {
                spans.push(Span::raw(V_PARTIALS[cell_e].repeat(BAR_W)));
            } else {
                let (lo, hi) = if item.outlier {
                    (outlier_low_rgb, outlier_high_rgb)
                } else {
                    (low_rgb, high_rgb)
                };
                if cell_e == 8 {
                    let top_col = lerp_color(lo, hi, top_t, map_rgb);
                    let bot_col = lerp_color(lo, hi, bot_t, map_rgb);
                    spans.push(Span::styled(
                        "▀".repeat(BAR_W),
                        Style::default().fg(top_col).bg(bot_col),
                    ));
                } else {
                    let mid_t = bot_t + (top_t - bot_t) * (cell_e as f64 / 8.0);
                    let color = lerp_color(lo, hi, mid_t, map_rgb);
                    spans.push(Span::styled(
                        V_PARTIALS[cell_e].repeat(BAR_W),
                        Style::default().fg(color).bg(surface_bg),
                    ));
                }
            }
        }
        lines.push(Line::from(spans));
    }

    // Bottom X label row (2-char suffix aligned directly under each sleek 2-wide pillar).
    let mut lbl_spans: Vec<Span<'static>> = Vec::with_capacity(shown.len());
    for (idx, item) in shown.iter().enumerate() {
        let short: String = item.label.chars().take(2).collect();
        let is_last = idx + 1 == shown.len();
        let lbl = if is_last {
            format!("{short:>2}")
        } else {
            format!("{short:>2} ")
        };
        lbl_spans.push(Span::styled(
            lbl,
            if mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(faint_color)
            },
        ));
    }
    lines.push(Line::from(lbl_spans));

    let bg_style = if mono {
        Style::default()
    } else {
        Style::default().bg(surface_bg)
    };
    frame.render_widget(Paragraph::new(lines).style(bg_style), area);
}

/// Renders one elevated obsidian KPI tile whose border lights up on mouse hover.
pub(crate) fn render_kpi_tile(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    hero_value: String,
    secondary: Line<'static>,
    accent: Color,
    border: Color,
    surface: Color,
    hovered_surface: Color,
    text_color: Color,
    hovered: bool,
    mono: bool,
) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    let bg = if hovered { hovered_surface } else { surface };
    let border_col = if hovered { accent } else { border };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if mono {
            if hovered {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            }
        } else {
            Style::default().fg(border_col).bg(bg)
        })
        .padding(Padding::horizontal(1))
        .style(if mono {
            Style::default()
        } else {
            Style::default().fg(text_color).bg(bg)
        })
        .title(Line::from(vec![
            Span::styled(
                if hovered { " ◆ " } else { " ▍" },
                if mono {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(accent).bg(bg)
                },
            ),
            Span::styled(
                format!("{title} "),
                if mono {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(if hovered { accent } else { text_color })
                        .bg(bg)
                        .add_modifier(Modifier::BOLD)
                },
            ),
        ]));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::with_capacity(2);
    lines.push(Line::from(Span::styled(
        hero_value,
        if mono {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        },
    )));
    if inner.height >= 2 {
        lines.push(secondary);
    }

    let body_style = if mono {
        Style::default()
    } else {
        Style::default().fg(text_color).bg(bg)
    };
    frame.render_widget(Paragraph::new(lines).style(body_style), inner);
}

fn resample_linear(values: &[f64], target_len: usize) -> Vec<f64> {
    if target_len == 0 {
        return Vec::new();
    }
    if values.is_empty() {
        return vec![0.0; target_len];
    }
    if values.len() == 1 {
        return vec![values[0]; target_len];
    }
    let last_idx = (values.len() - 1) as f64;
    let denom = (target_len.saturating_sub(1)).max(1) as f64;
    (0..target_len)
        .map(|i| {
            let pos = (i as f64 / denom) * last_idx;
            let lo = (pos.floor() as usize).min(values.len() - 1);
            let hi = (lo + 1).min(values.len() - 1);
            let frac = pos - lo as f64;
            values[lo] + (values[hi] - values[lo]) * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn gradient_gauge_preserves_exact_width_and_handles_edges() {
        for &ratio in &[-1.0, 0.0, 0.125, 0.5, 0.99, 1.0, 2.0, f64::NAN] {
            let spans = render_gradient_gauge(
                ratio,
                24,
                (14, 118, 88),
                (46, 234, 166),
                (168, 255, 228),
                Color::Rgb(24, 42, 46),
                Color::Rgb(11, 18, 22),
                false,
                Color::Rgb,
            );
            let w: usize = spans.iter().map(|s| s.width()).sum();
            assert_eq!(w, 24, "ratio={ratio}");

            let mono_spans = render_gradient_gauge(
                ratio,
                24,
                (14, 118, 88),
                (46, 234, 166),
                (168, 255, 228),
                Color::Reset,
                Color::Reset,
                true,
                Color::Rgb,
            );
            let mw: usize = mono_spans.iter().map(|s| s.width()).sum();
            assert_eq!(mw, 24, "mono ratio={ratio}");
        }
    }

    #[test]
    fn braille_area_chart_and_mini_spark_render_without_panicking() {
        let data = vec![2.0, 14.0, 31.0, 52.0, 48.0, 74.0, 66.0, 91.0, 84.0];
        let spark = render_mini_braille_spark(
            &data,
            16,
            (16, 128, 96),
            (86, 250, 198),
            Color::Rgb(40, 62, 64),
            false,
            Color::Rgb,
        );
        assert_eq!(spark.iter().map(|s| s.width()).sum::<usize>(), 16);

        let backend = TestBackend::new(40, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| {
                render_braille_area_chart(
                    f,
                    Rect::new(0, 0, 40, 8),
                    &data,
                    100.0,
                    (14, 108, 82),
                    (46, 234, 166),
                    (180, 255, 232),
                    Color::Rgb(26, 46, 48),
                    Color::Rgb(11, 18, 22),
                    false,
                    Color::Rgb,
                );
            })
            .expect("draw braille chart");
        let buf = terminal.backend().buffer();
        let has_quadrant_blocks = (0..8).any(|y| {
            (0..40).any(|x| {
                buf[(x, y)]
                    .symbol()
                    .chars()
                    .any(|c| ('\u{2580}'..='\u{259F}').contains(&c))
            })
        });
        assert!(
            has_quadrant_blocks,
            "expected flush 2x2 Unicode block/quadrant glyphs in chart buffer"
        );
    }

    #[test]
    fn gradient_bars_and_stacked_bar_render_cleanly() {
        let stacked = render_stacked_bar(
            &[
                (10.0, Color::Rgb(46, 234, 166)),
                (5.0, Color::Rgb(56, 214, 232)),
                (2.0, Color::Rgb(168, 139, 250)),
            ],
            20,
            Color::Rgb(24, 42, 46),
            false,
        );
        assert_eq!(stacked.iter().map(|s| s.width()).sum::<usize>(), 20);

        let items = vec![
            GradientBarItem {
                value: 30,
                label: "81".to_string(),
                badge: "30".to_string(),
                outlier: false,
            },
            GradientBarItem {
                value: 95,
                label: "82".to_string(),
                badge: "95".to_string(),
                outlier: true,
            },
            GradientBarItem {
                value: 28,
                label: "83".to_string(),
                badge: "28".to_string(),
                outlier: false,
            },
        ];
        let backend = TestBackend::new(30, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| {
                render_gradient_bars(
                    f,
                    Rect::new(0, 0, 30, 8),
                    &items,
                    100,
                    Some(30),
                    (16, 132, 98),
                    (78, 248, 194),
                    (180, 120, 22),
                    (251, 191, 36),
                    Color::Rgb(232, 244, 242),
                    Color::Rgb(68, 96, 98),
                    Color::Rgb(11, 18, 22),
                    false,
                    Color::Rgb,
                );
            })
            .expect("draw gradient bars");
        let buf = terminal.backend().buffer();
        let text: String = (0..8)
            .flat_map(|y| (0..30).map(move |x| buf[(x, y)].symbol()))
            .collect();
        assert!(text.contains("81") && text.contains("82") && text.contains("83"));
    }
}
