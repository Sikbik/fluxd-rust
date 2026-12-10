//! Animated Emerald Medallion startup splash screen for the `fluxd-rust` TUI.
//!
//! Renders the obsidian brushed-titanium medallion, recessed luminous emerald halo ring,
//! and four 3D beveled frosted-glass Flux crystal shards using an analytic 2D signed-distance
//! field (SDF) with 4x4 MSAA geometry precomputation. Precomputing static geometry once per
//! viewport size keeps per-frame animation cost under a millisecond at ~30 FPS and releases
//! the cache as soon as the splash completes or is dismissed.

use std::f64::consts::{FRAC_PI_4, PI};
use std::time::Duration;

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

/// Total runtime of the startup splash animation before automatic handoff to the dashboard.
pub(crate) const SPLASH_DURATION: Duration = Duration::from_millis(2350);

/// Target redraw cadence during the splash (~30 FPS for silky animation without busy-spinning).
pub(crate) const SPLASH_FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Canvas background RGB matching the Emerald-Obsidian TUI theme (`Theme::bg`).
const CANVAS_BG: [f32; 3] = [8.0, 12.0, 16.0];

/// Medallion radial geometry in normalized `[-1.0, 1.0]` coordinates.
const R_OUTER_BEZEL: f64 = 0.882;
const R_BEZEL_CREST: f64 = 0.858;
const R_OUTER_GROOVE: f64 = 0.806;
const R_RING_CENTER: f64 = 0.782;
const R_INNER_GROOVE: f64 = 0.758;
const R_INNER_LIP: f64 = 0.742;

/// Center and scale mapping the official Flux SVG coordinates (`viewBox="0 0 30.71 30.71"`)
/// cleanly inside the recessed emerald halo ring (matching `docs/assets/logo.png`).
const SVG_CENTER_X: f64 = 15.525;
const SVG_CENTER_Y: f64 = 15.445;
const SVG_SCALE: f64 = 0.0628;

/// Bevel thickness of the 3D crystal-glass shard walls in normalized coordinates.
const SHARD_BEVEL_WIDTH: f64 = 0.056;

/// Official Flux mark vector geometry (`viewBox="0 0 30.71 30.71"`).
/// Top chevron roof (`Path_74`).
const FLUX_POLY_ROOF: &[(f64, f64)] = &[
    (24.05, 10.53),
    (24.05, 12.58),
    (20.33, 10.43),
    (19.33, 9.85),
    (18.33, 10.43),
    (13.59, 13.17),
    (12.59, 13.75),
    (12.59, 15.00),
    (10.74, 13.90),
    (9.74, 13.32),
    (8.74, 13.90),
    (7.00, 14.89),
    (7.00, 10.53),
    (15.52, 5.62),
];

/// Small lower-left hexagon (`Path_76`).
const FLUX_POLY_SMALL_HEX: &[(f64, f64)] = &[
    (12.46, 17.22),
    (12.46, 20.37),
    (9.73, 21.94),
    (7.00, 20.37),
    (7.00, 17.22),
    (9.72, 15.65),
];

/// Large right-center hexagon (`Path_75`).
const FLUX_POLY_BIG_HEX: &[(f64, f64)] = &[
    (24.05, 14.91),
    (24.05, 20.38),
    (19.32, 23.11),
    (14.59, 20.38),
    (14.59, 14.91),
    (19.33, 12.18),
];

/// Bottom-center diagonal prism (`Path_73`).
const FLUX_POLY_BOTTOM: &[(f64, f64)] = &[
    (17.29, 24.27),
    (15.53, 25.27),
    (11.75, 23.09),
    (13.47, 22.09),
    (13.54, 22.09),
];

const SHARD_POLYS: [&[(f64, f64)]; 4] = [
    FLUX_POLY_ROOF,
    FLUX_POLY_SMALL_HEX,
    FLUX_POLY_BIG_HEX,
    FLUX_POLY_BOTTOM,
];

/// Sub-cell 1/8th horizontal block glyphs for ultra-smooth progress animation.
const PARTIAL_BLOCKS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// Color fidelity requested by the TUI renderer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SplashPaletteMode {
    TrueColor,
    Ansi256,
    Mono,
}

/// Precomputed 2x2-quadrant MSAA geometry and lighting factors for a given logo column width.
///
/// Each terminal cell maps to a 2x2 subpixel block (`sub_w = size * 2`, `sub_h = size`),
/// doubling horizontal resolution with optimal 2-color Unicode quadrant partitioning (`▀▌▘▝▖▗▞`).
#[derive(Clone, Debug)]
pub(crate) struct SplashCache {
    size: usize,
    sub_w: usize,
    pixels: Vec<CachedPixel>,
}

#[derive(Clone, Copy, Debug)]
struct CachedPixel {
    u: f32,
    v: f32,
    r: f32,
    /// Angular distance from top apex (`12 o'clock`, `theta = -PI/2`) in `[0.0, 1.0]`.
    arc_from_top: f32,
    medallion_mask: f32,
    outer_aura: f32,
    base_metal: [f32; 3],
    bezel_spec: f32,
    ring_core: f32,
    ring_bloom: f32,
    shard_shadow: [f32; 4],
    shard_spill: [f32; 4],
    shard_cov: [f32; 4],
    shard_rgb: [f32; 3],
    shard_rim: f32,
}

/// Inputs required to render one frame of the startup splash.
pub(crate) struct SplashRenderParams<'a> {
    pub progress: f64,
    pub stage_index: usize,
    pub startup_status: Option<&'a str>,
    pub version: &'a str,
    pub mode: SplashPaletteMode,
    pub map_rgb: fn(u8, u8, u8) -> Color,
}

impl SplashCache {
    /// Builds (or reuses) the cached geometry for `size` subpixels per side.
    pub(crate) fn for_size(slot: &mut Option<Self>, size: usize) -> &Self {
        let rebuild = slot.as_ref().is_none_or(|cache| cache.size != size);
        if rebuild {
            *slot = Some(Self::build(size));
        }
        slot.as_ref().expect("splash cache initialized")
    }

