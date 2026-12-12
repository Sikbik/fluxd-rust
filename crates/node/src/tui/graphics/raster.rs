//! Draw into a bounded, indexed canvas. Only the changed widgets reach here.
//! Palette entries are local to an image and the first color is its surface.
use super::{Graphic, Icon, Kind, Rgb, Screen};

pub(super) struct Canvas {
    pub data: Vec<u8>,
    pub palette: Vec<Rgb>,
    w: usize,
    h: usize,
}

fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

pub(super) fn draw(g: &Graphic) -> Canvas {
    let w = usize::from(g.pixels.width);
    let h = usize::from(g.pixels.height);
    let mut canvas = Canvas {
        w,
        h,
        data: vec![0; w * h],
        palette: vec![g.background],
    };
    match &g.kind {
        Kind::Meter { end, ink, large } => canvas.track(&[(*end, *ink)], *large, false),
        Kind::Shares(segments) => canvas.track(segments, true, true),
        Kind::Wave { values, max, ink } => canvas.wave(values, *max, *ink, g.area.height == 1),
        Kind::Bars {
            values,
            max,
            target,
            ink,
        } => {
            canvas.bars(values, *max, *target, *ink, w / usize::from(g.area.width));
        }
        Kind::Brand => canvas.brand(),
        Kind::Icon(icon, ink) => canvas.icon(*icon, *ink),
    }
    canvas
}

impl Canvas {
    fn color(&mut self, rgb: Rgb) -> u8 {
        let index = self.palette.len();
        debug_assert!(index < 256);
        self.palette.push(rgb);
        index as u8
    }

    fn ramp(&mut self, ink: Rgb, low: f32, high: f32, steps: u8) -> u8 {
        let start = self.palette.len() as u8;
        for i in 0..=steps {
            self.color(blend(
                self.palette[0],
                ink,
                low + (high - low) * f32::from(i) / f32::from(steps),
            ));
        }
        start
    }

    fn line(&mut self, y: usize, x: usize, end: usize, color: u8) {
        self.data[y * self.w + x..y * self.w + end].fill(color);
    }

    fn track(&mut self, segments: &[(u16, Rgb)], large: bool, split: bool) {
        let height = if large {
            (self.h * 2 / 5).max(3)
        } else {
            (self.h / 5).max(2)
        };
        let top = (self.h - height) / 2;
        let track = self.color(blend(self.palette[0], (94, 151, 149), 0.24));
        for y in top..top + height {
            self.line(y, 0, self.w, track);
        }
        let mut x0 = 0;
        for &(end, ink) in segments {
            let end = usize::from(end);
            if end <= x0 {
                continue;
            }
            let scale = self.ramp(ink, if split { 0.73 } else { 0.46 }, 0.97, 64);
            let cap = self.color(blend(ink, (244, 255, 255), 0.48));
            for x in x0..end {
                let level = (x - x0) * 64 / (end - x0);
                let c = if !split && x + 1 == end {
                    cap
                } else {
                    scale + level as u8
                };
                for y in top..top + height {
                    self.data[y * self.w + x] = c;
                }
            }
            x0 = end;
        }
    }

