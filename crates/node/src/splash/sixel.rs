use super::*;
use crate::sixel::{encode_indexed, CellSize};

#[derive(Default)]
pub(crate) struct Sixel {
    shown: Option<Placement>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    viewport: Rect,
    pub(super) fallback: Rect,
    logo: Rect,
    text: Option<Rect>,
}

impl Placement {
    pub(crate) fn new(viewport: Rect, cell: CellSize) -> Option<Self> {
        let CellSize {
            width: w,
            height: h,
        } = cell;
        let layout = SplashLayout::new(viewport);
        let logo = layout.logo;
        // The two origins are in terminal cells. Sizes are physical pixels.
        // Whole SIXEL bands avoid scrolling on short viewports.
        let side = (logo.width * w).min(logo.height * h).min(720) / 6 * 6;
        if side < 120 {
            return None;
        }
        let art = Rect::new(
            logo.x + (logo.width * w - side + w) / (2 * w),
            logo.y + (logo.height * h - side + h) / (2 * h),
            side,
            side,
        );
        let cols = side / w;
        let rows = side / h;
        let size = cols.min(rows * 2) & !1;
        let fallback = Rect::new(
            art.x + (cols - size) / 2,
            art.y + (rows - size / 2) / 2,
            size,
            size / 2,
        );
        let text = (layout.large_type && layout.gap > 0).then(|| {
            Rect::new(
                layout.text.x,
                layout.text.y,
                layout.text.width * w,
                wordmark::HEIGHT * h,
            )
        });
        Some(Self {
            viewport,
            logo: art,
            fallback,
            text,
        })
    }
}

impl Sixel {
    pub(crate) fn take_visible(&mut self) -> bool {
        self.shown.take().is_some()
    }

    // Prepare bytes before Ratatui flushes the character frame. This avoids a
    // visible low-resolution frame during the initial rasterization.
    pub(crate) fn prepare(&mut self, target: Placement) -> Vec<u8> {
        if self.shown == Some(target) {
            return Vec::new();
        }
        let mut image = Vec::new();
        let side = usize::from(target.logo.width);
        let resolution = side.min(288);
        let src = SplashCache::grid::<1>(resolution, resolution);
        let samples: Vec<_> = (0..resolution * resolution)
            .map(|n| src.sample_rgb(n % resolution, n / resolution, 1.0))
            .collect();
        // Interpolate between the sampled texels instead of repeating large
        // square pixels on high-DPI displays.
        let scale = (resolution - 1) as f32 / (side - 1) as f32;
        let blend = |a: (u8, u8, u8), b: (u8, u8, u8), t: f32| {
            let mix =
                |v: u8, w: u8| (f32::from(v) + (f32::from(w) - f32::from(v)) * t).round() as u8;
            (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
        };
        image.extend_from_slice(b"\x1b7");
        encode(&mut image, target.logo, |x, y| {
            let u = x as f32 * scale;
            let v = y as f32 * scale;
            let i = (u as usize).min(resolution - 2);
            let j = (v as usize).min(resolution - 2);
            let row = |line: usize| {
                let pos = line * resolution + i;
                blend(samples[pos], samples[pos + 1], u - i as f32)
            };
            blend(row(j), row(j + 1), v - j as f32)
        });
        if let Some(text) = target.text {
            encode(&mut image, text, |x, y| {
                wordmark::pixel(x, y, text.width.into(), text.height.into())
            });
        }
        image.extend_from_slice(b"\x1b8");
        self.shown = Some(target);
        image
    }
}

const COLORS: usize = 256;

/// Four color ramps preserve the difference between green glass and grey metal.
fn encode(out: &mut Vec<u8>, rect: Rect, mut pixel: impl FnMut(usize, usize) -> (u8, u8, u8)) {
    let width = usize::from(rect.width);
    let height = usize::from(rect.height);
    let mut sums = [[0u32; 4]; COLORS];
    let mut indices = Vec::with_capacity(width * height);
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = pixel(x, y);
            let tint = (usize::from(r) * 4 / usize::from(g.max(1))).min(3);
            let index = tint * 64 + usize::from(g / 4);
            let sum = &mut sums[index];
            sum[0] += u32::from(r);
            sum[1] += u32::from(g);
            sum[2] += u32::from(b);
            sum[3] += 1;
            indices.push(index as u8);
        }
    }
    let mut palette = Vec::new();
    let mut remap = [0; COLORS];
    for (i, [r, g, b, n]) in sums.into_iter().enumerate() {
        if n != 0 {
            remap[i] = palette.len() as u8;
            let avg = |v| ((v + n / 2) / n) as u8;
            palette.push((avg(r), avg(g), avg(b)));
        }
    }
    for index in &mut indices {
        *index = remap[usize::from(*index)];
    }
    encode_indexed(out, rect, &indices, &palette);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_art_covers_the_cell_fallback_and_respects_text_rows() {
        for (cols, rows) in [(80, 24), (104, 34), (105, 34), (144, 42), (200, 56)] {
            for (w, h) in [(7, 15), (8, 16), (10, 22), (14, 23), (18, 38)] {
                let viewport = Rect::new(0, 0, cols, rows);
                let placement = Placement::new(
                    viewport,
                    CellSize {
                        width: w,
                        height: h,
                    },
                )
                .unwrap();
                let bounds = SplashLayout::new(viewport);
                let logo = placement.logo;
                assert_eq!(logo.width, logo.height);
                assert!(logo.width <= 720 && logo.width.is_multiple_of(6));
                let art = placement.fallback;
                assert!(art.x >= logo.x && art.y >= logo.y);
                assert!((art.right() - logo.x) * w <= logo.width);
                assert!((art.bottom() - logo.y) * h <= logo.height);
                assert!(logo.x * w + logo.width <= bounds.logo.right() * w);
                assert!(logo.y * h + logo.height <= bounds.logo.bottom() * h);
                let text = placement.text.unwrap();
                assert_eq!(text.width, wordmark::WIDTH * w);
                assert_eq!(text.height, wordmark::HEIGHT * h);
            }
        }
    }

    #[test]
    fn single_image_pair_per_viewport_and_one_clear_on_dismissal() {
        let mut renderer = Sixel::default();
        let target = Placement::new(
            Rect::new(0, 0, 80, 24),
            CellSize {
                width: 6,
                height: 12,
            },
        )
        .unwrap();
        let first = renderer.prepare(target);
        assert!(first.starts_with(b"\x1b7") && first.ends_with(b"\x1b8"));
        assert_eq!(first.windows(2).filter(|w| *w == b"\x1bP").count(), 2);
        assert_eq!(first.windows(2).filter(|w| *w == b"\x1b\\").count(), 2);
        assert!(renderer.prepare(target).is_empty());
        assert!(renderer.take_visible());
        assert!(!renderer.take_visible());
    }
}