    /// Evaluates one frame's RGB color for subpixel `(px, py)` (`0..sub_w`, `0..sub_h`) at `progress`.
    pub(crate) fn sample_rgb(&self, px: usize, py: usize, progress: f64) -> (u8, u8, u8) {
        let p = progress.clamp(0.0, 1.0) as f32;
        let pix = &self.pixels[py * self.sub_w + px];

        // Phase 1: Smooth radial emergence of the obsidian titanium medallion (no pixel stepping).
        let med_global = smoothstep_f32(0.00, 0.22, p);
        let radial_wave = smoothstep_f32(pix.r * 0.13, pix.r * 0.13 + 0.15, p);
        let med_reveal = (med_global * 0.65 + radial_wave * 0.35).clamp(0.0, 1.0);

        // Phase 2: Dual-head emerald laser sparks racing symmetrically from 12 o'clock to 6 o'clock.
        let arc_head = ease_in_out_cubic(smoothstep_f32(0.05, 0.48, p));
        let ring_lit = smoothstep_f32(pix.arc_from_top - 0.035, pix.arc_from_top + 0.015, arc_head);
        let spark_dist = (pix.arc_from_top - arc_head).abs();
        let spark_active = smoothstep_f32(0.04, 0.09, p) * (1.0 - smoothstep_f32(0.45, 0.55, p));
        let spark_flare = (1.0 - (spark_dist / 0.16).clamp(0.0, 1.0)).powi(2) * spark_active;

        // Bottom collision bloom when the two ignition sparks meet at 6 o'clock.
        let impact_t = smoothstep_f32(0.43, 0.50, p) * (1.0 - smoothstep_f32(0.50, 0.66, p));
        let impact_loc = (1.0 - ((1.0 - pix.arc_from_top) / 0.34).clamp(0.0, 1.0)).powi(2);

        // Gentle breathing emerald halo once the full medallion settles.
        let breath_amp = smoothstep_f32(0.74, 0.90, p);
        let breath = 1.0 + 0.08 * breath_amp * ((p - 0.74) * 24.0).sin();

        // Phase 3: Staggered 4-shard crystal ignition (edge-first emerald bevels, then frosted core).
        let shard_windows: [(f32, f32); 4] = [
            (0.20, 0.44), // Top chevron roof
            (0.30, 0.52), // Small lower-left hex
            (0.38, 0.60), // Large lower-right hex
            (0.48, 0.66), // Bottom prism
        ];
        let mut shard_fill_alpha = [0.0f32; 4];
        let mut shard_edge_flash = [0.0f32; 4];
        for i in 0..4 {
            let (s0, s1) = shard_windows[i];
            let local = ((p - s0) / (s1 - s0)).clamp(0.0, 1.0);
            shard_fill_alpha[i] = ease_out_cubic(smoothstep_f32(0.14, 1.0, local));
            // Bright laser-cut emerald outline pulse during shard materialization.
            let rise = smoothstep_f32(0.0, 0.30, local);
            let settle = 1.0 - smoothstep_f32(0.30, 0.92, local);
            shard_edge_flash[i] = rise * settle;
        }

        // Phase 4: Diagonal studio specular glint sweeping cleanly across glass and titanium bezel.
        let diag = pix.u * 0.62 + pix.v * 0.78;
        let sweep_t = smoothstep_f32(0.58, 0.86, p);
        let sweep_active = smoothstep_f32(0.56, 0.62, p) * (1.0 - smoothstep_f32(0.82, 0.89, p));
        let sweep_pos = -1.35 + sweep_t * 2.70;
        let sweep_band =
            (1.0 - ((diag - sweep_pos).abs() / 0.22).clamp(0.0, 1.0)).powi(2) * sweep_active;

        // Start from Cyber-Obsidian canvas.
        let mut c = CANVAS_BG;

        // 1. Soft outer emerald ambient aura around the coin.
        let aura_power =
            (0.24 * med_reveal + 0.76 * ring_lit) * breath + impact_t * (0.28 + 0.55 * impact_loc);
        let aura = (pix.outer_aura * aura_power).clamp(0.0, 1.0);
        if aura > 0.0 {
            c = add_rgb(c, [8.0, 56.0, 44.0], aura);
        }

        // 2. Brushed dark titanium outer bezel + machined obsidian inner plate.
        if pix.medallion_mask > 0.0 {
            let mut metal = pix.base_metal;

            // Cast drop shadows + emerald caustic bounce from materialized shards onto the dish.
            let mut shadow_acc = 0.0f32;
            let mut spill_acc = 0.0f32;
            for i in 0..4 {
                shadow_acc = shadow_acc.max(pix.shard_shadow[i] * shard_fill_alpha[i]);
                spill_acc +=
                    pix.shard_spill[i] * (shard_fill_alpha[i] * 0.82 + shard_edge_flash[i] * 0.90);
            }
            let darken = 1.0 - 0.74 * shadow_acc.clamp(0.0, 1.0);
            metal[0] *= darken;
            metal[1] *= darken;
            metal[2] *= darken;

            if spill_acc > 0.0 {
                let sp = spill_acc.clamp(0.0, 1.30) * breath;
                metal = add_rgb(metal, [14.0, 136.0, 102.0], sp * 0.62);
            }

            // Recessed emerald halo bloom reflecting onto the titanium trench walls.
            let bloom_strength =
                (ring_lit * breath + spark_flare * 1.25 + impact_t * impact_loc).clamp(0.0, 1.6);
            if pix.ring_bloom > 0.0 && bloom_strength > 0.0 {
                metal = add_rgb(metal, [22.0, 166.0, 126.0], pix.ring_bloom * bloom_strength);
            }

            // Razor-crisp glowing neon emerald ring core + blazing mint spark heads.
            if pix.ring_core > 0.0 {
                let core_a = (pix.ring_core * (ring_lit * breath)).clamp(0.0, 1.0);
                metal = lerp_rgb(metal, [128.0, 255.0, 214.0], core_a);
                let spark_a =
                    (pix.ring_core * (spark_flare + impact_t * impact_loc * 0.90)).clamp(0.0, 1.0);
                if spark_a > 0.0 {
                    metal = lerp_rgb(metal, [242.0, 255.0, 250.0], spark_a);
                }
            }

            // Subtle glint across the machined titanium bezel during specular sweep.
            if sweep_band > 0.0 && pix.bezel_spec > 0.0 {
                metal = add_rgb(
                    metal,
                    [145.0, 200.0, 195.0],
                    sweep_band * pix.bezel_spec * 0.60,
                );
            }

            c = lerp_rgb(c, metal, pix.medallion_mask * med_reveal);
        }

        // 3. The four 3D beveled frosted-glass Flux crystal shards.
        let mut total_fill = 0.0f32;
        let mut total_flash = 0.0f32;
        for i in 0..4 {
            total_fill += pix.shard_cov[i] * shard_fill_alpha[i];
            total_flash += pix.shard_cov[i] * shard_edge_flash[i];
        }
        let total_fill = total_fill.clamp(0.0, 1.0);
        let total_flash = total_flash.clamp(0.0, 1.0);

        if total_fill > 0.0 || total_flash > 0.0 {
            let mut glass = pix.shard_rgb;

            // Gentle emerald bevel breathing pulse.
            if pix.shard_rim > 0.0 {
                glass = add_rgb(
                    glass,
                    [28.0, 110.0, 84.0],
                    pix.shard_rim * (breath - 0.92).max(0.0) * 1.4,
                );
            }

            // Diagonal glass specular sweep — extra crisp sparkle along beveled crystal edges!
            if sweep_band > 0.0 {
                let face_glint = sweep_band * 0.34;
                let rim_glint = sweep_band * pix.shard_rim * 0.72;
                glass = add_rgb(glass, [205.0, 255.0, 242.0], face_glint + rim_glint);
            }

            // Blend frosted crystal shard onto the obsidian plate.
            if total_fill > 0.0 {
                c = lerp_rgb(c, glass, total_fill);
            }

            // Edge-first emerald ignition glow while each shard materializes.
            if total_flash > 0.0 {
                let edge_glow = (0.35 + 0.95 * pix.shard_rim) * total_flash;
                c = add_rgb(c, [72.0, 255.0, 196.0], edge_glow * 0.85);
            }
        }

        (
            c[0].round().clamp(0.0, 255.0) as u8,
            c[1].round().clamp(0.0, 255.0) as u8,
            c[2].round().clamp(0.0, 255.0) as u8,
        )
    }