    fn bars(
        &mut self,
        values: &[(u64, bool)],
        max: u64,
        target: Option<u64>,
        ink: Rgb,
        cell: usize,
    ) {
        let grid = self.color(blend(self.palette[0], (119, 170, 166), 0.17));
        let guide = self.color(blend(self.palette[0], (158, 199, 195), 0.56));
        let normal = self.ramp(ink, 0.12, 0.86, 60);
        let warning = self.ramp((251, 198, 72), 0.15, 0.94, 60);
        let normal_tip = self.color(ink);
        let warning_tip = self.color((255, 214, 112));
        let newest_tip = self.color(blend(ink, (244, 255, 255), 0.42));
        self.line(self.h - 1, 0, self.w, grid);
        if let Some(target) = target.filter(|&v| v > 0 && v <= max) {
            let y = self.h - super::fraction(target as f64 / max as f64, self.h as u16) as usize;
            for x in (0..self.w).step_by(cell.max(5)) {
                self.line(y, x, (x + 3).min(self.w), guide);
            }
        }
        for (i, &(value, outlier)) in values.iter().enumerate() {
            if value == 0 {
                continue;
            }
            let recent = i + 1 == values.len();
            let (scale, tip) = if outlier {
                (warning, warning_tip)
            } else if recent {
                (normal, newest_tip)
            } else {
                (normal, normal_tip)
            };
            let height = super::fraction(value as f64 / max as f64, self.h as u16) as usize;
            let columns = crate::tui_visuals::bar_columns(i);
            let left = columns.start * cell;
            let right = columns.end * cell;
            let radius = (cell / 3).min(height / 2);
            for dy in 0..height {
                let y = self.h - height + dy;
                let inset = if dy < radius {
                    let d = (radius - dy) as f32 - 0.5;
                    (radius as f32 - ((radius * radius) as f32 - d * d).sqrt()).round() as usize
                } else {
                    0
                };
                let shade = (height - dy) * (if recent { 60 } else { 48 }) / height;
                let color = if dy < (cell / 4).max(1) {
                    tip
                } else {
                    scale + shade as u8
                };
                self.line(y, left + inset, right - inset, color);
            }
        }
    }

    fn wave(&mut self, values: &[f64], max: f64, ink: Rgb, mini: bool) {
        let fill = self.ramp(ink, 0.02, 0.44, 52);
        let stroke = self.ramp(ink, 0.08, 1., 24);
        let point = self.color(blend(ink, (248, 255, 255), 0.68));
        let pad = if mini {
            1
        } else {
            (self.h / 30)
                .clamp(2, 5)
                .min((self.h - 1) / 2)
                .min((self.w - 2) / 2)
        };
        let mid = self.h / 2;
        let samples = crate::tui_visuals::resample_linear(values, self.w - pad * 2);
        let ys: Vec<_> = samples
            .iter()
            .map(|v| {
                (self.h - 1 - pad) as f32
                    - (v / max).clamp(0., 1.) as f32 * (self.h - 1 - 2 * pad) as f32
            })
            .collect();
        if !mini {
            for x in (0..self.w).step_by(8) {
                self.line(mid, x, (x + 2).min(self.w), fill + 19);
            }
        }
        for (i, &y) in ys.iter().enumerate() {
            let x = i + pad;
            for row in y.ceil() as usize..self.h {
                let idx = row * self.w + x;
                let elevation = 1. - row as f32 / self.h as f32;
                let crest = (1. - (row as f32 - y) / (self.h as f32 * 0.18)).max(0.);
                let shade = 38. * elevation + 14. * crest * crest;
                self.data[idx] = self.data[idx].max(fill + shade as u8);
            }
        }
        for (i, ys) in ys.windows(2).enumerate() {
            let x = (pad + i) as f32;
            self.stroke(
                (x, ys[0]),
                (x + 1., ys[1]),
                if mini { 0.78 } else { 1.12 },
                stroke,
            );
        }
        if let Some(&y) = ys.last().filter(|_| !mini) {
            let center = ((self.w - 1 - pad) as f32, y);
            self.stroke(center, center, pad as f32, stroke);
            self.data[y.round() as usize * self.w + self.w - 1 - pad] = point;
        }
    }

    // Signed distance to a round-ended line segment, including the zero-length
    // case for a point. Only visit pixels within its antialiasing fringe.
    fn stroke(&mut self, a: (f32, f32), b: (f32, f32), radius: f32, ink: u8) {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let bounds = |a: f32, b: f32, n: usize| {
            (a.min(b) - radius - 0.5) as usize..((a.max(b) + radius + 1.5) as usize).min(n)
        };
        for y in bounds(a.1, b.1, self.h) {
            for x in bounds(a.0, b.0, self.w) {
                let px = x as f32 - a.0;
                let py = y as f32 - a.1;
                let t = ((px * dx + py * dy) / len2).clamp(0., 1.);
                let d = ((px - t * dx).powi(2) + (py - t * dy).powi(2)).sqrt();
                let alpha = (radius + 0.5 - d).clamp(0., 1.);
                if alpha > 0. {
                    let p = &mut self.data[y * self.w + x];
                    *p = (*p).max(ink + (alpha * 24.) as u8);
                }
            }
        }
    }