    fn build(size: usize) -> Self {
        // 2x2 subpixel quadrants per terminal cell (`sub_w = 2 * cols`, `sub_h = 2 * rows = cols`),
        // with 2x2 MSAA inside every quadrant (16 SDF evaluations per terminal cell).
        const MSAA: usize = 2;
        let sub_w = size * 2;
        let sub_h = size;
        let inv_samples = 1.0 / (MSAA * MSAA) as f64;
        let inv_w = 2.0 / sub_w as f64;
        let inv_h = 2.0 / sub_h as f64;
        let sub_step = 1.0 / MSAA as f64;
        // Ensure the neon ring filament remains razor-crisp even on small 80x24 terminals.
        let ring_sigma = 0.0115_f64.max(1.00 / sub_h as f64);

        // Pre-transform the 4 official Flux SVG polygons into normalized [-1, 1] space.
        let norm_polys: [Vec<(f64, f64)>; 4] = std::array::from_fn(|i| {
            SHARD_POLYS[i]
                .iter()
                .map(|&(sx, sy)| {
                    (
                        (sx - SVG_CENTER_X) * SVG_SCALE,
                        (sy - SVG_CENTER_Y) * SVG_SCALE,
                    )
                })
                .collect()
        });

        // Studio directional light vectors matching docs/assets/logo.png.
        let key_len = (0.62_f64 * 0.62 + 0.78 * 0.78).sqrt();
        let l_key = (-0.62 / key_len, -0.78 / key_len);
        let fill_len = (0.58_f64 * 0.58 + 0.81 * 0.81).sqrt();
        let l_fill = (0.58 / fill_len, 0.81 / fill_len);

        let mut pixels = Vec::with_capacity(sub_w * sub_h);
        for py in 0..sub_h {
            let cy_norm = (py as f64 + 0.5) * inv_h - 1.0;
            for px in 0..sub_w {
                let cx_norm = (px as f64 + 0.5) * inv_w - 1.0;
                let center_r = (cx_norm * cx_norm + cy_norm * cy_norm).sqrt();
                let center_theta = cy_norm.atan2(cx_norm);
                // Shortest angular distance from top apex (-PI/2), normalized to [0, 1].
                let mut d_top = (center_theta + PI * 0.5).abs();
                if d_top > PI {
                    d_top = 2.0 * PI - d_top;
                }
                let arc_from_top = (d_top / PI).clamp(0.0, 1.0) as f32;

                let mut med_mask = 0.0;
                let mut outer_aura = 0.0;
                let mut base_metal = [0.0f64; 3];
                let mut bezel_spec = 0.0;
                let mut ring_core = 0.0;
                let mut ring_bloom = 0.0;
                let mut shard_shadow = [0.0f64; 4];
                let mut shard_spill = [0.0f64; 4];
                let mut shard_cov = [0.0f64; 4];
                let mut shard_rgb_acc = [0.0f64; 3];
                let mut shard_rim_acc = 0.0;
                let mut shard_hits = 0.0;

                for sy in 0..MSAA {
                    let v = (py as f64 + (sy as f64 + 0.5) * sub_step) * inv_h - 1.0;
                    for sx in 0..MSAA {
                        let u = (px as f64 + (sx as f64 + 0.5) * sub_step) * inv_w - 1.0;
                        let r = (u * u + v * v).sqrt();
                        let theta = v.atan2(u);

                        // Outer soft ambient emerald aura (fades cleanly to zero before box edge).
                        if r > R_OUTER_BEZEL - 0.01 && r < 0.995 {
                            let dr = (r - R_OUTER_BEZEL).max(0.0);
                            let falloff = (-dr * 15.0).exp();
                            let edge_taper = 1.0 - smoothstep_f64(0.92, 0.995, r);
                            outer_aura += falloff * edge_taper;
                        }

                        if r <= R_OUTER_BEZEL {
                            med_mask += 1.0;
                            let (m_rgb, b_spec) = shade_obsidian_medallion(u, v, r, theta);
                            base_metal[0] += m_rgb[0];
                            base_metal[1] += m_rgb[1];
                            base_metal[2] += m_rgb[2];
                            bezel_spec += b_spec;

                            // Recessed luminous emerald halo ring & trench wall bloom.
                            let d_ring = (r - R_RING_CENTER).abs();
                            let core = (-(d_ring / ring_sigma).powi(2) * 1.45).exp();
                            // Slight natural specular modulation around ring circumference.
                            let ring_var = 0.86
                                + 0.14 * (theta - (-PI * 0.5)).cos().abs()
                                + 0.10 * (theta - FRAC_PI_4).cos().max(0.0);
                            ring_core += (core * ring_var).clamp(0.0, 1.0);

                            if r > 0.69 && r < 0.836 {
                                // Keep emerald bloom crisp inside the recessed ring channel so the
                                // outer dark brushed titanium rim retains cool steel contrast.
                                let outward_damp = if r > R_OUTER_GROOVE { 0.42 } else { 1.0 };
                                let bloom = (-d_ring / 0.032).exp() * 0.54 * outward_damp;
                                ring_bloom += bloom;
                            }
                        }

                        // Evaluate the 4 Flux crystal shards + cast shadows + emerald caustic spill.
                        if r < R_INNER_GROOVE {
                            for (idx, poly) in norm_polys.iter().enumerate() {
                                let (sd, nx, ny) = polygon_sdf_normal(u, v, poly);
                                if sd <= 0.0 {
                                    shard_cov[idx] += 1.0;
                                    let (s_rgb, s_rim) = shade_emerald_crystal_shard(
                                        u, v, sd, nx, ny, l_key, l_fill,
                                    );
                                    shard_rgb_acc[0] += s_rgb[0];
                                    shard_rgb_acc[1] += s_rgb[1];
                                    shard_rgb_acc[2] += s_rgb[2];
                                    shard_rim_acc += s_rim;
                                    shard_hits += 1.0;
                                } else if sd < 0.14 {
                                    // Emerald caustic spill pooling onto the obsidian plate,
                                    // biased slightly toward the glowing bottom-right glass bevels.
                                    let fill_bias =
                                        0.55 + 0.45 * (nx * l_fill.0 + ny * l_fill.1).max(0.0);
                                    let spill = (-sd / 0.036).exp() * fill_bias;
                                    shard_spill[idx] += spill;
                                }

                                // Soft cast drop shadow offset down-right from key light.
                                let (sh_sd, _, _) = polygon_sdf_normal(u - 0.022, v - 0.026, poly);
                                if sh_sd < 0.032 {
                                    let sh = 1.0 - smoothstep_f64(-0.012, 0.032, sh_sd);
                                    shard_shadow[idx] += sh;
                                }
                            }
                        }
                    }
                }

                let metal_norm = if med_mask > 0.0 { 1.0 / med_mask } else { 0.0 };
                let shard_norm = if shard_hits > 0.0 {
                    1.0 / shard_hits
                } else {
                    0.0
                };

                pixels.push(CachedPixel {
                    u: cx_norm as f32,
                    v: cy_norm as f32,
                    r: center_r as f32,
                    arc_from_top,
                    medallion_mask: (med_mask * inv_samples) as f32,
                    outer_aura: (outer_aura * inv_samples) as f32,
                    base_metal: [
                        (base_metal[0] * metal_norm) as f32,
                        (base_metal[1] * metal_norm) as f32,
                        (base_metal[2] * metal_norm) as f32,
                    ],
                    bezel_spec: (bezel_spec * metal_norm) as f32,
                    ring_core: (ring_core * inv_samples) as f32,
                    ring_bloom: (ring_bloom * inv_samples) as f32,
                    shard_shadow: [
                        (shard_shadow[0] * inv_samples) as f32,
                        (shard_shadow[1] * inv_samples) as f32,
                        (shard_shadow[2] * inv_samples) as f32,
                        (shard_shadow[3] * inv_samples) as f32,
                    ],
                    shard_spill: [
                        (shard_spill[0] * inv_samples) as f32,
                        (shard_spill[1] * inv_samples) as f32,
                        (shard_spill[2] * inv_samples) as f32,
                        (shard_spill[3] * inv_samples) as f32,
                    ],
                    shard_cov: [
                        (shard_cov[0] * inv_samples) as f32,
                        (shard_cov[1] * inv_samples) as f32,
                        (shard_cov[2] * inv_samples) as f32,
                        (shard_cov[3] * inv_samples) as f32,
                    ],
                    shard_rgb: [
                        (shard_rgb_acc[0] * shard_norm) as f32,
                        (shard_rgb_acc[1] * shard_norm) as f32,
                        (shard_rgb_acc[2] * shard_norm) as f32,
                    ],
                    shard_rim: (shard_rim_acc * shard_norm) as f32,
                });
            }
        }

        Self {
            size,
            sub_w,
            pixels,
        }
    }
}

/// Computes the responsive medallion width in terminal columns (always even; renders at
/// `size * 2` horizontal by `size` vertical 2x2 quadrant micro-pixels).
pub(crate) fn choose_logo_size(area: Rect) -> usize {
    // Reserve rows for breathing space + wordmark + subtitle + stages + bar + status.
    let chrome_rows: u16 = if area.height >= 30 { 11 } else { 8 };
    let avail_rows = area.height.saturating_sub(chrome_rows) as usize;
    let max_by_height = avail_rows * 2;
    let max_by_width = area.width.saturating_sub(6) as usize;
    let even = (max_by_height.min(max_by_width).min(96)) & !1;
    if even < 20 {
        0
    } else {
        even
    }
}

/// Renders the animated emerald medallion startup splash directly into `frame`.
pub(crate) fn draw_emerald_splash(
    frame: &mut Frame<'_>,
    cache_slot: &mut Option<SplashCache>,
    params: &SplashRenderParams<'_>,
) {
    let area = frame.area();
    let progress = params.progress.clamp(0.0, 1.0);
    let bg_color = (params.map_rgb)(8, 12, 16);
    let base_style = match params.mode {
        SplashPaletteMode::Mono => Style::default(),
        _ => Style::default().bg(bg_color),
    };

    let logo_px = choose_logo_size(area);
    let logo_rows = (logo_px / 2) as u16;
    let show_subtitle = area.height >= 15;
    let show_stages = area.height >= 18 && area.width >= 48;
    let spacious_bar = area.height >= 26;
    let chrome_rows: u16 = 1 /* wordmark */
        + u16::from(show_subtitle)
        + 1 /* spacer */
        + u16::from(show_stages)
        + u16::from(show_stages && spacious_bar) /* gap between stages and bar */
        + 1 /* progress bar */
        + u16::from(spacious_bar) /* gap between bar and status */
        + 1; /* status + skip hint */
    let total_height = if logo_rows > 0 {
        logo_rows + 1 + chrome_rows
    } else {
        chrome_rows
    };

    let top = area.y + area.height.saturating_sub(total_height) / 2;
    let mut y = top;

    // 1. High-density 2x2 quadrant-partitioned emerald medallion (4 subpixels per cell, zero gaps).
    if logo_px > 0 {
        let cache = SplashCache::for_size(cache_slot, logo_px);
        let mut logo_lines: Vec<Line<'static>> = Vec::with_capacity(logo_rows as usize);
        for row_idx in 0..logo_rows as usize {
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(logo_px);
            let sy = row_idx * 2;
            for col in 0..logo_px {
                let sx = col * 2;
                let tl = cache.sample_rgb(sx, sy, progress);
                let tr = cache.sample_rgb(sx + 1, sy, progress);
                let bl = cache.sample_rgb(sx, sy + 1, progress);
                let br = cache.sample_rgb(sx + 1, sy + 1, progress);
                if params.mode == SplashPaletteMode::Mono {
                    spans.push(Span::raw(mono_quadrant_block(tl, tr, bl, br)));
                } else {
                    let (glyph, fg_rgb, bg_rgb) = best_quadrant_cell(tl, tr, bl, br);
                    spans.push(Span::styled(
                        glyph,
                        Style::default()
                            .fg((params.map_rgb)(fg_rgb.0, fg_rgb.1, fg_rgb.2))
                            .bg((params.map_rgb)(bg_rgb.0, bg_rgb.1, bg_rgb.2)),
                    ));
                }
            }
            logo_lines.push(Line::from(spans).alignment(Alignment::Center));
        }
        let draw_rows = logo_rows.min(area.bottom().saturating_sub(y));
        if draw_rows > 0 {
            frame.render_widget(
                Paragraph::new(logo_lines).style(base_style),
                Rect::new(area.x, y, area.width, draw_rows),
            );
        }
        y = y.saturating_add(logo_rows + 1);
    }

    let mut render_row = |line: Line<'static>, y_pos: &mut u16| {
        if *y_pos < area.bottom() {
            frame.render_widget(
                Paragraph::new(vec![line]).style(base_style),
                Rect::new(area.x, *y_pos, area.width, 1),
            );
        }
        *y_pos = y_pos.saturating_add(1);
    };

    // 2. Centered fixed-width wordmark with smooth per-character luminance wave (zero jitter).
    let wordmark = build_wordmark_line(progress, params.mode, params.map_rgb);
    render_row(wordmark, &mut y);

    // 3. Subtitle + PURE RUST pill line with smooth fade-in.
    if show_subtitle {
        let sub_alpha = smoothstep_f64(0.22, 0.50, progress) as f32;
        let subtitle = build_subtitle_line(
            area.width,
            params.version,
            sub_alpha,
            params.mode,
            params.map_rgb,
        );
        render_row(subtitle, &mut y);
    }

    y = y.saturating_add(1);

    // 4. Four-stage boot pipeline tracker.
    if show_stages {
        let stage_alpha = smoothstep_f64(0.16, 0.44, progress) as f32;
        let stages = build_stage_line(
            params.stage_index,
            progress,
            stage_alpha,
            params.mode,
            params.map_rgb,
        );
        render_row(stages, &mut y);
        if spacious_bar {
            y = y.saturating_add(1);
        }
    }

    // 5. Sub-cell 1/8th-block emerald gradient progress bar.
    let bar_width = area.width.saturating_sub(10).clamp(16, 48) as usize;
    let bar_line = build_emerald_progress_bar(progress, bar_width, params.mode, params.map_rgb);
    render_row(bar_line, &mut y);

    if spacious_bar {
        y = y.saturating_add(1);
    }

    // 6. Startup status + subtle skip hint.
    let status_alpha = smoothstep_f64(0.10, 0.34, progress) as f32;
    let status_text = params
        .startup_status
        .unwrap_or("Ready  ·  launching terminal dashboard");
    let status_line = build_status_line(
        area.width,
        status_text,
        status_alpha,
        params.mode,
        params.map_rgb,
    );
    render_row(status_line, &mut y);
}