    fn brand(&mut self) {
        let ink = self.ramp((55, 244, 181), 0., 1., 24);
        let scale = self.w.min(self.h) as f64 / 23.;
        for y in 0..self.h {
            for x in 0..self.w {
                let u = (x as f64 + 0.5 - self.w as f64 / 2.) / scale;
                let v = (y as f64 + 0.5 - self.h as f64 / 2.) / scale;
                let edge = crate::splash::mark_distance(u, v) * scale;
                self.data[y * self.w + x] = ink + ((0.5 - edge).clamp(0., 1.) * 24.) as u8;
            }
        }
    }

    fn icon(&mut self, icon: Icon, color: Rgb) {
        use Icon::Tab;
        type Path = &'static [(u8, u8)];
        let paths: &[Path] = match icon {
            Icon::Mobile => &[
                &[
                    (6, 2),
                    (14, 2),
                    (15, 3),
                    (15, 17),
                    (14, 18),
                    (6, 18),
                    (5, 17),
                    (5, 3),
                    (6, 2),
                ],
                &[(9, 15), (11, 15)],
            ],
            Icon::Vault => &[
                &[
                    (10, 2),
                    (17, 5),
                    (16, 12),
                    (14, 15),
                    (10, 18),
                    (6, 15),
                    (4, 12),
                    (3, 5),
                    (10, 2),
                ],
                &[(8, 10), (10, 12), (13, 8)],
            ],
            Tab(Screen::Monitor) => &[&[(2, 11), (6, 11), (9, 4), (12, 16), (15, 9), (18, 9)]],
            Tab(Screen::Fluxnode) => &[
                &[
                    (10, 2),
                    (17, 6),
                    (17, 14),
                    (10, 18),
                    (3, 14),
                    (3, 6),
                    (10, 2),
                ],
                &[(3, 6), (10, 10), (17, 6)],
                &[(10, 10), (10, 18)],
            ],
            Tab(Screen::Peers) => &[&[(3, 15), (10, 4), (17, 15), (3, 15)]],
            Tab(Screen::Db) => &[
                &[
                    (4, 4),
                    (16, 4),
                    (17, 5),
                    (17, 15),
                    (16, 16),
                    (4, 16),
                    (3, 15),
                    (3, 5),
                    (4, 4),
                ],
                &[(3, 10), (17, 10)],
                &[(6, 7), (7, 7)],
                &[(6, 13), (7, 13)],
            ],
            Tab(Screen::Mempool) => &[
                &[(2, 7), (10, 3), (18, 7), (10, 11), (2, 7)],
                &[(2, 11), (10, 15), (18, 11)],
                &[(2, 15), (10, 19), (18, 15)],
            ],
            Tab(Screen::Wallet) => &[
                &[
                    (16, 7),
                    (16, 5),
                    (4, 5),
                    (3, 6),
                    (3, 15),
                    (4, 16),
                    (16, 16),
                    (16, 14),
                ],
                &[(17, 9), (12, 9), (12, 12), (17, 12), (17, 9)],
            ],
            Tab(Screen::Logs) => &[&[(3, 5), (8, 10), (3, 15)], &[(10, 15), (17, 15)]],
            Tab(Screen::Stats) => &[
                &[(4, 16), (4, 11)],
                &[(10, 16), (10, 4)],
                &[(16, 16), (16, 8)],
            ],
        };
        let scale = self.w.min(self.h) as f32 / 23.;
        let cx = (self.w - 1) as f32 / 2.;
        let cy = (self.h - 1) as f32 / 2.;
        let pos = |(x, y): (u8, u8)| {
            (
                cx + (f32::from(x) - 10.) * scale,
                cy + (f32::from(y) - 10.) * scale,
            )
        };
        let ink = self.ramp(color, 0., 1., 24);
        let weight = if icon == Tab(Screen::Stats) {
            1.42
        } else {
            0.87
        };
        for path in paths {
            for pair in path.windows(2) {
                self.stroke(pos(pair[0]), pos(pair[1]), (scale * weight).max(0.58), ink);
            }
        }
        if icon == Tab(Screen::Peers) {
            for &point in &paths[0][..3] {
                self.stroke(pos(point), pos(point), 2.65 * scale, ink);
            }
        }
    }
}