/// Shades the brushed dark-titanium outer bezel, milled ring groove, and inner obsidian plate.
fn shade_obsidian_medallion(u: f64, v: f64, r: f64, theta: f64) -> ([f64; 3], f64) {
    // Directional light response: peaks at top-left (-135 deg), subtle cool bounce at bottom-right.
    let ang_tl = (theta - (-3.0 * FRAC_PI_4)).cos();
    let tl_lit = (0.5 + 0.5 * ang_tl).powf(1.65);
    let br_bounce = (theta - FRAC_PI_4).cos().max(0.0).powf(2.8);
    // Concentric lathe brush grain + subtle angular anisotropic metallic sheen.
    let lathe = 0.5
        + 0.32 * (r * 210.0).sin()
        + 0.14 * (r * 98.0 + theta * 2.0).cos()
        + 0.08 * (theta * 14.0).sin();
    let grain = (lathe - 0.5) * 14.0;

    if r >= R_OUTER_GROOVE {
        // Outer brushed dark-titanium bezel (r = 0.806..0.882) with sharp studio top-left rim light.
        let t = ((r - R_OUTER_GROOVE) / (R_OUTER_BEZEL - R_OUTER_GROOVE)).clamp(0.0, 1.0);
        // Sharp bright machined highlight crest near the outer rim (r ~ 0.858).
        let crest = (-((r - R_BEZEL_CREST) / 0.015).powi(2)).exp();
        let outer_taper = 1.0 - smoothstep_f64(0.868, R_OUTER_BEZEL, r) * 0.45;

        let base_lum = (16.0 + 62.0 * tl_lit + 18.0 * br_bounce + grain * 0.90) * outer_taper;
        let crest_boost = crest * (22.0 + 124.0 * tl_lit.powf(1.35) + 28.0 * br_bounce);
        let lum = (base_lum + crest_boost).clamp(6.0, 224.0);

        // Cool brushed dark-chrome titanium matching docs/assets/logo.png.
        let rgb = [
            (lum * 0.86).clamp(6.0, 212.0),
            (lum * 0.99 + t * 3.0).clamp(10.0, 224.0),
            (lum * 1.05 + t * 4.0).clamp(12.0, 232.0),
        ];
        (rgb, (0.38 + 0.62 * crest).clamp(0.0, 1.0))
    } else if r >= R_INNER_GROOVE {
        // Recessed dark gunmetal channel holding the glowing neon emerald ring.
        let trench = [
            8.0 + 12.0 * tl_lit,
            18.0 + 18.0 * tl_lit,
            20.0 + 18.0 * tl_lit,
        ];
        (trench, 0.25)
    } else {
        // Inner machined obsidian dish (r < 0.758) with studio top-left gradient & lathe sheen.
        let dir_grad = (0.5 - (u * 0.48 + v * 0.52) * 0.68).clamp(0.0, 1.0);
        let dish_lum = 15.0 + 36.0 * dir_grad.powf(1.35) + grain * 0.55;
        // Crisp inner bevel lip just inside the neon trench (r ~ 0.742).
        let inner_lip = (-((r - R_INNER_LIP) / 0.015).powi(2)).exp()
            * (10.0 + 48.0 * tl_lit + 14.0 * br_bounce);
        // Subtle recessed dark groove framing the inner plate.
        let rim_shade = 1.0 - smoothstep_f64(0.69, R_INNER_GROOVE, r) * 0.26;
        let lum = ((dish_lum + inner_lip) * rim_shade).clamp(8.0, 145.0);
        let rgb = [
            (lum * 0.76).clamp(8.0, 130.0),
            (lum * 1.02).clamp(12.0, 152.0),
            (lum * 1.07).clamp(14.0, 158.0),
        ];
        (rgb, (0.14 + 0.40 * (inner_lip / 60.0).clamp(0.0, 1.0)))
    }
}

/// Shades one subsample inside one of the four 3D beveled frosted-glass Flux crystal shards.
fn shade_emerald_crystal_shard(
    u: f64,
    v: f64,
    sd: f64,
    nx: f64,
    ny: f64,
    l_key: (f64, f64),
    l_fill: (f64, f64),
) -> ([f64; 3], f64) {
    // Directional light across the frosted crystal face (top-left bright silver-mint -> bottom-right sea-glass).
    let face_grad = (0.55 - (u * 0.56 + v * 0.76) * 0.58).clamp(0.0, 1.0);
    let frost_r = 104.0 + 96.0 * face_grad;
    let frost_g = 140.0 + 90.0 * face_grad;
    let frost_b = 135.0 + 88.0 * face_grad;

    if sd <= -SHARD_BEVEL_WIDTH {
        // Frosted silver-mint glass plateau.
        let depth_in = (-sd - SHARD_BEVEL_WIDTH).max(0.0);
        // Subtle translucent emerald subsurface glow bleeding inward from the lower-right bevels.
        let sub_edge = (-depth_in / 0.045).exp() * (nx * l_fill.0 + ny * l_fill.1).max(0.0);
        let r = (frost_r - sub_edge * 8.0).clamp(70.0, 232.0);
        let g = (frost_g + sub_edge * 34.0).clamp(100.0, 248.0);
        let b = (frost_b + sub_edge * 18.0).clamp(96.0, 244.0);
        ([r, g, b], 0.14 * sub_edge)
    } else {
        // 3D beveled translucent emerald glass wall (`bevel_t`: 0 = outer perimeter, 1 = plateau ridge).
        let bevel_t = (-sd / SHARD_BEVEL_WIDTH).clamp(0.0, 1.0);
        let ndotl_key = nx * l_key.0 + ny * l_key.1;
        let ndotl_fill = nx * l_fill.0 + ny * l_fill.1;

        // Sharp outer glass caustic edge & crisp inner chamfer ridge.
        let outer_edge = (1.0 - bevel_t / 0.30).clamp(0.0, 1.0).powi(2);
        let inner_ridge = (-((bevel_t - 0.90) / 0.12).powi(2)).exp();

        let (mut r, mut g, mut b) = if ndotl_key > 0.18 {
            // Top-left lit bevel facets: luminous icy mint-emerald crystal highlight.
            let k = ((ndotl_key - 0.18) / 0.82).clamp(0.0, 1.0);
            let r = 82.0 + 128.0 * k + 28.0 * inner_ridge;
            let g = 216.0 + 36.0 * k + 18.0 * inner_ridge;
            let b = 186.0 + 54.0 * k + 22.0 * inner_ridge;
            (r, g, b)
        } else {
            // Side & bottom-right facets: signature translucent glowing emerald glass walls!
            let glow = (0.35 + 0.65 * ndotl_fill.max(0.0)).clamp(0.0, 1.0);
            // Mid-bevel jewel emerald -> bright neon mint caustic along the outer lip -> deep refraction crease near ridge.
            let crease = (-((bevel_t - 0.78) / 0.18).powi(2)).exp();
            let base_r = 18.0 + 46.0 * glow * outer_edge;
            let base_g = 148.0 + 88.0 * glow * (0.35 + 0.65 * outer_edge);
            let base_b = 116.0 + 68.0 * glow * (0.35 + 0.65 * outer_edge);
            let dark = 1.0 - 0.42 * crease;
            (
                base_r * dark + 26.0 * inner_ridge,
                base_g * dark + 58.0 * inner_ridge,
                base_b * dark + 46.0 * inner_ridge,
            )
        };

        // Luminous emerald outer glass rim across every facet edge.
        r += outer_edge * 26.0;
        g += outer_edge * 58.0;
        b += outer_edge * 42.0;

        // Smooth blend onto the frosted plateau right at the top ridge.
        let ridge_blend = smoothstep_f64(0.84, 1.0, bevel_t);
        r = r + (frost_r - r) * ridge_blend;
        g = g + (frost_g - g) * ridge_blend;
        b = b + (frost_b - b) * ridge_blend;

        let rim_intensity = (0.45 + 0.55 * outer_edge).clamp(0.0, 1.0);
        (
            [
                r.clamp(10.0, 252.0),
                g.clamp(24.0, 255.0),
                b.clamp(22.0, 252.0),
            ],
            rim_intensity,
        )
    }
}

/// Exact signed distance and unit outward normal from `(px, py)` to the nearest edge of `poly`.
/// Negative distance = inside polygon; positive = outside.
fn polygon_sdf_normal(px: f64, py: f64, poly: &[(f64, f64)]) -> (f64, f64, f64) {
    let n = poly.len();
    let mut inside = false;
    let mut min_dist_sq = f64::INFINITY;
    let mut nearest_x = px;
    let mut nearest_y = py;
    let mut nearest_edge_nx = 0.0;
    let mut nearest_edge_ny = -1.0;

    let mut j = n.saturating_sub(1);
    for i in 0..n {
        let (ax, ay) = poly[j];
        let (bx, by) = poly[i];

        // Even-odd ray crossing test.
        if ((ay > py) != (by > py)) && (px < (bx - ax) * (py - ay) / (by - ay) + ax) {
            inside = !inside;
        }

        // Closest point on segment AB.
        let abx = bx - ax;
        let aby = by - ay;
        let ab_len_sq = abx * abx + aby * aby;
        let t = if ab_len_sq > 1e-12 {
            (((px - ax) * abx + (py - ay) * aby) / ab_len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let qx = ax + abx * t;
        let qy = ay + aby * t;
        let dx = px - qx;
        let dy = py - qy;
        let dist_sq = dx * dx + dy * dy;
        if dist_sq < min_dist_sq {
            min_dist_sq = dist_sq;
            nearest_x = qx;
            nearest_y = qy;
            let len = ab_len_sq.sqrt().max(1e-9);
            nearest_edge_nx = aby / len;
            nearest_edge_ny = -abx / len;
        }
        j = i;
    }

    let dist = min_dist_sq.sqrt();
    let (nx, ny) = if dist > 1e-7 {
        if inside {
            // Inside: outward normal points from P toward nearest boundary point Q.
            ((nearest_x - px) / dist, (nearest_y - py) / dist)
        } else {
            // Outside: outward normal points from Q toward P.
            ((px - nearest_x) / dist, (py - nearest_y) / dist)
        }
    } else {
        (nearest_edge_nx, nearest_edge_ny)
    };

    (if inside { -dist } else { dist }, nx, ny)
}

fn build_wordmark_line(
    progress: f64,
    mode: SplashPaletteMode,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Line<'static> {
    let letters: &[(&str, [f32; 3])] = &[
        ("F", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("L", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("U", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("X", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("D", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("-", [54.0, 244.0, 178.0]),
        (" ", CANVAS_BG),
        ("R", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("U", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("S", [240.0, 248.0, 247.0]),
        (" ", CANVAS_BG),
        ("T", [240.0, 248.0, 247.0]),
    ];

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(letters.len());
    let n = letters.len() as f64;
    for (idx, &(ch, target)) in letters.iter().enumerate() {
        let frac = idx as f64 / n;
        let t = smoothstep_f64(0.12 + frac * 0.22, 0.30 + frac * 0.22, progress) as f32;
        if mode == SplashPaletteMode::Mono {
            let shown = if t > 0.35 { ch } else { " " };
            spans.push(Span::styled(
                shown,
                Style::default().add_modifier(Modifier::BOLD),
            ));
        } else {
            let c = lerp_rgb(CANVAS_BG, target, t);
            // Subtle passing mint glint across the wordmark during the sheen phase.
            let glint = smoothstep_f64(0.60 + frac * 0.14, 0.68 + frac * 0.14, progress)
                * (1.0 - smoothstep_f64(0.68 + frac * 0.14, 0.80 + frac * 0.14, progress));
            let lit = if ch == " " {
                CANVAS_BG
            } else {
                add_rgb(c, [92.0, 255.0, 208.0], glint as f32 * 0.48)
            };
            spans.push(Span::styled(
                ch,
                Style::default()
                    .fg(map_rgb(
                        lit[0].round().clamp(0.0, 255.0) as u8,
                        lit[1].round().clamp(0.0, 255.0) as u8,
                        lit[2].round().clamp(0.0, 255.0) as u8,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    Line::from(spans).alignment(Alignment::Center)
}

fn build_subtitle_line(
    width: u16,
    version: &str,
    alpha: f32,
    mode: SplashPaletteMode,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Line<'static> {
    let show_pill = width >= 66;
    let parts: Vec<String> = if width >= 78 {
        vec![
            "Flux Full Node".to_string(),
            format!("v{version}"),
            "Consensus Parity v9.1.0".to_string(),
            "Proto 170021".to_string(),
        ]
    } else if width >= 54 {
        vec![
            "Pure-Rust Flux Node".to_string(),
            format!("v{version}"),
            "Proto 170021".to_string(),
        ]
    } else {
        vec!["Flux Full Node".to_string(), format!("v{version}")]
    };

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(parts.len() * 2 + 4);
    let txt_rgb = lerp_rgb(CANVAS_BG, [146.0, 178.0, 182.0], alpha);
    let sep_rgb = lerp_rgb(CANVAS_BG, [44.0, 204.0, 152.0], alpha);

    if show_pill {
        if mode == SplashPaletteMode::Mono {
            spans.push(Span::styled(
                "[PURE RUST]",
                Style::default().add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                "  ·  ",
                Style::default().add_modifier(Modifier::DIM),
            ));
        } else {
            let pill_bg = lerp_rgb(CANVAS_BG, [14.0, 38.0, 34.0], alpha);
            let dot_fg = lerp_rgb(CANVAS_BG, [66.0, 245.0, 179.0], alpha);
            let pill_txt = lerp_rgb(CANVAS_BG, [196.0, 232.0, 222.0], alpha);
            let bg_c = map_rgb(pill_bg[0] as u8, pill_bg[1] as u8, pill_bg[2] as u8);
            spans.push(Span::styled(
                " ● ",
                Style::default()
                    .fg(map_rgb(dot_fg[0] as u8, dot_fg[1] as u8, dot_fg[2] as u8))
                    .bg(bg_c),
            ));
            spans.push(Span::styled(
                "PURE RUST ",
                Style::default()
                    .fg(map_rgb(
                        pill_txt[0] as u8,
                        pill_txt[1] as u8,
                        pill_txt[2] as u8,
                    ))
                    .bg(bg_c)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                "  ·  ",
                Style::default().fg(map_rgb(
                    sep_rgb[0] as u8,
                    sep_rgb[1] as u8,
                    sep_rgb[2] as u8,
                )),
            ));
        }
    }

    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            let sep_style = if mode == SplashPaletteMode::Mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(map_rgb(
                    sep_rgb[0] as u8,
                    sep_rgb[1] as u8,
                    sep_rgb[2] as u8,
                ))
            };
            spans.push(Span::styled("  ·  ", sep_style));
        }
        let style = if mode == SplashPaletteMode::Mono {
            Style::default()
        } else {
            Style::default().fg(map_rgb(
                txt_rgb[0] as u8,
                txt_rgb[1] as u8,
                txt_rgb[2] as u8,
            ))
        };
        spans.push(Span::styled(part, style));
    }

    Line::from(spans).alignment(Alignment::Center)
}

fn build_stage_line(
    current: usize,
    progress: f64,
    alpha: f32,
    mode: SplashPaletteMode,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Line<'static> {
    const STAGES: [&str; 4] = ["Database", "Params", "Network", "Ready"];
    let pulse = (0.5 + 0.5 * (progress * 18.0).sin()) as f32;
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(STAGES.len() * 3);

    for (idx, name) in STAGES.iter().enumerate() {
        if idx > 0 {
            let line_rgb = if idx <= current {
                lerp_rgb(CANVAS_BG, [36.0, 138.0, 108.0], alpha)
            } else {
                lerp_rgb(CANVAS_BG, [38.0, 52.0, 66.0], alpha)
            };
            let style = if mode == SplashPaletteMode::Mono {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(map_rgb(
                    line_rgb[0] as u8,
                    line_rgb[1] as u8,
                    line_rgb[2] as u8,
                ))
            };
            spans.push(Span::styled(" ── ", style));
        }

        let (dot, dot_target, label_target, bold) = if idx < current {
            ("● ", [50.0, 238.0, 172.0], [176.0, 218.0, 206.0], false)
        } else if idx == current {
            let glyph = if pulse > 0.5 { "◉ " } else { "◎ " };
            let active_dot = lerp_rgb([46.0, 224.0, 166.0], [156.0, 255.0, 226.0], pulse);
            (glyph, active_dot, [232.0, 248.0, 244.0], true)
        } else {
            ("○ ", [64.0, 82.0, 98.0], [78.0, 96.0, 114.0], false)
        };

        if mode == SplashPaletteMode::Mono {
            let mut st = Style::default();
            if bold {
                st = st.add_modifier(Modifier::BOLD);
            } else if idx > current {
                st = st.add_modifier(Modifier::DIM);
            }
            spans.push(Span::styled(format!("{dot}{name}"), st));
        } else {
            let d = lerp_rgb(CANVAS_BG, dot_target, alpha);
            let l = lerp_rgb(CANVAS_BG, label_target, alpha);
            let mut l_style = Style::default().fg(map_rgb(l[0] as u8, l[1] as u8, l[2] as u8));
            if bold {
                l_style = l_style.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(
                dot,
                Style::default().fg(map_rgb(d[0] as u8, d[1] as u8, d[2] as u8)),
            ));
            spans.push(Span::styled(*name, l_style));
        }
    }

    Line::from(spans).alignment(Alignment::Center)
}

/// Renders an ultra-smooth 1/8th-block horizontal emerald gradient progress bar.
fn build_emerald_progress_bar(
    progress: f64,
    width: usize,
    mode: SplashPaletteMode,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Line<'static> {
    let eased = ease_out_cubic(progress.clamp(0.0, 1.0) as f32) as f64;
    let total_eighths = (eased * (width * 8) as f64).round() as usize;
    let full_cells = (total_eighths / 8).min(width);
    let rem_eighths = total_eighths % 8;

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(width);
    let track_bg = map_rgb(16, 26, 34);
    let track_fg = map_rgb(30, 48, 56);

    for col in 0..width {
        let frac = if width > 1 {
            col as f32 / (width - 1) as f32
        } else {
            1.0
        };
        if col < full_cells {
            if mode == SplashPaletteMode::Mono {
                spans.push(Span::raw("█"));
            } else {
                let c = emerald_bar_gradient(frac, col + 1 == full_cells && rem_eighths == 0);
                spans.push(Span::styled(
                    "█",
                    Style::default().fg(map_rgb(c[0] as u8, c[1] as u8, c[2] as u8)),
                ));
            }
        } else if col == full_cells && rem_eighths > 0 {
            let ch = PARTIAL_BLOCKS[rem_eighths].to_string();
            if mode == SplashPaletteMode::Mono {
                spans.push(Span::raw(ch));
            } else {
                let c = emerald_bar_gradient(frac, true);
                spans.push(Span::styled(
                    ch,
                    Style::default()
                        .fg(map_rgb(c[0] as u8, c[1] as u8, c[2] as u8))
                        .bg(track_bg),
                ));
            }
        } else if mode == SplashPaletteMode::Mono {
            spans.push(Span::styled(
                "─",
                Style::default().add_modifier(Modifier::DIM),
            ));
        } else {
            spans.push(Span::styled("━", Style::default().fg(track_fg)));
        }
    }

    Line::from(spans).alignment(Alignment::Center)
}

fn build_status_line(
    width: u16,
    status_text: &str,
    alpha: f32,
    mode: SplashPaletteMode,
    map_rgb: fn(u8, u8, u8) -> Color,
) -> Line<'static> {
    let hint = if width >= 58 {
        "   ·   press any key to skip"
    } else {
        "  ·  any key"
    };
    if mode == SplashPaletteMode::Mono {
        return Line::from(vec![
            Span::raw(status_text.to_string()),
            Span::styled(hint, Style::default().add_modifier(Modifier::DIM)),
        ])
        .alignment(Alignment::Center);
    }

    let st_rgb = lerp_rgb(CANVAS_BG, [118.0, 144.0, 154.0], alpha);
    let ht_rgb = lerp_rgb(CANVAS_BG, [68.0, 88.0, 98.0], alpha);
    Line::from(vec![
        Span::styled(
            status_text.to_string(),
            Style::default().fg(map_rgb(st_rgb[0] as u8, st_rgb[1] as u8, st_rgb[2] as u8)),
        ),
        Span::styled(
            hint,
            Style::default().fg(map_rgb(ht_rgb[0] as u8, ht_rgb[1] as u8, ht_rgb[2] as u8)),
        ),
    ])
    .alignment(Alignment::Center)
}

fn emerald_bar_gradient(frac: f32, is_tip: bool) -> [f32; 3] {
    if is_tip {
        return [154.0, 255.0, 224.0];
    }
    let deep = [14.0, 118.0, 88.0];
    let vivid = [46.0, 232.0, 168.0];
    let mint = [110.0, 250.0, 206.0];
    if frac < 0.72 {
        lerp_rgb(deep, vivid, frac / 0.72)
    } else {
        lerp_rgb(vivid, mint, (frac - 0.72) / 0.28)
    }
}

/// Provably optimal 2-color Unicode 2x2 quadrant partition for a 4-subpixel cell `[tl, tr, bl, br]`.
///
/// Evaluates all 7 non-trivial partitions (`▀`, `▌`, `▘`, `▝`, `▖`, `▗`, `▞`) — swapping `fg`/`bg`
/// covers every complement — and picks the glyph + mean `(fg, bg)` minimizing squared RGB error.
#[inline]
fn best_quadrant_cell(
    tl: (u8, u8, u8),
    tr: (u8, u8, u8),
    bl: (u8, u8, u8),
    br: (u8, u8, u8),
) -> (&'static str, (u8, u8, u8), (u8, u8, u8)) {
    if tl == tr && tr == bl && bl == br {
        return (" ", tl, tl);
    }
    let px: [[i32; 3]; 4] = [
        [i32::from(tl.0), i32::from(tl.1), i32::from(tl.2)],
        [i32::from(tr.0), i32::from(tr.1), i32::from(tr.2)],
        [i32::from(bl.0), i32::from(bl.1), i32::from(bl.2)],
        [i32::from(br.0), i32::from(br.1), i32::from(br.2)],
    ];
    // Bit i set -> foreground pixel; bit i clear -> background pixel.
    const PARTITIONS: [(&str, u8); 7] = [
        ("▀", 0b0011), // top half
        ("▌", 0b0101), // left half
        ("▘", 0b0001), // top-left corner
        ("▝", 0b0010), // top-right corner
        ("▖", 0b0100), // bottom-left corner
        ("▗", 0b1000), // bottom-right corner
        ("▞", 0b0110), // anti-diagonal
    ];

    let mut best_err = i64::MAX;
    let mut best_glyph = "▀";
    let mut best_fg = tl;
    let mut best_bg = bl;

    for &(glyph, mask) in &PARTITIONS {
        let mut fg_sum = [0i32; 3];
        let mut bg_sum = [0i32; 3];
        let mut fg_cnt = 0i32;
        let mut bg_cnt = 0i32;
        for (i, c) in px.iter().enumerate() {
            if (mask & (1u8 << i)) != 0 {
                fg_sum[0] += c[0];
                fg_sum[1] += c[1];
                fg_sum[2] += c[2];
                fg_cnt += 1;
            } else {
                bg_sum[0] += c[0];
                bg_sum[1] += c[1];
                bg_sum[2] += c[2];
                bg_cnt += 1;
            }
        }
        let fg_mean = [
            (fg_sum[0] + fg_cnt / 2) / fg_cnt,
            (fg_sum[1] + fg_cnt / 2) / fg_cnt,
            (fg_sum[2] + fg_cnt / 2) / fg_cnt,
        ];
        let bg_mean = [
            (bg_sum[0] + bg_cnt / 2) / bg_cnt,
            (bg_sum[1] + bg_cnt / 2) / bg_cnt,
            (bg_sum[2] + bg_cnt / 2) / bg_cnt,
        ];
        let mut err = 0i64;
        for (i, c) in px.iter().enumerate() {
            let target = if (mask & (1u8 << i)) != 0 {
                &fg_mean
            } else {
                &bg_mean
            };
            let dr = i64::from(c[0] - target[0]);
            let dg = i64::from(c[1] - target[1]);
            let db = i64::from(c[2] - target[2]);
            // Perceptually weighted squared error (green weighted highest).
            err += dr * dr * 3 + dg * dg * 6 + db * db * 2;
        }
        if err < best_err {
            best_err = err;
            best_glyph = glyph;
            best_fg = (fg_mean[0] as u8, fg_mean[1] as u8, fg_mean[2] as u8);
            best_bg = (bg_mean[0] as u8, bg_mean[1] as u8, bg_mean[2] as u8);
        }
    }
    (best_glyph, best_fg, best_bg)
}

fn mono_quadrant_block(
    tl: (u8, u8, u8),
    tr: (u8, u8, u8),
    bl: (u8, u8, u8),
    br: (u8, u8, u8),
) -> &'static str {
    let lum = |c: (u8, u8, u8)| {
        (u32::from(c.0) * 299 + u32::from(c.1) * 587 + u32::from(c.2) * 114) / 1000
    };
    let l = [lum(tl), lum(tr), lum(bl), lum(br)];
    let bits = (usize::from(l[0] > 118))
        | (usize::from(l[1] > 118) << 1)
        | (usize::from(l[2] > 118) << 2)
        | (usize::from(l[3] > 118) << 3);
    const QUADS: [&str; 16] = [
        " ", "▘", "▝", "▀", "▖", "▌", "▞", "▛", "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█",
    ];
    if bits != 0 {
        return QUADS[bits];
    }
    let max_l = l.into_iter().max().unwrap_or(0);
    if max_l > 78 {
        "▓"
    } else if max_l > 44 {
        "▒"
    } else if max_l > 22 {
        "░"
    } else {
        " "
    }
}

#[inline]
fn smoothstep_f64(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

#[inline]
fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
    }
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn add_rgb(base: [f32; 3], delta: [f32; 3], weight: f32) -> [f32; 3] {
    let w = weight.max(0.0);
    [
        (base[0] + delta[0] * w).min(255.0),
        (base[1] + delta[1] * w).min(255.0),
        (base[2] + delta[2] * w).min(255.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emerald_medallion_cache_has_distinct_ring_shards_and_smooth_edges() {
        let mut slot = None;
        let cache = SplashCache::for_size(&mut slot, 56);

        // Corner pixels must blend cleanly into the Emerald-Obsidian canvas (no hard square box).
        let corner = cache.sample_rgb(0, 0, 1.0);
        assert_eq!(corner, (8, 12, 16));

        // Top apex of the recessed neon ring (u=0, v=-R_RING_CENTER) must glow vivid emerald!
        let ring_px = ((0.5 - R_RING_CENTER * 0.5) * 56.0).round() as usize;
        let ring = cache.sample_rgb(56, ring_px, 0.90);
        assert!(
            ring.1 > ring.0.saturating_add(40) && ring.1 > 130,
            "expected vivid emerald ring at (56, {ring_px}), got {ring:?}"
        );

        // Before ring ignition reaches the bottom (progress = 0.15), bottom ring is still dark;
        // after full ignition (progress = 0.70), bottom ring glows emerald.
        let bot_ring_px = ((0.5 + R_RING_CENTER * 0.5) * 56.0).round() as usize;
        let bot_early = cache.sample_rgb(56, bot_ring_px, 0.15);
        let bot_late = cache.sample_rgb(56, bot_ring_px, 0.70);
        assert!(
            bot_late.1 > bot_early.1.saturating_add(60),
            "expected bottom emerald ring to ignite over time: early={bot_early:?}, late={bot_late:?}"
        );

        // Big right-center hexagon interior should be bright frosted silver-mint at completion.
        let big_hex_u = (19.32 - SVG_CENTER_X) * SVG_SCALE;
        let big_hex_v = (17.65 - SVG_CENTER_Y) * SVG_SCALE;
        let hx = ((big_hex_u * 0.5 + 0.5) * 112.0).round() as usize;
        let hy = ((big_hex_v * 0.5 + 0.5) * 56.0).round() as usize;
        let hex_early = cache.sample_rgb(hx, hy, 0.15);
        let hex_late = cache.sample_rgb(hx, hy, 0.95);
        assert!(
            hex_late.1 > hex_early.1.saturating_add(50) && hex_late.1 > 120,
            "expected frosted mint-silver big hex at completion: early={hex_early:?}, late={hex_late:?}"
        );
    }

    #[test]
    fn choose_logo_size_scales_cleanly_across_terminal_sizes() {
        assert_eq!(choose_logo_size(Rect::new(0, 0, 48, 12)), 0);
        assert_eq!(choose_logo_size(Rect::new(0, 0, 80, 24)), 32);
        assert_eq!(choose_logo_size(Rect::new(0, 0, 120, 38)), 54);
        assert_eq!(choose_logo_size(Rect::new(0, 0, 180, 56)), 90);
        assert_eq!(choose_logo_size(Rect::new(0, 0, 220, 70)), 96);
        assert_eq!(choose_logo_size(Rect::new(0, 0, 220, 70)) % 2, 0);
    }

    #[test]
    fn wordmark_keeps_constant_width_throughout_animation() {
        let w_early = build_wordmark_line(0.05, SplashPaletteMode::TrueColor, Color::Rgb).width();
        let w_mid = build_wordmark_line(0.45, SplashPaletteMode::TrueColor, Color::Rgb).width();
        let w_late = build_wordmark_line(1.00, SplashPaletteMode::TrueColor, Color::Rgb).width();
        assert_eq!(w_early, w_mid);
        assert_eq!(w_mid, w_late);
    }

    #[test]
    fn splash_renders_cleanly_in_truecolor_ansi256_and_mono_across_keyframes() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut cache = None;
        for mode in [
            SplashPaletteMode::TrueColor,
            SplashPaletteMode::Ansi256,
            SplashPaletteMode::Mono,
        ] {
            for &progress in &[0.0, 0.20, 0.48, 0.74, 1.0] {
                let backend = TestBackend::new(116, 44);
                let mut terminal = Terminal::new(backend).expect("terminal");
                let params = SplashRenderParams {
                    progress,
                    stage_index: (progress * 3.0).round() as usize,
                    startup_status: Some("Opening database..."),
                    version: env!("CARGO_PKG_VERSION"),
                    mode,
                    map_rgb: Color::Rgb,
                };
                terminal
                    .draw(|f| draw_emerald_splash(f, &mut cache, &params))
                    .expect("draw splash");
                assert!(
                    cache.is_some(),
                    "geometry cache should be populated for large viewport"
                );
            }
        }
    }
}
