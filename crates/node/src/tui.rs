use std::cell::Cell as StdCell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};

use bech32::{Bech32, Hrp};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use qrcode::QrCode;
use rand::distributions::Alphanumeric;
use rand::Rng;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Padding, Paragraph, Row, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Table, TableState, Wrap,
};
use ratatui::Terminal;
use serde::de::DeserializeOwned;
use tokio::sync::{broadcast, watch};
use zeroize::{Zeroize, Zeroizing};

use fluxd_log as logging;

use fluxd_chainstate::metrics::ConnectMetrics;
use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_chainstate::validation::ValidationMetrics;
use fluxd_consensus::constants::COINBASE_MATURITY;
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::{address_to_script_pubkey, script_pubkey_to_address, OutPoint};

use crate::coin_control::{
    classify_collateral, lookup_active_fluxnode, ActiveFluxNodeInfo, CoinControlUtxo,
    CoinSelectionOptions, CollateralKind, LockReason, OutPointKey, UtxoHealthReport,
    DEFAULT_DUST_THRESHOLD_ZAT, SMALL_UTXO_THRESHOLD_ZAT,
};
use crate::fee_estimator::FeeEstimator;
use crate::mempool::Mempool;
use crate::mempool::MempoolPolicy;
use crate::p2p::{sanitize_terminal_text, NetTotals, PeerKind, PeerRegistry, TransportVersion};
use crate::splash::{
    self, SplashCache, SplashPaletteMode, SplashRenderParams, SPLASH_DURATION,
    SPLASH_FRAME_INTERVAL,
};
use crate::stats::{self, HeaderMetrics, MempoolMetrics, StatsSnapshot, SyncMetrics};
use crate::tui_visuals::{self, GradientBarItem};
use crate::wallet::{SaplingAddressInfo, TransparentAddressInfo, Wallet};
use crate::watchtower::{
    format_eta_compact, AlertSeverity, WatchNodeStatus, WatchtowerEngine, WatchtowerSnapshot,
};
use crate::RunProfile;
use crate::{Backend, Store};

const HISTORY_SAMPLES: usize = 900;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const UI_TICK: Duration = Duration::from_millis(250);
const QUIT_CONFIRM_TTL: Duration = Duration::from_secs(5);
const TOAST_TTL: Duration = Duration::from_secs(4);
const TOAST_MAX_VISIBLE: usize = 3;
const LOG_SNAPSHOT_LIMIT: usize = 4096;
const WALLET_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const WALLET_RECENT_TXS: usize = 12;
const WALLET_PENDING_OPS: usize = 12;
const MOUSE_WHEEL_STEP: usize = 3;
const CTRL_C_GRACE: Duration = Duration::from_secs(2);
const HEADER_LEAD_STEP: i32 = 5000;
const FLUXNODE_TIER_REFRESH: Duration = Duration::from_secs(20);
const RECENT_BLOCKS_CAP: usize = 48;
const MEMPOOL_ROWS_CAP: usize = 512;
/// Gap (in blocks) at or below which the Monitor tab switches from IBD throughput to tip cadence.
const NEAR_TIP_GAP: i64 = 5;
/// Fixed network fee used by the built-in 2-of-2 and Post Quantum Hash Vault spend flows.
const VAULT_SPEND_FEE_ZAT: i64 = 10_000;
/// Default dashboard port probed by `fluxd-rust tui` / `--tui-attach` when none is given.
const DEFAULT_ATTACH_PORT: u16 = 18080;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REMOTE_READ_TIMEOUT: Duration = Duration::from_secs(3);
const REMOTE_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Quiet zone (in modules) kept around every QR code so phone cameras lock on reliably.
const QR_QUIET_ZONE: usize = 4;
/// Auto-advance cadence for animated multi-frame `FXQR` codes in the QR modal.
const QR_ANIMATION_INTERVAL: Duration = Duration::from_millis(650);
const BREAKPOINT_STANDARD: u16 = 96;
const BREAKPOINT_WIDE: u16 = 140;
const MIN_TERM_WIDTH: u16 = 48;
const MIN_TERM_HEIGHT: u16 = 12;
/// Placeholder shown where a value is not available yet.
const NA: &str = "-";
const SSP_PUBLIC_RELAY_HOST: &str = "relay.sspwallet.io";
const WALLET_MODE_STANDARD: &str = "Standard (t/z)";
const WALLET_MODE_SSP: &str = "2-of-2 Mobile Multisig (SSP-Compatible)";
const WALLET_MODE_PQ: &str = "Post Quantum Hash Vaults";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Screen {
    Monitor,
    Fluxnode,
    Stats,
    Peers,
    Db,
    Mempool,
    Wallet,
    Logs,
}

/// Topmost interactive layer. Exactly one layer owns keyboard, paste, click, and wheel input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Layer {
    Base,
    Help,
    Setup,
    Palette,
    Qr,
    Wallet(WalletModal),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Breakpoint {
    Compact,
    Standard,
    Wide,
}

fn breakpoint_for(width: u16) -> Breakpoint {
    if width >= BREAKPOINT_WIDE {
        Breakpoint::Wide
    } else if width >= BREAKPOINT_STANDARD {
        Breakpoint::Standard
    } else {
        Breakpoint::Compact
    }
}

/// `(tab, full label, short label)` in header order.
const HEADER_TABS: &[(Screen, &str, &str)] = &[
    (Screen::Monitor, "1:Monitor", "1:Mon"),
    (Screen::Fluxnode, "2:FluxNode", "2:Node"),
    (Screen::Peers, "3:Peers", "3:Peer"),
    (Screen::Db, "4:DB", "4:DB"),
    (Screen::Mempool, "5:Pool", "5:Pool"),
    (Screen::Wallet, "6:Wallet", "6:Wal"),
    (Screen::Logs, "7:Logs", "7:Log"),
    (Screen::Stats, "8:Stats", "8:Stat"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WalletMode {
    Standard,
    SspMultisig,
    PqVault,
}

impl WalletMode {
    const ALL: [WalletMode; 3] = [
        WalletMode::Standard,
        WalletMode::SspMultisig,
        WalletMode::PqVault,
    ];

    fn next(self) -> Self {
        match self {
            WalletMode::Standard => WalletMode::SspMultisig,
            WalletMode::SspMultisig => WalletMode::PqVault,
            WalletMode::PqVault => WalletMode::Standard,
        }
    }

    fn prev(self) -> Self {
        match self {
            WalletMode::Standard => WalletMode::PqVault,
            WalletMode::SspMultisig => WalletMode::Standard,
            WalletMode::PqVault => WalletMode::SspMultisig,
        }
    }

    /// Canonical product name for the mode.
    fn label(self) -> &'static str {
        match self {
            WalletMode::Standard => WALLET_MODE_STANDARD,
            WalletMode::SspMultisig => WALLET_MODE_SSP,
            WalletMode::PqVault => WALLET_MODE_PQ,
        }
    }

    /// Abbreviated selector label used only when the canonical name cannot fit the row.
    fn short_label(self) -> &'static str {
        match self {
            WalletMode::Standard => "Standard",
            WalletMode::SspMultisig => "2-of-2 Multisig",
            WalletMode::PqVault => "PQ Hash Vaults",
        }
    }
}

/// Keyboard focus inside the Standard wallet (which table owns arrows / paging keys).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WalletPane {
    Addresses,
    Transactions,
}

// ---------------------------------------------------------------------------------------------
// Theme: Cyber-Obsidian canvas with truecolor, 256-color, and NO_COLOR renditions.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColorMode {
    /// 24-bit RGB (`COLORTERM=truecolor` / `24bit`).
    TrueColor,
    /// xterm 256-color palette approximation.
    Ansi256,
    /// `NO_COLOR`: terminal default colors only; emphasis comes from modifiers.
    Mono,
}

thread_local! {
    /// The TUI renders on a single thread, so the active color mode is thread-local. That keeps
    /// rendering deterministic for concurrently running `TestBackend` tests.
    static COLOR_MODE: StdCell<ColorMode> = const { StdCell::new(ColorMode::TrueColor) };
}

fn color_mode() -> ColorMode {
    COLOR_MODE.with(|mode| mode.get())
}

fn set_color_mode(mode: ColorMode) {
    COLOR_MODE.with(|slot| slot.set(mode));
}

/// Picks the richest palette the terminal advertises. `NO_COLOR` (any non-empty value) always
/// wins; truecolor requires an explicit `COLORTERM=truecolor|24bit`; everything else degrades to
/// the 256-color palette.
fn detect_color_mode(no_color: Option<&str>, colorterm: Option<&str>) -> ColorMode {
    if no_color.is_some_and(|value| !value.is_empty()) {
        return ColorMode::Mono;
    }
    match colorterm.map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if value == "truecolor" || value == "24bit" => ColorMode::TrueColor,
        _ => ColorMode::Ansi256,
    }
}

fn color_mode_from_env() -> ColorMode {
    detect_color_mode(
        std::env::var("NO_COLOR").ok().as_deref(),
        std::env::var("COLORTERM").ok().as_deref(),
    )
}

const ANSI_CUBE_STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];

const fn ansi_cube_level(value: u8) -> u8 {
    if value < 48 {
        0
    } else if value < 115 {
        1
    } else {
        ((value as u16 - 35) / 40) as u8
    }
}

const fn sq_dist(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let dr = a.0 as i32 - b.0 as i32;
    let dg = a.1 as i32 - b.1 as i32;
    let db = a.2 as i32 - b.2 as i32;
    (dr * dr + dg * dg + db * db) as u32
}

/// Nearest xterm-256 palette index (6x6x6 color cube or 24-step grayscale ramp) for an RGB color.
const fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    let ri = ansi_cube_level(r);
    let gi = ansi_cube_level(g);
    let bi = ansi_cube_level(b);
    let cube = (
        ANSI_CUBE_STEPS[ri as usize],
        ANSI_CUBE_STEPS[gi as usize],
        ANSI_CUBE_STEPS[bi as usize],
    );
    let cube_index = 16 + 36 * ri + 6 * gi + bi;

    let avg = (r as u16 + g as u16 + b as u16) / 3;
    let gray_step = if avg < 8 {
        0
    } else if avg > 233 {
        23
    } else {
        ((avg - 8 + 5) / 10) as u8
    };
    let gray_step = if gray_step > 23 { 23 } else { gray_step };
    let gray_value = 8 + 10 * gray_step;

    if sq_dist((r, g, b), (gray_value, gray_value, gray_value)) < sq_dist((r, g, b), cube) {
        232 + gray_step
    } else {
        cube_index
    }
}

const fn tone(mode: ColorMode, r: u8, g: u8, b: u8) -> Color {
    match mode {
        ColorMode::TrueColor => Color::Rgb(r, g, b),
        ColorMode::Ansi256 => Color::Indexed(rgb_to_ansi256(r, g, b)),
        ColorMode::Mono => Color::Reset,
    }
}

/// Adapts an arbitrary RGB color (gradients, logo pixels) to the active color mode.
fn rgb(r: u8, g: u8, b: u8) -> Color {
    tone(color_mode(), r, g, b)
}

#[derive(Clone, Copy, Debug)]
struct Theme {
    /// Deepest obsidian-emerald canvas layer.
    bg: Color,
    /// Card / panel surface (elevation 1).
    panel: Color,
    /// Raised chips, inactive pills, modal surface (elevation 2).
    surface: Color,
    /// Hover / pressed surface (elevation 3).
    raised: Color,
    /// Alternating table row tint.
    zebra: Color,
    /// Selected row background.
    select: Color,
    border: Color,
    text: Color,
    /// Cool sea-glass slate for metadata and labels.
    muted: Color,
    faint: Color,
    /// Signature luminous Flux emerald (`#2eeaa6`) for the medallion badge and primary actions.
    brand: Color,
    /// Crystal mint-emerald primary accent (`#52f6c6`).
    accent: Color,
    accent_bg: Color,
    /// Glacier cyan secondary telemetry highlight (`#38d6e8`).
    cyan: Color,
    /// Neon emerald: synced / healthy.
    success: Color,
    success_bg: Color,
    /// Warm gold-amber: syncing / caution / slow PoN slots.
    warning: Color,
    warning_bg: Color,
    /// Coral rose: danger / destructive.
    danger: Color,
    danger_bg: Color,
    /// Amethyst violet: post-quantum, shielded, and Tor surfaces.
    violet: Color,
    violet_bg: Color,
    /// Deep obsidian ink used on saturated luminous emerald backgrounds.
    on_accent: Color,
    scrim_fg: Color,
    scrim_bg: Color,
    qr_light: Color,
    qr_dark: Color,
}

const fn build_theme(mode: ColorMode) -> Theme {
    Theme {
        bg: tone(mode, 8, 12, 16),
        panel: tone(mode, 11, 18, 22),
        surface: tone(mode, 17, 29, 34),
        raised: tone(mode, 23, 44, 48),
        zebra: tone(mode, 13, 22, 26),
        select: tone(mode, 16, 56, 48),
        border: tone(mode, 30, 56, 58),
        text: tone(mode, 232, 244, 242),
        muted: tone(mode, 124, 156, 154),
        faint: tone(mode, 70, 98, 100),
        brand: tone(mode, 46, 234, 166),
        accent: tone(mode, 82, 246, 198),
        accent_bg: tone(mode, 12, 46, 39),
        cyan: tone(mode, 56, 214, 232),
        success: tone(mode, 56, 242, 176),
        success_bg: tone(mode, 10, 42, 34),
        warning: tone(mode, 248, 192, 66),
        warning_bg: tone(mode, 48, 36, 12),
        danger: tone(mode, 251, 113, 133),
        danger_bg: tone(mode, 76, 20, 34),
        violet: tone(mode, 168, 139, 250),
        violet_bg: tone(mode, 34, 26, 66),
        on_accent: tone(mode, 5, 16, 14),
        scrim_fg: tone(mode, 56, 76, 78),
        scrim_bg: tone(mode, 4, 7, 9),
        qr_light: tone(mode, 255, 255, 255),
        qr_dark: tone(mode, 0, 0, 0),
    }
}

static THEME_TRUECOLOR: Theme = build_theme(ColorMode::TrueColor);
static THEME_ANSI256: Theme = build_theme(ColorMode::Ansi256);
static THEME_MONO: Theme = build_theme(ColorMode::Mono);

fn th() -> &'static Theme {
    match color_mode() {
        ColorMode::TrueColor => &THEME_TRUECOLOR,
        ColorMode::Ansi256 => &THEME_ANSI256,
        ColorMode::Mono => &THEME_MONO,
    }
}

fn is_mono() -> bool {
    color_mode() == ColorMode::Mono
}

/// Foreground-only style: the enclosing surface (panel, modal, table row) supplies the background.
fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn fg_bold(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

fn style_base() -> Style {
    Style::default().fg(th().text).bg(th().bg)
}

fn style_panel() -> Style {
    Style::default().fg(th().text).bg(th().panel)
}

fn style_surface() -> Style {
    Style::default().fg(th().text).bg(th().surface)
}

fn style_text() -> Style {
    fg(th().text)
}

fn style_value() -> Style {
    fg_bold(th().text)
}

fn style_muted() -> Style {
    if is_mono() {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        fg(th().muted)
    }
}

fn style_faint() -> Style {
    if is_mono() {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        fg(th().faint)
    }
}

fn style_key() -> Style {
    fg_bold(th().accent)
}

fn style_accent() -> Style {
    fg(th().accent)
}

fn style_error() -> Style {
    fg_bold(th().danger)
}

fn style_warn() -> Style {
    fg_bold(th().warning)
}

fn style_ok() -> Style {
    fg_bold(th().success)
}

fn style_violet() -> Style {
    fg_bold(th().violet)
}

fn style_selected() -> Style {
    if is_mono() {
        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::default()
            .fg(th().text)
            .bg(th().select)
            .add_modifier(Modifier::BOLD)
    }
}

fn style_table_header() -> Style {
    if is_mono() {
        Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        fg_bold(th().muted)
    }
}

fn style_search_hit() -> Style {
    if is_mono() {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
            .fg(th().on_accent)
            .bg(th().warning)
            .add_modifier(Modifier::BOLD)
    }
}

fn zebra_bg(row: usize) -> Color {
    if row % 2 == 1 {
        th().zebra
    } else {
        th().panel
    }
}

fn panel_block(title: impl Into<String>) -> Block<'static> {
    panel_block_accent(title, th().brand)
}

fn panel_block_accent(title: impl Into<String>, accent: Color) -> Block<'static> {
    titled_block(title.into(), accent, th().border, th().panel)
}

/// Panel whose border lights up when it owns keyboard focus.
fn panel_block_focus(title: impl Into<String>, accent: Color, focused: bool) -> Block<'static> {
    let border = if focused { accent } else { th().border };
    titled_block(title.into(), accent, border, th().panel)
}

/// Interactive panel whose border and surface brighten subtly on mouse hover.
fn panel_block_hover(title: impl Into<String>, accent: Color, hovered: bool) -> Block<'static> {
    let border = if hovered { accent } else { th().border };
    let surface = if hovered { th().raised } else { th().panel };
    titled_block(title.into(), accent, border, surface)
}

fn modal_block(title: impl Into<String>, accent: Color) -> Block<'static> {
    titled_block(title.into(), accent, accent, th().surface)
}

fn titled_block(title: String, accent: Color, border: Color, surface: Color) -> Block<'static> {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border).bg(surface))
        .padding(Padding::horizontal(1))
        .style(Style::default().fg(th().text).bg(surface));
    if title.is_empty() {
        block
    } else {
        block.title(Line::from(vec![
            Span::styled(" ▍", Style::default().fg(accent).bg(surface)),
            Span::styled(
                format!("{title} "),
                Style::default()
                    .fg(th().text)
                    .bg(surface)
                    .add_modifier(Modifier::BOLD),
            ),
        ]))
    }
}

// ---------------------------------------------------------------------------------------------
// Text measurement. Every hit-box and truncation decision goes through these helpers so that
// clickable regions can never drift from what is painted, whatever glyphs a label contains.
// ---------------------------------------------------------------------------------------------

/// Terminal cell width of `text`. `Span::width` is ratatui's `UnicodeWidthStr::width`.
fn text_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn char_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    text_width(ch.encode_utf8(&mut buf))
}

fn width_u16(text: &str) -> u16 {
    u16::try_from(text_width(text)).unwrap_or(u16::MAX)
}

/// Truncates `value` to at most `max` cells, ending with `…` when anything was cut.
fn shorten(value: &str, max: usize) -> String {
    let trimmed = value.trim();
    if max == 0 {
        return String::new();
    }
    if text_width(trimmed) <= max {
        return trimmed.to_string();
    }
    let budget = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in trimmed.chars() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    let mut out = out.trim_end().to_string();
    out.push('…');
    out
}

/// Keeps the tail of `value` within `max` cells, prefixing `…` when anything was cut.
fn shorten_suffix(value: &str, max: usize) -> String {
    let trimmed = value.trim();
    if max == 0 {
        return String::new();
    }
    if text_width(trimmed) <= max {
        return trimmed.to_string();
    }
    let budget = max.saturating_sub(1);
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in trimmed.chars().rev() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        tail.push(ch);
        used += w;
    }
    let mut out = String::from("…");
    out.extend(tail.into_iter().rev());
    out
}

/// Middle-ellipsis for hashes and addresses: keeps both ends recognizable within `max` cells.
fn shorten_middle(value: &str, max: usize) -> String {
    let trimmed = value.trim();
    if text_width(trimmed) <= max {
        return trimmed.to_string();
    }
    if max < 5 {
        return shorten(trimmed, max);
    }
    let budget = max - 1;
    let head_budget = budget.div_ceil(2);
    let tail_budget = budget - head_budget;
    let mut head = String::new();
    let mut used = 0usize;
    for ch in trimmed.chars() {
        let w = char_width(ch);
        if used + w > head_budget {
            break;
        }
        head.push(ch);
        used += w;
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in trimmed.chars().rev() {
        let w = char_width(ch);
        if used + w > tail_budget {
            break;
        }
        tail.push(ch);
        used += w;
    }
    let mut out = head;
    out.push('…');
    out.extend(tail.into_iter().rev());
    out
}

/// Pads (never truncates) `value` with trailing spaces up to `width` cells.
fn pad_right(value: &str, width: usize) -> String {
    let used = text_width(value);
    let mut out = String::with_capacity(value.len() + width.saturating_sub(used));
    out.push_str(value);
    for _ in used..width {
        out.push(' ');
    }
    out
}

fn fmt_int(value: i64) -> String {
    let neg = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (idx, ch) in digits.chars().enumerate() {
        let rem = digits.len() - idx;
        if idx > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_bytes_short(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_mib(bytes: u64) -> String {
    format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn fmt_flux(zat: i64) -> String {
    format!("{} FLUX", crate::format_amount(zat as i128))
}

/// Hairline progress meter (`━━━━╸────`).
fn render_meter_spans(ratio: f64, width: usize, fill_color: Color) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let clamped = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let exact = clamped * width as f64;
    let full = (exact.floor() as usize).min(width);
    let has_tip = full < width && (exact - full as f64) >= 0.35;
    let empty = width.saturating_sub(full + usize::from(has_tip));
    let mut spans = Vec::with_capacity(3);
    if full > 0 {
        spans.push(Span::styled("━".repeat(full), fg(fill_color)));
    }
    if has_tip {
        spans.push(Span::styled("╸", fg(fill_color)));
    }
    if empty > 0 {
        spans.push(Span::styled("─".repeat(empty), style_faint()));
    }
    spans
}

/// Solid 1/8th-block horizontal gradient gauge used for hero progress bars.
fn render_block_gauge(ratio: f64, width: usize, fill_color: Color) -> Vec<Span<'static>> {
    let theme = th();
    let (low, high, tip) = if fill_color == theme.danger {
        ((152, 34, 54), (251, 113, 133), (255, 190, 200))
    } else if fill_color == theme.warning {
        ((156, 102, 18), (248, 192, 66), (255, 234, 152))
    } else if fill_color == theme.violet {
        ((96, 68, 178), (168, 139, 250), (226, 210, 255))
    } else if fill_color == theme.cyan {
        ((16, 116, 146), (56, 214, 232), (176, 248, 255))
    } else {
        ((14, 118, 88), (46, 234, 166), (174, 255, 228))
    };
    tui_visuals::render_gradient_gauge(
        ratio,
        width,
        low,
        high,
        tip,
        theme.border,
        theme.panel,
        is_mono(),
        rgb,
    )
}

/// `Label ........ value` row: label left, value right-aligned within `width` cells.
fn spread_line(
    label: &str,
    label_style: Style,
    value: &str,
    value_style: Style,
    width: usize,
) -> Line<'static> {
    let value = shorten(value, width.saturating_sub(text_width(label) + 1).max(1));
    let pad = width.saturating_sub(text_width(label) + text_width(&value));
    Line::from(vec![
        Span::styled(label.to_string(), label_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(value, value_style),
    ])
}

/// `Label   value` row with a fixed-width label column.
fn kv_line(label: &str, label_width: usize, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = Vec::with_capacity(value.len() + 1);
    spans.push(Span::styled(pad_right(label, label_width), style_muted()));
    spans.extend(value);
    Line::from(spans)
}

fn centered_line(text: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(Span::styled(text.into(), style)).alignment(Alignment::Center)
}

#[derive(Clone, Copy, Debug)]
enum CommandAction {
    Navigate(Screen),
    ToggleHelp,
    ToggleSetup,
    ToggleAdvanced,
    TogglePrivacyMode,
    ToggleMouseCapture,
    ToggleRail,
    CycleSort,
    Quit,
    LogLevel(Option<logging::Level>),
    WalletSend,
    WalletWatch,
    WalletNewTransparent,
    WalletNewSapling,
    WalletToggleQr,
    WalletToggleCoinControl,
    WalletOpenTxSimulate,
    WalletTogglePqTimelock,
    OpenLocalExplorer,
    LogsClear,
    LogsPause,
    LogsFollow,
    LogsSearch,
    Hint(&'static str),
}

#[derive(Clone, Copy, Debug)]
struct CommandSpec {
    command: &'static str,
    aliases: &'static [&'static str],
    description: &'static str,
    category: &'static str,
    quick: bool,
    action: CommandAction,
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        command: "/monitor",
        aliases: &["/m"],
        description: "Monitor view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Monitor),
    },
    CommandSpec {
        command: "/fluxnode",
        aliases: &["/fn", "/pon"],
        description: "Active FluxNode & PON Minter view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Fluxnode),
    },
    CommandSpec {
        command: "/stats",
        aliases: &["/coin"],
        description: "Coin stats view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Stats),
    },
    CommandSpec {
        command: "/peers",
        aliases: &["/p"],
        description: "Peers view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Peers),
    },
    CommandSpec {
        command: "/db",
        aliases: &["/d"],
        description: "DB view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Db),
    },
    CommandSpec {
        command: "/mempool",
        aliases: &["/t"],
        description: "Mempool view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Mempool),
    },
    CommandSpec {
        command: "/wallet",
        aliases: &["/w"],
        description: "Wallet view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Wallet),
    },
    CommandSpec {
        command: "/logs",
        aliases: &["/l"],
        description: "Logs view",
        category: "Quick",
        quick: true,
        action: CommandAction::Navigate(Screen::Logs),
    },
    CommandSpec {
        command: "/help",
        aliases: &["/h", "/?"],
        description: "Help panel",
        category: "Quick",
        quick: true,
        action: CommandAction::ToggleHelp,
    },
    CommandSpec {
        command: "/setup",
        aliases: &["/s"],
        description: "Setup wizard",
        category: "Quick",
        quick: true,
        action: CommandAction::ToggleSetup,
    },
    CommandSpec {
        command: "/simulate",
        aliases: &["/sim", "/dryrun"],
        description: "Consensus VM transaction dry-run simulator",
        category: "Wallet",
        quick: true,
        action: CommandAction::WalletOpenTxSimulate,
    },
    CommandSpec {
        command: "/timelock",
        aliases: &["/tl", "/inherit", "/clawback"],
        description: "Post Quantum Time-Locked Vaults & alarms",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletTogglePqTimelock,
    },
    CommandSpec {
        command: "/explorer",
        aliases: &["/exp"],
        description: "Open built-in local PoN explorer (loopback)",
        category: "Quick",
        quick: false,
        action: CommandAction::OpenLocalExplorer,
    },
    CommandSpec {
        command: "/quit",
        aliases: &["/q"],
        description: "Quit daemon",
        category: "Quick",
        quick: true,
        action: CommandAction::Quit,
    },
    CommandSpec {
        command: "/advanced",
        aliases: &["/a"],
        description: "Toggle advanced metrics",
        category: "System",
        quick: false,
        action: CommandAction::ToggleAdvanced,
    },
    CommandSpec {
        command: "/privacy",
        aliases: &["/priv", "/streamer"],
        description: "Toggle Privacy Mode (mask balances, addresses, QRs, paths)",
        category: "System",
        quick: true,
        action: CommandAction::TogglePrivacyMode,
    },
    CommandSpec {
        command: "/mouse",
        aliases: &[],
        description: "Toggle mouse capture for text selection",
        category: "System",
        quick: false,
        action: CommandAction::ToggleMouseCapture,
    },
    CommandSpec {
        command: "/send",
        aliases: &["/wallet-send"],
        description: "Send funds (in-process wallet)",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletSend,
    },
    CommandSpec {
        command: "/watch",
        aliases: &["/wallet-watch"],
        description: "Import watch-only address",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletWatch,
    },
    CommandSpec {
        command: "/new-t",
        aliases: &["/taddr", "/new-taddr"],
        description: "New transparent address",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletNewTransparent,
    },
    CommandSpec {
        command: "/new-z",
        aliases: &["/zaddr", "/new-zaddr"],
        description: "New sapling address",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletNewSapling,
    },
    CommandSpec {
        command: "/qr",
        aliases: &["/wallet-qr"],
        description: "Toggle wallet QR code",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletToggleQr,
    },
    CommandSpec {
        command: "/utxos",
        aliases: &["/coin-control", "/coins"],
        description: "Toggle UTXOs and Coin Control",
        category: "Wallet",
        quick: false,
        action: CommandAction::WalletToggleCoinControl,
    },
    CommandSpec {
        command: "/log",
        aliases: &[],
        description: "Set log level: trace|debug|info|warn|error",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(None),
    },
    CommandSpec {
        command: "/debug",
        aliases: &[],
        description: "Log level debug",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(Some(logging::Level::Debug)),
    },
    CommandSpec {
        command: "/info",
        aliases: &[],
        description: "Log level info",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(Some(logging::Level::Info)),
    },
    CommandSpec {
        command: "/warn",
        aliases: &[],
        description: "Log level warn",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(Some(logging::Level::Warn)),
    },
    CommandSpec {
        command: "/error",
        aliases: &[],
        description: "Log level error",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(Some(logging::Level::Error)),
    },
    CommandSpec {
        command: "/trace",
        aliases: &[],
        description: "Log level trace",
        category: "Logs",
        quick: false,
        action: CommandAction::LogLevel(Some(logging::Level::Trace)),
    },
    CommandSpec {
        command: "/log-clear",
        aliases: &["/clear"],
        description: "Clear captured logs",
        category: "Logs",
        quick: false,
        action: CommandAction::LogsClear,
    },
    CommandSpec {
        command: "/log-pause",
        aliases: &["/pause"],
        description: "Pause log capture",
        category: "Logs",
        quick: false,
        action: CommandAction::LogsPause,
    },
    CommandSpec {
        command: "/log-follow",
        aliases: &["/follow"],
        description: "Resume following logs",
        category: "Logs",
        quick: false,
        action: CommandAction::LogsFollow,
    },
    CommandSpec {
        command: "/cli-help",
        aliases: &["/help-cli"],
        description: "Show CLI help (run: fluxd --help)",
        category: "CLI",
        quick: false,
        action: CommandAction::Hint("Run: fluxd --help"),
    },
    CommandSpec {
        command: "/version",
        aliases: &["/cli-version"],
        description: "Show version (run: fluxd --version)",
        category: "CLI",
        quick: false,
        action: CommandAction::Hint("Run: fluxd --version"),
    },
    CommandSpec {
        command: "/backend",
        aliases: &[],
        description: "Storage backend (fjall|memory)",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --backend <fjall|memory>"),
    },
    CommandSpec {
        command: "/data-dir",
        aliases: &[],
        description: "Data directory path",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --data-dir <path>"),
    },
    CommandSpec {
        command: "/conf",
        aliases: &[],
        description: "Config file path",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --conf <path>"),
    },
    CommandSpec {
        command: "/params-dir",
        aliases: &[],
        description: "Shielded params directory",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --params-dir <path>"),
    },
    CommandSpec {
        command: "/profile",
        aliases: &[],
        description: "Tuning preset (low|default|high)",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --profile <low|default|high>"),
    },
    CommandSpec {
        command: "/network",
        aliases: &[],
        description: "Network (mainnet|testnet|regtest)",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --network <mainnet|testnet|regtest>"),
    },
    CommandSpec {
        command: "/miner-address",
        aliases: &[],
        description: "Default miner address",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --miner-address <addr>"),
    },
    CommandSpec {
        command: "/log-level",
        aliases: &[],
        description: "Startup log verbosity",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint(
            "Restart required: fluxd --log-level <error|warn|info|debug|trace>",
        ),
    },
    CommandSpec {
        command: "/log-format",
        aliases: &[],
        description: "Log output format (text|json)",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --log-format <text|json>"),
    },
    CommandSpec {
        command: "/log-timestamps",
        aliases: &[],
        description: "Enable timestamps in text logs",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --log-timestamps"),
    },
    CommandSpec {
        command: "/no-log-timestamps",
        aliases: &[],
        description: "Disable timestamps in text logs",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --no-log-timestamps"),
    },
    CommandSpec {
        command: "/fetch-params",
        aliases: &[],
        description: "Download shielded params",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --fetch-params"),
    },
    CommandSpec {
        command: "/tui",
        aliases: &[],
        description: "Launch TUI mode",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Start: fluxd-rust start  (or fluxd-rust lite)"),
    },
    CommandSpec {
        command: "/tui-attach",
        aliases: &[],
        description: "Launch TUI attach mode",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint("Attach: fluxd-rust tui --attach http://HOST:PORT/stats"),
    },
    CommandSpec {
        command: "/dashboard-addr",
        aliases: &[],
        description: "Dashboard HTTP bind address",
        category: "RPC",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --dashboard-addr <host:port>"),
    },
    CommandSpec {
        command: "/rpc-addr",
        aliases: &[],
        description: "RPC bind address",
        category: "RPC",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --rpc-addr <host:port>"),
    },
    CommandSpec {
        command: "/rpc-user",
        aliases: &[],
        description: "RPC username",
        category: "RPC",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --rpc-user <user>"),
    },
    CommandSpec {
        command: "/rpc-pass",
        aliases: &[],
        description: "RPC password",
        category: "RPC",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --rpc-pass <pass>"),
    },
    CommandSpec {
        command: "/rpc-allow-ip",
        aliases: &[],
        description: "RPC allowlist (CIDR)",
        category: "RPC",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --rpc-allow-ip <cidr>"),
    },
    CommandSpec {
        command: "/p2p-addr",
        aliases: &[],
        description: "P2P bind address",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --p2p-addr <host:port>"),
    },
    CommandSpec {
        command: "/no-p2p-listen",
        aliases: &[],
        description: "Disable inbound P2P listener",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --no-p2p-listen"),
    },
    CommandSpec {
        command: "/addnode",
        aliases: &[],
        description: "Add manual peer",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --addnode <host[:port]>"),
    },
    CommandSpec {
        command: "/maxconnections",
        aliases: &[],
        description: "Max peer connections",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --maxconnections <n>"),
    },
    CommandSpec {
        command: "/block-peers",
        aliases: &[],
        description: "Parallel block peers",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --block-peers <n>"),
    },
    CommandSpec {
        command: "/header-peers",
        aliases: &[],
        description: "Header sync peers",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --header-peers <n>"),
    },
    CommandSpec {
        command: "/header-peer",
        aliases: &[],
        description: "Pin header peer",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --header-peer <host[:port]>"),
    },
    CommandSpec {
        command: "/header-lead",
        aliases: &[],
        description: "Target header lead",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --header-lead <n>"),
    },
    CommandSpec {
        command: "/tx-peers",
        aliases: &[],
        description: "Relay peers for txs",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --tx-peers <n>"),
    },
    CommandSpec {
        command: "/inflight-per-peer",
        aliases: &[],
        description: "Concurrent getdata per peer",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --inflight-per-peer <n>"),
    },
    CommandSpec {
        command: "/getdata-batch",
        aliases: &[],
        description: "Blocks per getdata request",
        category: "P2P",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --getdata-batch <n>"),
    },
    CommandSpec {
        command: "/minrelaytxfee",
        aliases: &[],
        description: "Minimum relay fee-rate",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --minrelaytxfee <zatoshi/kB>"),
    },
    CommandSpec {
        command: "/limitfreerelay",
        aliases: &[],
        description: "Rate-limit free txs",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --limitfreerelay <n>"),
    },
    CommandSpec {
        command: "/accept-non-standard",
        aliases: &[],
        description: "Disable standardness checks",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --accept-non-standard"),
    },
    CommandSpec {
        command: "/require-standard",
        aliases: &[],
        description: "Force standardness on regtest",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --require-standard"),
    },
    CommandSpec {
        command: "/mempool-max-mb",
        aliases: &[],
        description: "Mempool size cap (MiB)",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --mempool-max-mb <n>"),
    },
    CommandSpec {
        command: "/mempool-persist-interval",
        aliases: &[],
        description: "Persist mempool every N seconds",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --mempool-persist-interval <secs>"),
    },
    CommandSpec {
        command: "/fee-estimates-persist-interval",
        aliases: &[],
        description: "Persist fee estimates",
        category: "Mempool",
        quick: false,
        action: CommandAction::Hint(
            "Restart required: fluxd --fee-estimates-persist-interval <secs>",
        ),
    },
    CommandSpec {
        command: "/db-cache-mb",
        aliases: &[],
        description: "Fjall cache size (MiB)",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-cache-mb <MiB>"),
    },
    CommandSpec {
        command: "/db-write-buffer-mb",
        aliases: &[],
        description: "Fjall write buffer (MiB)",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-write-buffer-mb <MiB>"),
    },
    CommandSpec {
        command: "/db-journal-mb",
        aliases: &[],
        description: "Fjall journal size (MiB)",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-journal-mb <MiB>"),
    },
    CommandSpec {
        command: "/db-memtable-mb",
        aliases: &[],
        description: "Fjall memtable size (MiB)",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-memtable-mb <MiB>"),
    },
    CommandSpec {
        command: "/db-flush-workers",
        aliases: &[],
        description: "Fjall flush worker threads",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-flush-workers <n>"),
    },
    CommandSpec {
        command: "/db-compaction-workers",
        aliases: &[],
        description: "Fjall compaction workers",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-compaction-workers <n>"),
    },
    CommandSpec {
        command: "/db-fsync-ms",
        aliases: &[],
        description: "Fjall async fsync interval",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --db-fsync-ms <ms>"),
    },
    CommandSpec {
        command: "/utxo-cache-entries",
        aliases: &[],
        description: "In-memory UTXO cache entries",
        category: "Storage",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --utxo-cache-entries <n>"),
    },
    CommandSpec {
        command: "/header-verify-workers",
        aliases: &[],
        description: "Header POW verification threads",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --header-verify-workers <n>"),
    },
    CommandSpec {
        command: "/verify-workers",
        aliases: &[],
        description: "Pre-validation worker threads",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --verify-workers <n>"),
    },
    CommandSpec {
        command: "/verify-queue",
        aliases: &[],
        description: "Pre-validation queue depth",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --verify-queue <n>"),
    },
    CommandSpec {
        command: "/shielded-workers",
        aliases: &[],
        description: "Shielded verification threads",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --shielded-workers <n>"),
    },
    CommandSpec {
        command: "/txconfirmtarget",
        aliases: &[],
        description: "Fee estimation target blocks",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --txconfirmtarget <blocks>"),
    },
    CommandSpec {
        command: "/status-interval",
        aliases: &[],
        description: "Status log interval seconds",
        category: "Performance",
        quick: false,
        action: CommandAction::Hint("Restart required: fluxd --status-interval <secs>"),
    },
    CommandSpec {
        command: "/reindex",
        aliases: &[],
        description: "Rebuild DB/indexes (offline)",
        category: "Maintenance",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --reindex"),
    },
    CommandSpec {
        command: "/resync",
        aliases: &[],
        description: "Wipe data-dir and resync (danger)",
        category: "Maintenance",
        quick: false,
        action: CommandAction::Hint("Danger: fluxd --resync (wipes data-dir)"),
    },
    CommandSpec {
        command: "/reindex-txindex",
        aliases: &[],
        description: "Rebuild txindex",
        category: "Maintenance",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --reindex-txindex"),
    },
    CommandSpec {
        command: "/reindex-spentindex",
        aliases: &[],
        description: "Rebuild spent index",
        category: "Maintenance",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --reindex-spentindex"),
    },
    CommandSpec {
        command: "/reindex-addressindex",
        aliases: &[],
        description: "Rebuild address index",
        category: "Maintenance",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --reindex-addressindex"),
    },
    CommandSpec {
        command: "/db-info",
        aliases: &[],
        description: "DB/flatfile size breakdown",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd db-info"),
    },
    CommandSpec {
        command: "/db-info-keys",
        aliases: &[],
        description: "DB key/byte counts (slow)",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd db-info-keys"),
    },
    CommandSpec {
        command: "/db-integrity",
        aliases: &[],
        description: "DB sanity + verify last 288 blocks",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd db-integrity"),
    },
    CommandSpec {
        command: "/scan-flatfiles",
        aliases: &[],
        description: "Scan flatfiles for mismatches",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd scan-flatfiles"),
    },
    CommandSpec {
        command: "/scan-supply",
        aliases: &[],
        description: "Scan supply from local DB",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd scan-supply"),
    },
    CommandSpec {
        command: "/scan-fluxnodes",
        aliases: &[],
        description: "Scan fluxnode records",
        category: "Diagnostics",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd scan-fluxnodes"),
    },
    CommandSpec {
        command: "/debug-fluxnode-payee-script",
        aliases: &[],
        description: "Find matching fluxnode payee script",
        category: "Debug",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --debug-fluxnode-payee-script <script-hex>"),
    },
    CommandSpec {
        command: "/debug-fluxnode-payouts",
        aliases: &[],
        description: "Print deterministic fluxnode payouts",
        category: "Debug",
        quick: false,
        action: CommandAction::Hint("Run once: fluxd --debug-fluxnode-payouts <height>"),
    },
    CommandSpec {
        command: "/debug-fluxnode-payee-candidates",
        aliases: &[],
        description: "Print ordered payee candidates",
        category: "Debug",
        quick: false,
        action: CommandAction::Hint(
            "Run once: fluxd --debug-fluxnode-payee-candidates <tier> <height> <limit>",
        ),
    },
    CommandSpec {
        command: "/skip-script",
        aliases: &[],
        description: "Disable script validation (testing)",
        category: "Debug",
        quick: false,
        action: CommandAction::Hint("Danger: fluxd --skip-script"),
    },
    CommandSpec {
        command: "/rail",
        aliases: &["/sidebar", "/telemetry"],
        description: "Toggle the telemetry rail",
        category: "System",
        quick: false,
        action: CommandAction::ToggleRail,
    },
    CommandSpec {
        command: "/sort",
        aliases: &[],
        description: "Cycle the sort column (Peers / Pool)",
        category: "System",
        quick: false,
        action: CommandAction::CycleSort,
    },
    CommandSpec {
        command: "/search",
        aliases: &["/find", "/grep"],
        description: "Search the log view",
        category: "Logs",
        quick: false,
        action: CommandAction::LogsSearch,
    },
    CommandSpec {
        command: "/tor",
        aliases: &["/proxy", "/privacy"],
        description: "Tor privacy (configure in Setup)",
        category: "Configuration",
        quick: false,
        action: CommandAction::Hint(
            "Tor privacy: open Setup (F2) and press t, or restart with --tor",
        ),
    },
];

fn command_query(input: &str) -> &str {
    input.split_whitespace().next().unwrap_or("")
}

fn normalize_command(value: &str) -> String {
    value.trim().trim_start_matches('/').to_lowercase()
}

/// Fuzzy subsequence score of `needle` inside `haystack` (both lowercase). Higher is better;
/// `None` when `needle` is not a subsequence. Exact, prefix, and contiguous matches rank first,
/// then matches that start on word boundaries and stay tightly clustered.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack == needle {
        return Some(1000);
    }
    if haystack.starts_with(needle) {
        return Some(800 - haystack.len().min(100) as i32);
    }
    if let Some(pos) = haystack.find(needle) {
        return Some(600 - (pos.min(100) as i32) * 2);
    }

    let hay: Vec<char> = haystack.chars().collect();
    let mut score = 300i32;
    let mut cursor = 0usize;
    let mut previous: Option<usize> = None;
    for wanted in needle.chars() {
        let found = hay[cursor..].iter().position(|ch| *ch == wanted)? + cursor;
        let boundary = found == 0 || matches!(hay[found - 1], '-' | '_' | ' ' | '/' | ':' | '.');
        if boundary {
            score += 12;
        }
        match previous {
            Some(prev) if found == prev + 1 => score += 10,
            Some(prev) => score -= ((found - prev - 1).min(12) as i32) * 2,
            None => score -= (found.min(12) as i32) * 2,
        }
        previous = Some(found);
        cursor = found + 1;
    }
    Some(score.max(1))
}

fn command_match_score(spec: &CommandSpec, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let mut best: Option<i32> = None;
    let mut consider = |candidate: Option<i32>, weight: i32| {
        if let Some(score) = candidate {
            let weighted = score + weight;
            if best.is_none_or(|current| weighted > current) {
                best = Some(weighted);
            }
        }
    };
    consider(fuzzy_score(&normalize_command(spec.command), query), 3000);
    for alias in spec.aliases {
        consider(fuzzy_score(&normalize_command(alias), query), 2500);
    }
    // Descriptions and categories only count on contiguous matches; fuzzy subsequences across a
    // whole sentence would match almost anything.
    let description = spec.description.to_lowercase();
    if let Some(pos) = description.find(query) {
        consider(Some(500 - (pos.min(100) as i32)), 0);
    }
    if spec.category.to_lowercase().contains(query) {
        consider(Some(100), 0);
    }
    best
}

fn command_suggestions(input: &str) -> Vec<&'static CommandSpec> {
    let raw_query = command_query(input);
    let blank = raw_query.is_empty() || raw_query == "/";
    let query = normalize_command(raw_query);
    if blank {
        return COMMANDS.iter().filter(|spec| spec.quick).collect();
    }

    let mut results: Vec<(i32, &CommandSpec)> = COMMANDS
        .iter()
        .filter_map(|spec| command_match_score(spec, &query).map(|score| (score, spec)))
        .collect();
    results.sort_by(|(score_a, spec_a), (score_b, spec_b)| {
        score_b
            .cmp(score_a)
            .then_with(|| spec_a.command.cmp(spec_b.command))
    });
    results.into_iter().map(|(_, spec)| spec).collect()
}

fn parse_log_level(value: &str) -> Option<logging::Level> {
    match value {
        "trace" => Some(logging::Level::Trace),
        "debug" => Some(logging::Level::Debug),
        "info" => Some(logging::Level::Info),
        "warn" | "warning" => Some(logging::Level::Warn),
        "error" => Some(logging::Level::Error),
        _ => None,
    }
}

fn log_level_label(level: logging::Level) -> &'static str {
    match level {
        logging::Level::Trace => "trace",
        logging::Level::Debug => "debug",
        logging::Level::Info => "info",
        logging::Level::Warn => "warn",
        logging::Level::Error => "error",
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut index = 0;
    while index < input.len() {
        let b0 = input[index];
        let b1 = input.get(index + 1).copied().unwrap_or(0);
        let b2 = input.get(index + 2).copied().unwrap_or(0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        output.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if index + 1 < input.len() {
            output.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if index + 2 < input.len() {
            output.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        index += 3;
    }
    output
}

fn osc52_copy(text: &str) -> Result<(), String> {
    let payload = base64_encode(text.as_bytes());
    let seq = format!("\u{1b}]52;c;{}\u{7}", payload);
    let mut stdout = io::stdout();
    stdout
        .write_all(seq.as_bytes())
        .map_err(|err| err.to_string())?;
    stdout.flush().map_err(|err| err.to_string())?;
    Ok(())
}

fn is_wsl() -> bool {
    if std::env::var("WSL_DISTRO_NAME").is_ok() || std::env::var("WSL_INTEROP").is_ok() {
        return true;
    }
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|value| value.to_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

fn wsl_clipboard_copy(text: &str) -> Result<(), String> {
    let mut child = Command::new("clip.exe")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| err.to_string())?;
    }
    let status = child.wait().map_err(|err| err.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("clip.exe failed".to_string())
    }
}

fn clipboard_copy(text: &str) -> Result<(), String> {
    if is_wsl() && wsl_clipboard_copy(text).is_ok() {
        return Ok(());
    }
    osc52_copy(text)
}

/// Graceful exit on `Ctrl+C`: the first press arms a short confirmation window, the second
/// requests shutdown. Works identically in every layer, including text-entry modals.
fn ctrl_c_exit(state: &mut TuiState, shutdown_tx: &watch::Sender<bool>) -> Result<bool, String> {
    let now = Instant::now();
    if let Some(last) = state.last_ctrl_c {
        if now.duration_since(last) <= CTRL_C_GRACE {
            let _ = shutdown_tx.send(true);
            return Ok(true);
        }
    }
    state.last_ctrl_c = Some(now);
    state.toast(ToastTone::Warning, "Press Ctrl+C again to quit");
    Ok(false)
}

fn explorer_tx_url(txid: &str) -> String {
    format!("https://explorer.runonflux.io/tx/{txid}")
}

fn explorer_address_url(address: &str) -> String {
    format!("https://explorer.runonflux.io/address/{address}")
}

fn open_url(url: &str) -> Result<(), String> {
    let candidates: [(&str, &[&str]); 3] = [
        ("xdg-open", &[url]),
        ("open", &[url]),
        ("explorer.exe", &[url]),
    ];
    for (cmd, args) in candidates {
        if Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
    }
    Err("no URL opener available".to_string())
}

fn open_or_copy_url(url: &str) -> Option<&'static str> {
    if open_url(url).is_ok() {
        return Some("Explorer opened");
    }
    if clipboard_copy(url).is_ok() {
        return Some("Explorer link copied");
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Pointer model: one hit map per frame, rebuilt by the renderer and consumed by the mouse handler.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UiButtonAction {
    Screen(Screen),
    OpenCommands,
    ToggleSetup,
    ToggleHelp,
    ToggleAdvanced,
    TogglePrivacyMode,
    ToggleMouse,
    ToggleRail,
    ToggleOnionReveal,
    SspTogglePairingQrReveal,
    OpenLocalExplorer,
    PromptQuit,
    ConfirmQuit,
    CancelQuit,
    /// Run the command palette suggestion at this index.
    PaletteRun(usize),
    LogsCycleLevel,
    LogsTogglePause,
    LogsClear,
    LogsSearch,
    PeersCycleSort,
    PeersSetSort(PeerSort),
    PeerSelect(usize),
    PoolCycleSort,
    PoolSetSort(PoolSort),
    PoolSelect(usize),
    WalletSetMode(WalletMode),
    WalletNewTransparent,
    WalletNewSapling,
    WalletOpenSend,
    WalletOpenWatch,
    WalletExpandQr,
    WalletToggleCoinControl,
    WalletToggleAutoLock,
    WalletClearSelectedInputs,
    WalletOpenTxSimulate,
    PqToggleTimelock,
    PqSelectTimelockVault(usize),
    /// Index into `TuiState::wallet_utxos`.
    WalletSelectUtxo(usize),
    /// Index into `TuiState::wallet_addresses`.
    WalletSelectAddress(usize),
    /// Index into `TuiState::wallet_recent_txs`.
    WalletSelectTx(usize),
    WalletFocusPane(WalletPane),
    SspInitOrNewAddr,
    SspPollRelay,
    SspConfirmFingerprint,
    SspRejectFingerprint,
    SspOpenSend,
    SspToggleRelay,
    SspCycleQr,
    SspSelectAddress(usize),
    PqNewSingle,
    PqNewMultisig,
    PqOpenSweep,
    PqOpenSeed,
    PqSeedReveal,
    PqSeedHide,
    PqSeedPromptRotate,
    PqSeedConfirmRotate,
    PqSeedCancelRotate,
    PqSeedClose,
    PqOpenRecover,
    PqToggleArchive,
    PqToggleShowArchived,
    /// Position inside the currently visible Post Quantum Hash Vault list.
    PqSelectVault(usize),
    /// Close whichever modal layer is on top.
    ModalClose,
    /// Primary action of the active form modal (same as `Enter`).
    ModalSubmit,
    /// Secondary toggle of the active form modal (same as `Ctrl+F`).
    ModalToggleOption,
    /// Focus the n-th field of the active form modal.
    ModalFocusField(u8),
    PqSweepConfirm,
    PqSweepBack,
    QrCopy,
    SetupSetNetwork(u8),
    SetupSetProfile(u8),
    SetupSetTor(bool),
    SetupSetTorListen(bool),
    SetupSetBlockFilterIndex(bool),
    SetupLeadDec,
    SetupLeadInc,
    SetupLeadToggle,
    SetupRegenAuth,
    SetupTogglePass,
    SetupWrite,
    SetupRescan,
    SetupNewDataSet,
    SetupApply,
    SetupBackupWallet,
    SetupDelete,
    SetupDeleteConfirm,
    SetupDeleteCancel,
    SetupSelectDataSet(usize),
}

#[derive(Clone, Copy, Debug)]
struct UiButton {
    rect: Rect,
    action: UiButtonAction,
}

/// Wheel-scrollable region registered by the renderer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScrollTarget {
    Logs,
    Peers,
    Pool,
    WalletAddresses,
    WalletTxs,
    WalletUtxos,
    SspAddresses,
    PqVaults,
    SetupDataSets,
    Palette,
    Help,
}

/// Single source of truth for pointer input, rebuilt on every frame.
///
/// The renderer registers every clickable rectangle and wheel zone as it paints them, using the
/// same width measurements as the glyphs it draws. The mouse handler resolves clicks and wheel
/// events exclusively through this map and never re-derives layout. Opening a modal calls
/// [`FrameHitMap::begin_modal`], which discards everything registered for the background, so a
/// click or wheel tick can never reach a tab hidden beneath an overlay.
#[derive(Clone, Debug, Default)]
struct FrameHitMap {
    buttons: Vec<UiButton>,
    scroll_zones: Vec<(Rect, ScrollTarget)>,
    /// Bounds of the active modal layer, if any.
    modal: Option<Rect>,
    /// Whether clicking the dimmed backdrop closes the modal (never true for forms).
    dismiss_on_backdrop: bool,
}

impl FrameHitMap {
    fn clear(&mut self) {
        self.buttons.clear();
        self.scroll_zones.clear();
        self.modal = None;
        self.dismiss_on_backdrop = false;
    }

    /// Starts a modal layer: drops every background hit-box and wheel zone and records the
    /// modal bounds so pointer events outside it are swallowed.
    fn begin_modal(&mut self, rect: Rect, dismiss_on_backdrop: bool) {
        self.buttons.clear();
        self.scroll_zones.clear();
        self.modal = Some(rect);
        self.dismiss_on_backdrop = dismiss_on_backdrop;
    }

    fn push(&mut self, rect: Rect, action: UiButtonAction) {
        if rect.width > 0 && rect.height > 0 {
            self.buttons.push(UiButton { rect, action });
        }
    }

    fn push_scroll(&mut self, rect: Rect, target: ScrollTarget) {
        if rect.width > 0 && rect.height > 0 {
            self.scroll_zones.push((rect, target));
        }
    }

    fn action_at(&self, col: u16, row: u16) -> Option<UiButtonAction> {
        self.button_at(col, row).map(|btn| btn.action)
    }

    fn button_at(&self, col: u16, row: u16) -> Option<UiButton> {
        self.buttons
            .iter()
            .rev()
            .find(|btn| rect_contains(btn.rect, col, row))
            .copied()
    }

    fn scroll_target_at(&self, col: u16, row: u16) -> Option<ScrollTarget> {
        self.scroll_zones
            .iter()
            .rev()
            .find(|(rect, _)| rect_contains(*rect, col, row))
            .map(|(_, target)| *target)
    }
}

fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PillTone {
    Normal,
    Active,
    Primary,
    Success,
    Warning,
    Danger,
    Violet,
}

fn pill_style(tone: PillTone, hovered: bool) -> Style {
    let t = th();
    if is_mono() {
        return if hovered {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            match tone {
                PillTone::Normal => Style::default().add_modifier(Modifier::UNDERLINED),
                _ => Style::default().add_modifier(Modifier::REVERSED),
            }
        };
    }
    if hovered {
        return Style::default()
            .fg(t.on_accent)
            .bg(t.accent)
            .add_modifier(Modifier::BOLD);
    }
    match tone {
        PillTone::Normal => Style::default().fg(t.muted).bg(t.surface),
        PillTone::Active => Style::default()
            .fg(t.accent)
            .bg(t.accent_bg)
            .add_modifier(Modifier::BOLD),
        PillTone::Primary => Style::default()
            .fg(t.on_accent)
            .bg(t.brand)
            .add_modifier(Modifier::BOLD),
        PillTone::Success => Style::default()
            .fg(t.success)
            .bg(t.success_bg)
            .add_modifier(Modifier::BOLD),
        PillTone::Warning => Style::default()
            .fg(t.warning)
            .bg(t.warning_bg)
            .add_modifier(Modifier::BOLD),
        PillTone::Danger => Style::default()
            .fg(t.text)
            .bg(t.danger_bg)
            .add_modifier(Modifier::BOLD),
        PillTone::Violet => Style::default()
            .fg(t.violet)
            .bg(t.violet_bg)
            .add_modifier(Modifier::BOLD),
    }
}

/// Builds one row of text, status badges, and clickable pills while tracking the exact cell
/// cursor. Each pill registers a hit-box whose width is the measured display width of its label,
/// so pills stay aligned with their click targets for any Unicode glyph.
struct PillRow {
    spans: Vec<Span<'static>>,
    x: u16,
    y: u16,
    max_x: u16,
}

impl PillRow {
    fn new(area: Rect) -> Self {
        Self {
            spans: Vec::new(),
            x: area.x,
            y: area.y,
            max_x: area.x.saturating_add(area.width),
        }
    }

    fn remaining(&self) -> u16 {
        self.max_x.saturating_sub(self.x)
    }

    /// Appends plain text, clipped to the remaining width.
    fn text(&mut self, text: impl AsRef<str>, style: Style) {
        let remaining = self.remaining() as usize;
        if remaining == 0 {
            return;
        }
        let text = text.as_ref();
        let clipped = if text_width(text) > remaining {
            shorten(text, remaining)
        } else {
            text.to_string()
        };
        let width = width_u16(&clipped);
        if width == 0 {
            return;
        }
        self.spans.push(Span::styled(clipped, style));
        self.x = self.x.saturating_add(width);
    }

    fn gap(&mut self, cells: u16) {
        let cells = cells.min(self.remaining());
        if cells > 0 {
            self.spans.push(Span::raw(" ".repeat(cells as usize)));
            self.x = self.x.saturating_add(cells);
        }
    }

    /// Pads with blanks so the next item starts at column `target_x` (no-op if already past it).
    fn pad_to(&mut self, target_x: u16) {
        let target = target_x.min(self.max_x);
        if target > self.x {
            self.gap(target - self.x);
        }
    }

    /// Non-interactive status badge. Returns `false` (drawing nothing) when it does not fit.
    fn badge(&mut self, label: &str, tone: PillTone) -> bool {
        let text = format!(" {label} ");
        let width = width_u16(&text);
        if width > self.remaining() {
            return false;
        }
        self.spans.push(Span::styled(text, pill_style(tone, false)));
        self.x = self.x.saturating_add(width);
        self.gap(1);
        true
    }

    /// Clickable pill. Returns `false` (drawing and registering nothing) when it does not fit.
    fn pill(
        &mut self,
        state: &mut TuiState,
        label: &str,
        action: UiButtonAction,
        tone: PillTone,
    ) -> bool {
        let text = format!(" {label} ");
        let width = width_u16(&text);
        if width > self.remaining() {
            return false;
        }
        let rect = Rect::new(self.x, self.y, width, 1);
        let hovered = state.is_hovered(rect, action);
        state.register_button(rect, action);
        self.spans
            .push(Span::styled(text, pill_style(tone, hovered)));
        self.x = self.x.saturating_add(width);
        self.gap(1);
        true
    }

    fn line(self) -> Line<'static> {
        Line::from(self.spans)
    }
}

/// Total cells a sequence of pills needs (each `" label "` plus a one-cell gap).
fn pills_width<'a>(labels: impl IntoIterator<Item = &'a str>) -> u16 {
    labels
        .into_iter()
        .map(|label| width_u16(label).saturating_add(3))
        .fold(0u16, u16::saturating_add)
}

// ---------------------------------------------------------------------------------------------
// Toasts
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToastTone {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    tone: ToastTone,
    expires_at: Instant,
}

/// Infers a toast tone from a free-form status message produced by wallet / setup helpers.
fn classify_status_tone(text: &str) -> ToastTone {
    let lower = text.to_lowercase();
    const ERROR_MARKERS: [&str; 14] = [
        "fail",
        "error",
        "invalid",
        "blocked",
        "poisoned",
        "cannot",
        "refus",
        "unavailable",
        "corrupt",
        "missing",
        "timed out",
        "unknown",
        "not found",
        "✗",
    ];
    const SUCCESS_MARKERS: [&str; 12] = [
        "✓",
        "copied",
        "saved",
        "generated",
        "created",
        "sent ",
        "watching",
        "wrote",
        "derived",
        "deleted",
        "opened",
        "switched",
    ];
    const WARNING_MARKERS: [&str; 6] = [
        "⚠",
        "press ",
        "type ",
        "archived",
        "remote attach",
        "do not",
    ];
    if ERROR_MARKERS.iter().any(|marker| lower.contains(marker)) {
        ToastTone::Error
    } else if SUCCESS_MARKERS.iter().any(|marker| lower.contains(marker)) {
        ToastTone::Success
    } else if WARNING_MARKERS.iter().any(|marker| lower.contains(marker)) {
        ToastTone::Warning
    } else {
        ToastTone::Info
    }
}

// ---------------------------------------------------------------------------------------------
// Text input
// ---------------------------------------------------------------------------------------------

/// Kind of single-line text field that currently owns the keyboard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputKind {
    Command,
    Search,
    Address,
    Amount,
    Label,
    Seed,
    Hex,
    Confirm,
}

impl InputKind {
    fn max_chars(self) -> usize {
        match self {
            InputKind::Command => 128,
            InputKind::Search => 96,
            InputKind::Address => 128,
            InputKind::Amount => 24,
            InputKind::Label => 64,
            InputKind::Seed => 400,
            InputKind::Hex => 200_000,
            InputKind::Confirm => 255,
        }
    }

    fn accepts(self, ch: char, current: &str) -> bool {
        match self {
            InputKind::Address => ch.is_ascii_alphanumeric(),
            InputKind::Amount => ch.is_ascii_digit() || (ch == '.' && !current.contains('.')),
            InputKind::Seed => ch.is_ascii_alphanumeric() || ch == ' ',
            InputKind::Hex => ch.is_ascii_hexdigit(),
            InputKind::Command | InputKind::Search | InputKind::Label | InputKind::Confirm => {
                !ch.is_control()
            }
        }
    }

    /// Whether interior whitespace is meaningful for this field.
    fn keeps_spaces(self) -> bool {
        matches!(
            self,
            InputKind::Command | InputKind::Search | InputKind::Label | InputKind::Seed
        )
    }
}

fn input_push_char(kind: InputKind, buf: &mut String, ch: char) -> bool {
    if buf.chars().count() >= kind.max_chars() || !kind.accepts(ch, buf) {
        return false;
    }
    buf.push(ch);
    true
}

/// Inserts pasted text into a single-line field. Line breaks and tabs never survive: a run of
/// them (`\r\n`, blank lines, tabs) becomes a single space in free-text fields, so a seed phrase
/// pasted across lines keeps its word boundaries, and is dropped entirely in address fields.
///
/// For `InputKind::Amount`, validates the ENTIRE trimmed payload as a strict plain decimal number
/// (ASCII digits and at most one `.`) so ambiguous values like `"1,50"` or `"1.2.3abc"` are
/// rejected outright rather than silently mutated into `"150"` or `"1.23"`.
/// Returns `Ok(inserted)` or `Err(reason)` leaving `buf` untouched.
fn input_paste_checked(kind: InputKind, buf: &mut String, text: &str) -> Result<usize, String> {
    if kind == InputKind::Amount {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let dots_in_paste = trimmed.bytes().filter(|&b| b == b'.').count();
        let all_valid = trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        let combined_dots = dots_in_paste + usize::from(buf.contains('.'));
        if !all_valid || combined_dots > 1 {
            return Err(
                "Invalid pasted amount (use plain digits and at most one decimal point, e.g. 1.50)"
                    .to_string(),
            );
        }
        if buf.len().saturating_add(trimmed.len()) > kind.max_chars() {
            return Err("Pasted amount exceeds maximum length".to_string());
        }
        buf.push_str(trimmed);
        return Ok(trimmed.len());
    }
    let mut inserted = 0usize;
    let mut in_break = false;
    for raw in text.chars() {
        let is_break = matches!(raw, '\r' | '\n' | '\t');
        if is_break && in_break {
            continue;
        }
        in_break = is_break;
        let ch = if is_break { ' ' } else { raw };
        if ch == ' ' {
            if !kind.keeps_spaces() {
                continue;
            }
            if kind == InputKind::Seed && (buf.is_empty() || buf.ends_with(' ')) {
                continue;
            }
        }
        if input_push_char(kind, buf, ch) {
            inserted += 1;
        }
    }
    Ok(inserted)
}

#[cfg(test)]
fn input_paste(kind: InputKind, buf: &mut String, text: &str) -> usize {
    input_paste_checked(kind, buf, text).unwrap_or(0)
}

fn input_with_cursor(value: &str, focused: bool) -> String {
    if focused {
        format!("{value}▌")
    } else {
        value.to_string()
    }
}

/// Renders a field value so the caret stays visible: when the text is wider than `width`, the
/// head is elided and the tail (where typing happens) is kept.
fn input_view(value: &str, focused: bool, width: usize) -> String {
    let shown = input_with_cursor(value, focused);
    if text_width(&shown) <= width {
        shown
    } else {
        shorten_suffix(&shown, width)
    }
}

fn execute_ui_button(
    action: UiButtonAction,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    execute_ui_click(action, false, state, shutdown_tx, wallet_ops)
}

/// Runs a pointer action. `link_click` (right-click or Ctrl+click) opens the block explorer for
/// rows that represent an address or transaction instead of copying them.
fn execute_ui_click(
    action: UiButtonAction,
    link_click: bool,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    match action {
        UiButtonAction::Screen(screen) => {
            state.confirm_quit_until = None;
            state.set_screen(screen);
        }
        UiButtonAction::OpenCommands => {
            state.confirm_quit_until = None;
            state.open_palette();
        }
        UiButtonAction::ToggleSetup => {
            state.confirm_quit_until = None;
            state.toggle_setup();
        }
        UiButtonAction::ToggleHelp => {
            state.confirm_quit_until = None;
            state.toggle_help();
        }
        UiButtonAction::ToggleAdvanced => state.toggle_advanced(),
        UiButtonAction::TogglePrivacyMode => state.toggle_privacy_mode(),
        UiButtonAction::ToggleMouse => toggle_mouse_capture(state)?,
        UiButtonAction::ToggleRail => state.toggle_rail(),
        UiButtonAction::ToggleOnionReveal => {
            if state.privacy_mode {
                state.onion_revealed = false;
                state.toast(
                    ToastTone::Warning,
                    "Privacy Mode is active: press Shift+P to turn it off before revealing .onion",
                );
            } else {
                state.onion_revealed = !state.onion_revealed;
                state.toast(
                    ToastTone::Info,
                    if state.onion_revealed {
                        "Tor v3 hidden service address revealed (click Hide before screenshotting)"
                    } else {
                        "Tor v3 hidden service address redacted"
                    },
                );
            }
        }
        UiButtonAction::SspTogglePairingQrReveal => state.toggle_ssp_pairing_qr_revealed(),
        UiButtonAction::OpenLocalExplorer => open_local_explorer_feedback(state),
        UiButtonAction::PromptQuit => {
            if state.is_remote {
                let _ = shutdown_tx.send(true);
                return Ok(true);
            }
            state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
        }
        UiButtonAction::ConfirmQuit => {
            state.confirm_quit_until = None;
            let _ = shutdown_tx.send(true);
            return Ok(true);
        }
        UiButtonAction::CancelQuit => {
            state.confirm_quit_until = None;
            state.toast(ToastTone::Info, "Quit cancelled");
        }
        UiButtonAction::PaletteRun(index) => {
            return run_palette_selection(state, Some(index), shutdown_tx, wallet_ops);
        }
        UiButtonAction::LogsCycleLevel => state.cycle_logs_min_level(),
        UiButtonAction::LogsTogglePause => state.toggle_logs_pause(),
        UiButtonAction::LogsClear => state.clear_logs(),
        UiButtonAction::LogsSearch => state.open_logs_search(),
        UiButtonAction::PeersCycleSort => state.cycle_peers_sort(),
        UiButtonAction::PeersSetSort(sort) => {
            if state.peers_sort == sort {
                state.peers_sort_desc = !state.peers_sort_desc;
            } else {
                state.peers_sort = sort;
                state.peers_sort_desc = matches!(sort, PeerSort::Height);
            }
        }
        UiButtonAction::PeerSelect(index) => state.peers_table.select(Some(index)),
        UiButtonAction::PoolCycleSort => state.cycle_pool_sort(),
        UiButtonAction::PoolSetSort(sort) => {
            if state.pool_sort == sort {
                state.pool_sort_desc = !state.pool_sort_desc;
            } else {
                state.pool_sort = sort;
                state.pool_sort_desc = true;
            }
        }
        UiButtonAction::PoolSelect(index) => {
            state.pool_table.select(Some(index));
            if let Some(row) = state.sorted_mempool_rows().get(index) {
                let txid = stats::hash256_to_hex(&row.txid);
                if link_click {
                    explorer_feedback(state, &explorer_tx_url(&txid));
                } else {
                    copy_feedback(state, &txid, "Txid");
                }
            }
        }
        UiButtonAction::WalletSetMode(mode) => state.set_wallet_mode(mode),
        UiButtonAction::WalletNewTransparent => tui_wallet_new_transparent(state, wallet_ops)?,
        UiButtonAction::WalletNewSapling => tui_wallet_new_sapling(state, wallet_ops)?,
        UiButtonAction::WalletOpenSend => open_send_modal(state),
        UiButtonAction::WalletOpenWatch => open_watch_modal(state),
        UiButtonAction::WalletExpandQr => state.toggle_qr_popup(),
        UiButtonAction::WalletToggleCoinControl => state.toggle_wallet_coin_control(),
        UiButtonAction::WalletToggleAutoLock => tui_wallet_toggle_auto_lock(state, wallet_ops),
        UiButtonAction::WalletClearSelectedInputs => {
            if !state.wallet_selected_inputs.is_empty() {
                state.wallet_selected_inputs.clear();
                state.toast(ToastTone::Info, "Cleared selected UTXOs");
            }
        }
        UiButtonAction::WalletOpenTxSimulate => open_tx_simulate_modal(state),
        UiButtonAction::PqToggleTimelock => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::PqVault);
            state.pq_timelock_open = !state.pq_timelock_open;
            state.wallet_force_refresh = true;
            if state.pq_timelock_open {
                let tip = state
                    .last_snapshot
                    .as_ref()
                    .map(|s| s.best_block_height)
                    .unwrap_or(0);
                state.pq_timelock_snapshot = crate::tui_features::load_timelock_snapshot(
                    &state.data_dir,
                    wallet_ops.map(|ops| ops.mempool),
                    tip,
                    unix_seconds(),
                );
                state.pq_timelock_selected = state
                    .pq_timelock_selected
                    .min(state.pq_timelock_snapshot.rows.len().saturating_sub(1));
            }
        }
        UiButtonAction::PqSelectTimelockVault(index) => {
            if let Some(row) = state.pq_timelock_snapshot.rows.get(index) {
                state.pq_timelock_selected = index;
                let addr = row.address.clone();
                if link_click {
                    explorer_feedback(state, &explorer_address_url(&addr));
                }
            }
        }
        UiButtonAction::WalletSelectUtxo(index) => {
            if let Some(row) = state.wallet_utxos.get(index) {
                let txid = stats::hash256_to_hex(&row.outpoint.hash);
                let outpoint_str = format!("{txid}:{}", row.outpoint.index);
                state.wallet_utxo_selected = index;
                if link_click {
                    explorer_feedback(state, &explorer_tx_url(&txid));
                } else {
                    copy_feedback(state, &outpoint_str, "OutPoint");
                }
            }
        }
        UiButtonAction::WalletSelectAddress(index) => {
            if let Some(row) = state.wallet_addresses.get(index) {
                let address = row.address.clone();
                state.wallet_selected_address = index;
                state.wallet_pane = WalletPane::Addresses;
                if link_click {
                    explorer_feedback(state, &explorer_address_url(&address));
                } else {
                    copy_feedback(state, &address, "Address");
                }
            }
        }
        UiButtonAction::WalletSelectTx(index) => {
            if let Some(entry) = state.wallet_recent_txs.get(index) {
                let txid = stats::hash256_to_hex(&entry.txid);
                state.wallet_tx_selected = index;
                state.wallet_pane = WalletPane::Transactions;
                if link_click {
                    explorer_feedback(state, &explorer_tx_url(&txid));
                } else {
                    copy_feedback(state, &txid, "Txid");
                }
            }
        }
        UiButtonAction::WalletFocusPane(pane) => state.wallet_pane = pane,
        UiButtonAction::SspInitOrNewAddr => tui_ssp_init_or_new_addr(state, wallet_ops),
        UiButtonAction::SspPollRelay => tui_ssp_poll_relay(state, wallet_ops),
        UiButtonAction::SspConfirmFingerprint => tui_ssp_confirm_fingerprint(state, wallet_ops),
        UiButtonAction::SspRejectFingerprint => tui_ssp_reject_fingerprint(state, wallet_ops),
        UiButtonAction::SspOpenSend => tui_ssp_open_send_modal(state),
        UiButtonAction::SspToggleRelay => tui_ssp_toggle_relay(state, wallet_ops),
        UiButtonAction::SspCycleQr => tui_ssp_cycle_qr(state),
        UiButtonAction::SspSelectAddress(index) => {
            let address = state
                .ssp_vault
                .as_ref()
                .and_then(|vault| vault.derive_flux_receive_addresses(state.network).ok())
                .and_then(|addrs| addrs.get(index).map(|item| item.address.clone()));
            if let Some(address) = address {
                state.ssp_selected_addr = index;
                state.ssp_qr_step = 2;
                if link_click {
                    explorer_feedback(state, &explorer_address_url(&address));
                } else {
                    copy_feedback(state, &address, "2-of-2 address");
                }
            }
        }
        UiButtonAction::PqNewSingle => tui_pq_create_single(state, wallet_ops),
        UiButtonAction::PqNewMultisig => tui_pq_create_multisig(state, wallet_ops),
        UiButtonAction::PqOpenSweep => tui_pq_open_sweep_modal(state),
        UiButtonAction::PqOpenSeed => tui_pq_open_seed_modal(state, wallet_ops),
        UiButtonAction::PqSeedReveal => {
            tui_pq_reveal_seed(state, wallet_ops);
        }
        UiButtonAction::PqSeedHide => {
            state.pq_seed_revealed = false;
            state.pq_seed_confirm_rotate = false;
            state.reseal_pq_vault_if_encrypted();
        }
        UiButtonAction::PqSeedPromptRotate => state.pq_seed_confirm_rotate = true,
        UiButtonAction::PqSeedConfirmRotate => tui_pq_rotate_seed(state, wallet_ops),
        UiButtonAction::PqSeedCancelRotate => state.pq_seed_confirm_rotate = false,
        UiButtonAction::PqSeedClose => {
            state.pq_seed_revealed = false;
            state.pq_seed_confirm_rotate = false;
            state.reseal_pq_vault_if_encrypted();
            state.wallet_modal = None;
        }
        UiButtonAction::PqOpenRecover => tui_pq_open_recover_modal(state),
        UiButtonAction::PqToggleArchive => tui_pq_toggle_archive(state, wallet_ops),
        UiButtonAction::PqToggleShowArchived => toggle_pq_show_archived(state),
        UiButtonAction::PqSelectVault(position) => {
            let visible = state.visible_pq_vault_indices();
            if let Some(&real_idx) = visible.get(position) {
                state.pq_selected = position;
                let record = state
                    .pq_vault
                    .as_ref()
                    .and_then(|store| store.vaults.get(real_idx))
                    .map(|rec| (rec.address.clone(), rec.archived));
                if let Some((address, archived)) = record {
                    if archived {
                        state.wallet_status = Some(
                            "Archived / spent PQ vault: do not reuse this address!".to_string(),
                        );
                    } else if link_click {
                        explorer_feedback(state, &explorer_address_url(&address));
                    } else {
                        copy_feedback(state, &address, "PQ vault address");
                    }
                }
            }
        }
        UiButtonAction::ModalClose => state.close_top_layer(),
        UiButtonAction::ModalSubmit => modal_submit(state, wallet_ops),
        UiButtonAction::ModalToggleOption => modal_toggle_option(state),
        UiButtonAction::ModalFocusField(index) => modal_focus_field(state, index),
        UiButtonAction::PqSweepConfirm => pq_sweep_confirm(state, wallet_ops),
        UiButtonAction::PqSweepBack => state.pq_sweep_form.stage = PqSweepStage::Edit,
        UiButtonAction::QrCopy => {
            if let Some((label, payload)) = state.qr_copy_payload() {
                if link_click && state.qr_frames.len() <= 1 && is_transparent_address(&payload) {
                    explorer_feedback(state, &explorer_address_url(&payload));
                } else {
                    copy_feedback(state, &payload, &label);
                }
            }
        }
        UiButtonAction::SetupSetNetwork(index) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.network = match index {
                    1 => Network::Testnet,
                    2 => Network::Regtest,
                    _ => Network::Mainnet,
                };
            }
        }
        UiButtonAction::SetupSetProfile(index) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.profile = match index {
                    0 => RunProfile::Low,
                    2 => RunProfile::High,
                    _ => RunProfile::Default,
                };
            }
        }
        UiButtonAction::SetupSetTor(enabled) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.set_tor(enabled);
            }
            spawn_tor_probe(state);
        }
        UiButtonAction::SetupSetTorListen(enabled) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.set_tor_listen(enabled);
            }
        }
        UiButtonAction::SetupSetBlockFilterIndex(enabled) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.set_block_filter_index(enabled);
            }
        }
        UiButtonAction::SetupLeadDec => {
            if let Some(setup) = state.setup.as_mut() {
                setup.adjust_header_lead(-HEADER_LEAD_STEP);
            }
        }
        UiButtonAction::SetupLeadInc => {
            if let Some(setup) = state.setup.as_mut() {
                setup.adjust_header_lead(HEADER_LEAD_STEP);
            }
        }
        UiButtonAction::SetupLeadToggle => {
            if let Some(setup) = state.setup.as_mut() {
                setup.toggle_header_lead_unlimited();
            }
        }
        UiButtonAction::SetupRegenAuth => {
            if let Some(setup) = state.setup.as_mut() {
                setup.regenerate_auth();
                setup.status = Some("Generated new RPC credentials (press w to write)".to_string());
            }
        }
        UiButtonAction::SetupTogglePass => {
            if state.privacy_mode {
                if let Some(setup) = state.setup.as_mut() {
                    setup.show_pass = false;
                    setup.status = Some(
                        "Privacy Mode is active: press Shift+P to disable before revealing RPC password"
                            .to_string(),
                    );
                }
            } else if let Some(setup) = state.setup.as_mut() {
                setup.toggle_pass_visible();
            }
        }
        UiButtonAction::SetupWrite => {
            if let Some(setup) = state.setup.as_mut() {
                if let Err(err) = setup.write_config() {
                    setup.status = Some(format!("Error: {err}"));
                }
            }
        }
        UiButtonAction::SetupRescan => {
            if let Some(setup) = state.setup.as_mut() {
                setup.refresh_data_sets();
                setup.status = Some("Data sets refreshed".to_string());
            }
            spawn_tor_probe(state);
        }
        UiButtonAction::SetupNewDataSet => {
            let is_remote = state.is_remote;
            if let Some(setup) = state.setup.as_mut() {
                if is_remote {
                    setup.status = Some("Remote attach mode: cannot create data dirs".to_string());
                } else if let Err(err) = setup.create_new_data_set() {
                    setup.status = Some(format!("Create failed: {err}"));
                }
            }
        }
        UiButtonAction::SetupApply => {
            if let Some(setup) = state.setup.as_mut() {
                if let Err(err) = setup.apply_selected_data_set() {
                    setup.status = Some(format!("Error: {err}"));
                }
            }
        }
        UiButtonAction::SetupBackupWallet => setup_backup_wallet(state, wallet_ops),
        UiButtonAction::SetupDelete => {
            if let Some(setup) = state.setup.as_mut() {
                setup.request_delete_selected();
            }
        }
        UiButtonAction::SetupDeleteConfirm => {
            if let Some(setup) = state.setup.as_mut() {
                setup.confirm_delete();
            }
        }
        UiButtonAction::SetupDeleteCancel => {
            if let Some(setup) = state.setup.as_mut() {
                setup.cancel_delete();
            }
        }
        UiButtonAction::SetupSelectDataSet(index) => {
            if let Some(setup) = state.setup.as_mut() {
                setup.highlight_data_set(index);
            }
        }
    }
    Ok(false)
}

fn toggle_mouse_capture(state: &mut TuiState) -> Result<(), String> {
    state.mouse_capture = !state.mouse_capture;
    set_mouse_capture(state.mouse_capture)?;
    if state.mouse_capture {
        state.toast(ToastTone::Info, "Mouse capture on");
    } else {
        state.toast(
            ToastTone::Info,
            "Mouse capture off: terminal text selection enabled (/mouse to re-enable)",
        );
    }
    Ok(())
}

fn toggle_pq_show_archived(state: &mut TuiState) {
    state.pq_show_archived = !state.pq_show_archived;
    state.clamp_pq_selection();
    state.wallet_status = Some(if state.pq_show_archived {
        "Showing archived / spent PQ vaults (read-only; never reuse spent addresses).".to_string()
    } else {
        "Hiding archived / spent PQ vaults.".to_string()
    });
}

fn is_transparent_address(value: &str) -> bool {
    value.starts_with("t1") || value.starts_with("t3")
}

fn copy_feedback(state: &mut TuiState, payload: &str, what: &str) {
    if clipboard_copy(payload).is_ok() {
        state.toast(ToastTone::Success, format!("{what} copied"));
    } else {
        state.toast(ToastTone::Error, format!("Clipboard unavailable ({what})"));
    }
}

fn explorer_feedback(state: &mut TuiState, url: &str) {
    if state.privacy_mode_active() || crate::configured_p2p_proxy().is_some() {
        if clipboard_copy(url).is_ok() {
            state.toast(
                ToastTone::Warning,
                "Explorer URL copied (clearnet browser disabled in Tor/proxy mode)",
            );
        } else {
            state.toast(
                ToastTone::Warning,
                "Explorer open disabled in Tor/proxy mode (clipboard unavailable)",
            );
        }
        return;
    }
    match open_or_copy_url(url) {
        Some(message) => state.toast(ToastTone::Success, message),
        None => state.toast(ToastTone::Error, "Explorer open failed"),
    }
}

fn open_send_modal(state: &mut TuiState) {
    if state.is_remote {
        state.wallet_status = Some("Remote attach mode: wallet send unavailable.".to_string());
        return;
    }
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::Send);
    state.wallet_send_form = WalletSendForm::default();
}

/// Watch-only import belongs to the Standard (t/z) wallet only; the 2-of-2 and Post Quantum
/// Hash Vault modes never open it.
fn open_local_explorer_feedback(state: &mut TuiState) {
    let has_candidate = state
        .last_snapshot
        .as_ref()
        .and_then(|snap| snap.dashboard_addr.as_deref())
        .is_some()
        || (state.is_remote && state.remote_endpoint.is_some());
    if !has_candidate {
        state.toast(
            ToastTone::Warning,
            "Local explorer not running (start with --dashboard-addr 127.0.0.1:18080)",
        );
        return;
    }
    let Some(url) = state.local_explorer_url() else {
        state.toast(
            ToastTone::Warning,
            "Refused to open non-loopback explorer address (bind to 127.0.0.1 or ::1)",
        );
        return;
    };
    match open_or_copy_url(&url) {
        Some(msg) => state.toast(ToastTone::Success, format!("{msg}: {url}")),
        None => state.toast(ToastTone::Info, format!("Local explorer: {url}")),
    }
}

fn open_tx_simulate_modal(state: &mut TuiState) {
    state.tx_sim_result = None;
    state.tx_sim_error = None;
    state.wallet_modal = Some(WalletModal::TxSimulate);
}

fn submit_tx_simulate(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let Some(ops) = wallet_ops else {
        state.tx_sim_error = Some(
            "Remote attach mode: dry-run simulation needs the in-process TUI or `fluxd-rust tx simulate`."
                .to_string(),
        );
        state.tx_sim_result = None;
        return;
    };
    let raw_hex = state.tx_sim_hex_input.clone();
    match crate::tui_features::run_tx_dry_run_hex(
        &raw_hex,
        ops.chainstate,
        ops.mempool,
        ops.chain_params,
        ops.mempool_policy,
    ) {
        Ok(summary) => {
            state.tx_sim_error = None;
            let pass = summary.standard_valid && summary.consensus_valid;
            state.toast(
                if pass {
                    ToastTone::Success
                } else {
                    ToastTone::Warning
                },
                format!("VM Dry-Run: {}", summary.verdict),
            );
            state.tx_sim_result = Some(summary);
        }
        Err(err) => {
            state.tx_sim_result = None;
            state.tx_sim_error = Some(err);
        }
    }
}

fn open_watch_modal(state: &mut TuiState) {
    if state.wallet_mode != WalletMode::Standard {
        state.wallet_status = Some(format!(
            "Watch-only import is available in {WALLET_MODE_STANDARD} mode only."
        ));
        return;
    }
    if state.is_remote {
        state.wallet_status = Some("Remote attach mode: wallet unavailable.".to_string());
        return;
    }
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::ImportWatch);
    state.wallet_import_watch_form = WalletImportWatchForm::default();
}

/// Runs the highlighted palette suggestion (or the one at `index` for a click), passing the
/// second word of the input as its argument (`/log debug`).
fn run_palette_selection(
    state: &mut TuiState,
    index: Option<usize>,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    let suggestions = command_suggestions(&state.command_input);
    let selected = index
        .unwrap_or(state.command_selected)
        .min(suggestions.len().saturating_sub(1));
    let spec = suggestions.get(selected).copied();
    let typed = command_query(&state.command_input).to_string();
    let arg = state
        .command_input
        .split_whitespace()
        .nth(1)
        .map(str::to_lowercase);
    state.close_palette();
    match spec {
        Some(spec) => run_command(spec, arg.as_deref(), state, shutdown_tx, wallet_ops),
        None => {
            if !typed.is_empty() && typed != "/" {
                state.toast(ToastTone::Error, format!("Unknown command: {typed}"));
            }
            Ok(false)
        }
    }
}

fn run_command(
    spec: &CommandSpec,
    arg: Option<&str>,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    match spec.action {
        CommandAction::Navigate(screen) => state.set_screen(screen),
        CommandAction::ToggleHelp => state.toggle_help(),
        CommandAction::ToggleSetup => state.toggle_setup(),
        CommandAction::ToggleAdvanced => state.toggle_advanced(),
        CommandAction::TogglePrivacyMode => state.toggle_privacy_mode(),
        CommandAction::ToggleMouseCapture => toggle_mouse_capture(state)?,
        CommandAction::ToggleRail => state.toggle_rail(),
        CommandAction::CycleSort => match state.screen {
            Screen::Peers => state.cycle_peers_sort(),
            Screen::Mempool => state.cycle_pool_sort(),
            _ => state.toast(
                ToastTone::Info,
                "Sorting applies to the Peers and Pool tabs",
            ),
        },
        CommandAction::Quit => {
            let _ = shutdown_tx.send(true);
            return Ok(true);
        }
        CommandAction::LogLevel(level) => {
            let level = match level {
                Some(level) => Some(level),
                None => match arg {
                    Some(value) => {
                        let parsed = parse_log_level(value);
                        if parsed.is_none() {
                            state.toast(ToastTone::Error, format!("Unknown log level: {value}"));
                        }
                        parsed
                    }
                    None => {
                        state.toast(ToastTone::Info, "Usage: /log <trace|debug|info|warn|error>");
                        None
                    }
                },
            };
            if let Some(level) = level {
                state.logs_min_level = level;
                state.toast(
                    ToastTone::Info,
                    format!("Log level: {}", log_level_label(level)),
                );
            }
        }
        CommandAction::LogsClear => {
            state.clear_logs();
            state.toast(ToastTone::Success, "Logs cleared");
        }
        CommandAction::LogsPause => {
            state.toggle_logs_pause();
            let message = if state.logs_paused {
                "Logs paused"
            } else {
                "Logs following"
            };
            state.toast(ToastTone::Info, message);
        }
        CommandAction::LogsFollow => {
            state.logs_follow = true;
            state.logs_paused = false;
            state.toast(ToastTone::Info, "Logs following");
        }
        CommandAction::LogsSearch => {
            state.set_screen(Screen::Logs);
            state.open_logs_search();
        }
        CommandAction::WalletSend => {
            state.set_screen(Screen::Wallet);
            match state.wallet_mode {
                WalletMode::Standard => open_send_modal(state),
                WalletMode::SspMultisig => tui_ssp_open_send_modal(state),
                WalletMode::PqVault => tui_pq_open_sweep_modal(state),
            }
        }
        CommandAction::WalletWatch => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::Standard);
            open_watch_modal(state);
        }
        CommandAction::WalletNewTransparent => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::Standard);
            if let Err(err) = tui_wallet_new_transparent(state, wallet_ops) {
                state.wallet_status = Some(format!("Error: {err}"));
            }
        }
        CommandAction::WalletNewSapling => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::Standard);
            if let Err(err) = tui_wallet_new_sapling(state, wallet_ops) {
                state.wallet_status = Some(format!("Error: {err}"));
            }
        }
        CommandAction::WalletToggleQr => {
            state.set_screen(Screen::Wallet);
            state.toggle_qr_popup();
        }
        CommandAction::WalletToggleCoinControl => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::Standard);
            state.toggle_wallet_coin_control();
        }
        CommandAction::WalletOpenTxSimulate => open_tx_simulate_modal(state),
        CommandAction::WalletTogglePqTimelock => {
            state.set_screen(Screen::Wallet);
            state.set_wallet_mode(WalletMode::PqVault);
            state.pq_timelock_open = true;
            state.wallet_force_refresh = true;
            let tip = state
                .last_snapshot
                .as_ref()
                .map(|s| s.best_block_height)
                .unwrap_or(0);
            state.pq_timelock_snapshot = crate::tui_features::load_timelock_snapshot(
                &state.data_dir,
                wallet_ops.map(|ops| ops.mempool),
                tip,
                unix_seconds(),
            );
        }
        CommandAction::OpenLocalExplorer => open_local_explorer_feedback(state),
        CommandAction::Hint(message) => state.toast(ToastTone::Info, message),
    }
    Ok(false)
}

// ---------------------------------------------------------------------------------------------
// Form modal actions (shared by keyboard and pointer)
// ---------------------------------------------------------------------------------------------

fn modal_submit(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    match state.wallet_modal {
        Some(WalletModal::Send) => submit_wallet_send(state, wallet_ops),
        Some(WalletModal::SspSend) => submit_ssp_send(state, wallet_ops),
        Some(WalletModal::PqSweep) => match state.pq_sweep_form.stage {
            PqSweepStage::Edit => pq_sweep_review(state, wallet_ops),
            // Broadcasting needs the explicit confirm action; Enter alone never spends.
            PqSweepStage::Review => state.toast(
                ToastTone::Warning,
                "Review the sweep, then press y to broadcast or Esc to go back",
            ),
        },
        Some(WalletModal::PqRecover) => submit_pq_recover(state, wallet_ops),
        Some(WalletModal::ImportWatch) => submit_import_watch(state, wallet_ops),
        Some(WalletModal::TxSimulate) => submit_tx_simulate(state, wallet_ops),
        Some(WalletModal::ConfirmCollateralUnlock) => {
            tui_wallet_confirm_unlock_collateral(state, wallet_ops);
        }
        Some(WalletModal::PqSeed) => {
            if !state.pq_seed_revealed {
                tui_pq_reveal_seed(state, wallet_ops);
            } else if state.pq_seed_confirm_rotate {
                tui_pq_rotate_seed(state, wallet_ops);
            }
        }
        None => {}
    }
}

/// `Ctrl+F` / option pill: subtract-fee for Send, fill-max for the vault spend forms.
fn modal_toggle_option(state: &mut TuiState) {
    match state.wallet_modal {
        Some(WalletModal::Send) => {
            state.wallet_send_form.subtract_fee = !state.wallet_send_form.subtract_fee;
        }
        Some(WalletModal::SspSend) => {
            let max = state
                .ssp_balance_zat
                .unwrap_or(0)
                .saturating_sub(VAULT_SPEND_FEE_ZAT);
            if max > 0 {
                state.wallet_send_form.amount = crate::format_amount(max as i128);
            } else {
                state.toast(
                    ToastTone::Warning,
                    "No spendable 2-of-2 balance for a max send",
                );
            }
        }
        Some(WalletModal::PqSweep) if state.pq_sweep_form.stage == PqSweepStage::Edit => {
            let max = state.pq_sweep_form.max_sweep_zat();
            state.pq_sweep_form.amount = crate::format_amount(max as i128);
        }
        _ => {}
    }
}

fn modal_cycle_focus(state: &mut TuiState) {
    match state.wallet_modal {
        Some(WalletModal::Send) | Some(WalletModal::SspSend) => {
            state.wallet_send_form.focus = state.wallet_send_form.focus.other();
        }
        Some(WalletModal::PqSweep) => {
            if state.pq_sweep_form.stage == PqSweepStage::Edit {
                state.pq_sweep_form.focus = state.pq_sweep_form.focus.other();
            }
        }
        Some(WalletModal::ImportWatch) => {
            state.wallet_import_watch_form.focus = match state.wallet_import_watch_form.focus {
                WalletImportWatchField::Address => WalletImportWatchField::Label,
                WalletImportWatchField::Label => WalletImportWatchField::Address,
            };
        }
        _ => {}
    }
}

fn modal_focus_field(state: &mut TuiState, index: u8) {
    let send_field = if index == 0 {
        WalletSendField::To
    } else {
        WalletSendField::Amount
    };
    match state.wallet_modal {
        Some(WalletModal::Send) | Some(WalletModal::SspSend) => {
            state.wallet_send_form.focus = send_field;
        }
        Some(WalletModal::PqSweep) => {
            if state.pq_sweep_form.stage == PqSweepStage::Edit {
                state.pq_sweep_form.focus = send_field;
            }
        }
        Some(WalletModal::ImportWatch) => {
            state.wallet_import_watch_form.focus = if index == 0 {
                WalletImportWatchField::Address
            } else {
                WalletImportWatchField::Label
            };
        }
        _ => {}
    }
}

fn submit_wallet_send(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
        return;
    };
    let to = state.wallet_send_form.to.trim().to_string();
    let amount = state.wallet_send_form.amount.trim().to_string();
    if to.is_empty() || amount.is_empty() {
        state.wallet_status = Some("Missing address or amount.".to_string());
        return;
    }

    let mut params = vec![
        serde_json::Value::String(to),
        serde_json::Value::String(amount),
    ];
    if state.wallet_send_form.subtract_fee {
        params.push(serde_json::Value::Null);
        params.push(serde_json::Value::Null);
        params.push(serde_json::Value::Bool(true));
    }

    let selected_inputs = if state.wallet_selected_inputs.is_empty() {
        None
    } else {
        Some(
            state
                .wallet_selected_inputs
                .iter()
                .filter_map(OutPointKey::to_outpoint)
                .collect::<Vec<_>>(),
        )
    };
    let coin_selection = CoinSelectionOptions {
        selected_inputs,
        allow_locked: false,
        prefer_consolidate: false,
    };

    match crate::rpc::rpc_sendtoaddress_with_coin_selection(
        ops.chainstate,
        ops.mempool,
        ops.mempool_policy,
        ops.mempool_metrics,
        ops.fee_estimator,
        ops.tx_confirm_target,
        ops.mempool_flags,
        ops.wallet,
        params,
        ops.chain_params,
        ops.tx_announce,
        coin_selection,
    ) {
        Ok(value) => {
            let txid = value
                .as_str()
                .map(|value| value.to_string())
                .unwrap_or_else(|| value.to_string());
            state.wallet_status = Some(format!("Sent {txid}"));
            state.wallet_modal = None;
            state.wallet_send_form = WalletSendForm::default();
            state.wallet_selected_inputs.clear();
            state.wallet_force_refresh = true;
        }
        Err(err) => {
            state.wallet_status = Some(format!("Send failed: {err}"));
        }
    }
}

fn tui_wallet_toggle_utxo_lock(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let idx = state.wallet_utxo_selected;
    let Some(row) = state.wallet_utxos.get(idx).cloned() else {
        return;
    };

    if row.lock_reason.is_some() {
        if let Some(collateral_kind) = row.collateral_kind {
            state.wallet_confirm_unlock_collateral = Some(WalletCollateralUnlockPrompt {
                outpoint: row.outpoint,
                address: row.address,
                value_zat: row.value_zat,
                collateral_kind,
            });
            state.wallet_modal = Some(WalletModal::ConfirmCollateralUnlock);
            return;
        }

        if let Some(ops) = wallet_ops {
            let res = ops
                .wallet
                .lock()
                .map_err(|_| "wallet lock poisoned".to_string())
                .and_then(|mut guard| {
                    guard
                        .unlock_outpoints_with_overrides([(row.outpoint.clone(), false)])
                        .map_err(|err| err.to_string())
                });
            if let Err(err) = res {
                state.toast(ToastTone::Error, format!("Unlock failed: {err}"));
                return;
            }
        }
        if let Some(target) = state.wallet_utxos.get_mut(idx) {
            target.lock_reason = None;
        }
        state.recompute_wallet_utxo_health();
        state.wallet_force_refresh = true;
        state.toast(ToastTone::Success, "Unlocked UTXO");
        return;
    }

    if let Some(ops) = wallet_ops {
        let res = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())
            .and_then(|mut guard| {
                if row.collateral_kind.is_some() && state.wallet_auto_lock_collaterals {
                    guard
                        .relock_collateral_outpoint(&row.outpoint)
                        .map_err(|err| err.to_string())
                } else {
                    guard
                        .lock_outpoint_with_reason(row.outpoint.clone(), "manual lock (TUI)")
                        .map_err(|err| err.to_string())
                }
            });
        if let Err(err) = res {
            state.toast(ToastTone::Error, format!("Lock failed: {err}"));
            return;
        }
    }
    let new_reason = match row.collateral_kind {
        Some(CollateralKind::ActiveFluxNodeCollateral { tier, status })
            if state.wallet_auto_lock_collaterals =>
        {
            LockReason::ActiveFluxNodeCollateral { tier, status }
        }
        Some(CollateralKind::ExactTierAmountCollateral { tier })
            if state.wallet_auto_lock_collaterals =>
        {
            LockReason::ExactTierAmountCollateral { tier }
        }
        _ => LockReason::Manual {
            reason: "manual lock (TUI)".to_string(),
            locked_at_unix: unix_seconds(),
        },
    };
    if let Some(target) = state.wallet_utxos.get_mut(idx) {
        target.lock_reason = Some(new_reason);
    }
    state
        .wallet_selected_inputs
        .remove(&OutPointKey::from_outpoint(&row.outpoint));
    state.recompute_wallet_utxo_health();
    state.wallet_force_refresh = true;
    state.toast(ToastTone::Info, "Locked UTXO");
}

fn tui_wallet_confirm_unlock_collateral(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) {
    let Some(prompt) = state.wallet_confirm_unlock_collateral.take() else {
        state.wallet_modal = None;
        return;
    };
    state.wallet_modal = None;

    if let Some(ops) = wallet_ops {
        let res = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())
            .and_then(|mut guard| {
                guard
                    .unlock_outpoints_with_overrides([(prompt.outpoint.clone(), true)])
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = res {
            state.toast(ToastTone::Error, format!("Collateral unlock failed: {err}"));
            return;
        }
    }
    for row in &mut state.wallet_utxos {
        if row.outpoint == prompt.outpoint {
            row.lock_reason = None;
        }
    }
    state.recompute_wallet_utxo_health();
    state.wallet_force_refresh = true;
    state.toast(
        ToastTone::Warning,
        "Unlocked FluxNode collateral; handle carefully",
    );
}

fn tui_wallet_toggle_utxo_select(state: &mut TuiState) {
    let Some(row) = state.wallet_utxos.get(state.wallet_utxo_selected).cloned() else {
        return;
    };
    if row.lock_reason.is_some() {
        state.toast(
            ToastTone::Warning,
            "Unlock UTXO with Space before selecting for spend",
        );
        return;
    }
    if !row.spendable_keys {
        state.toast(
            ToastTone::Warning,
            "Watch-only UTXO cannot be selected for spend",
        );
        return;
    }
    if row.is_coinbase && row.confirmations < COINBASE_MATURITY {
        state.toast(
            ToastTone::Warning,
            "Immature coinbase UTXO cannot be spent yet",
        );
        return;
    }
    let key = OutPointKey::from_outpoint(&row.outpoint);
    if !state.wallet_selected_inputs.remove(&key) {
        state.wallet_selected_inputs.insert(key);
    }
}

fn tui_wallet_toggle_auto_lock(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let next = !state.wallet_auto_lock_collaterals;
    if let Some(ops) = wallet_ops {
        let res = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())
            .and_then(|mut guard| {
                guard
                    .set_auto_lock_collaterals(next)
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = res {
            state.toast(ToastTone::Error, format!("Auto-lock update failed: {err}"));
            return;
        }
    }
    state.wallet_auto_lock_collaterals = next;
    for row in &mut state.wallet_utxos {
        if !next {
            if row
                .lock_reason
                .as_ref()
                .is_some_and(|reason| !reason.is_manual())
            {
                row.lock_reason = None;
            }
        } else if row.lock_reason.is_none() {
            if let Some(kind) = row.collateral_kind {
                row.lock_reason = Some(match kind {
                    CollateralKind::ActiveFluxNodeCollateral { tier, status } => {
                        LockReason::ActiveFluxNodeCollateral { tier, status }
                    }
                    CollateralKind::ExactTierAmountCollateral { tier } => {
                        LockReason::ExactTierAmountCollateral { tier }
                    }
                });
                state
                    .wallet_selected_inputs
                    .remove(&OutPointKey::from_outpoint(&row.outpoint));
            }
        }
    }
    state.recompute_wallet_utxo_health();
    state.wallet_force_refresh = true;
    state.toast(
        if next {
            ToastTone::Success
        } else {
            ToastTone::Warning
        },
        if next {
            "Auto-Lock Collaterals: ON"
        } else {
            "Auto-Lock Collaterals: OFF"
        },
    );
}

fn submit_ssp_send(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
        return;
    };
    // Revalidate wallet unlock and load an authoritative, unsealed vault under lock order
    // `ssp_vault_lock -> wallet` so a stale cached vault can never sign after wallet lock.
    let vault = {
        let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
            Ok(lock) => lock,
            Err(_) => {
                state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
                return;
            }
        };
        let mut guard = match ops.wallet.lock() {
            Ok(guard) => guard,
            Err(_) => {
                state.wallet_status = Some("Wallet lock poisoned.".to_string());
                return;
            }
        };
        if let Err(err) = guard.require_unlocked_mut() {
            state.wallet_status = Some(format!("2-of-2 send blocked: {err}"));
            return;
        }
        match crate::ssp::SspVaultState::load_unsealed_with_wallet(&state.data_dir, &guard) {
            Ok(Some(v)) => v,
            Ok(None) => {
                state.wallet_status = Some("2-of-2 vault not initialized.".to_string());
                return;
            }
            Err(err) => {
                state.wallet_status = Some(format!("2-of-2 vault unavailable: {err}"));
                return;
            }
        }
    };
    if let Err(err) = crate::ssp_relay::ensure_relay_allowed_under_proxy_with_flag(
        &vault.relay_url,
        state.privacy_mode_active(),
    ) {
        state.wallet_status = Some(err);
        return;
    }
    let to = state.wallet_send_form.to.trim().to_string();
    let amt_raw = state.wallet_send_form.amount.trim().to_string();
    if to.is_empty() || amt_raw.is_empty() {
        state.wallet_status = Some("Missing destination address or amount.".to_string());
        return;
    }
    let amount_zat = match parse_flux_zatoshis(&amt_raw) {
        Ok(value) => value,
        Err(err) => {
            state.wallet_status = Some(format!("Invalid amount: {err}"));
            return;
        }
    };
    let coin_control = match ops.wallet.lock() {
        Ok(guard) => guard.coin_control().clone(),
        Err(_) => {
            state.wallet_status = Some("Wallet lock poisoned.".to_string());
            return;
        }
    };
    match crate::rpc::prepare_ssp_auto_send(
        ops.chainstate,
        ops.mempool,
        &coin_control,
        &vault,
        &to,
        amount_zat,
        VAULT_SPEND_FEE_ZAT,
        Some(state.ssp_selected_addr as u32),
        false,
        false,
        ops.chain_params,
    ) {
        Ok(prepared) => {
            state.ssp_vault = Some(vault);
            state.wallet_modal = None;
            state.wallet_send_form = WalletSendForm::default();
            spawn_ssp_send_post(state, prepared);
        }
        Err(err) => {
            state.wallet_status = Some(format!("2-of-2 send failed: {err}"));
        }
    }
}

/// Validates the sweep form, plans the exact inputs/fee/change/archive outcome against live
/// chainstate when available, and moves to the read-only review stage. Nothing is signed or
/// broadcast here.
fn pq_sweep_review(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let network = state.network;
    let to = state.pq_sweep_form.to.trim().to_string();
    if to.is_empty() {
        state.wallet_status = Some("Enter a destination Flux address.".to_string());
        return;
    }
    if address_to_script_pubkey(&to, network).is_err() {
        state.wallet_status = Some("Invalid destination address for this network.".to_string());
        return;
    }
    if to == state.pq_sweep_form.source_address {
        state.wallet_status = Some(
            "Destination must differ from the vault being swept (never reuse a spent PQ vault)."
                .to_string(),
        );
        return;
    }
    let amt_raw = state.pq_sweep_form.amount.trim().to_string();
    let requested_amount = if amt_raw.is_empty() {
        None
    } else {
        match parse_flux_zatoshis(&amt_raw) {
            Ok(value) => Some(value),
            Err(err) => {
                state.wallet_status = Some(format!("Invalid amount: {err}"));
                return;
            }
        }
    };

    if let Some(ops) = wallet_ops {
        let record = match state.pq_sweep_source_record() {
            Ok(record) => record,
            Err(err) => {
                state.wallet_status = Some(format!("PQ sweep refused: {err}"));
                return;
            }
        };
        let plan = match crate::rpc::plan_pq_vault_sweep(
            ops.chainstate,
            ops.mempool,
            ops.mempool_policy,
            &record,
            &to,
            requested_amount,
            VAULT_SPEND_FEE_ZAT,
            ops.chain_params.network,
        ) {
            Ok(planned) => planned,
            Err(err) => {
                state.wallet_status = Some(format!("Cannot prepare PQ sweep: {err}"));
                return;
            }
        };
        state.pq_sweep_form.to = to;
        state.pq_sweep_form.review_amount_zat = plan.sent_zat;
        state.pq_sweep_form.review_plan = Some(plan);
        state.pq_sweep_form.stage = PqSweepStage::Review;
        state.pq_sweep_review_visible = false;
        state.wallet_status = None;
    } else {
        // Preview-only fallback used by offline UI harness tests without a live chainstate.
        let max = state.pq_sweep_form.max_sweep_zat();
        let amount_zat = requested_amount.unwrap_or(max);
        if amount_zat <= 0 || amount_zat > max {
            state.wallet_status = Some(format!(
                "Amount must be between 0.00000001 and {} FLUX (balance minus fee).",
                crate::format_amount(max as i128)
            ));
            return;
        }
        state.pq_sweep_form.to = to;
        state.pq_sweep_form.review_amount_zat = amount_zat;
        state.pq_sweep_form.review_plan = None;
        state.pq_sweep_form.stage = PqSweepStage::Review;
        state.pq_sweep_review_visible = false;
        state.wallet_status = None;
    }
}

/// Signs and broadcasts the reviewed sweep. The source vault is resolved by the address the form
/// was opened for (never by the current list selection), the review must currently be visible on
/// screen, and the live sweep plan must still match the exact plan shown to the user.
fn pq_sweep_confirm(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.wallet_modal != Some(WalletModal::PqSweep)
        || state.pq_sweep_form.stage != PqSweepStage::Review
    {
        return;
    }
    if !state.pq_sweep_review_visible {
        state.wallet_status = Some(
            "Review screen is not visible (resize terminal so the full sweep summary is shown before confirming)."
                .to_string(),
        );
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
        return;
    };
    let form = state.pq_sweep_form.clone();
    let Some(expected_plan) = form.review_plan.as_ref() else {
        state.wallet_status = Some(
            "Live sweep plan is missing — press Enter to prepare the review again.".to_string(),
        );
        state.pq_sweep_form.stage = PqSweepStage::Edit;
        state.pq_sweep_review_visible = false;
        return;
    };
    let record = match state.pq_sweep_source_record() {
        Ok(record) => record,
        Err(err) => {
            state.wallet_status = Some(format!("PQ sweep refused: {err}"));
            state.pq_sweep_form.stage = PqSweepStage::Edit;
            state.pq_sweep_review_visible = false;
            return;
        }
    };
    match crate::rpc::sweep_pq_vault_record_with_plan(
        ops.chainstate,
        ops.mempool,
        ops.mempool_policy,
        ops.mempool_metrics,
        ops.fee_estimator,
        ops.mempool_flags,
        ops.wallet,
        &record,
        &form.to,
        Some(expected_plan.sent_zat),
        VAULT_SPEND_FEE_ZAT,
        Some(expected_plan),
        ops.chain_params,
        ops.tx_announce,
    ) {
        Ok(outcome) => {
            state.wallet_modal = None;
            state.pq_sweep_form = PqSweepForm::default();
            state.pq_sweep_review_visible = false;
            state.reload_ssp_vault();
            state.wallet_force_refresh = true;
            let archive_note = if outcome.archived {
                "Vault auto-archived!".to_string()
            } else if outcome.pending_confirmation {
                "Pending on-chain confirmation before auto-archive".to_string()
            } else {
                format!(
                    "{} UTXO(s) remain — sweep again to archive",
                    outcome.remaining_utxos
                )
            };
            state.wallet_status = Some(format!(
                "✓ Swept {} FLUX ({} input(s)) · tx {} · {archive_note}",
                crate::format_amount(outcome.sent_zat as i128),
                outcome.inputs_swept,
                shorten(&outcome.txid, 18),
            ));
        }
        Err(err) => {
            state.wallet_status = Some(format!("PQ sweep failed: {err}"));
            state.pq_sweep_form.stage = PqSweepStage::Edit;
            state.pq_sweep_review_visible = false;
        }
    }
}

fn submit_pq_recover(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let seed_trimmed = Zeroizing::new(state.pq_recover_seed_input.trim().to_string());
    state.clear_pq_recover_seed_input();
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let seed_opt = (!seed_trimmed.is_empty()).then_some(seed_trimmed.as_str());
    match crate::rpc::recover_pq_vaults_from_seed(
        ops.chainstate,
        ops.mempool,
        ops.wallet,
        seed_opt,
        20,
        0,
        state.network,
    ) {
        Ok(summary) => {
            state.wallet_modal = None;
            state.reload_ssp_vault();
            state.clamp_pq_selection();
            state.wallet_force_refresh = true;
            let total_zat = summary
                .total_confirmed_zat
                .saturating_add(summary.total_unconfirmed_zat);
            let idx_note = if summary.address_index_enabled {
                ""
            } else {
                " · Note: -addressindex disabled (spent history unavailable)"
            };
            state.wallet_status = Some(format!(
                "✓ Recovered {} PQ vault(s) ({} funded · {} FLUX) across {}/{} scanned indices.{idx_note}",
                summary.recovered_count,
                summary.funded_count,
                crate::format_amount(total_zat as i128),
                summary.scanned_single,
                summary.scanned_multisig,
            ));
        }
        Err(err) => {
            state.wallet_status = Some(format!("PQ recovery failed: {err}"));
        }
    }
}

fn submit_import_watch(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let address = state.wallet_import_watch_form.address.trim().to_string();
    let label = state.wallet_import_watch_form.label.trim().to_string();
    if address.is_empty() {
        state.wallet_status = Some("Missing address.".to_string());
        return;
    }
    let script_pubkey = match address_to_script_pubkey(&address, ops.chain_params.network) {
        Ok(script) => script,
        Err(_) => {
            state.wallet_status = Some("Invalid address.".to_string());
            return;
        }
    };
    match ops.wallet.lock() {
        Err(_) => {
            state.wallet_status = Some("wallet lock poisoned".to_string());
            return;
        }
        Ok(mut guard) => {
            if let Err(err) = guard.import_watch_script_pubkey(script_pubkey.clone()) {
                state.wallet_status = Some(format!("Import failed: {err}"));
                return;
            }
            if !label.is_empty() {
                if let Err(err) = guard.set_label_for_script_pubkey(script_pubkey, label) {
                    state.wallet_status = Some(format!("Label failed: {err}"));
                    return;
                }
            }
        }
    }
    state.wallet_status = Some(format!("Watching {address}"));
    state.wallet_modal = None;
    state.wallet_import_watch_form = WalletImportWatchForm::default();
    state.wallet_select_after_refresh = Some(address);
    state.wallet_force_refresh = true;
}

fn setup_backup_wallet(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    let is_remote = state.is_remote;
    let Some(setup) = state.setup.as_mut() else {
        return;
    };
    let target_dir = setup.data_dir.clone();
    let backup_path = target_dir.join(format!(
        "{}.bak.{}",
        crate::wallet::WALLET_FILE_NAME,
        unix_seconds()
    ));
    if target_dir == setup.active_data_dir {
        let Some(ops) = wallet_ops else {
            setup.status = Some(wallet_ops_unavailable(is_remote));
            return;
        };
        setup.status = Some(match ops.wallet.lock() {
            Ok(mut guard) => match guard.backup_to(&backup_path) {
                Ok(()) => format!("Wallet backup saved to {}", backup_path.display()),
                Err(err) => format!("Backup failed: {err}"),
            },
            Err(_) => "Wallet lock poisoned".to_string(),
        });
    } else {
        let source = target_dir.join(crate::wallet::WALLET_FILE_NAME);
        if !source.exists() {
            setup.status = Some("wallet.dat not found in selected data dir".to_string());
            return;
        }
        setup.status = Some(match fs::copy(&source, &backup_path) {
            Ok(_) => format!("Wallet backup saved to {}", backup_path.display()),
            Err(err) => format!("Backup failed: {err}"),
        });
    }
}

fn tui_wallet_new_transparent(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<(), String> {
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return Ok(());
    };
    let address = {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard
            .generate_new_address(true)
            .map_err(|err| err.to_string())?
    };
    state.wallet_status = Some(format!("Generated {address}"));
    state.wallet_select_after_refresh = Some(address);
    state.wallet_force_refresh = true;
    Ok(())
}

fn tui_wallet_new_sapling(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<(), String> {
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return Ok(());
    };
    let address = {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        let had_keys = guard.has_sapling_keys();
        let bytes = guard
            .generate_new_sapling_address_bytes()
            .map_err(|err| err.to_string())?;
        if !had_keys {
            guard
                .ensure_sapling_scan_initialized_to_tip(ops.chainstate)
                .map_err(|err| err.to_string())?;
        }
        let hrp = match ops.chain_params.network {
            Network::Mainnet => "za",
            Network::Testnet => "ztestacadia",
            Network::Regtest => "zregtestsapling",
        };
        let hrp = Hrp::parse(hrp).map_err(|_| "invalid sapling address hrp".to_string())?;
        bech32::encode::<Bech32>(hrp, bytes.as_slice())
            .map_err(|_| "failed to encode sapling address".to_string())?
    };
    state.wallet_status = Some(format!("Generated {address}"));
    state.wallet_select_after_refresh = Some(address);
    state.wallet_force_refresh = true;
    Ok(())
}

/// On-disk state of `ssp_vault.json`, probed without creating or modifying the file.
#[derive(Clone, Debug, Eq, PartialEq)]
enum SspVaultDisk {
    /// The file does not exist (`NotFound`): generating a fresh vault is allowed.
    Missing,
    /// The file exists and parses.
    Present,
    /// The file exists but cannot be read or parsed. It may hold the only copy of the 2-of-2
    /// seed, so it must never be regenerated or overwritten.
    Unreadable(String),
}

fn probe_ssp_vault_disk(data_dir: &Path) -> SspVaultDisk {
    let path = crate::ssp::SspVaultState::path_for(data_dir);
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => SspVaultDisk::Missing,
        Err(err) => SspVaultDisk::Unreadable(format!("cannot access {}: {err}", path.display())),
        Ok(_) => match fs::read_to_string(&path) {
            Err(err) => {
                SspVaultDisk::Unreadable(format!("failed to read {}: {err}", path.display()))
            }
            Ok(raw) => match serde_json::from_str::<crate::ssp::SspVaultState>(&raw) {
                Ok(_) => SspVaultDisk::Present,
                Err(err) => SspVaultDisk::Unreadable(format!("invalid {}: {err}", path.display())),
            },
        },
    }
}

fn ssp_vault_preserved_message(reason: &str) -> String {
    format!(
        "ssp_vault.json could not be loaded ({reason}). The file was left untouched and no new \
         2-of-2 seed was generated. Restore it from backup or move it aside, then retry."
    )
}

/// Refuses any write to `ssp_vault.json` while the existing file is unreadable or corrupt, and
/// records the reason for the wallet view. Call with `ssp_vault_lock` held.
fn ssp_vault_write_guard(state: &mut TuiState) -> Result<(), String> {
    match probe_ssp_vault_disk(&state.data_dir) {
        SspVaultDisk::Unreadable(reason) => {
            let message = ssp_vault_preserved_message(&reason);
            state.ssp_vault_error = Some(message.clone());
            Err(message)
        }
        SspVaultDisk::Missing | SspVaultDisk::Present => {
            state.ssp_vault_error = None;
            Ok(())
        }
    }
}

fn tui_ensure_ssp_vault(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<(), String> {
    let Some(ops) = wallet_ops else {
        return Err(wallet_ops_unavailable(state.is_remote));
    };
    let _ssp_lock = crate::ssp::ssp_vault_lock()
        .lock()
        .map_err(|_| "ssp vault lock poisoned".to_string())?;
    // A fresh vault may only be generated when the file is genuinely absent. An existing file
    // that fails to read or parse is preserved byte-for-byte and reported instead.
    ssp_vault_write_guard(state)?;
    let relay = crate::configured_ssp_relay_url();
    let mut guard = ops
        .wallet
        .lock()
        .map_err(|_| "wallet lock poisoned".to_string())?;
    guard.require_unlocked_mut().map_err(|e| e.to_string())?;
    let loaded = crate::ssp::SspVaultState::load_or_create_with_wallet(
        &state.data_dir,
        Some(&relay),
        &guard,
    )?;
    state.ssp_vault = Some(loaded);
    Ok(())
}

fn tui_ssp_init_or_new_addr(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status = Some(
            "Remote attach mode: the 2-of-2 vault requires an in-process TUI or RPC.".to_string(),
        );
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    if state.ssp_vault.is_none() || state.ssp_vault.as_ref().is_some_and(|v| v.is_sealed()) {
        match tui_ensure_ssp_vault(state, Some(ops)) {
            Ok(()) => {
                state.ssp_qr_step = 0;
                state.wallet_status = Some(
                    "2-of-2 Mobile Multisig vault initialized. Scan the Step 1 QR in your SSP Key app."
                        .to_string(),
                );
            }
            Err(err) => {
                state.wallet_status = Some(format!("2-of-2 init failed: {err}"));
            }
        }
        return;
    }
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
            return;
        }
    };
    if let Err(err) = ssp_vault_write_guard(state) {
        state.wallet_status = Some(err);
        return;
    }
    let res = (|| -> Result<(crate::ssp::SspVaultState, u32), String> {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut vault =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&state.data_dir, &guard)?
                .ok_or_else(|| "2-of-2 vault not found on disk".to_string())?;
        if !vault.is_paired_flux() {
            return Err("UNPAIRED".to_string());
        }
        vault.next_receive_index = vault.next_receive_index.saturating_add(1);
        let idx = vault.next_receive_index.saturating_sub(1);
        vault.save_with_wallet(&state.data_dir, &guard)?;
        if let Ok(addrs) = vault.derive_flux_receive_addresses(state.network) {
            if let Some(latest) = addrs.last() {
                let _ = guard.import_redeem_script(latest.redeem_script.clone());
            }
        }
        Ok((vault, idx))
    })();
    match res {
        Ok((vault, idx)) => {
            if let Ok(addrs) = vault.derive_flux_receive_addresses(state.network) {
                if let Some(latest) = addrs.last() {
                    state.ssp_selected_addr = addrs.len().saturating_sub(1);
                    state.ssp_qr_step = 2;
                    state.wallet_status =
                        Some(format!("Derived 2-of-2 address #{idx}: {}", latest.address));
                    state.wallet_force_refresh = true;
                }
            }
            state.ssp_vault = Some(vault);
        }
        Err(err) if err == "UNPAIRED" => {
            let paired_id = state
                .ssp_vault
                .as_ref()
                .is_some_and(|v| v.is_paired_identity());
            state.ssp_qr_step = if paired_id { 1 } else { 0 };
            state.wallet_status =
                Some("Scan the pairing QR in your SSP Key app, then press N to sync.".to_string());
        }
        Err(err) => {
            state.wallet_status = Some(format!("Failed to save 2-of-2 vault: {err}"));
        }
    }
}

fn tui_ssp_open_send_modal(state: &mut TuiState) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: 2-of-2 send requires a local TUI.".to_string());
        return;
    }
    let Some(vault) = state.ssp_vault.as_ref() else {
        state.wallet_status =
            Some("Initialize and pair the 2-of-2 vault first (press n).".to_string());
        return;
    };
    if !vault.is_paired_flux() {
        state.wallet_status =
            Some("Scan QR in SSP Key phone app to finish pairing before sending.".to_string());
        return;
    }
    if state.ssp_pending_tx.is_some() {
        state.wallet_status =
            Some("A 2-of-2 transaction is already waiting for your phone approval.".to_string());
        return;
    }
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::SspSend);
    state.wallet_send_form = WalletSendForm::default();
}

fn spawn_ssp_sync_poll(state: &mut TuiState, silent: bool) {
    spawn_ssp_sync_poll_inner(state, silent, false);
}

fn spawn_ssp_sync_poll_inner(state: &mut TuiState, silent: bool, send_flux_request_once: bool) {
    if !state.can_use_ssp() || state.ssp_poll_inflight {
        return;
    }
    let Some(mut vault) = state.ssp_vault.clone() else {
        return;
    };
    if let Err(err) = crate::ssp_relay::ensure_relay_allowed_under_proxy_with_flag(
        &vault.relay_url,
        state.privacy_mode_active(),
    ) {
        if !silent {
            state.wallet_status = Some(err);
        }
        return;
    }
    let network = state.network;
    let tx = state.ssp_tx.clone();
    state.ssp_poll_inflight = true;
    state.ssp_last_auto_poll = Some(Instant::now());
    std::thread::spawn(move || {
        let evt = match crate::ssp_relay::poll_and_apply_ssp_sync(
            &mut vault,
            network,
            send_flux_request_once,
        ) {
            Ok(outcome) => SspAsyncEvent::SyncPolled {
                updated_vault: vault,
                outcome,
                silent,
            },
            Err(err) => SspAsyncEvent::SyncError { err, silent },
        };
        let _ = tx.send(evt);
    });
}

fn spawn_ssp_action_poll(state: &mut TuiState) {
    if !state.can_use_ssp() || state.ssp_poll_inflight {
        return;
    }
    let Some(vault) = state.ssp_vault.clone() else {
        return;
    };
    if let Err(err) = crate::ssp_relay::ensure_relay_allowed_under_proxy_with_flag(
        &vault.relay_url,
        state.privacy_mode_active(),
    ) {
        state.wallet_status = Some(err);
        return;
    }
    let tx = state.ssp_tx.clone();
    state.ssp_poll_inflight = true;
    state.ssp_last_auto_poll = Some(Instant::now());
    std::thread::spawn(move || {
        let client = crate::ssp_relay::SspRelayClient::new(&vault.relay_url);
        let evt = match client.poll_action(&vault) {
            Ok(Some(rec)) => {
                SspAsyncEvent::ActionPolled(crate::ssp_relay::classify_tx_action_response(&rec))
            }
            Ok(None) => SspAsyncEvent::ActionPolled(crate::ssp_relay::SspTxActionOutcome::Pending),
            Err(err) => SspAsyncEvent::ActionPollError(err),
        };
        let _ = tx.send(evt);
    });
}

fn spawn_ssp_send_post(state: &mut TuiState, prepared: crate::rpc::SspPreparedSend) {
    let Some(vault) = state.ssp_vault.clone() else {
        return;
    };
    if let Err(err) = crate::ssp_relay::ensure_relay_allowed_under_proxy_with_flag(
        &vault.relay_url,
        state.privacy_mode_active(),
    ) {
        state.wallet_status = Some(err);
        return;
    }
    let tx = state.ssp_tx.clone();
    state.ssp_poll_inflight = true;
    state.wallet_status = Some("Posting 2-of-2 tx to the relay (notifying phone)...".to_string());
    std::thread::spawn(move || {
        let client = crate::ssp_relay::SspRelayClient::new(&vault.relay_url);
        let evt = match client.post_action(&vault, &prepared.action) {
            Ok(()) => SspAsyncEvent::ActionPosted {
                to_address: prepared.to_address,
                amount_zat: prepared.amount_zat,
                fee_zat: prepared.fee_zat,
                offline_qr: prepared.offline_sign_qr,
                proposal: prepared.proposal,
            },
            Err(err) => SspAsyncEvent::ActionPostFailed(err),
        };
        let _ = tx.send(evt);
    });
}

fn drain_ssp_async_events(
    state: &mut TuiState,
    runtime: Option<&TuiInit>,
    mempool_flags: Option<&ValidationFlags>,
    chain_params: &ChainParams,
) -> bool {
    let mut changed = false;
    while let Ok(evt) = state.ssp_rx.try_recv() {
        changed = true;
        state.ssp_poll_inflight = false;
        match evt {
            SspAsyncEvent::SyncPolled {
                updated_vault,
                outcome,
                silent,
            } => {
                if outcome.changed {
                    let save_res = (|| -> Result<crate::ssp::SspVaultState, String> {
                        let Some(rt) = runtime else {
                            return Err(wallet_ops_unavailable(state.is_remote));
                        };
                        let _ssp_lock = crate::ssp::ssp_vault_lock()
                            .lock()
                            .map_err(|_| "ssp vault lock poisoned".to_string())?;
                        ssp_vault_write_guard(state)?;
                        let mut guard = rt
                            .wallet
                            .lock()
                            .map_err(|_| "wallet lock poisoned".to_string())?;
                        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
                        // Reload fresh from disk under the lock and merge ONLY pairing fields
                        // so a late network response can never clobber a newer relay_url or
                        // next_receive_index.
                        let mut latest = crate::ssp::SspVaultState::load_unsealed_with_wallet(
                            &state.data_dir,
                            &guard,
                        )?
                        .ok_or_else(|| "2-of-2 vault no longer exists on disk".to_string())?;
                        if latest.wallet_identity != updated_vault.wallet_identity {
                            return Err(
                                "stale 2-of-2 pairing response does not match current wallet identity"
                                    .to_string(),
                            );
                        }
                        if latest.key_btc_xpub.is_none() {
                            latest.key_btc_xpub = updated_vault.key_btc_xpub.clone();
                        }
                        if latest.wk_identity.is_none() {
                            latest.wk_identity = updated_vault.wk_identity.clone();
                        }
                        if latest.wk_witness_script_hex.is_none() {
                            latest.wk_witness_script_hex =
                                updated_vault.wk_witness_script_hex.clone();
                        }
                        if latest.key_flux_xpub.is_none() && updated_vault.key_flux_xpub.is_some() {
                            latest.key_flux_xpub = updated_vault.key_flux_xpub.clone();
                            latest.flux_address_confirmed = false;
                        }
                        if latest.key_flux_xpub.is_some() && latest.next_receive_index == 0 {
                            latest.next_receive_index = updated_vault.next_receive_index.max(1);
                        }
                        latest.save_with_wallet(&state.data_dir, &guard)?;
                        if let Ok(addrs) = latest.derive_flux_receive_addresses(state.network) {
                            for a in &addrs {
                                let _ = guard.import_redeem_script(a.redeem_script.clone());
                            }
                        }
                        Ok(latest)
                    })();
                    match save_res {
                        Ok(persisted) => {
                            state.ssp_qr_step = if persisted.is_paired_flux() {
                                2
                            } else if persisted.is_paired_identity() {
                                1
                            } else {
                                0
                            };
                            let msg = if outcome.awaiting_flux_confirmation {
                                format!(
                                    "⚠ Verify Flux 2-of-2 address #0 ({}) on your SSP Key phone: press Shift+V to confirm or Shift+X to reject.",
                                    outcome
                                        .paired_flux_address_0
                                        .as_deref()
                                        .unwrap_or("-")
                                )
                            } else if outcome.paired_flux_now && persisted.is_paired_flux() {
                                "✓ Paired! 2-of-2 Flux addresses are ready.".to_string()
                            } else if outcome.awaiting_wk_confirmation {
                                format!(
                                    "⚠ Verify wkIdentity {} on your SSP Key phone: press Shift+V to confirm or Shift+X to reject.",
                                    persisted.wk_identity.as_deref().unwrap_or("-")
                                )
                            } else if outcome.requested_flux_one_tap {
                                "✓ Identity confirmed! Sent a one-tap Flux sync request to your phone."
                                    .to_string()
                            } else if outcome.paired_btc_now {
                                "✓ Identity paired! Scan the Step 2 Flux QR in your SSP Key app."
                                    .to_string()
                            } else {
                                "2-of-2 keys synced from relay.".to_string()
                            };
                            state.ssp_vault = Some(persisted);
                            state.wallet_status = Some(msg);
                            state.wallet_force_refresh = true;
                        }
                        Err(err) => {
                            state.wallet_status =
                                Some(format!("Failed to save synced 2-of-2 vault: {err}"));
                        }
                    }
                } else if !silent {
                    state.wallet_status = Some(if outcome.fetched_records == 0 {
                        "No sync records yet: scan the Step 1 QR in your SSP Key app.".to_string()
                    } else {
                        "2-of-2 keys already up to date.".to_string()
                    });
                }
            }
            SspAsyncEvent::SyncError { err, silent } => {
                if !silent {
                    state.wallet_status = Some(format!("Relay poll error: {err}"));
                }
            }
            SspAsyncEvent::ActionPosted {
                to_address,
                amount_zat,
                fee_zat,
                offline_qr,
                proposal,
            } => {
                state.ssp_pending_tx = Some(SspPendingApproval {
                    to_address: to_address.clone(),
                    amount_zat,
                    fee_zat,
                    started_at: Instant::now(),
                    offline_qr,
                    proposal: Some(proposal.clone()),
                });
                if let Some(rt) = runtime {
                    if let Ok(_ssp_lock) = crate::ssp::ssp_vault_lock().lock() {
                        if let Ok(guard) = rt.wallet.lock() {
                            if let Ok(Some(mut latest)) =
                                crate::ssp::SspVaultState::load_unsealed_with_wallet(
                                    &state.data_dir,
                                    &guard,
                                )
                            {
                                latest.pending_tx_proposal = Some(proposal);
                                let _ = latest.save_with_wallet(&state.data_dir, &guard);
                            }
                        }
                    }
                }
                state.ssp_last_auto_poll = Some(Instant::now());
                state.wallet_status = Some(format!(
                    "◐ Phone notified! Approve in your SSP Key app to send {} FLUX → {}",
                    crate::format_amount(amount_zat as i128),
                    shorten(&to_address, 18)
                ));
            }
            SspAsyncEvent::ActionPostFailed(err) => {
                state.wallet_status = Some(format!("Failed to notify the relay: {err}"));
            }
            SspAsyncEvent::ActionPolled(outcome) => match outcome {
                crate::ssp_relay::SspTxActionOutcome::Pending => {
                    if let Some(pending) = state.ssp_pending_tx.as_ref() {
                        if pending.started_at.elapsed() >= Duration::from_secs(120) {
                            state.ssp_pending_tx = None;
                            state.wallet_status =
                                Some("Timed out waiting for phone approval (120s).".to_string());
                        }
                    }
                }
                crate::ssp_relay::SspTxActionOutcome::ApprovedTxid(txid) => {
                    state.ssp_pending_tx = None;
                    state.wallet_status = Some(format!(
                        "✓ Approved & broadcast by your phone! txid: {txid}"
                    ));
                    state.wallet_force_refresh = true;
                }
                crate::ssp_relay::SspTxActionOutcome::ApprovedRawTx(raw_tx) => {
                    let pending = state.ssp_pending_tx.take();
                    let Some(proposal) = pending.as_ref().and_then(|p| p.proposal.as_ref()) else {
                        state.wallet_status = Some(
                            "✗ Refusing to broadcast relay signed tx: no local pending transaction proposal matches."
                                .to_string(),
                        );
                        continue;
                    };
                    if let Err(err) = proposal.verify_signed_raw_tx(&raw_tx) {
                        state.wallet_status = Some(format!(
                            "✗ Refusing to broadcast relay signed tx: {}",
                            crate::p2p::sanitize_terminal_text(&err)
                        ));
                        continue;
                    }
                    if let (Some(rt), Some(flags)) = (runtime, mempool_flags) {
                        match crate::rpc::broadcast_ssp_signed_tx(
                            rt.chainstate.as_ref(),
                            rt.mempool.as_ref(),
                            rt.mempool_policy.as_ref(),
                            rt.mempool_metrics.as_ref(),
                            rt.fee_estimator.as_ref(),
                            flags,
                            chain_params,
                            &rt.tx_announce,
                            raw_tx,
                        ) {
                            Ok(txid) => {
                                state.wallet_status =
                                    Some(format!("✓ Co-signed & broadcast! txid: {txid}"));
                                state.wallet_force_refresh = true;
                            }
                            Err(err) => {
                                state.wallet_status =
                                    Some(format!("Co-signed tx broadcast failed: {err}"));
                            }
                        }
                    } else {
                        state.wallet_status = Some(
                            "Co-signed tx received, but daemon mempool not ready yet.".to_string(),
                        );
                    }
                }
                crate::ssp_relay::SspTxActionOutcome::Rejected(reason) => {
                    state.ssp_pending_tx = None;
                    state.wallet_status =
                        Some(format!("✗ {}", crate::p2p::sanitize_terminal_text(&reason)));
                }
            },
            SspAsyncEvent::ActionPollError(err) => {
                state.wallet_status = Some(format!("2-of-2 approval poll error: {err}"));
            }
        }
    }
    changed
}

fn tui_ssp_confirm_fingerprint(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    }
    enum PendingConfirm {
        WkIdentity(String),
        FluxAddress0(String),
    }
    let pending = state.ssp_vault.as_ref().and_then(|v| {
        if v.is_paired_identity() && !v.wk_identity_confirmed {
            v.wk_identity.clone().map(PendingConfirm::WkIdentity)
        } else if v.is_awaiting_flux_confirmation() {
            v.pending_flux_address_0(state.network)
                .ok()
                .flatten()
                .map(|a| PendingConfirm::FluxAddress0(a.address))
        } else {
            None
        }
    });
    let Some(pending) = pending else {
        state.wallet_status = Some(
            "No pending wkIdentity fingerprint or Flux address #0 awaiting confirmation."
                .to_string(),
        );
        return;
    };
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let is_flux_confirm = matches!(pending, PendingConfirm::FluxAddress0(_));
    let res = (|| -> Result<crate::ssp::SspVaultState, String> {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        ssp_vault_write_guard(state)?;
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut latest =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&state.data_dir, &guard)?
                .ok_or_else(|| "2-of-2 vault not initialized yet".to_string())?;
        match &pending {
            PendingConfirm::WkIdentity(displayed_wk) => {
                // Bind confirmation strictly to the exact wkIdentity displayed to the operator.
                latest.confirm_wk_identity(Some(displayed_wk))?;
            }
            PendingConfirm::FluxAddress0(displayed_addr0) => {
                // Bind confirmation strictly to the exact Flux 2-of-2 address #0 displayed.
                latest.confirm_flux_address(Some(displayed_addr0), state.network)?;
            }
        }
        latest.save_with_wallet(&state.data_dir, &guard)?;
        if let Ok(addrs) = latest.derive_flux_receive_addresses(state.network) {
            for a in &addrs {
                let _ = guard.import_redeem_script(a.redeem_script.clone());
            }
        }
        Ok(latest)
    })();
    match res {
        Ok(confirmed) => {
            if is_flux_confirm {
                let addr0 = confirmed
                    .pending_flux_address_0(state.network)
                    .ok()
                    .flatten()
                    .map(|a| a.address)
                    .unwrap_or_default();
                state.ssp_vault = Some(confirmed);
                state.ssp_qr_step = 2;
                state.wallet_status = Some(format!(
                    "✓ Flux 2-of-2 address #0 ({addr0}) confirmed! 2-of-2 Flux addresses are ready."
                ));
                state.toast(
                    ToastTone::Success,
                    "Flux 2-of-2 address #0 confirmed — wallet ready",
                );
                state.wallet_force_refresh = true;
            } else {
                let wk = confirmed.wk_identity.clone().unwrap_or_default();
                state.ssp_vault = Some(confirmed);
                state.ssp_qr_step = 1;
                state.wallet_status = Some(format!(
                    "✓ Fingerprint {wk} confirmed! Sending one-tap Flux sync request..."
                ));
                state.toast(
                    ToastTone::Success,
                    "wkIdentity fingerprint confirmed — requesting Flux key",
                );
                // Send the one-tap Flux chain sync request ONCE right after confirmation.
                spawn_ssp_sync_poll_inner(state, false, true);
            }
        }
        Err(err) => {
            state.wallet_status = Some(format!("Confirmation failed: {err}"));
        }
    }
}

fn tui_ssp_reject_fingerprint(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    }
    let awaiting_wk = state
        .ssp_vault
        .as_ref()
        .is_some_and(|v| v.is_paired_identity() && !v.wk_identity_confirmed);
    let awaiting_flux = state
        .ssp_vault
        .as_ref()
        .is_some_and(|v| v.is_awaiting_flux_confirmation());
    if !awaiting_wk && !awaiting_flux {
        state.wallet_status =
            Some("No unconfirmed wkIdentity fingerprint or Flux pairing to reject.".to_string());
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let res = (|| -> Result<crate::ssp::SspVaultState, String> {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        ssp_vault_write_guard(state)?;
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut latest =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&state.data_dir, &guard)?
                .ok_or_else(|| "2-of-2 vault not initialized yet".to_string())?;
        if awaiting_flux {
            latest.reject_unconfirmed_flux_pairing()?;
        } else {
            latest.reject_unconfirmed_tofu_pairing()?;
        }
        latest.save_with_wallet(&state.data_dir, &guard)?;
        Ok(latest)
    })();
    match res {
        Ok(reset) => {
            state.ssp_vault = Some(reset);
            state.ssp_qr_step = if awaiting_flux { 1 } else { 0 };
            state.wallet_status = Some(if awaiting_flux {
                "Unconfirmed Flux pairing rejected and cleared. Rescan Step 2 Flux QR or press N to resync."
                    .to_string()
            } else {
                "Unconfirmed pairing rejected and cleared. Rescan Step 1 QR or switch to a self-hosted relay."
                    .to_string()
            });
            state.toast(
                ToastTone::Warning,
                if awaiting_flux {
                    "Unconfirmed Flux pairing rejected"
                } else {
                    "Unconfirmed wkIdentity rejected"
                },
            );
        }
        Err(err) => {
            state.wallet_status = Some(format!("Reject failed: {err}"));
        }
    }
}

fn tui_ssp_poll_relay(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status =
            Some("Remote attach mode: relay sync requires a local TUI.".to_string());
        return;
    }
    if let Err(err) = tui_ensure_ssp_vault(state, wallet_ops) {
        state.wallet_status = Some(format!("2-of-2 init failed: {err}"));
        return;
    }
    state.wallet_status = Some("Syncing with relay...".to_string());
    spawn_ssp_sync_poll(state, false);
}

fn tui_ssp_toggle_relay(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status =
            Some("Remote attach mode: relay toggle requires an in-process TUI or RPC.".to_string());
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    if let Err(err) = tui_ensure_ssp_vault(state, Some(ops)) {
        state.wallet_status = Some(format!("2-of-2 init failed: {err}"));
        return;
    }
    let local_url = crate::built_in_ssp_relay_client_url()
        .unwrap_or_else(|| "http://127.0.0.1:3080".to_string());
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
            return;
        }
    };
    if let Err(err) = ssp_vault_write_guard(state) {
        state.wallet_status = Some(err);
        return;
    }
    let res = (|| -> Result<(crate::ssp::SspVaultState, String), String> {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut vault =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&state.data_dir, &guard)?
                .ok_or_else(|| "2-of-2 vault not found on disk".to_string())?;
        let is_public = is_public_ssp_relay(&vault.relay_url);
        vault.relay_url = if is_public {
            local_url
        } else {
            crate::ssp::DEFAULT_SSP_RELAY_URL.to_string()
        };
        let next = vault.relay_url.clone();
        vault.save_with_wallet(&state.data_dir, &guard)?;
        Ok((vault, next))
    })();
    match res {
        Ok((vault, next)) => {
            state.ssp_vault = Some(vault);
            state.wallet_status = Some(format!(
                "Relay switched to {next} ({})",
                ssp_relay_kind_label(&next)
            ));
        }
        Err(err) => {
            state.wallet_status = Some(format!("Failed to save relay URL: {err}"));
        }
    }
}

fn tui_ssp_cycle_qr(state: &mut TuiState) {
    let has_flux = state.ssp_vault.as_ref().is_some_and(|v| v.is_paired_flux());
    let has_pending = state.ssp_pending_tx.is_some();
    let max_steps = if has_pending {
        4
    } else if has_flux {
        3
    } else {
        2
    };
    state.ssp_qr_step = (state.ssp_qr_step + 1) % max_steps;
}

fn parse_flux_zatoshis(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("amount cannot be empty".to_string());
    }
    let (whole_s, frac_s) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if frac_s.len() > 8 || frac_s.contains('.') {
        return Err("amount supports at most 8 decimal places".to_string());
    }
    let whole: i64 = if whole_s.is_empty() {
        0
    } else {
        whole_s
            .parse::<i64>()
            .map_err(|_| "invalid amount".to_string())?
    };
    if whole < 0 {
        return Err("amount must be positive".to_string());
    }
    let mut frac_padded = String::with_capacity(8);
    frac_padded.push_str(frac_s);
    while frac_padded.len() < 8 {
        frac_padded.push('0');
    }
    let frac: i64 = frac_padded
        .parse::<i64>()
        .map_err(|_| "invalid fractional amount".to_string())?;
    let total = whole
        .checked_mul(100_000_000)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| "amount overflow".to_string())?;
    if total <= 0 {
        return Err("amount must be greater than zero".to_string());
    }
    Ok(total)
}

fn tui_ensure_pq_vault(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<(), String> {
    let Some(ops) = wallet_ops else {
        return Err(wallet_ops_unavailable(state.is_remote));
    };
    let _pq_lock = crate::pq_vault::pq_vault_lock()
        .lock()
        .map_err(|_| "pq vault lock poisoned".to_string())?;
    let _ssp_lock = crate::ssp::ssp_vault_lock()
        .lock()
        .map_err(|_| "ssp vault lock poisoned".to_string())?;
    let mut guard = ops
        .wallet
        .lock()
        .map_err(|_| "wallet lock poisoned".to_string())?;
    guard.require_unlocked_mut().map_err(|e| e.to_string())?;
    let store = crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
    state.pq_vault = Some(store);
    // Keep in-memory ssp_vault synced if legacy PQ vaults were migrated out of ssp_vault.json.
    if let Ok(loaded_ssp) = crate::ssp::SspVaultState::load(&state.data_dir) {
        state.ssp_vault = loaded_ssp;
    }
    Ok(())
}

fn tui_pq_reveal_seed(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.privacy_mode {
        state.pq_seed_revealed = false;
        state.pq_seed_confirm_rotate = false;
        state.wallet_status = Some(
            "Privacy Mode is active: press Shift+P to disable before revealing PQ seed."
                .to_string(),
        );
        return;
    }
    if let Err(err) = tui_ensure_pq_vault(state, wallet_ops) {
        state.pq_seed_revealed = false;
        state.pq_seed_confirm_rotate = false;
        state.wallet_status = Some(format!("Cannot reveal PQ seed: {err}"));
        return;
    }
    if state.pq_vault.as_ref().is_none_or(|s| s.is_sealed()) {
        state.pq_seed_revealed = false;
        state.pq_seed_confirm_rotate = false;
        state.wallet_status =
            Some("Wallet is locked: unlock wallet before revealing PQ backup seed.".to_string());
        return;
    }
    state.pq_seed_revealed = true;
    state.pq_seed_confirm_rotate = false;
}

fn tui_pq_create_single(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status = Some(
            "Remote attach mode: PQ vault creation requires an in-process TUI or RPC.".to_string(),
        );
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let _pq_lock = match crate::pq_vault::pq_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("PQ vault lock poisoned.".to_string());
            return;
        }
    };
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
            return;
        }
    };
    let result = (|| -> Result<(Option<crate::pq_vault::PqVaultStore>, String, u32), String> {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut store =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
        let (vault, rec) = store.allocate_deterministic_single(state.network, unix_seconds())?;
        store.save_with_wallet(&state.data_dir, &guard)?;
        let _ = guard.import_redeem_script(vault.redeem_script.clone());
        let cached = if guard.is_encrypted() {
            crate::pq_vault::PqVaultStore::load_readonly(&state.data_dir)?.filter(|s| s.is_sealed())
        } else {
            Some(store)
        };
        Ok((
            cached,
            vault.address.clone(),
            rec.derivation_index.unwrap_or(0),
        ))
    })();
    match result {
        Ok((store, address, idx)) => {
            state.pq_vault = store;
            state.select_pq_vault_by_address(&address);
            state.wallet_status = Some(format!(
                "Created Deterministic 1-of-1 PQ Vault (Seed #{idx}): {address}"
            ));
            state.wallet_force_refresh = true;
        }
        Err(err) => {
            state.wallet_status = Some(format!("PQ vault failed: {err}"));
        }
    }
}

fn tui_pq_create_multisig(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status = Some(
            "Remote attach mode: PQ vault creation requires an in-process TUI or RPC.".to_string(),
        );
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let _pq_lock = match crate::pq_vault::pq_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("PQ vault lock poisoned.".to_string());
            return;
        }
    };
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
            return;
        }
    };
    let result = (|| -> Result<(Option<crate::pq_vault::PqVaultStore>, String, u32), String> {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut store =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
        let (vault, rec) = store.allocate_deterministic_multisig(state.network, unix_seconds())?;
        store.save_with_wallet(&state.data_dir, &guard)?;
        let _ = guard.import_redeem_script(vault.redeem_script.clone());
        let cached = if guard.is_encrypted() {
            crate::pq_vault::PqVaultStore::load_readonly(&state.data_dir)?.filter(|s| s.is_sealed())
        } else {
            Some(store)
        };
        Ok((
            cached,
            vault.address.clone(),
            rec.derivation_index.unwrap_or(0),
        ))
    })();
    match result {
        Ok((store, address, idx)) => {
            state.pq_vault = store;
            state.select_pq_vault_by_address(&address);
            state.wallet_status = Some(format!(
                "Created Deterministic 2-of-2 PQ Vault (Seed #{idx}): {address}"
            ));
            state.wallet_force_refresh = true;
        }
        Err(err) => {
            state.wallet_status = Some(format!("PQ 2-of-2 vault failed: {err}"));
        }
    }
}

fn tui_pq_open_seed_modal(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: PQ seed backup requires local TUI.".to_string());
        return;
    }
    if let Err(err) = tui_ensure_pq_vault(state, wallet_ops) {
        state.wallet_status = Some(format!("Failed to open PQ seed store: {err}"));
        return;
    }
    // Keep only the sealed on-disk store cached while the warning gate is shown on encrypted wallets;
    // the unsealed copy is loaded strictly on explicit reveal consent.
    state.reseal_pq_vault_if_encrypted();
    state.pq_seed_revealed = false;
    state.pq_seed_confirm_rotate = false;
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::PqSeed);
}

fn tui_pq_rotate_seed(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        return;
    }
    let Some(ops) = wallet_ops else {
        state.pq_seed_confirm_rotate = false;
        state.wallet_status = Some(
            "PQ seed rotation requires an active local wallet (use `fluxd-rust pq seed --new`)."
                .to_string(),
        );
        return;
    };
    match crate::rpc::rotate_pq_seed_guarded(
        ops.chainstate,
        ops.mempool,
        ops.wallet,
        ops.chain_params.network,
        false,
    ) {
        Ok((store, bak)) => {
            state.pq_vault = Some(store);
            state.pq_seed_confirm_rotate = false;
            state.pq_seed_revealed = true;
            state.clamp_pq_selection();
            state.wallet_force_refresh = true;
            state.wallet_status = Some(format!(
                "✓ Generated a new 24-word PQ seed (backup saved to {}).",
                bak.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("pq_vault.json.bak")
            ));
        }
        Err(err) => {
            state.pq_seed_confirm_rotate = false;
            state.wallet_status = Some(format!("PQ seed rotation blocked: {err}"));
        }
    }
}

fn tui_pq_open_recover_modal(state: &mut TuiState) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: PQ seed recovery requires local TUI.".to_string());
        return;
    }
    state.clear_pq_recover_seed_input();
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::PqRecover);
}

fn tui_pq_open_sweep_modal(state: &mut TuiState) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: PQ vault sweep requires local TUI.".to_string());
        return;
    }
    let Some(rec) = state.selected_pq_vault().cloned() else {
        state.wallet_status = Some("Create or select a PQ vault first (press n).".to_string());
        return;
    };
    if rec.spent_txid.is_some() {
        state.wallet_status =
            Some("This PQ vault was already spent and auto-archived.".to_string());
        return;
    }
    let bal = state.pq_balance_for(&rec.address);
    let total = bal.total_zat();
    if total <= VAULT_SPEND_FEE_ZAT {
        state.wallet_status = Some(
            "Selected PQ vault has no spendable balance yet (deposit FLUX to its t3… address first)."
                .to_string(),
        );
        return;
    }
    // The form captures the vault it was opened for. Later list refreshes, archive toggles, or
    // selection changes cannot redirect the sweep to a different vault.
    let mut form = PqSweepForm {
        source_address: rec.address.clone(),
        source_kind: rec.kind.clone(),
        source_redeem_script_hex: rec.redeem_script_hex.clone(),
        source_derivation_index: rec.derivation_index,
        available_zat: total,
        utxo_count: bal.utxo_count,
        ..PqSweepForm::default()
    };
    form.amount = crate::format_amount(form.max_sweep_zat() as i128);
    state.pq_sweep_form = form;
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::PqSweep);
}

fn tui_pq_toggle_archive(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status = Some(
            "Remote attach mode: archiving PQ vaults requires an in-process TUI or RPC."
                .to_string(),
        );
        return;
    }
    let Some(ops) = wallet_ops else {
        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
        return;
    };
    let Some(target_addr) = state.selected_pq_vault().map(|v| v.address.clone()) else {
        state.wallet_status = Some("No PQ vault selected.".to_string());
        return;
    };
    let _pq_lock = match crate::pq_vault::pq_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("PQ vault lock poisoned.".to_string());
            return;
        }
    };
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("2-of-2 vault lock poisoned.".to_string());
            return;
        }
    };
    let res = (|| -> Result<(Option<crate::pq_vault::PqVaultStore>, String), String> {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        let mut store =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
        let Some(rec) = store.vaults.iter_mut().find(|v| v.address == target_addr) else {
            return Err("selected PQ vault no longer present on disk".to_string());
        };
        rec.archived = !rec.archived;
        let addr_short = shorten(&rec.address, 22);
        let msg = if rec.archived {
            format!("Archived PQ vault {addr_short} (press u to view archived).")
        } else {
            format!("Unarchived PQ vault {addr_short} back to active inventory.")
        };
        store.save_with_wallet(&state.data_dir, &guard)?;
        let cached = if guard.is_encrypted() {
            crate::pq_vault::PqVaultStore::load_readonly(&state.data_dir)?.filter(|s| s.is_sealed())
        } else {
            Some(store)
        };
        Ok((cached, msg))
    })();
    match res {
        Ok((store, msg)) => {
            state.pq_vault = store;
            state.clamp_pq_selection();
            state.wallet_status = Some(msg);
        }
        Err(err) => {
            state.wallet_status = Some(format!("Failed to save PQ vault archive state: {err}"));
        }
    }
}

fn normalize_relay_endpoint(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn is_public_ssp_relay(url: &str) -> bool {
    normalize_relay_endpoint(url) == normalize_relay_endpoint(crate::ssp::DEFAULT_SSP_RELAY_URL)
}

/// Human label for a relay endpoint. Compares exact normalized endpoints so custom relays are
/// never mislabeled as the public relay or the built-in relay.
fn ssp_relay_kind_label(url: &str) -> &'static str {
    let norm = normalize_relay_endpoint(url);
    if norm == normalize_relay_endpoint(crate::ssp::DEFAULT_SSP_RELAY_URL) {
        "third-party public relay"
    } else if crate::built_in_ssp_relay_client_url()
        .is_some_and(|local| normalize_relay_endpoint(&local) == norm)
    {
        "built-in self-hosted relay"
    } else {
        "custom relay"
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteNetTotals {
    bytes_recv: u64,
    bytes_sent: u64,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct RemotePeerInfo {
    addr: String,
    kind: String,
    inbound: bool,
    version: i32,
    start_height: i32,
    user_agent: String,
    #[serde(default)]
    bytes_recv: u64,
    #[serde(default)]
    bytes_sent: u64,
    /// Round-trip time in milliseconds when the daemon reports one.
    #[serde(default)]
    rtt_ms: Option<u32>,
    #[serde(default)]
    transport_protocol_type: Option<String>,
    #[serde(default)]
    v2_session_id: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteLogEntry {
    ts_ms: u64,
    level: String,
    target: String,
    file: String,
    line: u32,
    msg: String,
}

impl RemoteLogEntry {
    fn parsed_level(&self) -> logging::Level {
        logging::Level::parse(&self.level).unwrap_or(logging::Level::Info)
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteMempoolVersionCount {
    version: i32,
    count: u64,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteMempoolAgeSecs {
    newest_secs: u64,
    median_secs: u64,
    oldest_secs: u64,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteMempoolSummary {
    size: u64,
    bytes: u64,
    fee_zero: u64,
    fee_nonzero: u64,
    versions: Vec<RemoteMempoolVersionCount>,
    age_secs: RemoteMempoolAgeSecs,
}

/// One mempool transaction as shown in the Pool table (in-process mode).
#[derive(Clone, Debug)]
struct MempoolRow {
    txid: Hash256,
    fee: i64,
    size: usize,
    time: u64,
    version: i32,
}

impl MempoolRow {
    /// Fee rate in zatoshi per kilobyte.
    fn fee_rate(&self) -> i64 {
        if self.size == 0 {
            0
        } else {
            self.fee.saturating_mul(1000) / self.size as i64
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PoolSort {
    FeeRate,
    Fee,
    Size,
    Age,
}

impl PoolSort {
    fn next(self) -> Self {
        match self {
            PoolSort::FeeRate => PoolSort::Fee,
            PoolSort::Fee => PoolSort::Size,
            PoolSort::Size => PoolSort::Age,
            PoolSort::Age => PoolSort::FeeRate,
        }
    }

    fn label(self) -> &'static str {
        match self {
            PoolSort::FeeRate => "Fee rate",
            PoolSort::Fee => "Fee",
            PoolSort::Size => "Size",
            PoolSort::Age => "Age",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PeerSort {
    Height,
    Rtt,
    Role,
    Dir,
    Client,
}

impl PeerSort {
    fn next(self) -> Self {
        match self {
            PeerSort::Height => PeerSort::Rtt,
            PeerSort::Rtt => PeerSort::Role,
            PeerSort::Role => PeerSort::Dir,
            PeerSort::Dir => PeerSort::Client,
            PeerSort::Client => PeerSort::Height,
        }
    }

    fn label(self) -> &'static str {
        match self {
            PeerSort::Height => "Height",
            PeerSort::Rtt => "RTT",
            PeerSort::Role => "Role",
            PeerSort::Dir => "Dir",
            PeerSort::Client => "Client",
        }
    }
}

/// Peer as rendered in the Peers table, unified across in-process and attach modes.
#[derive(Clone, Debug)]
struct PeerRow {
    kind: String,
    inbound: bool,
    addr: String,
    start_height: i32,
    version: i32,
    user_agent: String,
    bytes_recv: u64,
    bytes_sent: u64,
    rtt_ms: Option<u32>,
    transport_v2: bool,
    v2_session_id: Option<String>,
}

impl PeerRow {
    fn kind_rank(&self) -> u8 {
        match self.kind.as_str() {
            "block" => 0,
            "header" => 1,
            "relay" => 2,
            _ => 3,
        }
    }

    fn is_onion(&self) -> bool {
        self.addr.to_ascii_lowercase().contains(".onion")
    }

    fn is_fluxd_rust(&self) -> bool {
        self.user_agent.contains("FluxdRust")
    }

    fn is_v2(&self) -> bool {
        self.transport_v2
    }
}

fn sort_peer_rows(rows: &mut [PeerRow], sort: PeerSort, descending: bool) {
    rows.sort_by(|a, b| {
        let primary = match sort {
            PeerSort::Height => a.start_height.cmp(&b.start_height),
            // Unknown RTTs always sort last, whatever the direction.
            PeerSort::Rtt => match (a.rtt_ms, b.rtt_ms) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            },
            PeerSort::Role => a.kind_rank().cmp(&b.kind_rank()),
            PeerSort::Dir => a.inbound.cmp(&b.inbound),
            PeerSort::Client => a
                .user_agent
                .to_lowercase()
                .cmp(&b.user_agent.to_lowercase()),
        };
        let primary = if descending
            && !(sort == PeerSort::Rtt && (a.rtt_ms.is_none() || b.rtt_ms.is_none()))
        {
            primary.reverse()
        } else {
            primary
        };
        primary
            .then_with(|| a.kind_rank().cmp(&b.kind_rank()))
            .then_with(|| a.addr.cmp(&b.addr))
    });
}

/// A recently connected block near the chain tip (Monitor tab cadence chart).
#[derive(Clone, Debug)]
struct RecentBlock {
    height: i32,
    /// Seconds between this block and its parent.
    interval_secs: u32,
    /// Transactions in the block (only known in-process).
    tx_count: Option<u32>,
}

/// Confirmed FluxNode counts per tier.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FluxnodeTierCounts {
    cumulus: u64,
    nimbus: u64,
    stratus: u64,
}

impl FluxnodeTierCounts {
    fn total(self) -> u64 {
        self.cumulus
            .saturating_add(self.nimbus)
            .saturating_add(self.stratus)
    }
}

#[derive(Clone, Debug)]
struct WalletTxRow {
    txid: Hash256,
    received_at: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WalletAddressKind {
    TransparentReceive,
    TransparentChange,
    TransparentWatch,
    Sapling,
    SaplingWatch,
}

impl WalletAddressKind {
    fn label(self) -> &'static str {
        match self {
            Self::TransparentReceive => "t",
            Self::TransparentChange => "t·chg",
            Self::TransparentWatch => "t·watch",
            Self::Sapling => "z",
            Self::SaplingWatch => "z·watch",
        }
    }

    fn hidden_in_basic(self) -> bool {
        matches!(
            self,
            Self::TransparentChange | Self::TransparentWatch | Self::SaplingWatch
        )
    }

    fn is_transparent(self) -> bool {
        matches!(
            self,
            Self::TransparentReceive | Self::TransparentChange | Self::TransparentWatch
        )
    }
}

#[derive(Clone, Debug)]
struct WalletAddressRow {
    kind: WalletAddressKind,
    address: String,
    label: Option<String>,
    transparent_balance: Option<WalletBalanceBucket>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WalletModal {
    Send,
    SspSend,
    PqSweep,
    PqSeed,
    PqRecover,
    ImportWatch,
    ConfirmCollateralUnlock,
    TxSimulate,
}

#[derive(Clone, Debug)]
struct WalletUtxoDisplayRow {
    outpoint: OutPoint,
    address: String,
    value_zat: i64,
    confirmations: i32,
    is_coinbase: bool,
    spendable_keys: bool,
    collateral_kind: Option<CollateralKind>,
    lock_reason: Option<LockReason>,
}

#[derive(Clone, Debug)]
struct WalletCollateralUnlockPrompt {
    outpoint: OutPoint,
    address: String,
    value_zat: i64,
    collateral_kind: CollateralKind,
}

#[derive(Clone, Debug)]
struct SspPendingApproval {
    to_address: String,
    amount_zat: i64,
    fee_zat: i64,
    started_at: Instant,
    offline_qr: String,
    proposal: Option<crate::ssp::SspPendingTxProposal>,
}

enum SspAsyncEvent {
    SyncPolled {
        updated_vault: crate::ssp::SspVaultState,
        outcome: crate::ssp_relay::SspSyncPollOutcome,
        silent: bool,
    },
    SyncError {
        err: String,
        silent: bool,
    },
    ActionPosted {
        to_address: String,
        amount_zat: i64,
        fee_zat: i64,
        offline_qr: String,
        proposal: crate::ssp::SspPendingTxProposal,
    },
    ActionPostFailed(String),
    ActionPolled(crate::ssp_relay::SspTxActionOutcome),
    ActionPollError(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum WalletSendField {
    #[default]
    To,
    Amount,
}

impl WalletSendField {
    fn other(self) -> Self {
        match self {
            WalletSendField::To => WalletSendField::Amount,
            WalletSendField::Amount => WalletSendField::To,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct WalletSendForm {
    to: String,
    amount: String,
    subtract_fee: bool,
    focus: WalletSendField,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum PqSweepStage {
    /// Editing destination and amount.
    #[default]
    Edit,
    /// Read-only summary awaiting an explicit confirmation before anything is broadcast.
    Review,
}

/// Sweep form for one specific Post Quantum Hash Vault.
///
/// The source vault identity (`source_address` plus its redeem script) is captured when the
/// modal opens and is the only thing the spend path trusts. The vault list can refresh, be
/// re-filtered, or have its selection moved in the background without affecting which vault
/// gets swept.
#[derive(Clone, Debug, Default)]
struct PqSweepForm {
    source_address: String,
    source_kind: String,
    source_redeem_script_hex: String,
    source_derivation_index: Option<u32>,
    /// Balance of the source vault when the modal opened.
    available_zat: i64,
    utxo_count: usize,
    to: String,
    amount: String,
    focus: WalletSendField,
    stage: PqSweepStage,
    /// Exact amount shown on the review screen and passed to the spend path.
    review_amount_zat: i64,
    /// Live planned sweep economics computed against chainstate/mempool when entering Review.
    review_plan: Option<crate::rpc::PqSweepPlan>,
}

impl PqSweepForm {
    fn max_sweep_zat(&self) -> i64 {
        self.available_zat
            .saturating_sub(VAULT_SPEND_FEE_ZAT)
            .max(0)
    }

    fn kind_label(&self) -> &'static str {
        pq_vault_kind_label(&self.source_kind)
    }
}

fn pq_vault_kind_label(kind: &str) -> &'static str {
    if kind == "pq_2of2_multisig" {
        "2-of-2 Post Quantum Hash Vault"
    } else {
        "1-of-1 Post Quantum Hash Vault"
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum WalletImportWatchField {
    #[default]
    Address,
    Label,
}

#[derive(Clone, Debug, Default)]
struct WalletImportWatchForm {
    address: String,
    label: String,
    focus: WalletImportWatchField,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SaplingNoteOwnership {
    Spendable,
    WatchOnly,
}

#[derive(Clone, Debug)]
struct SaplingNoteSummary {
    ownership: SaplingNoteOwnership,
    value: i64,
    height: i32,
    nullifier: Hash256,
}

#[derive(Clone, Debug, Default)]
struct WalletBalanceBucket {
    confirmed: i64,
    unconfirmed: i64,
    immature: i64,
}

impl WalletBalanceBucket {
    fn total(&self) -> i64 {
        self.confirmed
            .saturating_add(self.unconfirmed)
            .saturating_add(self.immature)
    }
}

/// Local Tor SOCKS5 readiness as last probed from the Setup wizard.
#[derive(Clone, Debug, Eq, PartialEq)]
enum TorProbe {
    Unknown,
    Checking,
    /// A SOCKS5 proxy answered the no-auth greeting at this address.
    Reachable(String),
    Unreachable,
}

/// Pending typed confirmation for deleting a data directory.
#[derive(Clone, Debug)]
struct DeleteConfirm {
    target: PathBuf,
    /// Directory name the operator must type verbatim.
    expected: String,
    typed: String,
}

/// Settings the wizard owns inside `flux.conf`. Every other directive and comment is preserved
/// (including custom `rpcbind`, `rpcport`, `rpcallowip`, `proxy`, `addnode`, `externalip`, etc.).
const SETUP_WIZARD_KEYS: &[&str] = &[
    "profile",
    "testnet",
    "regtest",
    "headerlead",
    "rpcuser",
    "rpcpassword",
    "tor",
    "torlisten",
    "blockfilterindex",
];

/// Key of an active `flux.conf` directive (`None` for blanks and comments), parsed the same way
/// the daemon parses it: inline `#` / `;` comments are ignored and a bare key means `key=1`.
fn conf_line_key(raw_line: &str) -> Option<String> {
    let mut line = raw_line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    if let Some(idx) = line.find('#') {
        line = &line[..idx];
    }
    if let Some(idx) = line.find(';') {
        line = &line[..idx];
    }
    let key = match line.split_once('=') {
        Some((key, _)) => key.trim(),
        None => line.trim(),
    };
    if key.is_empty() {
        None
    } else {
        Some(key.to_ascii_lowercase())
    }
}

fn conf_bool(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// Returns true only when `dir` contains a real Flux data-directory marker:
/// a `db/` subdirectory, a `flux.conf` file, or a `.lock` file (ignoring symlinks).
fn has_flux_data_dir_marker(dir: &Path) -> bool {
    let db_ok = fs::symlink_metadata(dir.join("db"))
        .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        .unwrap_or(false);
    if db_ok {
        return true;
    }
    let conf_ok = fs::symlink_metadata(dir.join("flux.conf"))
        .map(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .unwrap_or(false);
    if conf_ok {
        return true;
    }
    fs::symlink_metadata(dir.join(crate::DATA_DIR_LOCK_FILE_NAME))
        .map(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .unwrap_or(false)
}

/// Whether another process (or this node) currently holds the data-dir lock in `dir`, or
/// whether inspecting the lock failed (fail-closed: only `NotFound` or an explicitly acquired
/// and released lock returns `Ok(false)`).
fn data_dir_in_use(dir: &Path) -> Result<bool, String> {
    let lock_path = dir.join(crate::DATA_DIR_LOCK_FILE_NAME);
    match fs::symlink_metadata(&lock_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "cannot inspect lock file {}: {err}",
                lock_path.display()
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing symlink lock file {}",
                lock_path.display()
            ));
        }
        Ok(_) => {}
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|err| format!("cannot open lock file {}: {err}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(err)) => Err(format!(
            "cannot verify lock file {}: {err}",
            lock_path.display()
        )),
    }
}

/// Blocking RFC 1928 no-auth greeting against `addr`.
fn probe_socks5_blocking(addr: std::net::SocketAddr, timeout: Duration) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(&[0x05, 0x01, 0x00]).is_err() {
        return false;
    }
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).is_ok() && reply == [0x05, 0x00]
}

/// Looks for a local Tor SOCKS5 proxy on the default ports (`9050`, then `9150`).
fn probe_local_tor(timeout: Duration) -> TorProbe {
    for port in crate::socks5::DEFAULT_TOR_SOCKS_PORTS {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        if probe_socks5_blocking(addr, timeout) {
            return TorProbe::Reachable(addr.to_string());
        }
    }
    TorProbe::Unreachable
}

/// Refreshes the wizard's Tor readiness indicator from a short-lived background thread so the
/// render loop never waits on a socket.
fn spawn_tor_probe(state: &mut TuiState) {
    if cfg!(test) {
        return;
    }
    let Some(setup) = state.setup.as_mut() else {
        return;
    };
    if setup.tor_probe == TorProbe::Checking {
        return;
    }
    setup.tor_probe = TorProbe::Checking;
    let tx = state.tor_probe_tx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(probe_local_tor(Duration::from_millis(400)));
    });
}

#[derive(Clone, Debug)]
struct SetupWizard {
    data_dir: PathBuf,
    active_data_dir: PathBuf,
    active_conf_path: PathBuf,
    conf_path: PathBuf,
    data_sets: Vec<PathBuf>,
    data_set_index: usize,
    delete_confirm: Option<DeleteConfirm>,
    network: Network,
    profile: RunProfile,
    header_lead: i32,
    rpc_user: String,
    rpc_pass: String,
    show_pass: bool,
    /// Tor privacy toggle (`tor=1` in `flux.conf`).
    tor_enabled: bool,
    /// Auto Tor v3 hidden service listener (`torlisten=1` in `flux.conf`).
    tor_listen_enabled: bool,
    /// BIP 157/158 compact block filters (`blockfilterindex=1` in `flux.conf`).
    block_filter_index_enabled: bool,
    /// Operator-managed `proxy=` directive, if any. It is preserved as-is and takes precedence
    /// over `tor=` in the daemon.
    custom_proxy: Option<String>,
    tor_probe: TorProbe,
    status: Option<String>,
}

impl SetupWizard {
    fn new(data_dir: PathBuf, conf_path: PathBuf, network: Network, header_lead: i32) -> Self {
        let mut wizard = Self {
            data_dir: data_dir.clone(),
            active_data_dir: data_dir,
            active_conf_path: conf_path.clone(),
            conf_path,
            data_sets: Vec::new(),
            data_set_index: 0,
            delete_confirm: None,
            network,
            profile: RunProfile::Default,
            header_lead: header_lead.max(0),
            rpc_user: String::new(),
            rpc_pass: String::new(),
            show_pass: false,
            tor_enabled: false,
            tor_listen_enabled: false,
            block_filter_index_enabled: false,
            custom_proxy: None,
            tor_probe: TorProbe::Unknown,
            status: None,
        };
        wizard.refresh_data_sets();
        if wizard.rpc_user.is_empty() || wizard.rpc_pass.is_empty() {
            wizard.regenerate_auth();
        }
        wizard
    }

    fn cycle_network(&mut self) {
        self.network = match self.network {
            Network::Mainnet => Network::Testnet,
            Network::Testnet => Network::Regtest,
            Network::Regtest => Network::Mainnet,
        };
    }

    fn cycle_profile(&mut self) {
        self.profile = match self.profile {
            RunProfile::Low => RunProfile::Default,
            RunProfile::Default => RunProfile::High,
            RunProfile::High => RunProfile::Low,
        };
    }

    fn set_tor(&mut self, enabled: bool) {
        self.tor_enabled = enabled;
        self.status = Some(if enabled {
            "Tor privacy ON: press w to write tor=1 to flux.conf (applies on restart)".to_string()
        } else {
            "Tor privacy OFF: press w to remove tor= from flux.conf (applies on restart)"
                .to_string()
        });
    }

    fn toggle_tor(&mut self) {
        self.set_tor(!self.tor_enabled);
    }

    fn set_tor_listen(&mut self, enabled: bool) {
        self.tor_listen_enabled = enabled;
        self.status = Some(if enabled {
            "Tor v3 hidden service ON: press w to write torlisten=1 (applies on restart)"
                .to_string()
        } else {
            "Tor v3 hidden service OFF: press w to remove torlisten= (applies on restart)"
                .to_string()
        });
    }

    fn toggle_tor_listen(&mut self) {
        self.set_tor_listen(!self.tor_listen_enabled);
    }

    fn set_block_filter_index(&mut self, enabled: bool) {
        self.block_filter_index_enabled = enabled;
        self.status = Some(if enabled {
            "BIP 157/158 filters ON: press w to write blockfilterindex=1 (applies on restart)"
                .to_string()
        } else {
            "BIP 157/158 filters OFF: press w to remove blockfilterindex= (applies on restart)"
                .to_string()
        });
    }

    fn toggle_block_filter_index(&mut self) {
        self.set_block_filter_index(!self.block_filter_index_enabled);
    }

    fn refresh_data_sets(&mut self) {
        let normalize = |path: PathBuf| fs::canonicalize(&path).unwrap_or(path);

        let canonical_active = normalize(self.active_data_dir.clone());
        let canonical_selected = normalize(self.data_dir.clone());

        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(parent) = canonical_active
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            roots.push(parent.to_path_buf());
        }
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors() {
                if ancestor
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value == "target")
                {
                    if let Some(parent) = ancestor.parent() {
                        roots.push(parent.to_path_buf());
                    }
                    break;
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd);
        }

        let mut root_set: HashSet<PathBuf> = HashSet::new();
        let mut unique_roots: Vec<PathBuf> = Vec::new();
        for root in roots {
            let root = normalize(root);
            if root_set.insert(root.clone()) {
                unique_roots.push(root);
            }
        }

        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut sets: Vec<PathBuf> = Vec::new();
        for root in unique_roots {
            if let Ok(entries) = fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    // Never follow directory symlinks during dataset discovery.
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }
                    let name = path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("");
                    if !name.starts_with("data") || !has_flux_data_dir_marker(&path) {
                        continue;
                    }
                    let path = normalize(path);
                    if seen.insert(path.clone()) {
                        sets.push(path);
                    }
                }
            }
        }

        for extra in [canonical_active.clone(), canonical_selected.clone()] {
            if seen.insert(extra.clone()) {
                sets.push(extra);
            }
        }

        sets.sort_by(|left, right| {
            let left_name = left
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_string();
            let right_name = right
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("")
                .to_string();
            left_name
                .cmp(&right_name)
                .then_with(|| left.to_string_lossy().cmp(&right.to_string_lossy()))
        });
        self.data_sets = sets;
        self.active_data_dir = canonical_active;
        self.data_dir = canonical_selected;
        // Retain explicit `--conf` path when targeting the active dataset.
        self.conf_path = if self.data_dir == self.active_data_dir {
            self.active_conf_path.clone()
        } else {
            self.data_dir.join("flux.conf")
        };

        if let Some(index) = self
            .data_sets
            .iter()
            .position(|path| path == &self.data_dir)
        {
            self.data_set_index = index;
        } else if let Some(index) = self
            .data_sets
            .iter()
            .position(|path| path == &self.active_data_dir)
        {
            self.data_set_index = index;
        } else {
            self.data_set_index = 0;
        }

        self.load_conf_settings();
        self.delete_confirm = None;
    }

    /// Mirrors all wizard-managed directives of the selected `flux.conf` so saving a Tor or
    /// profile edit never silently rewrites another dataset's network, profile, or headerlead.
    fn load_conf_settings(&mut self) {
        let conf = crate::load_flux_conf(&self.conf_path).ok().flatten();
        let last = |key: &str| -> Option<String> {
            conf.as_ref()
                .and_then(|conf| conf.get(key))
                .and_then(|values| values.last())
                .cloned()
        };
        if conf.is_some() {
            self.network = if last("regtest").is_some_and(|v| conf_bool(&v)) {
                Network::Regtest
            } else if last("testnet").is_some_and(|v| conf_bool(&v)) {
                Network::Testnet
            } else {
                Network::Mainnet
            };
            if let Some(raw_profile) = last("profile") {
                if let Some(parsed) = RunProfile::parse(&raw_profile) {
                    self.profile = parsed;
                }
            }
            if let Some(raw_lead) = last("headerlead") {
                if let Ok(parsed) = raw_lead.trim().parse::<i32>() {
                    self.header_lead = parsed.max(0);
                }
            }
        }
        if let (Some(user), Some(pass)) = (last("rpcuser"), last("rpcpassword")) {
            self.rpc_user = user;
            self.rpc_pass = pass;
        }
        self.tor_enabled = last("tor").is_some_and(|value| conf_bool(&value));
        self.tor_listen_enabled = last("torlisten").is_some_and(|value| conf_bool(&value));
        self.block_filter_index_enabled =
            last("blockfilterindex").is_some_and(|value| conf_bool(&value));
        self.custom_proxy = last("proxy").filter(|value| !value.trim().is_empty());
    }

    fn datadir_pointer_path(&self) -> Option<PathBuf> {
        crate::user_datadir_pointer_path()
    }

    fn write_datadir_pointer(&self) -> Result<(), String> {
        let Some(pointer_path) = self.datadir_pointer_path() else {
            return Ok(());
        };
        if let Some(parent) = pointer_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
        }
        let contents = format!("{}\n", self.data_dir.display());
        fs::write(&pointer_path, contents)
            .map_err(|err| format!("failed to write {}: {err}", pointer_path.display()))?;
        Ok(())
    }

    fn apply_selected_data_set(&mut self) -> Result<(), String> {
        let Some(path) = self.data_sets.get(self.data_set_index).cloned() else {
            return Ok(());
        };
        let path = fs::canonicalize(&path).unwrap_or(path);
        self.data_dir = path;
        self.conf_path = if self.data_dir == self.active_data_dir {
            self.active_conf_path.clone()
        } else {
            self.data_dir.join("flux.conf")
        };
        self.load_conf_settings();
        self.write_datadir_pointer()?;
        self.delete_confirm = None;
        if self.data_dir == self.active_data_dir {
            self.status = Some("Selected active data dir".to_string());
        } else {
            self.status = Some(format!(
                "Default data dir set to {} (restart fluxd)",
                self.data_dir.display()
            ));
        }
        Ok(())
    }

    fn highlight_data_set(&mut self, index: usize) {
        if index < self.data_sets.len() && index != self.data_set_index {
            self.data_set_index = index;
            if let Some(path) = self.data_sets.get(index) {
                self.status = Some(format!("Highlight {} (Enter to select)", path.display()));
            }
        }
        self.delete_confirm = None;
    }

    fn move_data_set(&mut self, delta: i32) {
        if self.data_sets.is_empty() {
            return;
        }
        let len = self.data_sets.len();
        let current = self.data_set_index as i32;
        let next = (current + delta).clamp(0, (len - 1) as i32) as usize;
        self.highlight_data_set(next);
    }

    fn write_config_for_data_dir(&mut self, data_dir: PathBuf) -> Result<(), String> {
        let saved_data_dir = self.data_dir.clone();
        let saved_conf_path = self.conf_path.clone();
        let saved_status = self.status.clone();

        self.data_dir = data_dir;
        self.conf_path = self.data_dir.join("flux.conf");

        let result = if self.conf_path.exists() {
            Ok(())
        } else {
            self.write_config()
        };

        self.data_dir = saved_data_dir;
        self.conf_path = saved_conf_path;
        self.status = saved_status;
        result
    }

    fn create_new_data_set(&mut self) -> Result<(), String> {
        let root = self
            .active_data_dir
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let base = "data-new";
        let mut suffix = 0u32;
        let target = loop {
            let name = if suffix == 0 {
                base.to_string()
            } else {
                format!("{base}{suffix}")
            };
            let candidate = root.join(name);
            if !candidate.exists() {
                break candidate;
            }
            suffix = suffix.saturating_add(1);
            if suffix > 10_000 {
                return Err("too many data-new* dirs exist".to_string());
            }
        };

        fs::create_dir_all(&target)
            .map_err(|err| format!("failed to create {}: {err}", target.display()))?;

        let canonical_target = fs::canonicalize(&target).unwrap_or(target);
        self.write_config_for_data_dir(canonical_target.clone())?;
        self.refresh_data_sets();
        if let Some(index) = self
            .data_sets
            .iter()
            .position(|path| path == &canonical_target)
        {
            self.data_set_index = index;
        }
        self.status = Some(format!(
            "Created {} with starter flux.conf (Enter to select)",
            canonical_target.display()
        ));
        Ok(())
    }

    /// Reasons a data directory must never be deleted from the wizard. Fails closed on any
    /// symlink, canonicalization error, active-dir ancestor/descendant overlap, or lock error.
    fn delete_guard(&self, target: &Path) -> Result<(), String> {
        let meta = fs::symlink_metadata(target).map_err(|err| {
            format!(
                "Refusing to delete {}: cannot inspect path ({err}).",
                target.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Refusing to delete {}: target must be a real directory (not a symlink).",
                target.display()
            ));
        }
        let canonical_target = fs::canonicalize(target).map_err(|err| {
            format!(
                "Refusing to delete {}: cannot resolve canonical path ({err}).",
                target.display()
            )
        })?;
        let canonical_active = fs::canonicalize(&self.active_data_dir)
            .unwrap_or_else(|_| self.active_data_dir.clone());
        if canonical_target == canonical_active || target == self.active_data_dir {
            return Err(
                "Refusing to delete the active data dir: this running node is using it."
                    .to_string(),
            );
        }
        if canonical_active.starts_with(&canonical_target) {
            return Err(format!(
                "Refusing to delete {}: it contains the active data dir.",
                target.display()
            ));
        }
        if canonical_target.starts_with(&canonical_active) {
            return Err(format!(
                "Refusing to delete {}: it is inside the running node's active data dir.",
                target.display()
            ));
        }
        if !has_flux_data_dir_marker(&canonical_target) {
            return Err(format!(
                "Refusing to delete {}: missing Flux data-dir marker (db/, flux.conf, or {}).",
                target.display(),
                crate::DATA_DIR_LOCK_FILE_NAME
            ));
        }
        match data_dir_in_use(&canonical_target) {
            Ok(true) => {
                return Err(format!(
                    "Refusing to delete {}: a running node holds its lock.",
                    target.display()
                ));
            }
            Ok(false) => {}
            Err(reason) => {
                return Err(format!(
                    "Refusing to delete {}: {reason}.",
                    target.display()
                ));
            }
        }
        Ok(())
    }

    /// Step one of deletion: validates the highlighted directory and opens the typed
    /// confirmation. Nothing is removed here.
    fn request_delete_selected(&mut self) {
        let Some(target) = self.data_sets.get(self.data_set_index).cloned() else {
            return;
        };
        if let Err(reason) = self.delete_guard(&target) {
            self.delete_confirm = None;
            self.status = Some(reason);
            return;
        }
        let Some(expected) = target
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_string)
            .filter(|name| !name.is_empty())
        else {
            self.status = Some(format!(
                "Refusing to delete {}: directory has no usable name.",
                target.display()
            ));
            return;
        };
        self.status = Some(format!(
            "Type {expected} and press Enter to permanently delete it (Esc cancels)"
        ));
        self.delete_confirm = Some(DeleteConfirm {
            target,
            expected,
            typed: String::new(),
        });
    }

    fn cancel_delete(&mut self) {
        if self.delete_confirm.take().is_some() {
            self.status = Some("Delete cancelled".to_string());
        }
    }

    /// Step two of deletion: requires the directory name typed verbatim, re-validates every
    /// guard, then removes the directory.
    fn confirm_delete(&mut self) {
        let Some(confirm) = self.delete_confirm.clone() else {
            return;
        };
        if confirm.typed.trim() != confirm.expected {
            self.status = Some(format!(
                "Name does not match: type {} exactly to delete (Esc cancels)",
                confirm.expected
            ));
            return;
        }
        self.delete_confirm = None;
        if let Err(reason) = self.delete_guard(&confirm.target) {
            self.status = Some(reason);
            return;
        }
        // Hold an exclusive data-dir lock across an atomic rename into a private staging path,
        // then remove the renamed directory so a concurrently starting daemon can never race the
        // recursive delete.
        let lock_path = confirm.target.join(crate::DATA_DIR_LOCK_FILE_NAME);
        let lock_file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(err) => {
                self.status = Some(format!("Delete blocked (cannot open lock): {err}"));
                return;
            }
        };
        if let Err(err) = lock_file.try_lock() {
            self.status = Some(format!(
                "Refusing to delete {}: directory became locked ({err}).",
                confirm.target.display()
            ));
            return;
        }
        let parent = confirm
            .target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staged = parent.join(format!(".fluxd-deleting-{}-{nanos}", std::process::id()));
        if let Err(err) = fs::rename(&confirm.target, &staged) {
            let _ = lock_file.unlock();
            self.status = Some(format!("Delete failed (atomic rename): {err}"));
            return;
        }
        let remove_res = fs::remove_dir_all(&staged);
        let _ = lock_file.unlock();
        drop(lock_file);
        if let Err(err) = remove_res {
            self.status = Some(format!("Delete failed: {err}"));
            return;
        }
        if confirm.target == self.data_dir {
            self.data_dir = self.active_data_dir.clone();
            self.conf_path = self.active_conf_path.clone();
            let _ = self.write_datadir_pointer();
        }
        self.refresh_data_sets();
        self.status = Some(format!("Deleted {}", confirm.target.display()));
    }

    fn toggle_header_lead_unlimited(&mut self) {
        if self.header_lead == 0 {
            self.header_lead = crate::DEFAULT_HEADER_LEAD;
        } else {
            self.header_lead = 0;
        }
    }

    fn adjust_header_lead(&mut self, delta: i32) {
        if self.header_lead == 0 {
            if delta <= 0 {
                return;
            }
            self.header_lead = crate::DEFAULT_HEADER_LEAD;
        }
        let next = self.header_lead.saturating_add(delta);
        self.header_lead = next.max(0);
    }

    fn regenerate_auth(&mut self) {
        let mut rng = rand::thread_rng();
        let user_suffix: String = (&mut rng)
            .sample_iter(&Alphanumeric)
            .take(6)
            .map(char::from)
            .collect();
        let pass: String = (&mut rng)
            .sample_iter(&Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        self.rpc_user = format!("rpc{user_suffix}");
        self.rpc_pass = pass;
        self.status = None;
    }

    fn toggle_pass_visible(&mut self) {
        self.show_pass = !self.show_pass;
    }

    fn masked_pass(&self) -> String {
        if self.show_pass {
            return self.rpc_pass.clone();
        }
        if self.rpc_pass.is_empty() {
            return "-".to_string();
        }
        let shown = self.rpc_pass.chars().take(4).collect::<String>();
        format!("{shown}…")
    }

    fn write_config(&mut self) -> Result<(), String> {
        if let Some(conf_dir) = self
            .conf_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(conf_dir)
                .map_err(|err| format!("failed to create conf dir: {err}"))?;
        }
        fs::create_dir_all(&self.data_dir)
            .map_err(|err| format!("failed to create data dir: {err}"))?;

        // Preserve every directive and comment the wizard does not own (proxy, addnode,
        // externalip, lite, rpcbind, rpcport, rpcallowip, fluxnode*, zmqpub*, ssprelay*, custom
        // settings, comments) so saving never strips operator settings. Any read error other than
        // `NotFound` aborts the write so an unreadable config is never silently wiped.
        let mut preserved_lines: Vec<String> = Vec::new();
        let mut has_rpcbind = false;
        let mut has_rpcport = false;
        let mut has_rpcallowip = false;
        let existing_bytes: Option<Vec<u8>> = match fs::read(&self.conf_path) {
            Ok(bytes) => {
                let existing = String::from_utf8(bytes.clone()).map_err(|err| {
                    format!(
                        "refusing to overwrite non-UTF-8 {}: {err}",
                        self.conf_path.display()
                    )
                })?;
                for raw_line in existing.lines() {
                    let trimmed = raw_line.trim();
                    if trimmed.is_empty()
                        || trimmed == "# fluxd-rust configuration file"
                        || trimmed == "# Generated by the in-process TUI setup wizard."
                        || trimmed == "# Preserved operator settings:"
                    {
                        continue;
                    }
                    if let Some(key) = conf_line_key(raw_line) {
                        if SETUP_WIZARD_KEYS.contains(&key.as_str()) {
                            continue;
                        }
                        match key.as_str() {
                            "rpcbind" => has_rpcbind = true,
                            "rpcport" => has_rpcport = true,
                            "rpcallowip" => has_rpcallowip = true,
                            _ => {}
                        }
                    }
                    preserved_lines.push(raw_line.to_string());
                }
                Some(bytes)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(format!(
                    "failed to read existing {}: {err}",
                    self.conf_path.display()
                ));
            }
        };

        let mut contents = String::new();
        writeln!(&mut contents, "# fluxd-rust configuration file").ok();
        writeln!(
            &mut contents,
            "# Generated by the in-process TUI setup wizard."
        )
        .ok();
        writeln!(&mut contents).ok();
        writeln!(&mut contents, "profile={}", self.profile.as_str()).ok();
        match self.network {
            Network::Mainnet => {}
            Network::Testnet => {
                writeln!(&mut contents, "testnet=1").ok();
            }
            Network::Regtest => {
                writeln!(&mut contents, "regtest=1").ok();
            }
        }
        writeln!(&mut contents, "headerlead={}", self.header_lead).ok();
        if self.tor_enabled {
            writeln!(&mut contents, "tor=1").ok();
        }
        if self.tor_listen_enabled {
            writeln!(&mut contents, "torlisten=1").ok();
        }
        if self.block_filter_index_enabled {
            writeln!(&mut contents, "blockfilterindex=1").ok();
        }
        writeln!(&mut contents).ok();
        writeln!(&mut contents, "rpcuser={}", self.rpc_user).ok();
        writeln!(&mut contents, "rpcpassword={}", self.rpc_pass).ok();
        if !has_rpcbind {
            writeln!(&mut contents, "rpcbind=127.0.0.1").ok();
        }
        if !has_rpcport {
            writeln!(
                &mut contents,
                "rpcport={}",
                crate::default_rpc_addr(self.network).port()
            )
            .ok();
        }
        if !has_rpcallowip {
            writeln!(&mut contents, "rpcallowip=127.0.0.1").ok();
        }
        if !preserved_lines.is_empty() {
            writeln!(&mut contents).ok();
            writeln!(&mut contents, "# Preserved operator settings:").ok();
            for line in &preserved_lines {
                writeln!(&mut contents, "{line}").ok();
            }
        }

        let mut backup: Option<PathBuf> = None;
        if let Some(prev_bytes) = existing_bytes.as_ref() {
            let suffix = unix_seconds();
            let backup_dir = self
                .conf_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(self.data_dir.as_path());
            let mut chosen: Option<PathBuf> = None;
            for attempt in 0u32..1000 {
                let backup_name = if attempt == 0 {
                    format!("flux.conf.bak.{suffix}")
                } else {
                    format!("flux.conf.bak.{suffix}.{attempt}")
                };
                let candidate = backup_dir.join(backup_name);
                match crate::wallet::write_private_file_new(&candidate, prev_bytes) {
                    Ok(()) => {
                        chosen = Some(candidate);
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return Err(format!("failed to backup existing flux.conf: {err}"));
                    }
                }
            }
            backup = Some(chosen.ok_or_else(|| {
                "failed to allocate unique flux.conf backup filename".to_string()
            })?);
        }

        crate::wallet::write_private_file_atomic(&self.conf_path, contents.as_bytes())
            .map_err(|err| format!("failed to write flux.conf: {err}"))?;

        self.status = Some(match backup {
            Some(path) => format!(
                "Wrote {} (backed up previous to {}). Restart the daemon to apply.",
                self.conf_path.display(),
                path.display()
            ),
            None => format!(
                "Wrote {}. Restart the daemon to apply.",
                self.conf_path.display()
            ),
        });
        Ok(())
    }
}

struct RatePoint {
    t: f64,
    value: f64,
}

struct RateHistory {
    points: VecDeque<RatePoint>,
    capacity: usize,
}

impl RateHistory {
    fn new(capacity: usize) -> Self {
        Self {
            points: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn push(&mut self, point: RatePoint) {
        if self.points.len() == self.capacity {
            let _ = self.points.pop_front();
        }
        self.points.push_back(point);
    }

    fn as_vec(&self) -> Vec<(f64, f64)> {
        self.points
            .iter()
            .map(|point| (point.t, point.value))
            .collect()
    }
}

struct TuiState {
    screen: Screen,
    help_open: bool,
    help_scroll: usize,
    setup_open: bool,
    advanced: bool,
    is_remote: bool,
    remote_endpoint: Option<String>,
    local_ssp_enabled: bool,
    /// Explicit telemetry-rail visibility chosen with `b`; `None` follows the breakpoint default.
    rail_override: Option<bool>,
    /// Size of the most recently drawn frame.
    frame_size: (u16, u16),
    last_snapshot: Option<StatsSnapshot>,
    last_rate_snapshot: Option<StatsSnapshot>,
    last_error: Option<String>,
    startup_status: Option<String>,
    blocks_per_sec: Option<f64>,
    headers_per_sec: Option<f64>,
    orphan_count: Option<usize>,
    orphan_bytes: Option<usize>,
    mempool_detail: Option<RemoteMempoolSummary>,
    mempool_rows: Vec<MempoolRow>,
    pool_sort: PoolSort,
    pool_sort_desc: bool,
    pool_table: TableState,
    pool_view_rows: usize,
    logs_min_level: logging::Level,
    logs_follow: bool,
    logs_paused: bool,
    /// First visible wrapped row when not following.
    logs_scroll: usize,
    /// Scroll range and viewport height of the last rendered log frame (for paging and clamps).
    logs_max_scroll: usize,
    logs_view_rows: usize,
    logs: Vec<logging::CapturedLog>,
    remote_logs: Vec<RemoteLogEntry>,
    remote_logs_supported: bool,
    /// Attach mode: lines at or before this timestamp were cleared locally and stay hidden even
    /// though the daemon still serves them. Exact entry fingerprints at the boundary millisecond
    /// ensure genuinely new entries arriving in the same millisecond are still displayed.
    remote_logs_cleared_ms: Option<u64>,
    remote_logs_cleared_boundary: HashSet<u64>,
    logs_search: String,
    logs_search_active: bool,
    wallet_encrypted: Option<bool>,
    wallet_unlocked_until: Option<u64>,
    wallet_key_count: Option<usize>,
    wallet_keypool_size: Option<usize>,
    wallet_tx_count: Option<usize>,
    wallet_pay_tx_fee_per_kb: Option<i64>,
    wallet_has_sapling_keys: Option<bool>,
    wallet_transparent: Option<WalletBalanceBucket>,
    wallet_transparent_watchonly: Option<WalletBalanceBucket>,
    wallet_sapling_spendable: Option<i64>,
    wallet_sapling_watchonly: Option<i64>,
    wallet_sapling_scan_height: Option<i32>,
    wallet_sapling_note_count: Option<usize>,
    wallet_recent_txs: Vec<WalletTxRow>,
    wallet_pending_ops: Vec<crate::rpc::AsyncOpSnapshot>,
    wallet_detail_error: Option<String>,
    wallet_addresses: Vec<WalletAddressRow>,
    wallet_selected_address: usize,
    wallet_tx_selected: usize,
    wallet_pane: WalletPane,
    wallet_coin_control_open: bool,
    wallet_utxos: Vec<WalletUtxoDisplayRow>,
    wallet_utxo_selected: usize,
    wallet_selected_inputs: BTreeSet<OutPointKey>,
    wallet_auto_lock_collaterals: bool,
    wallet_utxo_health: UtxoHealthReport,
    wallet_confirm_unlock_collateral: Option<WalletCollateralUnlockPrompt>,
    wallet_view_rows: usize,
    wallet_qr_expanded: bool,
    /// `(title, payload)` captured when the QR popup opened. The popup renders this frozen copy
    /// so a background refresh or selection change can never swap the code mid-scan.
    qr_frozen: Option<(String, String)>,
    /// Frozen multi-frame `FXQR` payload list for animated QR playback while the popup is open.
    qr_frames: Vec<String>,
    qr_frame_index: usize,
    qr_paused: bool,
    qr_last_advance: Option<Instant>,
    wallet_status: Option<String>,
    wallet_force_refresh: bool,
    wallet_select_after_refresh: Option<String>,
    wallet_modal: Option<WalletModal>,
    wallet_send_form: WalletSendForm,
    wallet_import_watch_form: WalletImportWatchForm,
    pq_sweep_form: PqSweepForm,
    /// True only when the most recent rendered frame visibly displayed the full PQ sweep review.
    pq_sweep_review_visible: bool,
    data_dir: PathBuf,
    network: Network,
    wallet_mode: WalletMode,
    ssp_vault: Option<crate::ssp::SspVaultState>,
    /// Set while `ssp_vault.json` exists on disk but cannot be read or parsed.
    ssp_vault_error: Option<String>,
    ssp_balance_zat: Option<i64>,
    ssp_selected_addr: usize,
    ssp_qr_step: u8,
    ssp_pending_tx: Option<SspPendingApproval>,
    ssp_poll_inflight: bool,
    ssp_last_auto_poll: Option<Instant>,
    ssp_tx: crossbeam_channel::Sender<SspAsyncEvent>,
    ssp_rx: crossbeam_channel::Receiver<SspAsyncEvent>,
    pq_vault: Option<crate::pq_vault::PqVaultStore>,
    pq_selected: usize,
    pq_show_archived: bool,
    pq_balances: std::collections::HashMap<String, crate::rpc::PqVaultBalance>,
    pq_recover_seed_input: Zeroizing<String>,
    pq_seed_revealed: bool,
    pq_seed_confirm_rotate: bool,
    setup: Option<SetupWizard>,
    tor_probe_tx: crossbeam_channel::Sender<TorProbe>,
    tor_probe_rx: crossbeam_channel::Receiver<TorProbe>,
    bps_history: RateHistory,
    hps_history: RateHistory,
    recent_blocks: VecDeque<RecentBlock>,
    /// Tip the in-process cadence window was last built for.
    recent_blocks_tip: Option<Hash256>,
    /// Attach mode: `(height, unix time)` of the last observed tip advance.
    remote_tip_observed: Option<(i32, u64)>,
    fluxnode_tiers: Option<FluxnodeTierCounts>,
    watchtower_snapshot: Option<WatchtowerSnapshot>,
    peers_sort: PeerSort,
    peers_sort_desc: bool,
    peers_table: TableState,
    peers_view_rows: usize,
    remote_peers: Vec<RemotePeerInfo>,
    remote_net_totals: Option<RemoteNetTotals>,
    command_mode: bool,
    command_input: String,
    command_selected: usize,
    mouse_capture: bool,
    last_ctrl_c: Option<Instant>,
    confirm_quit_until: Option<Instant>,
    splash_started_at: Option<Instant>,
    splash_cache: Option<SplashCache>,
    toasts: VecDeque<Toast>,
    toasted_wallet_status: Option<String>,
    toasted_setup_status: Option<String>,
    hit: FrameHitMap,
    hovered_button: Option<UiButtonAction>,
    hovered_rect: Option<Rect>,
    /// Whether the operator explicitly revealed the in-process Tor v3 `.onion` address.
    onion_revealed: bool,
    /// Global streamer / privacy mode (`Shift+P`): masks balances, addresses, QRs, and home paths.
    privacy_mode: bool,
    /// Whether the private SSP 2-of-2 pairing QR & identity are explicitly revealed (`v`).
    ssp_pairing_qr_revealed: bool,
    /// Sub-view inside `WalletMode::PqVault` showing Inheritance & Clawback timelock vaults.
    pq_timelock_open: bool,
    pq_timelock_snapshot: crate::tui_features::TimelockSnapshot,
    pq_timelock_selected: usize,
    /// Consensus VM transaction dry-run simulator modal input and latest report.
    tx_sim_hex_input: String,
    tx_sim_result: Option<crate::tui_features::TxSimSummary>,
    tx_sim_error: Option<String>,
}

impl TuiState {
    fn new() -> Self {
        let (ssp_tx, ssp_rx) = crossbeam_channel::unbounded();
        let (tor_probe_tx, tor_probe_rx) = crossbeam_channel::unbounded();
        Self {
            screen: Screen::Monitor,
            help_open: false,
            help_scroll: 0,
            setup_open: false,
            advanced: false,
            is_remote: false,
            remote_endpoint: None,
            local_ssp_enabled: false,
            rail_override: None,
            frame_size: (120, 32),
            last_snapshot: None,
            last_rate_snapshot: None,
            last_error: None,
            startup_status: None,
            blocks_per_sec: None,
            headers_per_sec: None,
            orphan_count: None,
            orphan_bytes: None,
            mempool_detail: None,
            mempool_rows: Vec::new(),
            pool_sort: PoolSort::FeeRate,
            pool_sort_desc: true,
            pool_table: TableState::default(),
            pool_view_rows: 10,
            logs_min_level: logging::Level::Info,
            logs_follow: true,
            logs_paused: false,
            logs_scroll: 0,
            logs_max_scroll: 0,
            logs_view_rows: 10,
            logs: Vec::new(),
            remote_logs: Vec::new(),
            remote_logs_supported: false,
            remote_logs_cleared_ms: None,
            remote_logs_cleared_boundary: HashSet::new(),
            logs_search: String::new(),
            logs_search_active: false,
            wallet_encrypted: None,
            wallet_unlocked_until: None,
            wallet_key_count: None,
            wallet_keypool_size: None,
            wallet_tx_count: None,
            wallet_pay_tx_fee_per_kb: None,
            wallet_has_sapling_keys: None,
            wallet_transparent: None,
            wallet_transparent_watchonly: None,
            wallet_sapling_spendable: None,
            wallet_sapling_watchonly: None,
            wallet_sapling_scan_height: None,
            wallet_sapling_note_count: None,
            wallet_recent_txs: Vec::new(),
            wallet_pending_ops: Vec::new(),
            wallet_detail_error: None,
            wallet_addresses: Vec::new(),
            wallet_selected_address: 0,
            wallet_tx_selected: 0,
            wallet_pane: WalletPane::Addresses,
            wallet_coin_control_open: false,
            wallet_utxos: Vec::new(),
            wallet_utxo_selected: 0,
            wallet_selected_inputs: BTreeSet::new(),
            wallet_auto_lock_collaterals: true,
            wallet_utxo_health: UtxoHealthReport::default(),
            wallet_confirm_unlock_collateral: None,
            wallet_view_rows: 8,
            wallet_qr_expanded: false,
            qr_frozen: None,
            qr_frames: Vec::new(),
            qr_frame_index: 0,
            qr_paused: false,
            qr_last_advance: None,
            wallet_status: None,
            wallet_force_refresh: false,
            wallet_select_after_refresh: None,
            wallet_modal: None,
            wallet_send_form: WalletSendForm::default(),
            wallet_import_watch_form: WalletImportWatchForm::default(),
            pq_sweep_form: PqSweepForm::default(),
            pq_sweep_review_visible: false,
            data_dir: PathBuf::from("."),
            network: Network::Mainnet,
            wallet_mode: WalletMode::Standard,
            ssp_vault: None,
            ssp_vault_error: None,
            ssp_balance_zat: None,
            ssp_selected_addr: 0,
            ssp_qr_step: 0,
            ssp_pending_tx: None,
            ssp_poll_inflight: false,
            ssp_last_auto_poll: None,
            ssp_tx,
            ssp_rx,
            pq_vault: None,
            pq_selected: 0,
            pq_show_archived: false,
            pq_balances: std::collections::HashMap::new(),
            pq_recover_seed_input: Zeroizing::new(String::new()),
            pq_seed_revealed: false,
            pq_seed_confirm_rotate: false,
            setup: None,
            tor_probe_tx,
            tor_probe_rx,
            bps_history: RateHistory::new(HISTORY_SAMPLES),
            hps_history: RateHistory::new(HISTORY_SAMPLES),
            recent_blocks: VecDeque::with_capacity(RECENT_BLOCKS_CAP),
            recent_blocks_tip: None,
            remote_tip_observed: None,
            fluxnode_tiers: None,
            watchtower_snapshot: None,
            peers_sort: PeerSort::Height,
            peers_sort_desc: true,
            peers_table: TableState::default(),
            peers_view_rows: 10,
            remote_peers: Vec::new(),
            remote_net_totals: None,
            command_mode: false,
            command_input: String::new(),
            command_selected: 0,
            mouse_capture: true,
            last_ctrl_c: None,
            confirm_quit_until: None,
            splash_started_at: Some(Instant::now()),
            splash_cache: None,
            toasts: VecDeque::new(),
            toasted_wallet_status: None,
            toasted_setup_status: None,
            hit: FrameHitMap::default(),
            hovered_button: None,
            hovered_rect: None,
            onion_revealed: false,
            privacy_mode: false,
            ssp_pairing_qr_revealed: false,
            pq_timelock_open: false,
            pq_timelock_snapshot: crate::tui_features::TimelockSnapshot::default(),
            pq_timelock_selected: 0,
            tx_sim_hex_input: String::new(),
            tx_sim_result: None,
            tx_sim_error: None,
        }
    }

    fn local_explorer_url(&self) -> Option<String> {
        let bind = self
            .last_snapshot
            .as_ref()
            .and_then(|snap| snap.dashboard_addr.as_deref())
            .or_else(|| {
                if self.is_remote {
                    self.remote_endpoint
                        .as_deref()
                        .map(|ep| ep.strip_prefix("http://").unwrap_or(ep))
                        .and_then(|ep| ep.split('/').next())
                } else {
                    None
                }
            })?;
        crate::tui_features::safe_local_explorer_url(bind)
    }

    // --- layers -----------------------------------------------------------------------------

    /// The single layer that currently owns keyboard, paste, click, and wheel input.
    fn layer(&self) -> Layer {
        if self.command_mode {
            Layer::Palette
        } else if let Some(modal) = self.wallet_modal {
            Layer::Wallet(modal)
        } else if self.wallet_qr_expanded {
            Layer::Qr
        } else if self.setup_open {
            Layer::Setup
        } else if self.help_open {
            Layer::Help
        } else {
            Layer::Base
        }
    }

    /// The text field that owns printable keys and pastes right now, if any.
    fn focused_input(&mut self) -> Option<(InputKind, &mut String)> {
        match self.layer() {
            Layer::Palette => Some((InputKind::Command, &mut self.command_input)),
            Layer::Wallet(WalletModal::Send) | Layer::Wallet(WalletModal::SspSend) => {
                Some(match self.wallet_send_form.focus {
                    WalletSendField::To => (InputKind::Address, &mut self.wallet_send_form.to),
                    WalletSendField::Amount => {
                        (InputKind::Amount, &mut self.wallet_send_form.amount)
                    }
                })
            }
            Layer::Wallet(WalletModal::PqSweep) => {
                if self.pq_sweep_form.stage != PqSweepStage::Edit {
                    return None;
                }
                Some(match self.pq_sweep_form.focus {
                    WalletSendField::To => (InputKind::Address, &mut self.pq_sweep_form.to),
                    WalletSendField::Amount => (InputKind::Amount, &mut self.pq_sweep_form.amount),
                })
            }
            Layer::Wallet(WalletModal::PqRecover) => {
                Some((InputKind::Seed, &mut *self.pq_recover_seed_input))
            }
            Layer::Wallet(WalletModal::ImportWatch) => {
                Some(match self.wallet_import_watch_form.focus {
                    WalletImportWatchField::Address => (
                        InputKind::Address,
                        &mut self.wallet_import_watch_form.address,
                    ),
                    WalletImportWatchField::Label => {
                        (InputKind::Label, &mut self.wallet_import_watch_form.label)
                    }
                })
            }
            Layer::Wallet(WalletModal::TxSimulate) => {
                Some((InputKind::Hex, &mut self.tx_sim_hex_input))
            }
            Layer::Wallet(WalletModal::PqSeed)
            | Layer::Wallet(WalletModal::ConfirmCollateralUnlock)
            | Layer::Qr
            | Layer::Help => None,
            Layer::Setup => self
                .setup
                .as_mut()
                .and_then(|setup| setup.delete_confirm.as_mut())
                .map(|confirm| (InputKind::Confirm, &mut confirm.typed)),
            Layer::Base => {
                if self.logs_search_active && self.screen == Screen::Logs {
                    Some((InputKind::Search, &mut self.logs_search))
                } else {
                    None
                }
            }
        }
    }

    fn close_top_layer(&mut self) {
        match self.layer() {
            Layer::Palette => self.close_palette(),
            Layer::Wallet(WalletModal::PqSeed) => {
                self.pq_seed_revealed = false;
                self.pq_seed_confirm_rotate = false;
                self.reseal_pq_vault_if_encrypted();
                self.wallet_modal = None;
            }
            Layer::Wallet(WalletModal::PqRecover) => {
                self.clear_pq_recover_seed_input();
                self.wallet_modal = None;
            }
            Layer::Wallet(WalletModal::ConfirmCollateralUnlock) => {
                self.wallet_confirm_unlock_collateral = None;
                self.wallet_modal = None;
            }
            Layer::Wallet(WalletModal::TxSimulate) => {
                self.tx_sim_result = None;
                self.tx_sim_error = None;
                self.wallet_modal = None;
            }
            Layer::Wallet(_) => self.wallet_modal = None,
            Layer::Qr => self.close_qr_popup(),
            Layer::Setup => {
                self.setup_open = false;
                if let Some(setup) = self.setup.as_mut() {
                    setup.delete_confirm = None;
                }
            }
            Layer::Help => self.help_open = false,
            Layer::Base => {}
        }
    }

    fn open_palette(&mut self) {
        self.command_mode = true;
        self.command_input.clear();
        self.command_input.push('/');
        self.command_selected = 0;
    }

    fn close_palette(&mut self) {
        self.command_mode = false;
        self.command_input.clear();
        self.command_selected = 0;
    }

    fn toggle_help(&mut self) {
        self.help_open = !self.help_open;
        self.help_scroll = 0;
    }

    fn toggle_setup(&mut self) {
        if self.setup_open {
            self.setup_open = false;
            if let Some(setup) = self.setup.as_mut() {
                setup.delete_confirm = None;
            }
            return;
        }
        let Some(setup) = self.setup.as_mut() else {
            self.toast(
                ToastTone::Warning,
                "Setup wizard is unavailable in remote attach mode",
            );
            return;
        };
        setup.refresh_data_sets();
        self.help_open = false;
        self.setup_open = true;
        spawn_tor_probe(self);
    }

    fn set_privacy_mode(&mut self, enabled: bool) {
        self.privacy_mode = enabled;
        if enabled {
            self.onion_revealed = false;
            self.ssp_pairing_qr_revealed = false;
            self.pq_seed_revealed = false;
            self.pq_seed_confirm_rotate = false;
            if let Some(setup) = self.setup.as_mut() {
                setup.show_pass = false;
            }
            self.close_qr_popup();
        }
    }

    fn toggle_privacy_mode(&mut self) {
        let next = !self.privacy_mode;
        self.set_privacy_mode(next);
        self.toast(
            ToastTone::Info,
            if next {
                "Privacy Mode ON: balances, addresses, QRs, and home paths are masked (Shift+P to disable)"
            } else {
                "Privacy Mode OFF"
            },
        );
    }

    fn is_ssp_pairing_qr_active(&self) -> bool {
        self.wallet_mode == WalletMode::SspMultisig
            && self.ssp_vault.is_some()
            && !(self.ssp_qr_step == 3 && self.ssp_pending_tx.is_some())
            && (self.ssp_qr_step <= 1
                || self
                    .ssp_vault
                    .as_ref()
                    .is_some_and(|vault| !vault.is_paired_flux()))
    }

    fn toggle_ssp_pairing_qr_revealed(&mut self) {
        if self.privacy_mode {
            self.ssp_pairing_qr_revealed = false;
            let msg =
                "Privacy Mode is active: press Shift+P to turn it off before showing pairing QR";
            self.wallet_status = Some(msg.to_string());
            self.toast(ToastTone::Warning, msg);
            return;
        }
        self.ssp_pairing_qr_revealed = !self.ssp_pairing_qr_revealed;
        let msg = if self.ssp_pairing_qr_revealed {
            "SSP pairing QR revealed (press v to hide before screenshotting)"
        } else {
            "SSP pairing QR hidden"
        };
        self.wallet_status = Some(msg.to_string());
        self.toast(ToastTone::Info, msg);
    }

    fn open_qr_popup(&mut self) {
        if self.privacy_mode {
            let msg = "QR is hidden in Privacy Mode: press Shift+P to turn off Privacy Mode first";
            self.wallet_status = Some(msg.to_string());
            self.toast(ToastTone::Warning, msg);
            return;
        }
        if self.is_ssp_pairing_qr_active() && !self.ssp_pairing_qr_revealed {
            let msg = "Pairing QR is hidden: click Show Pairing QR or press v first";
            self.wallet_status = Some(msg.to_string());
            self.toast(ToastTone::Warning, msg);
            return;
        }
        match self.active_wallet_qr_payload() {
            Some((title, payload)) => {
                if payload.contains(crate::airgap_qr::FXQR_PREFIX) {
                    if let Ok(frames) = crate::airgap_qr::extract_fxqr_frames_from_text(&payload) {
                        if frames.len() > 1 {
                            self.open_qr_frames(title, frames);
                            return;
                        }
                    }
                }
                self.qr_frames.clear();
                self.qr_frame_index = 0;
                self.qr_paused = false;
                self.qr_last_advance = None;
                self.qr_frozen = Some((title, payload));
                self.wallet_qr_expanded = true;
            }
            None => {
                let message = if self.is_remote && !self.can_use_ssp() {
                    "Remote attach mode: wallet keys and QR codes stay on the node"
                } else {
                    "No address or pairing QR to show yet"
                };
                self.toast(ToastTone::Info, message);
            }
        }
    }

    /// Opens the full-size QR popup for a frozen multi-frame `FXQR` sequence.
    fn open_qr_frames(&mut self, title: String, frames: Vec<String>) {
        if frames.is_empty() {
            self.toast(ToastTone::Info, "No QR frames to show yet");
            return;
        }
        let first = frames[0].clone();
        self.qr_frames = frames;
        self.qr_frame_index = 0;
        self.qr_paused = false;
        self.qr_last_advance = Some(Instant::now());
        self.qr_frozen = Some((title, first));
        self.wallet_qr_expanded = true;
    }

    fn close_qr_popup(&mut self) {
        self.wallet_qr_expanded = false;
        self.qr_frozen = None;
        self.qr_frames.clear();
        self.qr_frame_index = 0;
        self.qr_paused = false;
        self.qr_last_advance = None;
    }

    fn qr_step_frame(&mut self, delta: isize) {
        let len = self.qr_frames.len();
        if len <= 1 {
            return;
        }
        let cur = (self.qr_frame_index % len) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.qr_frame_index = next;
        self.qr_last_advance = Some(Instant::now());
        if let Some((_, ref mut payload)) = self.qr_frozen {
            *payload = self.qr_frames[next].clone();
        }
    }

    fn qr_toggle_pause(&mut self) {
        if self.qr_frames.len() <= 1 {
            return;
        }
        self.qr_paused = !self.qr_paused;
        self.qr_last_advance = Some(Instant::now());
    }

    fn advance_qr_animation_if_due(&mut self, now: Instant) -> bool {
        if !self.wallet_qr_expanded || self.qr_frames.len() <= 1 || self.qr_paused {
            return false;
        }
        let Some(last) = self.qr_last_advance else {
            self.qr_last_advance = Some(now);
            return false;
        };
        if now.saturating_duration_since(last) < QR_ANIMATION_INTERVAL {
            return false;
        }
        let len = self.qr_frames.len();
        self.qr_frame_index = (self.qr_frame_index + 1) % len;
        self.qr_last_advance = Some(now);
        if let Some((_, ref mut payload)) = self.qr_frozen {
            *payload = self.qr_frames[self.qr_frame_index].clone();
        }
        true
    }

    fn next_qr_animation_deadline(&self) -> Option<Instant> {
        if !self.wallet_qr_expanded || self.qr_frames.len() <= 1 || self.qr_paused {
            return None;
        }
        Some(self.qr_last_advance.unwrap_or_else(Instant::now) + QR_ANIMATION_INTERVAL)
    }

    fn active_qr_modal_display(&self) -> (String, String, bool) {
        if self.qr_frames.len() > 1 {
            let base_title = self
                .qr_frozen
                .as_ref()
                .map(|(t, _)| t.as_str())
                .unwrap_or("Air-Gap QR");
            let total = self.qr_frames.len();
            let idx = self.qr_frame_index % total;
            let suffix = if self.qr_paused { " · Paused" } else { "" };
            let title = format!("{base_title} [Frame {}/{total}]{suffix}", idx + 1);
            return (title, self.qr_frames[idx].clone(), true);
        }
        if self.qr_frames.len() == 1 {
            let base_title = self
                .qr_frozen
                .as_ref()
                .map(|(t, _)| t.clone())
                .unwrap_or_else(|| "Air-Gap QR".to_string());
            return (base_title, self.qr_frames[0].clone(), false);
        }
        let (title, payload) = self
            .qr_frozen
            .clone()
            .unwrap_or_else(|| ("QR".to_string(), String::new()));
        (title, payload, false)
    }

    fn qr_copy_payload(&self) -> Option<(String, String)> {
        if !self.qr_frames.is_empty() {
            let label = self
                .qr_frozen
                .as_ref()
                .map(|(t, _)| t.clone())
                .unwrap_or_else(|| "Air-Gap QR".to_string());
            return Some((label, self.qr_frames.join("\n")));
        }
        self.qr_frozen.clone()
    }

    fn toggle_qr_popup(&mut self) {
        if self.wallet_qr_expanded {
            self.close_qr_popup();
        } else {
            self.open_qr_popup();
        }
    }

    // --- pointer ----------------------------------------------------------------------------

    fn clear_buttons(&mut self) {
        self.hit.clear();
    }

    fn register_button(&mut self, rect: Rect, action: UiButtonAction) {
        self.hit.push(rect, action);
    }

    #[cfg(test)]
    fn button_at(&self, col: u16, row: u16) -> Option<UiButtonAction> {
        self.hit.action_at(col, row)
    }

    fn update_hover(&mut self, col: u16, row: u16) -> bool {
        let hit = self.hit.button_at(col, row);
        let next_action = hit.map(|btn| btn.action);
        let next_rect = hit.map(|btn| btn.rect);
        if next_action != self.hovered_button || next_rect != self.hovered_rect {
            self.hovered_button = next_action;
            self.hovered_rect = next_rect;
            true
        } else {
            false
        }
    }

    fn is_hovered(&self, rect: Rect, action: UiButtonAction) -> bool {
        if self.hovered_button != Some(action) {
            return false;
        }
        match self.hovered_rect {
            Some(hovered) => hovered == rect,
            None => true,
        }
    }

    // --- toasts -----------------------------------------------------------------------------

    fn toast(&mut self, tone: ToastTone, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        let expires_at = Instant::now() + TOAST_TTL;
        if let Some(last) = self.toasts.back_mut() {
            if last.text == text {
                last.tone = tone;
                last.expires_at = expires_at;
                return;
            }
        }
        self.toasts.push_back(Toast {
            text,
            tone,
            expires_at,
        });
        while self.toasts.len() > TOAST_MAX_VISIBLE * 2 {
            let _ = self.toasts.pop_front();
        }
    }

    /// Drops expired toasts. Returns `true` when the frame needs repainting.
    fn expire_toasts(&mut self) -> bool {
        let now = Instant::now();
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.expires_at > now);
        before != self.toasts.len()
    }

    fn next_toast_deadline(&self) -> Option<Instant> {
        self.toasts.iter().map(|toast| toast.expires_at).min()
    }

    /// Mirrors fresh wallet / setup status messages into floating toasts so feedback is visible
    /// wherever the pointer or focus happens to be.
    fn sync_status_toasts(&mut self) {
        if self.wallet_status != self.toasted_wallet_status {
            self.toasted_wallet_status = self.wallet_status.clone();
            if let Some(status) = self.wallet_status.clone() {
                let tone = classify_status_tone(&status);
                self.toast(tone, status);
            }
        }
        let setup_status = self.setup.as_ref().and_then(|setup| setup.status.clone());
        if setup_status != self.toasted_setup_status {
            self.toasted_setup_status = setup_status.clone();
            if let Some(status) = setup_status {
                let tone = classify_status_tone(&status);
                self.toast(tone, status);
            }
        }
    }

    // --- shell ------------------------------------------------------------------------------

    fn breakpoint(&self) -> Breakpoint {
        breakpoint_for(self.frame_size.0)
    }

    fn rail_visible(&self) -> bool {
        self.rail_override
            .unwrap_or(self.breakpoint() != Breakpoint::Compact)
    }

    fn toggle_rail(&mut self) {
        self.rail_override = Some(!self.rail_visible());
    }

    /// Endpoint of the SOCKS5 / Tor proxy carrying outbound P2P traffic, if known locally.
    fn proxy_endpoint(&self) -> Option<String> {
        crate::configured_p2p_proxy()
            .map(|addr| addr.to_string())
            .or_else(|| {
                self.last_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.proxy.clone())
            })
    }

    /// True whenever outbound P2P runs through a Tor/SOCKS5 proxy, either in-process or as
    /// reported via the non-sensitive `tor_active` indicator on `/stats` in attach mode.
    fn privacy_mode_active(&self) -> bool {
        self.proxy_endpoint().is_some()
            || self
                .last_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.tor_active)
    }

    fn clear_pq_recover_seed_input(&mut self) {
        self.pq_recover_seed_input.zeroize();
    }

    /// Drops any cached PQ vault store (zeroizing secrets via `PqVaultStore::drop`) and resets
    /// PQ seed reveal flags when leaving the Wallet tab.
    fn drop_unsealed_pq_vault(&mut self) {
        self.pq_seed_revealed = false;
        self.pq_seed_confirm_rotate = false;
        self.pq_vault = None;
    }

    /// Drops an unsealed in-memory PQ vault when the wallet locks and, if still on the Wallet tab,
    /// keeps only a sealed on-disk store so plaintext secrets are never retained while locked.
    fn reseal_pq_vault_on_lock(&mut self) {
        self.pq_seed_revealed = false;
        self.pq_seed_confirm_rotate = false;
        self.pq_vault = None;
        if self.screen == Screen::Wallet && self.can_use_ssp() {
            if let Ok(Some(disk_store)) =
                crate::pq_vault::PqVaultStore::load_readonly(&self.data_dir)
            {
                if disk_store.is_sealed() {
                    self.pq_vault = Some(disk_store);
                }
            }
            self.clamp_pq_selection();
        }
    }

    /// Drops an unsealed in-memory PQ vault and reloads the sealed on-disk store when the wallet
    /// is encrypted (or disk storage is sealed).
    fn reseal_pq_vault_if_encrypted(&mut self) {
        let encrypted = self.wallet_encrypted == Some(true);
        let disk_sealed = crate::pq_vault::PqVaultStore::load_readonly(&self.data_dir)
            .ok()
            .flatten()
            .filter(|store| store.is_sealed());
        if encrypted || disk_sealed.is_some() {
            self.pq_vault = None;
            if self.screen == Screen::Wallet {
                self.pq_vault = disk_sealed;
                self.clamp_pq_selection();
            }
        }
    }

    fn set_screen(&mut self, screen: Screen) {
        let leaving_wallet = self.screen == Screen::Wallet && screen != Screen::Wallet;
        let entering_wallet = self.screen != Screen::Wallet && screen == Screen::Wallet;
        if screen != self.screen {
            self.ssp_pairing_qr_revealed = false;
        }
        self.screen = screen;
        self.logs_search_active = false;
        if leaving_wallet {
            self.drop_unsealed_pq_vault();
            self.clear_pq_recover_seed_input();
        } else if entering_wallet {
            self.wallet_force_refresh = true;
        }
    }

    fn can_use_ssp(&self) -> bool {
        !self.is_remote || self.local_ssp_enabled
    }

    fn set_wallet_mode(&mut self, mode: WalletMode) {
        let leaving_pq = self.wallet_mode == WalletMode::PqVault && mode != WalletMode::PqVault;
        self.wallet_mode = mode;
        self.ssp_pairing_qr_revealed = false;
        self.pq_seed_revealed = false;
        self.pq_seed_confirm_rotate = false;
        if leaving_pq {
            self.reseal_pq_vault_if_encrypted();
        }
        self.close_qr_popup();
        self.reload_ssp_vault();
    }

    fn visible_pq_vault_indices(&self) -> Vec<usize> {
        let Some(store) = self.pq_vault.as_ref() else {
            return Vec::new();
        };
        store
            .vaults
            .iter()
            .enumerate()
            .filter(|(_, rec)| self.pq_show_archived || !rec.archived)
            .map(|(idx, _)| idx)
            .collect()
    }

    fn clamp_pq_selection(&mut self) {
        let visible = self.visible_pq_vault_indices();
        if visible.is_empty() {
            self.pq_selected = 0;
        } else if self.pq_selected >= visible.len() {
            self.pq_selected = visible.len() - 1;
        }
    }

    fn selected_pq_vault_index(&self) -> Option<usize> {
        let visible = self.visible_pq_vault_indices();
        if visible.is_empty() {
            return None;
        }
        visible
            .get(self.pq_selected.min(visible.len() - 1))
            .copied()
    }

    fn selected_pq_vault(&self) -> Option<&crate::ssp::PqVaultRecord> {
        let idx = self.selected_pq_vault_index()?;
        self.pq_vault.as_ref()?.vaults.get(idx)
    }

    fn select_pq_vault_by_address(&mut self, address: &str) {
        let visible = self.visible_pq_vault_indices();
        if let Some(store) = self.pq_vault.as_ref() {
            if let Some(pos) = visible
                .iter()
                .position(|&real_idx| store.vaults[real_idx].address == address)
            {
                self.pq_selected = pos;
                return;
            }
        }
        self.clamp_pq_selection();
    }

    fn pq_balance_for(&self, address: &str) -> crate::rpc::PqVaultBalance {
        self.pq_balances.get(address).copied().unwrap_or_default()
    }

    /// Resolves the vault the sweep form was opened for from the current store. The lookup is
    /// by the locked address only; the list selection is never consulted. The record must still
    /// be the one the user reviewed (same kind and redeem script) and must not have been spent.
    fn pq_sweep_source_record(&self) -> Result<crate::ssp::PqVaultRecord, String> {
        let form = &self.pq_sweep_form;
        if form.source_address.is_empty() {
            return Err("no source vault is locked to this form".to_string());
        }
        let store = self
            .pq_vault
            .as_ref()
            .ok_or_else(|| "PQ vault store is not loaded".to_string())?;
        let mut matches = store
            .vaults
            .iter()
            .filter(|rec| rec.address == form.source_address);
        let record = matches
            .next()
            .ok_or_else(|| "the source vault is no longer present".to_string())?;
        if matches.next().is_some() {
            return Err("more than one vault matches the source address".to_string());
        }
        if record.kind != form.source_kind
            || record.redeem_script_hex != form.source_redeem_script_hex
        {
            return Err("the source vault changed since this form was opened".to_string());
        }
        if record.spent_txid.is_some() {
            return Err("the source vault was already spent".to_string());
        }
        Ok(record.clone())
    }

    /// Reloads the vault files from disk strictly READ-ONLY (never migrating or modifying
    /// files on disk). A missing `ssp_vault.json` simply means "not initialized"; a file that
    /// exists but cannot be read or parsed is reported and left untouched.
    fn reload_ssp_vault(&mut self) {
        if !self.can_use_ssp() {
            return;
        }
        match probe_ssp_vault_disk(&self.data_dir) {
            SspVaultDisk::Unreadable(reason) => {
                let message = ssp_vault_preserved_message(&reason);
                if self.ssp_vault_error.as_deref() != Some(message.as_str()) {
                    self.toast(ToastTone::Error, message.clone());
                }
                self.ssp_vault_error = Some(message);
                if let Ok(loaded_pq) = crate::pq_vault::PqVaultStore::load(&self.data_dir) {
                    self.pq_vault = loaded_pq;
                }
            }
            SspVaultDisk::Missing | SspVaultDisk::Present => {
                self.ssp_vault_error = None;
                if let Ok(loaded_pq) = crate::pq_vault::PqVaultStore::load_readonly(&self.data_dir)
                {
                    self.pq_vault = loaded_pq;
                }
                if let Ok(loaded) = crate::ssp::SspVaultState::load(&self.data_dir) {
                    self.ssp_vault = loaded;
                }
            }
        }
        self.clamp_pq_selection();
    }

    fn active_wallet_qr_payload(&self) -> Option<(String, String)> {
        match self.wallet_mode {
            WalletMode::Standard => self
                .wallet_addresses
                .get(self.wallet_selected_address)
                .map(|row| ("Receive Address".to_string(), row.address.clone())),
            WalletMode::SspMultisig => {
                if self.ssp_qr_step == 3 {
                    if let Some(pending) = self.ssp_pending_tx.as_ref() {
                        return Some((
                            "Offline Sign QR (scan in your SSP Key app)".to_string(),
                            pending.offline_qr.clone(),
                        ));
                    }
                }
                let vault = self.ssp_vault.as_ref()?;
                match self.ssp_qr_step {
                    0 => Some((
                        "Step 1 · Identity Pairing QR".to_string(),
                        vault.identity_pairing_qr(),
                    )),
                    1 => Some((
                        "Step 2 · Flux Chain Pairing QR".to_string(),
                        vault.flux_pairing_qr(self.network),
                    )),
                    _ => {
                        let addrs = vault.derive_flux_receive_addresses(self.network).ok()?;
                        let idx = self.ssp_selected_addr.min(addrs.len().saturating_sub(1));
                        addrs.get(idx).map(|a| {
                            (
                                format!("2-of-2 Receive #{}", a.address_index),
                                a.address.clone(),
                            )
                        })
                    }
                }
            }
            WalletMode::PqVault if self.pq_timelock_open => {
                let row = self
                    .pq_timelock_snapshot
                    .rows
                    .get(self.pq_timelock_selected)?;
                let kind_label = match row.kind {
                    crate::pq_timelock::PqTimelockVaultKind::Inheritance => "Inheritance",
                    crate::pq_timelock::PqTimelockVaultKind::Clawback => "Clawback",
                };
                let label = if row.expired {
                    format!("Timelock {kind_label} (EXPIRED · DO NOT DEPOSIT)")
                } else {
                    format!("Timelock {kind_label}")
                };
                Some((label, row.address.clone()))
            }
            WalletMode::PqVault => {
                let rec = self.selected_pq_vault()?;
                if rec.archived {
                    return None;
                }
                Some((
                    pq_vault_kind_label(&rec.kind).to_string(),
                    rec.address.clone(),
                ))
            }
        }
    }

    // --- splash / quit ------------------------------------------------------------------------

    fn splash_progress(&self) -> Option<f64> {
        let started = self.splash_started_at?;
        let elapsed = started.elapsed();
        if elapsed >= SPLASH_DURATION {
            None
        } else {
            Some((elapsed.as_secs_f64() / SPLASH_DURATION.as_secs_f64()).clamp(0.0, 1.0))
        }
    }

    fn splash_active(&self) -> bool {
        self.splash_progress().is_some()
    }

    fn finish_splash_if_elapsed(&mut self) -> bool {
        if self.splash_started_at.is_some() && !self.splash_active() {
            self.splash_started_at = None;
            self.splash_cache = None;
            return true;
        }
        false
    }

    fn dismiss_splash(&mut self) -> bool {
        self.splash_cache = None;
        self.splash_started_at.take().is_some()
    }

    fn quit_confirm_active(&self) -> bool {
        self.confirm_quit_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    fn clear_expired_quit_confirm(&mut self) -> bool {
        if let Some(deadline) = self.confirm_quit_until {
            if Instant::now() >= deadline {
                self.confirm_quit_until = None;
                return true;
            }
        }
        false
    }

    // --- navigation -------------------------------------------------------------------------

    fn cycle_screen(&mut self) {
        let next = match self.screen {
            Screen::Monitor => Screen::Fluxnode,
            Screen::Fluxnode => Screen::Peers,
            Screen::Peers => Screen::Db,
            Screen::Db => Screen::Mempool,
            Screen::Mempool => Screen::Wallet,
            Screen::Wallet => Screen::Logs,
            Screen::Logs => Screen::Stats,
            Screen::Stats => Screen::Monitor,
        };
        self.set_screen(next);
    }

    fn cycle_screen_reverse(&mut self) {
        let next = match self.screen {
            Screen::Monitor => Screen::Stats,
            Screen::Fluxnode => Screen::Monitor,
            Screen::Peers => Screen::Fluxnode,
            Screen::Db => Screen::Peers,
            Screen::Mempool => Screen::Db,
            Screen::Wallet => Screen::Mempool,
            Screen::Logs => Screen::Wallet,
            Screen::Stats => Screen::Logs,
        };
        self.set_screen(next);
    }

    fn toggle_advanced(&mut self) {
        self.advanced = !self.advanced;
        self.wallet_clamp_selection();
    }

    fn cycle_peers_sort(&mut self) {
        self.peers_sort = self.peers_sort.next();
        // Tallest chain first for Height; every other column starts ascending.
        self.peers_sort_desc = self.peers_sort == PeerSort::Height;
        self.peers_table.select(Some(0));
    }

    fn cycle_pool_sort(&mut self) {
        self.pool_sort = self.pool_sort.next();
        self.pool_table.select(Some(0));
        self.sort_mempool_rows();
    }

    // --- telemetry --------------------------------------------------------------------------

    fn update_snapshot(&mut self, snapshot: StatsSnapshot) {
        let (headers_per_sec, blocks_per_sec) = match self.last_rate_snapshot.as_ref() {
            Some(prev) => {
                let dt = snapshot.unix_time_secs.saturating_sub(prev.unix_time_secs);
                if dt == 0 {
                    (None, None)
                } else {
                    let headers_delta = snapshot.header_count.saturating_sub(prev.header_count);
                    let blocks_delta = snapshot.block_count.saturating_sub(prev.block_count);
                    (
                        Some(headers_delta as f64 / dt as f64),
                        Some(blocks_delta as f64 / dt as f64),
                    )
                }
            }
            None => (None, None),
        };

        self.headers_per_sec = headers_per_sec;
        self.blocks_per_sec = blocks_per_sec;

        let t = snapshot.uptime_secs as f64;
        if let Some(value) = blocks_per_sec {
            self.bps_history.push(RatePoint { t, value });
        }
        if let Some(value) = headers_per_sec {
            self.hps_history.push(RatePoint { t, value });
        }

        if self.is_remote {
            self.observe_remote_tip(&snapshot);
        }

        self.last_rate_snapshot = Some(snapshot.clone());
        self.last_snapshot = Some(snapshot);
        self.last_error = None;
    }

    /// Attach mode has no chain access, so block cadence is derived from observed tip advances.
    fn observe_remote_tip(&mut self, snapshot: &StatsSnapshot) {
        let height = snapshot.best_block_height;
        let now = snapshot.unix_time_secs;
        let Some((last_height, last_time)) = self.remote_tip_observed else {
            self.remote_tip_observed = Some((height, now));
            return;
        };
        if height == last_height {
            return;
        }
        self.remote_tip_observed = Some((height, now));
        let advanced = height.saturating_sub(last_height);
        if advanced <= 0 || advanced > 8 || snapshot.header_gap > NEAR_TIP_GAP {
            // Reorg, bulk catch-up, or still syncing: per-block intervals would be meaningless.
            if advanced <= 0 || snapshot.header_gap > NEAR_TIP_GAP {
                self.recent_blocks.clear();
            }
            return;
        }
        let elapsed = now.saturating_sub(last_time);
        let per_block = u32::try_from(elapsed / advanced as u64).unwrap_or(u32::MAX);
        for step in 1..=advanced {
            self.push_recent_block(RecentBlock {
                height: last_height.saturating_add(step),
                interval_secs: per_block,
                tx_count: None,
            });
        }
    }

    fn push_recent_block(&mut self, block: RecentBlock) {
        if self.recent_blocks.len() == RECENT_BLOCKS_CAP {
            let _ = self.recent_blocks.pop_front();
        }
        self.recent_blocks.push_back(block);
    }

    fn update_error(&mut self, err: String) {
        self.last_error = Some(err);
    }

    fn update_orphans(&mut self, orphan_count: Option<usize>, orphan_bytes: Option<usize>) {
        self.orphan_count = orphan_count;
        self.orphan_bytes = orphan_bytes;
    }

    fn update_wallet(
        &mut self,
        wallet_encrypted: Option<bool>,
        wallet_unlocked_until: Option<u64>,
        wallet_key_count: Option<usize>,
        wallet_keypool_size: Option<usize>,
        wallet_tx_count: Option<usize>,
        wallet_pay_tx_fee_per_kb: Option<i64>,
        wallet_has_sapling_keys: Option<bool>,
    ) {
        self.wallet_encrypted = wallet_encrypted;
        self.wallet_unlocked_until = wallet_unlocked_until;
        self.wallet_key_count = wallet_key_count;
        self.wallet_keypool_size = wallet_keypool_size;
        self.wallet_tx_count = wallet_tx_count;
        self.wallet_pay_tx_fee_per_kb = wallet_pay_tx_fee_per_kb;
        self.wallet_has_sapling_keys = wallet_has_sapling_keys;
        let now = unix_seconds();
        let locked = wallet_encrypted == Some(true) && wallet_unlocked_until.unwrap_or(0) <= now;
        if locked
            && (self.pq_seed_revealed
                || self
                    .pq_vault
                    .as_ref()
                    .is_some_and(|store| !store.is_sealed()))
        {
            self.reseal_pq_vault_on_lock();
        }
    }

    fn set_mempool_rows(&mut self, rows: Vec<MempoolRow>) {
        self.mempool_rows = rows;
        self.sort_mempool_rows();
    }

    fn sort_mempool_rows(&mut self) {
        let sort = self.pool_sort;
        let descending = self.pool_sort_desc;
        self.mempool_rows.sort_by(|a, b| {
            let ordering = match sort {
                PoolSort::FeeRate => a.fee_rate().cmp(&b.fee_rate()),
                PoolSort::Fee => a.fee.cmp(&b.fee),
                PoolSort::Size => a.size.cmp(&b.size),
                // Larger timestamp = younger; "descending age" lists the oldest first.
                PoolSort::Age => b.time.cmp(&a.time),
            };
            let ordering = if descending {
                ordering.reverse()
            } else {
                ordering
            };
            ordering.then_with(|| a.txid.cmp(&b.txid))
        });
    }

    fn sorted_mempool_rows(&self) -> &[MempoolRow] {
        &self.mempool_rows
    }

    // --- wallet -----------------------------------------------------------------------------

    fn wallet_visible_indices(&self) -> Vec<usize> {
        self.wallet_addresses
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                if self.advanced || !row.kind.hidden_in_basic() {
                    return Some(idx);
                }
                match row.kind {
                    WalletAddressKind::TransparentChange | WalletAddressKind::TransparentWatch => {
                        let total = row
                            .transparent_balance
                            .as_ref()
                            .map(WalletBalanceBucket::total)
                            .unwrap_or(0);
                        (total != 0).then_some(idx)
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn wallet_clamp_selection(&mut self) {
        let visible = self.wallet_visible_indices();
        if visible.is_empty() {
            self.wallet_selected_address = 0;
            return;
        }
        if visible.contains(&self.wallet_selected_address) {
            return;
        }
        self.wallet_selected_address = visible[0];
    }

    fn wallet_move_selection(&mut self, delta: isize) {
        let visible = self.wallet_visible_indices();
        if visible.is_empty() {
            return;
        }
        let current_pos = visible
            .iter()
            .position(|idx| *idx == self.wallet_selected_address)
            .unwrap_or(0) as isize;
        let max_pos = visible.len().saturating_sub(1) as isize;
        let next_pos = current_pos.saturating_add(delta).clamp(0, max_pos) as usize;
        self.wallet_selected_address = visible[next_pos];
    }

    fn wallet_tx_move_selection(&mut self, delta: isize) {
        let max = self.wallet_recent_txs.len().saturating_sub(1) as isize;
        self.wallet_tx_selected = (self.wallet_tx_selected as isize)
            .saturating_add(delta)
            .clamp(0, max.max(0)) as usize;
    }

    fn wallet_utxo_move_selection(&mut self, delta: isize) {
        let max = self.wallet_utxos.len().saturating_sub(1) as isize;
        self.wallet_utxo_selected = (self.wallet_utxo_selected as isize)
            .saturating_add(delta)
            .clamp(0, max.max(0)) as usize;
    }

    fn toggle_wallet_coin_control(&mut self) {
        self.wallet_coin_control_open = !self.wallet_coin_control_open;
        if self.wallet_coin_control_open {
            self.wallet_force_refresh = true;
            self.wallet_utxo_move_selection(0);
        }
    }

    fn wallet_selected_inputs_summary(&self) -> (usize, i64) {
        let mut count = 0usize;
        let mut total_zat = 0i64;
        for row in &self.wallet_utxos {
            let key = OutPointKey::from_outpoint(&row.outpoint);
            if self.wallet_selected_inputs.contains(&key) && row.lock_reason.is_none() {
                count += 1;
                total_zat = total_zat.saturating_add(row.value_zat);
            }
        }
        (count, total_zat)
    }

    fn recompute_wallet_utxo_health(&mut self) {
        let mut valid_selectable = BTreeSet::new();
        let mut report = UtxoHealthReport {
            total_utxos: self.wallet_utxos.len(),
            ..UtxoHealthReport::default()
        };
        for row in &self.wallet_utxos {
            let mature = !row.is_coinbase || row.confirmations >= COINBASE_MATURITY;
            if let Some(kind) = row.collateral_kind {
                report.collateral_count += 1;
                report.collateral_balance_zat =
                    report.collateral_balance_zat.saturating_add(row.value_zat);
                match kind {
                    CollateralKind::ActiveFluxNodeCollateral { .. } => {
                        report.active_collateral_count += 1;
                    }
                    CollateralKind::ExactTierAmountCollateral { .. } => {
                        report.exact_amount_collateral_count += 1;
                    }
                }
            }
            if let Some(reason) = &row.lock_reason {
                report.locked_count += 1;
                report.locked_balance_zat = report.locked_balance_zat.saturating_add(row.value_zat);
                if reason.is_manual() {
                    report.manual_locked_count += 1;
                }
            } else if row.spendable_keys && mature && row.value_zat > 0 {
                report.spendable_count += 1;
                report.spendable_balance_zat =
                    report.spendable_balance_zat.saturating_add(row.value_zat);
                valid_selectable.insert(OutPointKey::from_outpoint(&row.outpoint));
            }
            if row.value_zat > 0 && row.value_zat <= DEFAULT_DUST_THRESHOLD_ZAT {
                report.dust_count += 1;
                report.dust_balance_zat = report.dust_balance_zat.saturating_add(row.value_zat);
            } else if row.value_zat > DEFAULT_DUST_THRESHOLD_ZAT
                && row.value_zat < SMALL_UTXO_THRESHOLD_ZAT
            {
                report.small_utxo_count += 1;
                report.small_utxo_balance_zat =
                    report.small_utxo_balance_zat.saturating_add(row.value_zat);
            }
        }
        self.wallet_selected_inputs
            .retain(|key| valid_selectable.contains(key));
        self.wallet_utxo_health = report;
        self.wallet_utxo_move_selection(0);
    }

    fn ssp_address_count(&self) -> usize {
        self.ssp_vault
            .as_ref()
            .filter(|vault| vault.is_paired_flux())
            .map(|vault| vault.next_receive_index as usize)
            .unwrap_or(0)
    }

    fn ssp_move_selection(&mut self, delta: isize) {
        let max = self.ssp_address_count().saturating_sub(1) as isize;
        self.ssp_selected_addr = (self.ssp_selected_addr as isize)
            .saturating_add(delta)
            .clamp(0, max.max(0)) as usize;
    }

    fn pq_move_selection(&mut self, delta: isize) {
        if self.pq_timelock_open {
            let max = self.pq_timelock_snapshot.rows.len().saturating_sub(1) as isize;
            self.pq_timelock_selected = (self.pq_timelock_selected as isize)
                .saturating_add(delta)
                .clamp(0, max.max(0)) as usize;
            return;
        }
        let max = self.visible_pq_vault_indices().len().saturating_sub(1) as isize;
        self.pq_selected = (self.pq_selected as isize)
            .saturating_add(delta)
            .clamp(0, max.max(0)) as usize;
    }

    /// Moves the selection of whichever wallet table currently owns the keyboard.
    fn wallet_move_focused(&mut self, delta: isize) {
        match self.wallet_mode {
            WalletMode::Standard if self.wallet_coin_control_open => {
                self.wallet_utxo_move_selection(delta);
            }
            WalletMode::Standard => match self.wallet_pane {
                WalletPane::Addresses => self.wallet_move_selection(delta),
                WalletPane::Transactions => self.wallet_tx_move_selection(delta),
            },
            WalletMode::SspMultisig => self.ssp_move_selection(delta),
            WalletMode::PqVault => self.pq_move_selection(delta),
        }
    }

    fn update_wallet_addresses(&mut self, addresses: Vec<WalletAddressRow>) {
        self.wallet_addresses = addresses;

        if let Some(target) = self.wallet_select_after_refresh.take() {
            if let Some(found) = self
                .wallet_addresses
                .iter()
                .position(|row| row.address == target)
            {
                self.wallet_selected_address = found;
            }
        }

        self.wallet_clamp_selection();
    }

    // --- logs -------------------------------------------------------------------------------

    fn update_logs(&mut self, logs: Vec<logging::CapturedLog>) {
        self.logs = logs;
    }

    /// Stable fingerprint for a remote log entry so entries arriving within the same
    /// millisecond as a clear boundary are never erroneously dropped.
    fn remote_log_fingerprint(entry: &RemoteLogEntry) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        entry.ts_ms.hash(&mut hasher);
        entry.level.hash(&mut hasher);
        entry.target.hash(&mut hasher);
        entry.file.hash(&mut hasher);
        entry.line.hash(&mut hasher);
        entry.msg.hash(&mut hasher);
        hasher.finish()
    }

    /// Stores a fresh `/logs` poll, hiding anything the user already cleared while preserving
    /// genuinely new entries that share the boundary millisecond.
    fn set_remote_logs(&mut self, mut logs: Vec<RemoteLogEntry>) {
        if let Some(cleared) = self.remote_logs_cleared_ms {
            let boundary = &self.remote_logs_cleared_boundary;
            logs.retain(|entry| {
                entry.ts_ms > cleared
                    || (entry.ts_ms == cleared
                        && !boundary.contains(&Self::remote_log_fingerprint(entry)))
            });
        }
        self.remote_logs = logs;
    }

    /// Clears the log view for both sources: the in-process capture ring and the attach-mode
    /// buffer. A remote daemon keeps serving its own ring, so the newest timestamp and the exact
    /// entries at that millisecond are remembered and stay hidden on later polls.
    fn clear_logs(&mut self) {
        logging::clear_captured_logs();
        if let Some(newest) = self.remote_logs.iter().map(|entry| entry.ts_ms).max() {
            let prev = self.remote_logs_cleared_ms.unwrap_or(0);
            if newest > prev {
                self.remote_logs_cleared_boundary.clear();
            }
            let cleared = prev.max(newest);
            self.remote_logs_cleared_ms = Some(cleared);
            for entry in &self.remote_logs {
                if entry.ts_ms == cleared {
                    self.remote_logs_cleared_boundary
                        .insert(Self::remote_log_fingerprint(entry));
                }
            }
        }
        self.logs.clear();
        self.remote_logs.clear();
        self.logs_scroll = 0;
        self.logs_max_scroll = 0;
        self.logs_follow = true;
        self.logs_paused = false;
    }

    fn cycle_logs_min_level(&mut self) {
        self.logs_min_level = match self.logs_min_level {
            logging::Level::Error => logging::Level::Warn,
            logging::Level::Warn => logging::Level::Info,
            logging::Level::Info => logging::Level::Debug,
            logging::Level::Debug => logging::Level::Trace,
            logging::Level::Trace => logging::Level::Error,
        };
    }

    fn toggle_logs_pause(&mut self) {
        self.logs_paused = !self.logs_paused;
        if self.logs_paused {
            self.logs_scroll = self.logs_top();
            self.logs_follow = false;
        } else {
            self.logs_follow = true;
        }
    }

    /// First wrapped row currently shown.
    fn logs_top(&self) -> usize {
        if self.logs_follow {
            self.logs_max_scroll
        } else {
            self.logs_scroll.min(self.logs_max_scroll)
        }
    }

    /// Scrolls the log view by `delta` wrapped rows. Scrolling back down to the newest row
    /// resumes following (unless capture is paused).
    fn logs_scroll_by(&mut self, delta: isize) {
        let max = self.logs_max_scroll as isize;
        let next = (self.logs_top() as isize)
            .saturating_add(delta)
            .clamp(0, max);
        self.logs_scroll = next as usize;
        self.logs_follow = delta > 0 && next >= max && !self.logs_paused;
    }

    fn open_logs_search(&mut self) {
        if self.screen == Screen::Logs {
            self.logs_search_active = true;
        }
    }
}

fn set_mouse_capture(enabled: bool) -> Result<(), String> {
    let mut stdout = io::stdout();
    if enabled {
        execute!(stdout, EnableMouseCapture).map_err(|err| err.to_string())?;
    } else {
        execute!(stdout, DisableMouseCapture).map_err(|err| err.to_string())?;
    }
    Ok(())
}

thread_local! {
    /// Set on the thread that owns the terminal while the TUI is running.
    static TUI_TERMINAL_OWNER: StdCell<bool> = const { StdCell::new(false) };
}

/// Best-effort, idempotent terminal restoration: leaves raw mode, bracketed paste, mouse
/// capture, and the alternate screen, and shows the cursor again.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(
        stdout,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

/// Restores the terminal before the default panic report is printed, so a crash on the TUI
/// thread leaves a readable message in a usable shell instead of a frozen alternate screen.
fn install_panic_hook() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TUI_TERMINAL_OWNER.with(|owner| owner.get()) {
                restore_terminal();
                logging::set_stderr_enabled(true);
            }
            previous(info);
        }));
    });
}

/// RAII owner of the terminal session. Entering silences stderr logging and switches the
/// terminal into TUI mode (raw mode, alternate screen, mouse capture, bracketed paste); dropping
/// it, on normal exit, early error return, or unwinding panic, always undoes all of that and
/// re-enables stderr logging.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        install_panic_hook();
        logging::set_stderr_enabled(false);
        // Construct the guard first: if any setup step below fails, `Drop` rolls back the rest.
        let guard = Self;
        TUI_TERMINAL_OWNER.with(|owner| owner.set(true));
        enable_raw_mode().map_err(|err| err.to_string())?;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            Hide,
            EnableMouseCapture,
            EnableBracketedPaste
        )
        .map_err(|err| err.to_string())?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        TUI_TERMINAL_OWNER.with(|owner| owner.set(false));
        logging::set_stderr_enabled(true);
    }
}

pub struct TuiInit {
    pub chainstate: Arc<ChainState<Store>>,
    pub store: Arc<Store>,
    pub sync_metrics: Arc<SyncMetrics>,
    pub header_metrics: Arc<HeaderMetrics>,
    pub validation_metrics: Arc<ValidationMetrics>,
    pub connect_metrics: Arc<ConnectMetrics>,
    pub mempool: Arc<Mutex<Mempool>>,
    pub mempool_policy: Arc<MempoolPolicy>,
    pub mempool_metrics: Arc<MempoolMetrics>,
    pub fee_estimator: Arc<Mutex<FeeEstimator>>,
    pub tx_confirm_target: u32,
    pub mempool_flags_rx: Receiver<ValidationFlags>,
    pub wallet: Arc<Mutex<Wallet>>,
    pub tx_announce: broadcast::Sender<Hash256>,
    pub watchtower: Arc<WatchtowerEngine>,
}

fn wallet_ops_for<'a>(
    state: &TuiState,
    runtime: Option<&'a TuiInit>,
    mempool_flags: Option<&'a ValidationFlags>,
    chain_params: &'a ChainParams,
) -> Option<InProcessWalletOps<'a>> {
    if state.is_remote {
        return None;
    }
    let runtime = runtime?;
    let flags = mempool_flags?;
    Some(InProcessWalletOps {
        chainstate: runtime.chainstate.as_ref(),
        mempool: runtime.mempool.as_ref(),
        mempool_policy: runtime.mempool_policy.as_ref(),
        mempool_metrics: runtime.mempool_metrics.as_ref(),
        fee_estimator: runtime.fee_estimator.as_ref(),
        tx_confirm_target: runtime.tx_confirm_target,
        mempool_flags: flags,
        wallet: runtime.wallet.as_ref(),
        chain_params,
        tx_announce: &runtime.tx_announce,
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct EventOutcome {
    redraw: bool,
    quit: bool,
    resized: bool,
}

/// Routes one terminal event to the key, paste, or mouse handler.
fn dispatch_event(
    event: Event,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<EventOutcome, String> {
    let mut outcome = EventOutcome::default();
    match event {
        Event::Key(key) => {
            if key.kind != KeyEventKind::Press {
                return Ok(outcome);
            }
            outcome.redraw = true;
            if state.dismiss_splash() {
                return Ok(outcome);
            }
            outcome.quit = handle_key(key, state, shutdown_tx, wallet_ops)?;
            state.sync_status_toasts();
        }
        Event::Paste(text) => {
            outcome.redraw = true;
            if state.dismiss_splash() {
                return Ok(outcome);
            }
            handle_paste(&text, state);
        }
        Event::Mouse(mouse) => {
            if state.splash_active() {
                if matches!(
                    mouse.kind,
                    MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                ) {
                    state.dismiss_splash();
                    outcome.redraw = true;
                }
            } else if matches!(mouse.kind, MouseEventKind::Moved) {
                outcome.redraw = state.update_hover(mouse.column, mouse.row);
            } else {
                outcome.redraw = true;
                outcome.quit = handle_mouse(mouse, state, shutdown_tx, wallet_ops)?;
                state.sync_status_toasts();
            }
        }
        Event::Resize(_, _) => {
            outcome.redraw = true;
            outcome.resized = true;
        }
        _ => {}
    }
    Ok(outcome)
}

/// Housekeeping shared by both event loops. Returns `true` when a repaint is needed.
fn tick_housekeeping(state: &mut TuiState) -> bool {
    let mut redraw = false;
    if state.clear_expired_quit_confirm() || state.finish_splash_if_elapsed() {
        redraw = true;
    }
    if state.expire_toasts() {
        redraw = true;
    }
    while let Ok(probe) = state.tor_probe_rx.try_recv() {
        if let Some(setup) = state.setup.as_mut() {
            setup.tor_probe = probe;
            redraw = true;
        }
    }
    redraw
}

fn next_poll_timeout(state: &TuiState, next_wake: Instant, next_splash_frame: Instant) -> Duration {
    let mut wake = next_wake;
    let mut cap = UI_TICK;
    if state.splash_active() {
        wake = wake.min(next_splash_frame);
        cap = SPLASH_FRAME_INTERVAL;
    }
    if let Some(deadline) = state.next_toast_deadline() {
        wake = wake.min(deadline);
    }
    if let Some(deadline) = state.confirm_quit_until {
        wake = wake.min(deadline);
    }
    if let Some(deadline) = state.next_qr_animation_deadline() {
        wake = wake.min(deadline);
    }
    wake.saturating_duration_since(Instant::now()).min(cap)
}

fn collect_mempool_rows(mempool: &Mutex<Mempool>) -> Vec<MempoolRow> {
    let Ok(guard) = mempool.lock() else {
        return Vec::new();
    };
    let mut rows: Vec<MempoolRow> = guard
        .entries()
        .map(|entry| MempoolRow {
            txid: entry.txid,
            fee: entry.fee,
            size: entry.size(),
            time: entry.time,
            version: entry.tx.version,
        })
        .collect();
    drop(guard);
    if rows.len() > MEMPOOL_ROWS_CAP {
        rows.sort_by_key(|row| std::cmp::Reverse(row.fee_rate()));
        rows.truncate(MEMPOOL_ROWS_CAP);
    }
    rows
}

fn count_fluxnode_tiers(chainstate: &ChainState<Store>) -> Option<FluxnodeTierCounts> {
    let records = chainstate.fluxnode_records().ok()?;
    let mut counts = FluxnodeTierCounts::default();
    for record in records {
        if record.status != fluxd_fluxnode::storage::FluxnodeStatus::Confirmed {
            continue;
        }
        match record.tier {
            1 => counts.cumulus += 1,
            2 => counts.nimbus += 1,
            3 => counts.stratus += 1,
            _ => {}
        }
    }
    Some(counts)
}

/// Walks back from `tip_hash` collecting the interval and transaction count of recent blocks,
/// oldest first.
fn collect_recent_blocks(
    chainstate: &ChainState<Store>,
    tip_hash: Hash256,
    limit: usize,
) -> Vec<RecentBlock> {
    let mut out = Vec::with_capacity(limit);
    let mut hash = tip_hash;
    let Ok(Some(mut entry)) = chainstate.header_entry(&hash) else {
        return out;
    };
    for _ in 0..limit {
        if entry.height <= 0 {
            break;
        }
        let Ok(Some(parent)) = chainstate.header_entry(&entry.prev_hash) else {
            break;
        };
        let tx_count = chainstate
            .block_index_entry(&hash)
            .ok()
            .flatten()
            .map(|index| index.tx_count);
        out.push(RecentBlock {
            height: entry.height,
            interval_secs: entry.time.saturating_sub(parent.time),
            tx_count,
        });
        hash = entry.prev_hash;
        entry = parent;
    }
    out.reverse();
    out
}

#[allow(clippy::too_many_arguments)]
pub fn run_tui(
    data_dir: PathBuf,
    conf_path: PathBuf,
    start_in_setup: bool,
    start_in_privacy: bool,
    header_lead: i32,
    peer_registry: Arc<PeerRegistry>,
    net_totals: Arc<NetTotals>,
    chain_params: Arc<ChainParams>,
    network: Network,
    storage_backend: Backend,
    start_time: Instant,
    shutdown_rx: watch::Receiver<bool>,
    shutdown_tx: watch::Sender<bool>,
    init_rx: Receiver<TuiInit>,
) -> Result<(), String> {
    set_color_mode(color_mode_from_env());
    let _guard = TerminalGuard::enter()?;
    let term_backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(term_backend).map_err(|err| err.to_string())?;
    terminal.clear().map_err(|err| err.to_string())?;

    let mut state = TuiState::new();
    state.data_dir = data_dir.clone();
    state.network = network;
    state.reload_ssp_vault();
    state.setup = Some(SetupWizard::new(data_dir, conf_path, network, header_lead));
    if start_in_privacy {
        state.set_privacy_mode(true);
    }
    if start_in_setup {
        state.toggle_setup();
    }
    set_mouse_capture(state.mouse_capture)?;
    let mut next_sample = Instant::now();
    let mut next_wallet_refresh = Instant::now();
    let mut next_tier_refresh = Instant::now();
    let mut next_splash_frame = Instant::now();
    let mut needs_redraw = true;
    let mut runtime: Option<TuiInit> = None;
    let mut mempool_flags: Option<ValidationFlags> = None;
    state.startup_status = Some("Opening database...".to_string());

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if runtime.is_none() {
            match init_rx.try_recv() {
                Ok(init) => {
                    runtime = Some(init);
                    state.startup_status = Some("Loading shielded params...".to_string());
                    needs_redraw = true;
                }
                Err(TryRecvError::Disconnected) => {
                    state.update_error("Startup: init channel disconnected".to_string());
                    needs_redraw = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if mempool_flags.is_none() {
            if let Some(runtime) = runtime.as_ref() {
                if let Ok(flags) = runtime.mempool_flags_rx.try_recv() {
                    mempool_flags = Some(flags);
                    state.startup_status = None;
                    needs_redraw = true;
                }
            }
        }

        if tick_housekeeping(&mut state) {
            needs_redraw = true;
        }
        if drain_ssp_async_events(
            &mut state,
            runtime.as_ref(),
            mempool_flags.as_ref(),
            chain_params.as_ref(),
        ) {
            state.sync_status_toasts();
            needs_redraw = true;
        }
        // Background relay polling: never blocks the TUI event loop.
        if !state.is_remote && !state.ssp_poll_inflight {
            let poll_due = |interval: Duration| {
                state
                    .ssp_last_auto_poll
                    .map(|t| t.elapsed() >= interval)
                    .unwrap_or(true)
            };
            if state.ssp_pending_tx.is_some() {
                if poll_due(Duration::from_secs(2)) {
                    spawn_ssp_action_poll(&mut state);
                    needs_redraw = true;
                }
            } else if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::SspMultisig)
                && state
                    .ssp_vault
                    .as_ref()
                    .is_some_and(|v| !v.is_paired_flux())
                && poll_due(Duration::from_secs(3))
            {
                spawn_ssp_sync_poll(&mut state, true);
            }
        }

        let now = Instant::now();
        if state.advance_qr_animation_if_due(now) {
            needs_redraw = true;
        }
        if state.splash_active() && now >= next_splash_frame {
            next_splash_frame = now + SPLASH_FRAME_INTERVAL;
            needs_redraw = true;
        }
        if now >= next_sample {
            needs_redraw = true;
            if let Some(runtime) = runtime.as_ref() {
                match stats::snapshot_stats(
                    runtime.chainstate.as_ref(),
                    Some(runtime.store.as_ref()),
                    network,
                    storage_backend,
                    start_time,
                    Some(runtime.sync_metrics.as_ref()),
                    Some(runtime.header_metrics.as_ref()),
                    Some(runtime.validation_metrics.as_ref()),
                    Some(runtime.connect_metrics.as_ref()),
                    Some(runtime.mempool.as_ref()),
                    Some(runtime.mempool_metrics.as_ref()),
                ) {
                    Ok(snapshot) => {
                        let near_tip =
                            snapshot.header_gap <= NEAR_TIP_GAP && snapshot.best_header_height > 0;
                        state.update_snapshot(snapshot);
                        let (orphan_count, orphan_bytes) = match runtime.mempool.lock() {
                            Ok(guard) => (Some(guard.orphan_count()), Some(guard.orphan_bytes())),
                            Err(_) => (None, None),
                        };
                        state.update_orphans(orphan_count, orphan_bytes);
                        if matches!(state.screen, Screen::Mempool) {
                            state.mempool_detail = compute_mempool_detail(runtime.mempool.as_ref());
                            state.set_mempool_rows(collect_mempool_rows(runtime.mempool.as_ref()));
                        } else {
                            state.mempool_detail = None;
                        }

                        if matches!(state.screen, Screen::Monitor) && near_tip {
                            if let Ok(Some(tip)) = runtime.chainstate.best_block() {
                                if state.recent_blocks_tip != Some(tip.hash) {
                                    state.recent_blocks = collect_recent_blocks(
                                        runtime.chainstate.as_ref(),
                                        tip.hash,
                                        RECENT_BLOCKS_CAP,
                                    )
                                    .into();
                                    state.recent_blocks_tip = Some(tip.hash);
                                }
                            }
                        }

                        if matches!(state.screen, Screen::Fluxnode) {
                            let mut wt = runtime.watchtower.snapshot();
                            if now >= next_tier_refresh {
                                state.fluxnode_tiers =
                                    count_fluxnode_tiers(runtime.chainstate.as_ref());
                                if wt.watched_targets > 0 && wt.nodes.is_empty() {
                                    if let Ok((fresh, _)) = runtime
                                        .watchtower
                                        .refresh(runtime.chainstate.as_ref(), chain_params.as_ref())
                                    {
                                        wt = fresh;
                                    }
                                }
                                next_tier_refresh = now + FLUXNODE_TIER_REFRESH;
                            }
                            state.watchtower_snapshot = Some(wt);
                        }

                        let wallet_snapshot = match runtime.wallet.lock() {
                            Ok(mut guard) => (
                                Some(guard.is_encrypted()),
                                Some(guard.unlocked_until()),
                                Some(guard.key_count()),
                                Some(guard.keypool_size()),
                                Some(guard.tx_count()),
                                Some(guard.pay_tx_fee_per_kb()),
                                Some(guard.has_sapling_keys()),
                            ),
                            Err(_) => (None, None, None, None, None, None, None),
                        };
                        state.update_wallet(
                            wallet_snapshot.0,
                            wallet_snapshot.1,
                            wallet_snapshot.2,
                            wallet_snapshot.3,
                            wallet_snapshot.4,
                            wallet_snapshot.5,
                            wallet_snapshot.6,
                        );
                    }
                    Err(err) => {
                        state.update_error(err);
                        state.update_orphans(None, None);
                        state.update_wallet(None, None, None, None, None, None, None);
                    }
                }
            }

            if matches!(
                state.screen,
                Screen::Logs | Screen::Monitor | Screen::Fluxnode
            ) && !state.logs_paused
            {
                let limit = if matches!(state.screen, Screen::Logs) {
                    LOG_SNAPSHOT_LIMIT
                } else {
                    256
                };
                state.update_logs(logging::capture_snapshot(limit));
            }
            if matches!(state.screen, Screen::Wallet)
                && (now >= next_wallet_refresh || state.wallet_force_refresh)
            {
                let keeping_revealed_seed =
                    state.wallet_modal == Some(WalletModal::PqSeed) && state.pq_seed_revealed;
                if keeping_revealed_seed {
                    // Revalidate wallet unlock while seed modal is open: if the wallet
                    // relocked, immediately hide the seed and drop/re-seal the PQ store.
                    let still_unlocked = runtime.as_ref().is_some_and(|rt| {
                        rt.wallet
                            .lock()
                            .ok()
                            .is_some_and(|g| g.require_unlocked_ref().is_ok())
                    });
                    if !still_unlocked {
                        state.reseal_pq_vault_on_lock();
                    }
                } else {
                    state.reload_ssp_vault();
                    if state.wallet_encrypted == Some(true)
                        && state.wallet_unlocked_until.unwrap_or(0) <= unix_seconds()
                        && state
                            .pq_vault
                            .as_ref()
                            .is_some_and(|store| !store.is_sealed())
                    {
                        state.reseal_pq_vault_on_lock();
                    }
                }
                let tip_height = state
                    .last_snapshot
                    .as_ref()
                    .map(|snap| snap.best_block_height);
                if let Some(runtime) = runtime.as_ref() {
                    if state.wallet_mode == WalletMode::PqVault && state.pq_timelock_open {
                        state.pq_timelock_snapshot = crate::tui_features::load_timelock_snapshot(
                            &state.data_dir,
                            Some(runtime.mempool.as_ref()),
                            tip_height.unwrap_or(0),
                            unix_seconds(),
                        );
                        state.pq_timelock_selected = state
                            .pq_timelock_selected
                            .min(state.pq_timelock_snapshot.rows.len().saturating_sub(1));
                    }
                    match refresh_wallet_details(
                        runtime.chainstate.as_ref(),
                        runtime.mempool.as_ref(),
                        runtime.wallet.as_ref(),
                        tip_height,
                    ) {
                        Ok(details) => {
                            state.wallet_transparent = Some(details.transparent_owned);
                            state.wallet_transparent_watchonly =
                                Some(details.transparent_watchonly);
                            state.wallet_sapling_spendable = Some(details.sapling_spendable);
                            state.wallet_sapling_watchonly = Some(details.sapling_watchonly);
                            state.wallet_sapling_scan_height = Some(details.sapling_scan_height);
                            state.wallet_sapling_note_count = Some(details.sapling_note_count);
                            state.update_wallet_addresses(details.addresses);
                            state.wallet_recent_txs = details.recent_txs;
                            state.wallet_tx_move_selection(0);
                            state.wallet_pending_ops = details.pending_ops;
                            state.wallet_utxos = details.utxos;
                            state.wallet_auto_lock_collaterals = details.auto_lock_collaterals;
                            state.wallet_utxo_health = details.utxo_health;
                            state.wallet_utxo_move_selection(0);
                            let valid_keys: BTreeSet<OutPointKey> = state
                                .wallet_utxos
                                .iter()
                                .filter(|row| {
                                    row.lock_reason.is_none()
                                        && row.spendable_keys
                                        && (!row.is_coinbase
                                            || row.confirmations >= COINBASE_MATURITY)
                                })
                                .map(|row| OutPointKey::from_outpoint(&row.outpoint))
                                .collect();
                            state
                                .wallet_selected_inputs
                                .retain(|key| valid_keys.contains(key));
                            state.wallet_detail_error = None;
                            state.ssp_balance_zat = state.ssp_vault.as_ref().and_then(|v| {
                                if v.is_paired_flux() {
                                    crate::rpc::ssp_spendable_balance(
                                        runtime.chainstate.as_ref(),
                                        runtime.mempool.as_ref(),
                                        v,
                                        state.network,
                                    )
                                    .ok()
                                } else {
                                    None
                                }
                            });
                            if crate::rpc::reconcile_pq_vault_pending_spends(
                                runtime.chainstate.as_ref(),
                                runtime.mempool.as_ref(),
                                runtime.wallet.as_ref(),
                                state.network,
                            )
                            .unwrap_or(false)
                            {
                                state.reload_ssp_vault();
                            }
                            let _ = crate::rpc::reconcile_pq_timelock_pending_spends(
                                runtime.chainstate.as_ref(),
                                runtime.mempool.as_ref(),
                                runtime.wallet.as_ref(),
                                state.network,
                            );
                            state.pq_balances = state
                                .pq_vault
                                .as_ref()
                                .and_then(|v| {
                                    crate::rpc::pq_vault_balances(
                                        runtime.chainstate.as_ref(),
                                        runtime.mempool.as_ref(),
                                        &v.vaults,
                                        state.network,
                                    )
                                    .ok()
                                })
                                .unwrap_or_default();
                        }
                        Err(err) => {
                            state.wallet_transparent = None;
                            state.wallet_transparent_watchonly = None;
                            state.wallet_sapling_spendable = None;
                            state.wallet_sapling_watchonly = None;
                            state.wallet_sapling_scan_height = None;
                            state.wallet_sapling_note_count = None;
                            state.wallet_addresses.clear();
                            state.wallet_recent_txs.clear();
                            state.wallet_pending_ops.clear();
                            state.wallet_utxos.clear();
                            state.wallet_utxo_health = UtxoHealthReport::default();
                            state.wallet_detail_error = Some(err);
                        }
                    }
                } else {
                    state.wallet_detail_error = Some(wallet_ops_unavailable(state.is_remote));
                }
                state.wallet_force_refresh = false;
                next_wallet_refresh = now + WALLET_REFRESH_INTERVAL;
            }
            next_sample = now + SAMPLE_INTERVAL;
        }

        if needs_redraw {
            terminal
                .draw(|frame| {
                    draw(
                        frame,
                        &mut state,
                        peer_registry.as_ref(),
                        net_totals.as_ref(),
                    )
                })
                .map_err(|err| err.to_string())?;
            needs_redraw = false;
        }

        let poll_timeout = next_poll_timeout(&state, next_sample, next_splash_frame);
        if event::poll(poll_timeout).map_err(|err| err.to_string())? {
            let event = event::read().map_err(|err| err.to_string())?;
            let wallet_ops = wallet_ops_for(
                &state,
                runtime.as_ref(),
                mempool_flags.as_ref(),
                chain_params.as_ref(),
            );
            let outcome = dispatch_event(event, &mut state, &shutdown_tx, wallet_ops.as_ref())?;
            if outcome.resized {
                terminal.clear().map_err(|err| err.to_string())?;
            }
            if outcome.redraw {
                needs_redraw = true;
            }
            if outcome.quit {
                break;
            }
        }
    }

    terminal.show_cursor().map_err(|err| err.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Attach mode: all HTTP polling happens on a background thread.
// ---------------------------------------------------------------------------------------------

enum RemoteUpdate {
    Stats(Result<StatsSnapshot, String>),
    Peers(Vec<RemotePeerInfo>),
    NetTotals(RemoteNetTotals),
    Logs(Vec<RemoteLogEntry>),
    Mempool(RemoteMempoolSummary),
}

#[derive(Default)]
struct RemotePollFlags {
    stop: AtomicBool,
    want_logs: AtomicBool,
    want_mempool: AtomicBool,
}

/// Background poller for `--tui-attach`. The render/input loop only ever does a non-blocking
/// `try_recv`, so a slow or stalled daemon can delay data but never keystrokes or repaints.
struct RemotePoller {
    flags: Arc<RemotePollFlags>,
    rx: Receiver<RemoteUpdate>,
}

impl RemotePoller {
    fn spawn(endpoint: String) -> Self {
        let flags = Arc::new(RemotePollFlags::default());
        // Bounded: if the UI ever falls behind, stale samples are dropped instead of queued.
        let (tx, rx) = crossbeam_channel::bounded(64);
        let thread_flags = Arc::clone(&flags);
        std::thread::spawn(move || remote_poll_loop(&endpoint, &thread_flags, &tx));
        Self { flags, rx }
    }
}

impl Drop for RemotePoller {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Relaxed);
    }
}

fn remote_poll_loop(
    endpoint: &str,
    flags: &RemotePollFlags,
    tx: &crossbeam_channel::Sender<RemoteUpdate>,
) {
    use crossbeam_channel::TrySendError;

    // Returns `false` once the UI side has gone away.
    let send = |update: RemoteUpdate| -> bool {
        !matches!(tx.try_send(update), Err(TrySendError::Disconnected(_)))
    };
    let mut next_stats = Instant::now();
    let mut next_aux = Instant::now();
    while !flags.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_stats {
            next_stats = now + SAMPLE_INTERVAL;
            if !send(RemoteUpdate::Stats(fetch_remote_json(endpoint, "/stats"))) {
                return;
            }
        }
        if now >= next_aux && !flags.stop.load(Ordering::Relaxed) {
            next_aux = now + Duration::from_secs(2);
            if flags.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(peers) = fetch_remote_json(endpoint, "/peers") {
                if !send(RemoteUpdate::Peers(peers)) {
                    return;
                }
            }
            if flags.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(totals) = fetch_remote_json(endpoint, "/nettotals") {
                if !send(RemoteUpdate::NetTotals(totals)) {
                    return;
                }
            }
            if flags.want_logs.load(Ordering::Relaxed) && !flags.stop.load(Ordering::Relaxed) {
                if let Ok(logs) = fetch_remote_json(endpoint, "/logs") {
                    if !send(RemoteUpdate::Logs(logs)) {
                        return;
                    }
                }
            }
            if flags.want_mempool.load(Ordering::Relaxed) && !flags.stop.load(Ordering::Relaxed) {
                if let Ok(detail) = fetch_remote_json(endpoint, "/mempool") {
                    if !send(RemoteUpdate::Mempool(detail)) {
                        return;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn apply_remote_update(state: &mut TuiState, update: RemoteUpdate) {
    match update {
        RemoteUpdate::Stats(Ok(snapshot)) => state.update_snapshot(snapshot),
        RemoteUpdate::Stats(Err(err)) => state.update_error(err),
        RemoteUpdate::Peers(peers) => state.remote_peers = peers,
        RemoteUpdate::NetTotals(totals) => state.remote_net_totals = Some(totals),
        RemoteUpdate::Logs(logs) => {
            state.remote_logs_supported = true;
            if !state.logs_paused {
                state.set_remote_logs(logs);
            }
        }
        RemoteUpdate::Mempool(detail) => {
            if matches!(state.screen, Screen::Mempool) {
                state.mempool_detail = Some(detail);
            }
        }
    }
}

pub fn run_remote_tui(
    endpoint: String,
    data_dir: PathBuf,
    network: Network,
    start_in_privacy: bool,
) -> Result<(), String> {
    let endpoint = endpoint.trim().to_string();
    if endpoint.is_empty() {
        return Err("missing --tui-attach endpoint".to_string());
    }
    let _ = parse_remote_host_port(&endpoint)?;

    set_color_mode(color_mode_from_env());
    let _guard = TerminalGuard::enter()?;
    let term_backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(term_backend).map_err(|err| err.to_string())?;
    terminal.clear().map_err(|err| err.to_string())?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let peer_registry = PeerRegistry::default();
    let net_totals = NetTotals::default();

    let mut state = TuiState::new();
    state.is_remote = true;
    state.remote_endpoint = Some(endpoint.clone());
    // Attach mode is strictly read-only for wallets and vaults so it never writes unencrypted
    // seeds beside an encrypted daemon wallet or issues direct relay traffic behind a TOR badge.
    state.local_ssp_enabled = false;
    state.data_dir = data_dir;
    state.network = network;
    if start_in_privacy {
        state.set_privacy_mode(true);
    }
    state.startup_status = Some(format!("Attaching to {endpoint}..."));
    set_mouse_capture(state.mouse_capture)?;

    let poller = RemotePoller::spawn(endpoint);
    let mut next_tick = Instant::now();
    let mut next_splash_frame = Instant::now();
    let mut needs_redraw = true;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if tick_housekeeping(&mut state) {
            needs_redraw = true;
        }

        // Tell the poller which optional feeds the current view needs.
        let want_logs = !state.logs_paused
            && (matches!(
                state.screen,
                Screen::Logs | Screen::Monitor | Screen::Fluxnode
            ) || state.remote_logs.is_empty());
        poller.flags.want_logs.store(want_logs, Ordering::Relaxed);
        poller
            .flags
            .want_mempool
            .store(matches!(state.screen, Screen::Mempool), Ordering::Relaxed);

        loop {
            match poller.rx.try_recv() {
                Ok(update) => {
                    if matches!(update, RemoteUpdate::Stats(Ok(_))) {
                        state.startup_status = None;
                    }
                    apply_remote_update(&mut state, update);
                    needs_redraw = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    state.update_error("attach poller stopped".to_string());
                    break;
                }
            }
        }
        if !matches!(state.screen, Screen::Mempool) {
            state.mempool_detail = None;
        }

        let now = Instant::now();
        if state.advance_qr_animation_if_due(now) {
            needs_redraw = true;
        }
        if state.splash_active() && now >= next_splash_frame {
            next_splash_frame = now + SPLASH_FRAME_INTERVAL;
            needs_redraw = true;
        }
        if now >= next_tick {
            next_tick = now + UI_TICK;
        }

        if needs_redraw {
            terminal
                .draw(|frame| draw(frame, &mut state, &peer_registry, &net_totals))
                .map_err(|err| err.to_string())?;
            needs_redraw = false;
        }

        let poll_timeout = next_poll_timeout(&state, next_tick, next_splash_frame);
        if event::poll(poll_timeout).map_err(|err| err.to_string())? {
            let event = event::read().map_err(|err| err.to_string())?;
            let outcome = dispatch_event(event, &mut state, &shutdown_tx, None)?;
            if outcome.resized {
                terminal.clear().map_err(|err| err.to_string())?;
            }
            if outcome.redraw {
                needs_redraw = true;
            }
            if outcome.quit {
                break;
            }
        }
    }

    terminal.show_cursor().map_err(|err| err.to_string())?;
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn is_loopback_endpoint(endpoint: &str) -> bool {
    parse_remote_host_port(endpoint)
        .map(|(host, _)| is_loopback_host(&host))
        .unwrap_or(false)
}

/// Splits an attach endpoint (`host`, `host:port`, `[::1]:port`, or a full `http://host:port/path`
/// URL) into host and port, defaulting to the dashboard port `18080`. Rejects `https://` rather
/// than silently downgrading to plaintext HTTP.
fn parse_remote_host_port(endpoint: &str) -> Result<(String, u16), String> {
    let endpoint = endpoint.trim();
    if endpoint.len() >= 8 && endpoint[..8].eq_ignore_ascii_case("https://") {
        return Err(
            "https:// is not supported for --tui-attach (the dashboard serves plain HTTP; use an SSH tunnel to localhost)"
                .to_string(),
        );
    }
    let endpoint = if endpoint.len() >= 7 && endpoint[..7].eq_ignore_ascii_case("http://") {
        &endpoint[7..]
    } else {
        endpoint
    };
    let authority = endpoint.split('/').next().unwrap_or(endpoint).trim();
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err("invalid --tui-attach endpoint".to_string());
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = rest.split_once(']') else {
            return Err("invalid --tui-attach endpoint".to_string());
        };
        if ipv6.trim().is_empty() {
            return Err("invalid --tui-attach endpoint".to_string());
        }
        let port = if tail.is_empty() {
            DEFAULT_ATTACH_PORT
        } else if let Some(raw_port) = tail.strip_prefix(':') {
            raw_port
                .parse::<u16>()
                .map_err(|_| "invalid --tui-attach port".to_string())?
        } else {
            return Err("invalid --tui-attach endpoint".to_string());
        };
        (format!("[{ipv6}]"), port)
    } else if authority.matches(':').count() > 1 {
        // Bare IPv6 address (e.g. `::1`) without port.
        (format!("[{authority}]"), DEFAULT_ATTACH_PORT)
    } else {
        let (h, p) = authority
            .rsplit_once(':')
            .and_then(|(host, port)| port.parse::<u16>().ok().map(|port| (host, port)))
            .unwrap_or((authority, DEFAULT_ATTACH_PORT));
        (h.to_string(), p)
    };
    if host.trim().is_empty() {
        return Err("invalid --tui-attach endpoint".to_string());
    }
    Ok((host, port))
}

fn decode_http_response_body(raw: &[u8]) -> Result<String, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "invalid http response".to_string())?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| "remote response headers not valid utf-8".to_string())?;
    let body_bytes = &raw[split + 4..];

    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    if status_line.split_whitespace().nth(1) != Some("200") {
        return Err(format!("remote returned '{status_line}'"));
    }

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| "invalid Content-Length header".to_string())?;
                if parsed > REMOTE_MAX_RESPONSE_BYTES {
                    return Err("remote response too large".to_string());
                }
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err("conflicting Content-Length headers".to_string());
                    }
                }
                content_length = Some(parsed);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        }
    }

    let decoded: Vec<u8> = if is_chunked {
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut saw_terminator = false;
        while pos < body_bytes.len() {
            let Some(crlf_rel) = body_bytes[pos..].windows(2).position(|w| w == b"\r\n") else {
                return Err("truncated chunked response header".to_string());
            };
            let size_line = std::str::from_utf8(&body_bytes[pos..pos + crlf_rel])
                .map_err(|_| "invalid chunk size encoding".to_string())?;
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .map_err(|_| "invalid chunk size".to_string())?;
            pos += crlf_rel + 2;
            if chunk_len == 0 {
                if !body_bytes[pos..].starts_with(b"\r\n") {
                    return Err("truncated chunked response trailer".to_string());
                }
                saw_terminator = true;
                break;
            }
            if out.len().saturating_add(chunk_len) > REMOTE_MAX_RESPONSE_BYTES {
                return Err("remote response too large".to_string());
            }
            if pos.saturating_add(chunk_len).saturating_add(2) > body_bytes.len() {
                return Err("truncated chunked response body".to_string());
            }
            out.extend_from_slice(&body_bytes[pos..pos + chunk_len]);
            pos += chunk_len;
            if &body_bytes[pos..pos + 2] != b"\r\n" {
                return Err("malformed chunked response delimiter".to_string());
            }
            pos += 2;
        }
        if !saw_terminator {
            return Err("truncated chunked response (missing final chunk)".to_string());
        }
        out
    } else if let Some(expected) = content_length {
        if body_bytes.len() < expected {
            return Err("truncated remote response (premature EOF)".to_string());
        }
        body_bytes[..expected].to_vec()
    } else {
        body_bytes.to_vec()
    };

    String::from_utf8(decoded).map_err(|_| "remote response not valid utf-8".to_string())
}

fn fetch_remote_json<T: DeserializeOwned>(endpoint: &str, path: &str) -> Result<T, String> {
    let body = fetch_remote_body(endpoint, path)?;
    serde_json::from_str::<T>(&body).map_err(|err| format!("invalid json: {err}"))
}

/// Minimal blocking HTTP/1.1 GET with a 2s connect timeout, 3s socket read/write timeouts, an
/// overall response deadline, strict framing validation, and a response size cap. Only ever
/// called from the poller thread.
fn fetch_remote_body(endpoint: &str, path: &str) -> Result<String, String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err("invalid remote path".to_string());
    }
    let (host, port) = parse_remote_host_port(endpoint)?;
    if crate::configured_p2p_proxy().is_some() && !is_loopback_host(&host) {
        return Err(
            "remote dashboard polling to non-loopback host is disabled in Tor/proxy privacy mode"
                .to_string(),
        );
    }
    let addr_label = format!("{host}:{port}");
    let addrs = addr_label
        .to_socket_addrs()
        .map_err(|err| format!("resolve {addr_label}: {err}"))?;
    let mut stream: Option<TcpStream> = None;
    let mut last_err = "no addresses resolved".to_string();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, REMOTE_CONNECT_TIMEOUT) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(err) => last_err = err.to_string(),
        }
    }
    let mut stream = stream.ok_or_else(|| format!("connect {addr_label}: {last_err}"))?;
    let _ = stream.set_read_timeout(Some(REMOTE_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REMOTE_READ_TIMEOUT));

    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("write request: {err}"))?;

    let deadline = Instant::now() + REMOTE_READ_TIMEOUT * 2;
    let mut response_bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                response_bytes.extend_from_slice(&chunk[..read]);
                if response_bytes.len() > REMOTE_MAX_RESPONSE_BYTES {
                    return Err("remote response too large".to_string());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read response: {err}")),
        }
        if Instant::now() >= deadline {
            return Err("read response: timed out".to_string());
        }
    }

    decode_http_response_body(&response_bytes)
}

struct WalletDetails {
    transparent_owned: WalletBalanceBucket,
    transparent_watchonly: WalletBalanceBucket,
    sapling_spendable: i64,
    sapling_watchonly: i64,
    sapling_scan_height: i32,
    sapling_note_count: usize,
    addresses: Vec<WalletAddressRow>,
    recent_txs: Vec<WalletTxRow>,
    pending_ops: Vec<crate::rpc::AsyncOpSnapshot>,
    utxos: Vec<WalletUtxoDisplayRow>,
    auto_lock_collaterals: bool,
    utxo_health: UtxoHealthReport,
}

fn refresh_wallet_details(
    chainstate: &ChainState<Store>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    tip_height: Option<i32>,
) -> Result<WalletDetails, String> {
    let (
        scripts,
        watch_script_set,
        wallet_network,
        sapling_scan_height,
        sapling_note_count,
        sapling_notes,
        mut addresses,
        coin_control,
    ) = {
        let guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        let scripts = guard
            .all_script_pubkeys_including_watchonly()
            .map_err(|err| err.to_string())?;
        let mut watch_scripts = HashSet::new();
        for script in &scripts {
            if guard.script_pubkey_is_watchonly(script) {
                watch_scripts.insert(script.clone());
            }
        }

        let sapling_scan_height = guard.sapling_scan_height();
        let sapling_note_count = guard.sapling_note_count();
        let wallet_network = guard.network();
        let coin_control = guard.coin_control().clone();
        let mut sapling_notes = Vec::new();
        if guard.has_sapling_keys() {
            for note in guard.sapling_note_map().values() {
                let is_mine = guard
                    .sapling_address_is_mine(&note.address)
                    .map_err(|err| err.to_string())?;
                let ownership = if is_mine {
                    Some(SaplingNoteOwnership::Spendable)
                } else if guard
                    .sapling_address_is_watchonly(&note.address)
                    .map_err(|err| err.to_string())?
                {
                    Some(SaplingNoteOwnership::WatchOnly)
                } else {
                    None
                };
                let Some(ownership) = ownership else {
                    continue;
                };
                sapling_notes.push(SaplingNoteSummary {
                    ownership,
                    value: note.value,
                    height: note.height,
                    nullifier: note.nullifier,
                });
            }
        }

        let mut addresses = Vec::new();
        let transparent = guard
            .transparent_address_infos()
            .map_err(|err| err.to_string())?;
        for TransparentAddressInfo {
            address,
            label,
            is_change,
        } in transparent
        {
            addresses.push(WalletAddressRow {
                kind: if is_change {
                    WalletAddressKind::TransparentChange
                } else {
                    WalletAddressKind::TransparentReceive
                },
                address,
                label,
                transparent_balance: None,
            });
        }
        for script_pubkey in &watch_scripts {
            let Some(address) = script_pubkey_to_address(script_pubkey, wallet_network) else {
                continue;
            };
            let label = guard
                .label_for_script_pubkey(script_pubkey)
                .map(str::to_owned)
                .filter(|value| !value.is_empty());
            addresses.push(WalletAddressRow {
                kind: WalletAddressKind::TransparentWatch,
                address,
                label,
                transparent_balance: None,
            });
        }
        let sapling = guard
            .sapling_address_infos()
            .map_err(|err| err.to_string())?;
        for SaplingAddressInfo {
            address,
            is_watchonly,
        } in sapling
        {
            addresses.push(WalletAddressRow {
                kind: if is_watchonly {
                    WalletAddressKind::SaplingWatch
                } else {
                    WalletAddressKind::Sapling
                },
                address,
                label: None,
                transparent_balance: None,
            });
        }
        addresses.sort_by(|a, b| {
            wallet_address_kind_sort_key(a.kind)
                .cmp(&wallet_address_kind_sort_key(b.kind))
                .then_with(|| a.address.cmp(&b.address))
        });

        (
            scripts,
            watch_scripts,
            wallet_network,
            sapling_scan_height,
            sapling_note_count,
            sapling_notes,
            addresses,
            coin_control,
        )
    };

    let utxos = collect_wallet_utxos(chainstate, mempool, &scripts, true)?;
    let mut owned = WalletBalanceBucket::default();
    let mut watch = WalletBalanceBucket::default();
    let mut balances_by_script: BTreeMap<Vec<u8>, WalletBalanceBucket> = BTreeMap::new();
    for utxo in &utxos {
        let bucket = if watch_script_set.contains(&utxo.script_pubkey) {
            &mut watch
        } else {
            &mut owned
        };
        let per_script_bucket = balances_by_script
            .entry(utxo.script_pubkey.clone())
            .or_default();

        if utxo.confirmations == 0 {
            bucket.unconfirmed = bucket
                .unconfirmed
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            per_script_bucket.unconfirmed = per_script_bucket
                .unconfirmed
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            continue;
        }
        if utxo.is_coinbase && utxo.confirmations < COINBASE_MATURITY {
            bucket.immature = bucket
                .immature
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            per_script_bucket.immature = per_script_bucket
                .immature
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            continue;
        }
        bucket.confirmed = bucket
            .confirmed
            .checked_add(utxo.value)
            .ok_or_else(|| "wallet balance overflow".to_string())?;
        per_script_bucket.confirmed = per_script_bucket
            .confirmed
            .checked_add(utxo.value)
            .ok_or_else(|| "wallet balance overflow".to_string())?;
    }

    for row in &mut addresses {
        if !matches!(
            row.kind,
            WalletAddressKind::TransparentReceive
                | WalletAddressKind::TransparentChange
                | WalletAddressKind::TransparentWatch
        ) {
            continue;
        }
        if let Ok(script) = address_to_script_pubkey(&row.address, wallet_network) {
            row.transparent_balance = balances_by_script.get(&script).cloned();
        }
    }

    if !utxos.is_empty() {
        let txids = utxos
            .iter()
            .map(|utxo| utxo.outpoint.hash)
            .collect::<HashSet<_>>();
        if let Ok(mut guard) = wallet.lock() {
            let _ = guard.record_txids(txids);
        }
    }
    let recent_txs = wallet
        .lock()
        .map_err(|_| "wallet lock poisoned".to_string())?
        .recent_transactions(WALLET_RECENT_TXS)
        .into_iter()
        .map(|(txid, received_at)| WalletTxRow { txid, received_at })
        .collect::<Vec<_>>();

    let best_height = tip_height
        .or_else(|| chainstate.best_block().ok().flatten().map(|tip| tip.height))
        .unwrap_or(0);
    let mut sapling_spendable = 0i64;
    let mut sapling_watchonly = 0i64;
    let mut chain_spend_status: Vec<(SaplingNoteSummary, bool)> =
        Vec::with_capacity(sapling_notes.len());
    for note in sapling_notes {
        let confirmations = best_height.saturating_sub(note.height).saturating_add(1);
        if confirmations < 1 {
            continue;
        }
        let spent = chainstate
            .sapling_nullifier_spent(&note.nullifier)
            .map_err(|err| err.to_string())?;
        chain_spend_status.push((note, spent));
    }
    let mempool_guard = mempool
        .lock()
        .map_err(|_| "mempool lock poisoned".to_string())?;
    for (note, spent_in_chain) in chain_spend_status {
        if spent_in_chain {
            continue;
        }
        if mempool_guard
            .sapling_nullifier_spender(&note.nullifier)
            .is_some()
        {
            continue;
        }
        match note.ownership {
            SaplingNoteOwnership::Spendable => {
                sapling_spendable = sapling_spendable
                    .checked_add(note.value)
                    .ok_or_else(|| "wallet balance overflow".to_string())?;
            }
            SaplingNoteOwnership::WatchOnly => {
                sapling_watchonly = sapling_watchonly
                    .checked_add(note.value)
                    .ok_or_else(|| "wallet balance overflow".to_string())?;
            }
        }
    }

    let mut cc_utxos = Vec::with_capacity(utxos.len());
    let mut display_utxos = Vec::with_capacity(utxos.len());
    for utxo in &utxos {
        let spendable_keys = !watch_script_set.contains(&utxo.script_pubkey);
        let active_fluxnode: Option<ActiveFluxNodeInfo> =
            lookup_active_fluxnode(chainstate, &utxo.outpoint).map_err(|err| err.to_string())?;
        let collateral_kind = classify_collateral(utxo.value, active_fluxnode);
        let lock_reason =
            coin_control.is_locked_with_info(&utxo.outpoint, utxo.value, |_| active_fluxnode);
        let address = script_pubkey_to_address(&utxo.script_pubkey, wallet_network)
            .unwrap_or_else(|| "unknown".to_string());
        cc_utxos.push(CoinControlUtxo {
            outpoint: utxo.outpoint.clone(),
            value: utxo.value,
            confirmations: utxo.confirmations,
            is_coinbase: utxo.is_coinbase,
            address: Some(address.clone()),
            spendable_keys,
            active_fluxnode,
        });
        display_utxos.push(WalletUtxoDisplayRow {
            outpoint: utxo.outpoint.clone(),
            address,
            value_zat: utxo.value,
            confirmations: utxo.confirmations,
            is_coinbase: utxo.is_coinbase,
            spendable_keys,
            collateral_kind,
            lock_reason,
        });
    }
    display_utxos.sort_by(|a, b| {
        b.collateral_kind
            .is_some()
            .cmp(&a.collateral_kind.is_some())
            .then_with(|| b.lock_reason.is_some().cmp(&a.lock_reason.is_some()))
            .then_with(|| b.value_zat.cmp(&a.value_zat))
            .then_with(|| a.outpoint.hash.cmp(&b.outpoint.hash))
            .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
    });
    let utxo_health = coin_control.analyze_fragmentation(&cc_utxos);

    let pending_ops = crate::rpc::tui_async_ops_snapshot(WALLET_PENDING_OPS);

    Ok(WalletDetails {
        transparent_owned: owned,
        transparent_watchonly: watch,
        sapling_spendable,
        sapling_watchonly,
        sapling_scan_height,
        sapling_note_count,
        addresses,
        recent_txs,
        pending_ops,
        utxos: display_utxos,
        auto_lock_collaterals: coin_control.auto_lock_collaterals,
        utxo_health,
    })
}

#[derive(Clone)]
struct WalletUtxoRow {
    outpoint: OutPoint,
    value: i64,
    script_pubkey: Vec<u8>,
    is_coinbase: bool,
    confirmations: i32,
}

fn collect_wallet_utxos(
    chainstate: &ChainState<Store>,
    mempool: &Mutex<Mempool>,
    scripts: &[Vec<u8>],
    include_mempool_outputs: bool,
) -> Result<Vec<WalletUtxoRow>, String> {
    if scripts.is_empty() {
        return Ok(Vec::new());
    }

    let tip = chainstate.best_block().map_err(|err| err.to_string())?;
    let best_height = tip.as_ref().map(|t| t.height).unwrap_or(0);

    let mut seen: HashSet<OutPoint> = HashSet::new();
    let mut out = Vec::new();
    if chainstate.options().index_address {
        for script_pubkey in scripts {
            let outpoints = chainstate
                .address_outpoints(script_pubkey)
                .map_err(|err| err.to_string())?;
            for outpoint in outpoints {
                if !seen.insert(outpoint.clone()) {
                    continue;
                }
                let entry = chainstate
                    .utxo_entry(&outpoint)
                    .map_err(|err| err.to_string())?
                    .ok_or_else(|| "missing utxo entry".to_string())?;
                let height_i32 = i32::try_from(entry.height).unwrap_or(0);
                let confirmations = if best_height >= height_i32 {
                    best_height.saturating_sub(height_i32).saturating_add(1)
                } else {
                    0
                };
                out.push(WalletUtxoRow {
                    outpoint,
                    value: entry.value,
                    script_pubkey: entry.script_pubkey,
                    is_coinbase: entry.is_coinbase,
                    confirmations,
                });
            }
        }
    } else {
        for (outpoint, entry) in
            crate::rpc::confirmed_utxos_without_address_index(chainstate, scripts, tip)?
        {
            if !seen.insert(outpoint.clone()) {
                continue;
            }
            let height_i32 = i32::try_from(entry.height).unwrap_or(0);
            let confirmations = if best_height >= height_i32 {
                best_height.saturating_sub(height_i32).saturating_add(1)
            } else {
                0
            };
            out.push(WalletUtxoRow {
                outpoint,
                value: entry.value,
                script_pubkey: entry.script_pubkey,
                is_coinbase: entry.is_coinbase,
                confirmations,
            });
        }
    }

    let mempool_guard = mempool
        .lock()
        .map_err(|_| "mempool lock poisoned".to_string())?;
    out.retain(|row| !mempool_guard.is_spent(&row.outpoint));

    if include_mempool_outputs {
        for entry in mempool_guard.entries() {
            for (output_index, output) in entry.tx.vout.iter().enumerate() {
                if !scripts
                    .iter()
                    .any(|script| script.as_slice() == output.script_pubkey.as_slice())
                {
                    continue;
                }
                let outpoint = OutPoint {
                    hash: entry.txid,
                    index: output_index as u32,
                };
                if mempool_guard.is_spent(&outpoint) {
                    continue;
                }
                if !seen.insert(outpoint.clone()) {
                    continue;
                }
                out.push(WalletUtxoRow {
                    outpoint,
                    value: output.value,
                    script_pubkey: output.script_pubkey.clone(),
                    is_coinbase: false,
                    confirmations: 0,
                });
            }
        }
    }
    Ok(out)
}

struct InProcessWalletOps<'a> {
    chainstate: &'a ChainState<Store>,
    mempool: &'a Mutex<Mempool>,
    mempool_policy: &'a MempoolPolicy,
    mempool_metrics: &'a MempoolMetrics,
    fee_estimator: &'a Mutex<FeeEstimator>,
    tx_confirm_target: u32,
    mempool_flags: &'a ValidationFlags,
    wallet: &'a Mutex<Wallet>,
    chain_params: &'a ChainParams,
    tx_announce: &'a broadcast::Sender<Hash256>,
}

fn wallet_ops_unavailable(is_remote: bool) -> String {
    if is_remote {
        "Remote attach mode: wallet unavailable.".to_string()
    } else {
        "Wallet is initializing (loading shielded params)...".to_string()
    }
}

fn wallet_send_unavailable(is_remote: bool) -> String {
    if is_remote {
        "Remote attach mode: wallet send unavailable.".to_string()
    } else {
        "Wallet send unavailable until shielded params finish loading.".to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// Keyboard, paste, and pointer input
// ---------------------------------------------------------------------------------------------

fn is_ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_ctrl_char(key: &KeyEvent, ch: char) -> bool {
    is_ctrl(key) && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))
}

/// Applies an editing key to the focused text field. Printable keys (including `q` and `f`) are
/// always inserted; chords with Ctrl / Alt never are. Returns `true` when the key was consumed.
fn edit_focused_input(key: KeyEvent, state: &mut TuiState) -> bool {
    let chord = key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let ctrl_u = is_ctrl_char(&key, 'u');
    let ctrl_w = is_ctrl_char(&key, 'w');
    let Some((kind, buf)) = state.focused_input() else {
        return false;
    };
    match key.code {
        KeyCode::Backspace => {
            buf.pop();
            true
        }
        KeyCode::Char(_) if ctrl_u => {
            if kind == InputKind::Seed {
                buf.zeroize();
            } else {
                buf.clear();
            }
            true
        }
        KeyCode::Char(_) if ctrl_w => {
            let trimmed = buf.trim_end().len();
            buf.truncate(trimmed);
            let cut = buf.rfind(' ').map(|idx| idx + 1).unwrap_or(0);
            buf.truncate(cut);
            true
        }
        KeyCode::Char(ch) if !chord => {
            input_push_char(kind, buf, ch);
            true
        }
        _ => false,
    }
}

/// Bracketed paste: the whole payload goes to the focused text field, sanitized to a single
/// line. Ambiguous pasted amounts (e.g. `"1,50"`) are rejected outright without mutating the
/// field. With no field focused it is dropped; pasted text is never replayed as hotkeys.
fn handle_paste(text: &str, state: &mut TuiState) -> bool {
    let layer = state.layer();
    let result = {
        let Some((kind, buf)) = state.focused_input() else {
            return false;
        };
        input_paste_checked(kind, buf, text)
    };
    match result {
        Ok(inserted) => {
            if layer == Layer::Palette {
                state.command_selected = 0;
            }
            inserted > 0
        }
        Err(err) => {
            state.toast(ToastTone::Error, err.clone());
            if matches!(layer, Layer::Wallet(_)) {
                state.wallet_status = Some(err);
            }
            true
        }
    }
}

fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    // Ctrl+C is the single global chord: graceful exit from every layer and every modal.
    if is_ctrl_char(&key, 'c') {
        return ctrl_c_exit(state, shutdown_tx);
    }
    // Each non-base layer consumes every key it receives, so a keystroke meant for a modal can
    // never reach the tab underneath (or the node's quit handler).
    match state.layer() {
        Layer::Palette => handle_palette_key(key, state, shutdown_tx, wallet_ops),
        Layer::Wallet(modal) => {
            handle_wallet_modal_key(modal, key, state, wallet_ops);
            Ok(false)
        }
        Layer::Qr => {
            handle_qr_key(key, state);
            Ok(false)
        }
        Layer::Setup => {
            handle_setup_key(key, state, wallet_ops);
            Ok(false)
        }
        Layer::Help => {
            handle_help_key(key, state);
            Ok(false)
        }
        Layer::Base => handle_base_key(key, state, shutdown_tx, wallet_ops),
    }
}

fn handle_palette_key(
    key: KeyEvent,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    let count = command_suggestions(&state.command_input).len();
    let last = count.saturating_sub(1);
    match key.code {
        KeyCode::Esc => state.close_palette(),
        KeyCode::Enter => return run_palette_selection(state, None, shutdown_tx, wallet_ops),
        KeyCode::Up => state.command_selected = state.command_selected.min(last).saturating_sub(1),
        KeyCode::Down => state.command_selected = (state.command_selected + 1).min(last),
        KeyCode::PageUp => {
            state.command_selected = state.command_selected.min(last).saturating_sub(5);
        }
        KeyCode::PageDown => state.command_selected = (state.command_selected + 5).min(last),
        KeyCode::Home => state.command_selected = 0,
        KeyCode::End => state.command_selected = last,
        KeyCode::Tab => {
            if count > 0 {
                state.command_selected = (state.command_selected.min(last) + 1) % count;
            }
        }
        KeyCode::BackTab => {
            if count > 0 {
                state.command_selected = (state.command_selected.min(last) + count - 1) % count;
            }
        }
        KeyCode::Backspace if state.command_input.is_empty() => state.close_palette(),
        _ => {
            if is_ctrl_char(&key, 'k') {
                state.close_palette();
            } else if edit_focused_input(key, state) {
                state.command_selected = 0;
            }
        }
    }
    Ok(false)
}

fn handle_wallet_modal_key(
    modal: WalletModal,
    key: KeyEvent,
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) {
    if modal == WalletModal::ConfirmCollateralUnlock {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                tui_wallet_confirm_unlock_collateral(state, wallet_ops);
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                state.close_top_layer();
            }
            _ => {}
        }
        return;
    }

    if modal == WalletModal::PqSeed {
        match key.code {
            KeyCode::Esc => {
                if state.pq_seed_confirm_rotate {
                    state.pq_seed_confirm_rotate = false;
                } else {
                    state.close_top_layer();
                }
            }
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                modal_submit(state, wallet_ops);
            }
            KeyCode::Char('h') | KeyCode::Char('H') => {
                state.pq_seed_revealed = false;
                state.pq_seed_confirm_rotate = false;
                state.reseal_pq_vault_if_encrypted();
            }
            KeyCode::Char('g') | KeyCode::Char('G') if state.pq_seed_revealed => {
                state.pq_seed_confirm_rotate = true;
            }
            _ => {}
        }
        return;
    }

    if modal == WalletModal::PqSweep && state.pq_sweep_form.stage == PqSweepStage::Review {
        match key.code {
            // Only an explicit `y` (or the Confirm pill) broadcasts.
            KeyCode::Char('y') | KeyCode::Char('Y') => pq_sweep_confirm(state, wallet_ops),
            KeyCode::Enter => modal_submit(state, wallet_ops),
            KeyCode::Esc
            | KeyCode::Backspace
            | KeyCode::Char('n')
            | KeyCode::Char('N')
            | KeyCode::Char('b')
            | KeyCode::Char('B') => state.pq_sweep_form.stage = PqSweepStage::Edit,
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Esc => state.close_top_layer(),
        KeyCode::Enter => modal_submit(state, wallet_ops),
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => modal_cycle_focus(state),
        _ => {
            if is_ctrl_char(&key, 'f') {
                modal_toggle_option(state);
            } else {
                edit_focused_input(key, state);
            }
        }
    }
}

fn handle_qr_key(key: KeyEvent, state: &mut TuiState) {
    match key.code {
        KeyCode::Esc | KeyCode::Enter => state.close_qr_popup(),
        KeyCode::Char('P') => state.toggle_privacy_mode(),
        KeyCode::Char(' ') => state.qr_toggle_pause(),
        KeyCode::Left => state.qr_step_frame(-1),
        KeyCode::Right => state.qr_step_frame(1),
        KeyCode::Char('c') | KeyCode::Char('C') => {
            if let Some((label, payload)) = state.qr_copy_payload() {
                copy_feedback(state, &payload, &label);
            }
        }
        KeyCode::Char('o') | KeyCode::Char('O') if state.qr_frames.len() <= 1 => {
            if let Some((_, payload)) = state.qr_frozen.clone() {
                if is_transparent_address(&payload) {
                    explorer_feedback(state, &explorer_address_url(&payload));
                }
            }
        }
        _ => {}
    }
}

fn handle_help_key(key: KeyEvent, state: &mut TuiState) {
    match key.code {
        KeyCode::Esc
        | KeyCode::Enter
        | KeyCode::F(1)
        | KeyCode::Char('?')
        | KeyCode::Char('h')
        | KeyCode::Char('q') => state.help_open = false,
        KeyCode::Up => state.help_scroll = state.help_scroll.saturating_sub(1),
        KeyCode::Down => state.help_scroll = state.help_scroll.saturating_add(1),
        KeyCode::PageUp => state.help_scroll = state.help_scroll.saturating_sub(8),
        KeyCode::PageDown | KeyCode::Char(' ') => {
            state.help_scroll = state.help_scroll.saturating_add(8);
        }
        KeyCode::Home => state.help_scroll = 0,
        KeyCode::End => state.help_scroll = usize::MAX,
        _ => {}
    }
}

fn handle_setup_key(
    key: KeyEvent,
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) {
    let confirming_delete = state
        .setup
        .as_ref()
        .is_some_and(|setup| setup.delete_confirm.is_some());
    if confirming_delete {
        // Typed confirmation owns the keyboard: every printable key is text, nothing is a hotkey.
        match key.code {
            KeyCode::Esc => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.cancel_delete();
                }
            }
            KeyCode::Enter => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.confirm_delete();
                }
            }
            _ => {
                edit_focused_input(key, state);
            }
        }
        return;
    }

    let action = match key.code {
        KeyCode::Esc | KeyCode::F(2) | KeyCode::Char('s') => {
            state.close_top_layer();
            return;
        }
        KeyCode::Up => {
            if let Some(setup) = state.setup.as_mut() {
                setup.move_data_set(-1);
            }
            return;
        }
        KeyCode::Down => {
            if let Some(setup) = state.setup.as_mut() {
                setup.move_data_set(1);
            }
            return;
        }
        KeyCode::Char('n') => {
            if let Some(setup) = state.setup.as_mut() {
                setup.cycle_network();
            }
            return;
        }
        KeyCode::Char('p') => {
            if let Some(setup) = state.setup.as_mut() {
                setup.cycle_profile();
            }
            return;
        }
        KeyCode::Char('P') => {
            state.toggle_privacy_mode();
            return;
        }
        KeyCode::Char('t') => {
            if let Some(setup) = state.setup.as_mut() {
                setup.toggle_tor();
            }
            spawn_tor_probe(state);
            return;
        }
        KeyCode::Char('o') => {
            if let Some(setup) = state.setup.as_mut() {
                setup.toggle_tor_listen();
            }
            return;
        }
        KeyCode::Char('f') => {
            if let Some(setup) = state.setup.as_mut() {
                setup.toggle_block_filter_index();
            }
            return;
        }
        KeyCode::Enter => UiButtonAction::SetupApply,
        KeyCode::Char('r') => UiButtonAction::SetupRescan,
        KeyCode::Char('d') => UiButtonAction::SetupDelete,
        KeyCode::Char('b') => UiButtonAction::SetupBackupWallet,
        KeyCode::Char('N') => UiButtonAction::SetupNewDataSet,
        KeyCode::Char('l') => UiButtonAction::SetupLeadToggle,
        KeyCode::Char('[') => UiButtonAction::SetupLeadDec,
        KeyCode::Char(']') => UiButtonAction::SetupLeadInc,
        KeyCode::Char('g') => UiButtonAction::SetupRegenAuth,
        KeyCode::Char('v') => UiButtonAction::SetupTogglePass,
        KeyCode::Char('w') => UiButtonAction::SetupWrite,
        // Every other key is swallowed while Setup is open.
        _ => return,
    };
    run_setup_action(action, state, wallet_ops);
}

/// Setup actions never quit the TUI, so they do not need the shutdown channel.
fn run_setup_action(
    action: UiButtonAction,
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) {
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    if let Err(err) = execute_ui_button(action, state, &shutdown_tx, wallet_ops) {
        if let Some(setup) = state.setup.as_mut() {
            setup.status = Some(format!("Error: {err}"));
        }
    }
}

fn prompt_quit(state: &mut TuiState, shutdown_tx: &watch::Sender<bool>) -> bool {
    if state.is_remote {
        let _ = shutdown_tx.send(true);
        return true;
    }
    state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
    false
}

fn handle_base_key(
    key: KeyEvent,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    // Live log search owns the keyboard while its input is open.
    if state.logs_search_active && state.screen == Screen::Logs {
        match key.code {
            KeyCode::Esc => {
                state.logs_search_active = false;
                state.logs_search.clear();
            }
            KeyCode::Enter => state.logs_search_active = false,
            KeyCode::Up => state.logs_scroll_by(-1),
            KeyCode::Down => state.logs_scroll_by(1),
            KeyCode::PageUp => state.logs_scroll_by(-(state.logs_view_rows.max(2) as isize - 1)),
            KeyCode::PageDown => state.logs_scroll_by(state.logs_view_rows.max(2) as isize - 1),
            _ => {
                edit_focused_input(key, state);
            }
        }
        return Ok(false);
    }

    if state.quit_confirm_active() {
        return Ok(match key.code {
            KeyCode::Char('q') | KeyCode::Char('y') | KeyCode::Enter => {
                state.confirm_quit_until = None;
                let _ = shutdown_tx.send(true);
                true
            }
            _ => {
                state.confirm_quit_until = None;
                state.toast(ToastTone::Info, "Quit cancelled");
                false
            }
        });
    }

    if is_ctrl_char(&key, 'k') {
        state.open_palette();
        return Ok(false);
    }
    if is_ctrl(&key) || key.modifiers.contains(KeyModifiers::ALT) {
        return Ok(false);
    }

    let on_wallet = state.screen == Screen::Wallet;
    let page = |rows: usize| rows.max(2) as isize - 1;
    match key.code {
        KeyCode::Esc => {
            if state.screen == Screen::Logs && !state.logs_search.is_empty() {
                state.logs_search.clear();
            } else if state.screen != Screen::Monitor {
                state.set_screen(Screen::Monitor);
            } else {
                return Ok(prompt_quit(state, shutdown_tx));
            }
        }
        KeyCode::Char('q') => return Ok(prompt_quit(state, shutdown_tx)),
        KeyCode::Char('/') => {
            if state.screen == Screen::Logs {
                state.open_logs_search();
            } else {
                state.open_palette();
            }
        }
        KeyCode::Char(':') => state.open_palette(),
        KeyCode::Char('?') | KeyCode::Char('h') | KeyCode::F(1) => state.toggle_help(),
        KeyCode::F(2) => state.toggle_setup(),
        KeyCode::Char('s') => match state.screen {
            Screen::Peers => state.cycle_peers_sort(),
            Screen::Mempool => state.cycle_pool_sort(),
            _ => state.toggle_setup(),
        },
        KeyCode::Char('S') => match state.screen {
            Screen::Peers => state.peers_sort_desc = !state.peers_sort_desc,
            Screen::Mempool => {
                state.pool_sort_desc = !state.pool_sort_desc;
                state.sort_mempool_rows();
            }
            Screen::Wallet if state.wallet_mode == WalletMode::PqVault => {
                tui_pq_open_seed_modal(state, wallet_ops);
            }
            Screen::Wallet
                if state.wallet_mode == WalletMode::Standard && state.wallet_coin_control_open =>
            {
                open_send_modal(state);
            }
            _ => {}
        },
        KeyCode::Char('A') => {
            if on_wallet
                && state.wallet_mode == WalletMode::Standard
                && state.wallet_coin_control_open
            {
                tui_wallet_toggle_auto_lock(state, wallet_ops);
            }
        }
        KeyCode::Char('C') => {
            if on_wallet
                && state.wallet_mode == WalletMode::Standard
                && state.wallet_coin_control_open
                && !state.wallet_selected_inputs.is_empty()
            {
                state.wallet_selected_inputs.clear();
                state.toast(ToastTone::Info, "Cleared selected UTXOs");
            }
        }
        KeyCode::Tab | KeyCode::Right => state.cycle_screen(),
        KeyCode::BackTab | KeyCode::Left => state.cycle_screen_reverse(),
        KeyCode::Char('a') => state.toggle_advanced(),
        KeyCode::Char('b') => state.toggle_rail(),
        KeyCode::Char('P') => state.toggle_privacy_mode(),
        KeyCode::Char('f') => {
            if state.screen == Screen::Logs {
                state.cycle_logs_min_level();
            }
        }
        KeyCode::Char(' ') => match state.screen {
            Screen::Logs => state.toggle_logs_pause(),
            Screen::Wallet
                if state.wallet_mode == WalletMode::Standard && state.wallet_coin_control_open =>
            {
                tui_wallet_toggle_utxo_lock(state, wallet_ops);
            }
            _ => {}
        },
        KeyCode::Char('c') => match state.screen {
            Screen::Logs => state.clear_logs(),
            Screen::Wallet => {
                if state.wallet_mode == WalletMode::Standard && state.wallet_coin_control_open {
                    if let Some(row) = state.wallet_utxos.get(state.wallet_utxo_selected) {
                        let outpoint = format!(
                            "{}:{}",
                            stats::hash256_to_hex(&row.outpoint.hash),
                            row.outpoint.index
                        );
                        copy_feedback(state, &outpoint, "OutPoint");
                    }
                } else if state.wallet_mode == WalletMode::Standard
                    && state.wallet_pane == WalletPane::Transactions
                {
                    if let Some(entry) = state.wallet_recent_txs.get(state.wallet_tx_selected) {
                        let txid = stats::hash256_to_hex(&entry.txid);
                        copy_feedback(state, &txid, "Txid");
                    }
                } else if let Some((label, payload)) = state.active_wallet_qr_payload() {
                    copy_feedback(state, &payload, &label);
                }
            }
            _ => {}
        },
        KeyCode::Char('[') if on_wallet => state.set_wallet_mode(state.wallet_mode.prev()),
        KeyCode::Char(']') if on_wallet => state.set_wallet_mode(state.wallet_mode.next()),
        KeyCode::Char('r') => {
            if on_wallet && state.wallet_mode == WalletMode::SspMultisig {
                tui_ssp_toggle_relay(state, wallet_ops);
            }
        }
        KeyCode::Char('v') if on_wallet && state.wallet_mode == WalletMode::SspMultisig => {
            state.toggle_ssp_pairing_qr_revealed();
        }
        KeyCode::Char('V')
            if on_wallet
                && state.wallet_mode == WalletMode::SspMultisig
                && state.ssp_vault.as_ref().is_some_and(|v| {
                    (v.is_paired_identity() && !v.wk_identity_confirmed)
                        || v.is_awaiting_flux_confirmation()
                }) =>
        {
            tui_ssp_confirm_fingerprint(state, wallet_ops);
        }
        KeyCode::Char('X')
            if on_wallet
                && state.wallet_mode == WalletMode::SspMultisig
                && state.ssp_vault.as_ref().is_some_and(|v| {
                    (v.is_paired_identity() && !v.wk_identity_confirmed)
                        || v.is_awaiting_flux_confirmation()
                }) =>
        {
            tui_ssp_reject_fingerprint(state, wallet_ops);
        }
        KeyCode::Char('k') => {
            if on_wallet && state.wallet_mode == WalletMode::SspMultisig {
                tui_ssp_cycle_qr(state);
            } else if on_wallet && state.wallet_mode == WalletMode::PqVault {
                state.pq_timelock_open = !state.pq_timelock_open;
                state.wallet_force_refresh = true;
                if state.pq_timelock_open {
                    let tip = state
                        .last_snapshot
                        .as_ref()
                        .map(|s| s.best_block_height)
                        .unwrap_or(0);
                    state.pq_timelock_snapshot = crate::tui_features::load_timelock_snapshot(
                        &state.data_dir,
                        wallet_ops.map(|ops| ops.mempool),
                        tip,
                        unix_seconds(),
                    );
                }
            }
        }
        KeyCode::Char('m') if on_wallet || state.screen == Screen::Mempool => {
            open_tx_simulate_modal(state);
        }
        KeyCode::Enter => {
            if on_wallet {
                state.toggle_qr_popup();
            }
        }
        KeyCode::Char('o') => {
            if on_wallet {
                if state.wallet_mode == WalletMode::Standard && state.wallet_coin_control_open {
                    if let Some(row) = state.wallet_utxos.get(state.wallet_utxo_selected) {
                        let txid = stats::hash256_to_hex(&row.outpoint.hash);
                        explorer_feedback(state, &explorer_tx_url(&txid));
                    }
                } else if state.wallet_mode == WalletMode::Standard
                    && state.wallet_pane == WalletPane::Transactions
                {
                    if let Some(entry) = state.wallet_recent_txs.get(state.wallet_tx_selected) {
                        let txid = stats::hash256_to_hex(&entry.txid);
                        explorer_feedback(state, &explorer_tx_url(&txid));
                    }
                } else if let Some((_, payload)) = state
                    .active_wallet_qr_payload()
                    .filter(|(_, payload)| is_transparent_address(payload))
                {
                    explorer_feedback(state, &explorer_address_url(&payload));
                }
            }
        }
        KeyCode::Char('x') => {
            if on_wallet {
                match state.wallet_mode {
                    WalletMode::Standard if state.wallet_coin_control_open => {
                        tui_wallet_toggle_utxo_select(state);
                    }
                    WalletMode::Standard => open_send_modal(state),
                    WalletMode::SspMultisig => tui_ssp_open_send_modal(state),
                    WalletMode::PqVault => tui_pq_open_sweep_modal(state),
                }
            }
        }
        KeyCode::Char('z') | KeyCode::Delete => {
            if on_wallet && state.wallet_mode == WalletMode::PqVault {
                tui_pq_toggle_archive(state, wallet_ops);
            }
        }
        KeyCode::Char('u') => {
            if on_wallet {
                match state.wallet_mode {
                    WalletMode::Standard => state.toggle_wallet_coin_control(),
                    WalletMode::PqVault => toggle_pq_show_archived(state),
                    WalletMode::SspMultisig => {}
                }
            }
        }
        // Watch-only import exists in the Standard (t/z) wallet only.
        KeyCode::Char('i') => {
            if on_wallet && state.wallet_mode == WalletMode::Standard {
                open_watch_modal(state);
            }
        }
        KeyCode::Char('n') => {
            if on_wallet {
                match state.wallet_mode {
                    WalletMode::Standard => tui_wallet_new_transparent(state, wallet_ops)?,
                    WalletMode::SspMultisig => tui_ssp_init_or_new_addr(state, wallet_ops),
                    WalletMode::PqVault => tui_pq_create_single(state, wallet_ops),
                }
            }
        }
        KeyCode::Char('N') => {
            if on_wallet {
                match state.wallet_mode {
                    WalletMode::Standard => tui_wallet_new_sapling(state, wallet_ops)?,
                    WalletMode::SspMultisig => tui_ssp_poll_relay(state, wallet_ops),
                    WalletMode::PqVault => tui_pq_create_multisig(state, wallet_ops),
                }
            }
        }
        KeyCode::Char('R') => {
            if on_wallet && state.wallet_mode == WalletMode::PqVault {
                tui_pq_open_recover_modal(state);
            }
        }
        KeyCode::Char('T') => {
            if on_wallet && state.wallet_mode == WalletMode::Standard {
                state.wallet_pane = match state.wallet_pane {
                    WalletPane::Addresses => WalletPane::Transactions,
                    WalletPane::Transactions => WalletPane::Addresses,
                };
            }
        }
        KeyCode::Up => match state.screen {
            Screen::Logs => state.logs_scroll_by(-1),
            Screen::Peers => state.peers_table.select_previous(),
            Screen::Mempool => state.pool_table.select_previous(),
            Screen::Wallet => state.wallet_move_focused(-1),
            _ => {}
        },
        KeyCode::Down => match state.screen {
            Screen::Logs => state.logs_scroll_by(1),
            Screen::Peers => state.peers_table.select_next(),
            Screen::Mempool => state.pool_table.select_next(),
            Screen::Wallet => state.wallet_move_focused(1),
            _ => {}
        },
        KeyCode::PageUp => match state.screen {
            Screen::Logs => state.logs_scroll_by(-page(state.logs_view_rows)),
            Screen::Peers => {
                let rows = page(state.peers_view_rows) as u16;
                state.peers_table.scroll_up_by(rows);
            }
            Screen::Mempool => {
                let rows = page(state.pool_view_rows) as u16;
                state.pool_table.scroll_up_by(rows);
            }
            Screen::Wallet => state.wallet_move_focused(-page(state.wallet_view_rows)),
            _ => {}
        },
        KeyCode::PageDown => match state.screen {
            Screen::Logs => state.logs_scroll_by(page(state.logs_view_rows)),
            Screen::Peers => {
                let rows = page(state.peers_view_rows) as u16;
                state.peers_table.scroll_down_by(rows);
            }
            Screen::Mempool => {
                let rows = page(state.pool_view_rows) as u16;
                state.pool_table.scroll_down_by(rows);
            }
            Screen::Wallet => state.wallet_move_focused(page(state.wallet_view_rows)),
            _ => {}
        },
        KeyCode::Home => match state.screen {
            Screen::Logs => {
                state.logs_follow = false;
                state.logs_scroll = 0;
            }
            Screen::Peers => state.peers_table.select_first(),
            Screen::Mempool => state.pool_table.select_first(),
            Screen::Wallet => state.wallet_move_focused(isize::MIN / 2),
            _ => {}
        },
        KeyCode::End => match state.screen {
            Screen::Logs => {
                state.logs_paused = false;
                state.logs_follow = true;
            }
            Screen::Peers => state.peers_table.select_last(),
            Screen::Mempool => state.pool_table.select_last(),
            Screen::Wallet => state.wallet_move_focused(isize::MAX / 2),
            _ => {}
        },
        KeyCode::Char('m') | KeyCode::Char('1') => state.set_screen(Screen::Monitor),
        KeyCode::Char('v') | KeyCode::Char('2') => state.set_screen(Screen::Fluxnode),
        KeyCode::Char('p') | KeyCode::Char('3') => state.set_screen(Screen::Peers),
        KeyCode::Char('d') | KeyCode::Char('4') => state.set_screen(Screen::Db),
        KeyCode::Char('t') | KeyCode::Char('5') => state.set_screen(Screen::Mempool),
        KeyCode::Char('w') | KeyCode::Char('6') => state.set_screen(Screen::Wallet),
        KeyCode::Char('l') | KeyCode::Char('7') => state.set_screen(Screen::Logs),
        KeyCode::Char('8') => state.set_screen(Screen::Stats),
        _ => {}
    }
    Ok(false)
}

/// Whether a right-click / Ctrl+click on this action should open the explorer.
fn action_supports_link(action: UiButtonAction) -> bool {
    matches!(
        action,
        UiButtonAction::WalletSelectAddress(_)
            | UiButtonAction::WalletSelectTx(_)
            | UiButtonAction::WalletSelectUtxo(_)
            | UiButtonAction::SspSelectAddress(_)
            | UiButtonAction::PqSelectVault(_)
            | UiButtonAction::PoolSelect(_)
            | UiButtonAction::QrCopy
    )
}

fn apply_scroll(state: &mut TuiState, target: ScrollTarget, up: bool) {
    let step: isize = if up { -1 } else { 1 };
    match target {
        ScrollTarget::Logs => state.logs_scroll_by(step * MOUSE_WHEEL_STEP as isize),
        ScrollTarget::Peers => {
            if up {
                state.peers_table.select_previous();
            } else {
                state.peers_table.select_next();
            }
        }
        ScrollTarget::Pool => {
            if up {
                state.pool_table.select_previous();
            } else {
                state.pool_table.select_next();
            }
        }
        ScrollTarget::WalletAddresses => state.wallet_move_selection(step),
        ScrollTarget::WalletTxs => state.wallet_tx_move_selection(step),
        ScrollTarget::WalletUtxos => state.wallet_utxo_move_selection(step),
        ScrollTarget::SspAddresses => state.ssp_move_selection(step),
        ScrollTarget::PqVaults => state.pq_move_selection(step),
        ScrollTarget::SetupDataSets => {
            if let Some(setup) = state.setup.as_mut() {
                setup.move_data_set(step as i32);
            }
        }
        ScrollTarget::Palette => {
            let last = command_suggestions(&state.command_input)
                .len()
                .saturating_sub(1);
            state.command_selected = if up {
                state.command_selected.min(last).saturating_sub(1)
            } else {
                (state.command_selected + 1).min(last)
            };
        }
        ScrollTarget::Help => {
            state.help_scroll = if up {
                state.help_scroll.saturating_sub(MOUSE_WHEEL_STEP)
            } else {
                state.help_scroll.saturating_add(MOUSE_WHEEL_STEP)
            };
        }
    }
}

/// Pointer input. Everything is resolved through the frame hit map built by the last render:
/// with a modal open, only the modal's own hit-boxes and wheel zones exist, so clicks and wheel
/// ticks are consumed by the modal layer and can never act on the tab behind it.
fn handle_mouse(
    event: MouseEvent,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    if !state.mouse_capture {
        return Ok(false);
    }
    let (col, row) = (event.column, event.row);

    match event.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let up = matches!(event.kind, MouseEventKind::ScrollUp);
            if let Some(target) = state.hit.scroll_target_at(col, row) {
                apply_scroll(state, target, up);
            }
            Ok(false)
        }
        MouseEventKind::Down(button @ (MouseButton::Left | MouseButton::Right)) => {
            let right = button == MouseButton::Right;
            let link_click = right || event.modifiers.contains(KeyModifiers::CONTROL);

            if let Some(modal) = state.hit.modal {
                if !rect_contains(modal, col, row) {
                    // A click on the dimmed backdrop is always swallowed; informational
                    // overlays additionally close on it.
                    if !right && state.hit.dismiss_on_backdrop {
                        state.close_top_layer();
                    }
                    return Ok(false);
                }
            }

            let Some(action) = state.hit.action_at(col, row) else {
                return Ok(false);
            };
            if right && !action_supports_link(action) {
                return Ok(false);
            }
            if matches!(action, UiButtonAction::WalletSelectAddress(_)) {
                state.wallet_pane = WalletPane::Addresses;
            }
            execute_ui_click(action, link_click, state, shutdown_tx, wallet_ops)
        }
        _ => Ok(false),
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: shell
// ---------------------------------------------------------------------------------------------

type Frame<'a, 'b> = &'a mut ratatui::Frame<'b>;

struct ShellLayout {
    header: Rect,
    main: Rect,
    rail: Option<Rect>,
    footer: Rect,
}

/// Three-breakpoint shell: a one-row header, the active tab, an optional telemetry rail on the
/// right, and a one-row footer. The rail is hidden by default on compact terminals (`b` toggles
/// it everywhere) and widens on widescreen terminals.
fn shell_layout(state: &TuiState, area: Rect) -> ShellLayout {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    let rail_width: u16 = match breakpoint_for(area.width) {
        Breakpoint::Compact => 30,
        Breakpoint::Standard => 34,
        Breakpoint::Wide => 44,
    };
    if state.rail_visible() && area.width >= rail_width + 34 {
        let [main, _gutter, rail] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(rail_width),
        ])
        .areas(body);
        ShellLayout {
            header,
            main,
            rail: Some(rail),
            footer,
        }
    } else {
        ShellLayout {
            header,
            main: body,
            rail: None,
            footer,
        }
    }
}

fn centered_fixed(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn dim_channel(value: u8, factor: f32) -> u8 {
    (f32::from(value) * factor).round().clamp(0.0, 255.0) as u8
}

/// Scrim: mutes everything already painted so the modal above reads as a separate layer.
/// Truecolor darkens each cell in place; 256-color flattens to two dim tones; `NO_COLOR` uses the
/// terminal's DIM attribute.
fn dim_backdrop(frame: Frame<'_, '_>, area: Rect) {
    let mode = color_mode();
    let theme = th();
    let buf = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            match mode {
                ColorMode::TrueColor => {
                    cell.fg = match cell.fg {
                        Color::Rgb(r, g, b) => Color::Rgb(
                            dim_channel(r, 0.42),
                            dim_channel(g, 0.42),
                            dim_channel(b, 0.42),
                        ),
                        _ => theme.scrim_fg,
                    };
                    cell.bg = match cell.bg {
                        Color::Rgb(r, g, b) => Color::Rgb(
                            dim_channel(r, 0.55),
                            dim_channel(g, 0.55),
                            dim_channel(b, 0.55),
                        ),
                        _ => theme.scrim_bg,
                    };
                }
                ColorMode::Ansi256 => {
                    cell.fg = theme.scrim_fg;
                    cell.bg = theme.scrim_bg;
                }
                ColorMode::Mono => {}
            }
            cell.modifier.remove(Modifier::BOLD | Modifier::REVERSED);
            cell.modifier.insert(Modifier::DIM);
        }
    }
}

/// Starts a modal layer and returns its inner content area.
///
/// Order matters: the backdrop is dimmed, then the frame hit map is reset so that no hit-box or
/// wheel zone of the background survives, and only then is the modal painted and its own
/// controls registered.
fn begin_modal(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    title: &str,
    accent: Color,
    width: u16,
    height: u16,
    dismiss_on_backdrop: bool,
) -> Rect {
    let area = frame.area();
    dim_backdrop(frame, area);
    let rect = centered_fixed(width, height, area);
    state.hit.begin_modal(rect, dismiss_on_backdrop);
    frame.render_widget(Clear, rect);
    let block = modal_block(title, accent);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    inner
}

fn render_lines(frame: Frame<'_, '_>, area: Rect, lines: Vec<Line<'static>>, base: Style) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(Paragraph::new(lines).style(base), area);
}

fn render_wrapped(frame: Frame<'_, '_>, area: Rect, lines: Vec<Line<'static>>, base: Style) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(lines).style(base).wrap(Wrap { trim: false }),
        area,
    );
}

fn render_vertical_scrollbar(
    frame: Frame<'_, '_>,
    area: Rect,
    content_length: usize,
    position: usize,
    viewport_length: usize,
) {
    if area.width == 0 || area.height == 0 || content_length <= viewport_length {
        return;
    }
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("┆"))
        .thumb_symbol("┃")
        .track_style(style_faint())
        .thumb_style(fg(th().muted));
    // `ScrollbarState` positions the thumb over `content_length - viewport` scroll steps.
    let mut scrollbar_state = ScrollbarState::new(content_length.saturating_sub(viewport_length))
        .position(position)
        .viewport_content_length(viewport_length);
    frame.render_stateful_widget(scrollbar, area, &mut scrollbar_state);
}

/// Splits `area` into a content column and a one-cell scrollbar column, separated by a one-cell
/// gap so right-aligned content never touches the scrollbar.
fn split_scrollbar(area: Rect) -> (Rect, Rect) {
    let [content, _gap, bar] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    (content, bar)
}

fn draw(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
) {
    let area = frame.area();
    state.frame_size = (area.width, area.height);
    state.pq_sweep_review_visible = false;
    state.clear_buttons();
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(style_base()), area);

    if area.width < MIN_TERM_WIDTH || area.height < MIN_TERM_HEIGHT {
        let lines = vec![
            centered_line("fluxd-rust", style_key()),
            centered_line(
                format!("Terminal too small ({}x{}).", area.width, area.height),
                style_text(),
            ),
            centered_line(
                format!("Resize to at least {MIN_TERM_WIDTH}x{MIN_TERM_HEIGHT}."),
                style_muted(),
            ),
        ];
        let rect = centered_fixed(area.width, 3.min(area.height), area);
        render_lines(frame, rect, lines, style_base());
        return;
    }

    if let Some(progress) = state.splash_progress() {
        draw_startup_splash(frame, state, progress);
        return;
    }

    let shell = shell_layout(state, area);
    draw_header(frame, state, shell.header);
    if let Some(rail) = shell.rail {
        draw_rail(frame, state, peer_registry, net_totals, rail);
    }
    draw_footer(frame, state, shell.footer);

    let main = shell.main;
    match state.screen {
        Screen::Monitor => draw_monitor(frame, state, peer_registry, net_totals, main),
        Screen::Fluxnode => draw_fluxnode(frame, state, main),
        Screen::Stats => draw_stats(frame, state, main),
        Screen::Peers => draw_peers(frame, state, peer_registry, net_totals, main),
        Screen::Db => draw_db(frame, state, main),
        Screen::Mempool => draw_mempool(frame, state, main),
        Screen::Wallet => draw_wallet(frame, state, main),
        Screen::Logs => draw_logs(frame, state, main),
    }

    // Overlays. Each one starts with `begin_modal`, which dims the frame and discards every
    // background hit-box before registering its own.
    match state.layer() {
        Layer::Base => {}
        Layer::Help => draw_help(frame, state),
        Layer::Setup => draw_setup(frame, state),
        Layer::Palette => draw_command_palette(frame, state),
        Layer::Qr => draw_wallet_qr_modal(frame, state),
        Layer::Wallet(WalletModal::Send) => draw_wallet_send_modal(frame, state),
        Layer::Wallet(WalletModal::SspSend) => draw_wallet_ssp_send_modal(frame, state),
        Layer::Wallet(WalletModal::PqSweep) => draw_wallet_pq_sweep_modal(frame, state),
        Layer::Wallet(WalletModal::PqSeed) => draw_wallet_pq_seed_modal(frame, state),
        Layer::Wallet(WalletModal::PqRecover) => draw_wallet_pq_recover_modal(frame, state),
        Layer::Wallet(WalletModal::ImportWatch) => draw_wallet_import_watch_modal(frame, state),
        Layer::Wallet(WalletModal::ConfirmCollateralUnlock) => {
            draw_wallet_confirm_collateral_unlock_modal(frame, state);
        }
        Layer::Wallet(WalletModal::TxSimulate) => {
            draw_wallet_tx_simulate_modal(frame, state);
        }
    }

    // Suppress floating toasts while the QR popup is open so they never cover the QR quiet zone.
    if state.layer() != Layer::Qr {
        draw_toasts(frame, state, shell.footer);
    }
}

fn startup_stage_index(state: &TuiState) -> usize {
    match state.startup_status.as_deref().map(str::to_lowercase) {
        Some(status) if status.contains("database") => 0,
        Some(status) if status.contains("param") => 1,
        Some(_) => 2,
        None => 3,
    }
}

fn draw_startup_splash(frame: Frame<'_, '_>, state: &mut TuiState, progress: f64) {
    let mode = match color_mode() {
        ColorMode::TrueColor => SplashPaletteMode::TrueColor,
        ColorMode::Ansi256 => SplashPaletteMode::Ansi256,
        ColorMode::Mono => SplashPaletteMode::Mono,
    };
    let stage_index = startup_stage_index(state);
    let startup_status = state.startup_status.as_deref();
    let params = SplashRenderParams {
        progress,
        stage_index,
        startup_status,
        version: env!("CARGO_PKG_VERSION"),
        mode,
        map_rgb: rgb,
    };
    splash::draw_emerald_splash(frame, &mut state.splash_cache, &params);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TabLabels {
    Full,
    Short,
    /// Digits for inactive tabs, full name for the active one.
    Numbers,
}

fn tab_label(index: usize, active: bool, labels: TabLabels) -> String {
    let (_, full, short) = HEADER_TABS[index];
    match labels {
        TabLabels::Full => full.to_string(),
        TabLabels::Short => short.to_string(),
        TabLabels::Numbers => {
            if active {
                full.to_string()
            } else {
                (index + 1).to_string()
            }
        }
    }
}

/// How much room the header status cluster may take.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BadgeDensity {
    /// Glyphs and full words.
    Rich,
    /// Abbreviated labels.
    Compact,
    /// Abbreviated labels without the memory badge (network, TOR, and sync always stay).
    Minimal,
}

/// Status badges on the right edge of the header: network, TOR privacy, sync, memory.
fn header_status_badges(state: &TuiState, density: BadgeDensity) -> Vec<(String, PillTone)> {
    let rich = density == BadgeDensity::Rich;
    let mut badges: Vec<(String, PillTone)> = Vec::with_capacity(4);
    let snapshot = state.last_snapshot.as_ref();

    let network = snapshot
        .map(|snap| snap.network.to_ascii_uppercase())
        .unwrap_or_else(|| {
            match state.network {
                Network::Mainnet => "MAINNET",
                Network::Testnet => "TESTNET",
                Network::Regtest => "REGTEST",
            }
            .to_string()
        });
    badges.push((
        if rich {
            format!("● {network}")
        } else {
            network.chars().take(4).collect()
        },
        PillTone::Active,
    ));

    // Privacy badge: shown whenever outbound P2P runs through a SOCKS5 / Tor proxy, both
    // in-process (configured proxy) and in attach mode (daemon-reported `stats.tor_active`).
    if state.privacy_mode_active() {
        badges.push(("TOR".to_string(), PillTone::Violet));
    }

    if state.privacy_mode {
        badges.push((
            if rich { "PRIVACY" } else { "PRIV" }.to_string(),
            PillTone::Warning,
        ));
    }

    match snapshot {
        Some(snap) if snap.header_gap <= 1 && snap.best_header_height > 0 => {
            badges.push((
                if rich { "● SYNCED" } else { "SYNCED" }.to_string(),
                PillTone::Success,
            ));
        }
        Some(snap) => {
            let pct = sync_ratio(snap) * 100.0;
            badges.push((
                if rich {
                    format!("◐ SYNC {pct:.1}%")
                } else {
                    format!("{pct:.1}%")
                },
                PillTone::Warning,
            ));
        }
        None => badges.push((
            if rich { "○ STARTING" } else { "START" }.to_string(),
            PillTone::Normal,
        )),
    }

    if density == BadgeDensity::Minimal {
        return badges;
    }
    if let Some(rss) = snapshot.and_then(|snap| snap.process_rss_bytes) {
        let mib = rss as f64 / (1024.0 * 1024.0);
        badges.push((
            if rich {
                format!("RAM {mib:.0} MiB")
            } else {
                format!("{mib:.0}M")
            },
            PillTone::Normal,
        ));
    }
    badges
}

fn sync_ratio(snapshot: &StatsSnapshot) -> f64 {
    if snapshot.best_header_height > 0 {
        (f64::from(snapshot.best_block_height.max(0)) / f64::from(snapshot.best_header_height))
            .clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn is_synced(snapshot: &StatsSnapshot) -> bool {
    snapshot.header_gap <= 1 && snapshot.best_header_height > 0
}

/// One-row header: Flux badge, tabs, then network / TOR / sync / RAM status on the right.
/// Labels step down through progressively shorter forms until everything fits, so the row never
/// overflows (down to 80 columns and below).
fn draw_header(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    frame.render_widget(Block::default().style(style_panel()), area);

    let mode_badge: Option<(&str, PillTone)> = if state.is_remote {
        Some(if state.local_ssp_enabled {
            ("ATTACH", PillTone::Active)
        } else {
            ("REMOTE", PillTone::Warning)
        })
    } else {
        None
    };

    let left_width = |labels: TabLabels, brand: &str| -> u16 {
        let mut width = width_u16(brand) + 3;
        if let Some((label, _)) = mode_badge {
            width += width_u16(label) + 3;
        }
        for (index, (screen, _, _)) in HEADER_TABS.iter().enumerate() {
            let active = *screen == state.screen;
            width += width_u16(&tab_label(index, active, labels)) + 3;
        }
        width
    };
    let status_width = |badges: &[(String, PillTone)]| -> u16 {
        pills_width(badges.iter().map(|(label, _)| label.as_str())).saturating_sub(1)
    };

    let rich_badges = header_status_badges(state, BadgeDensity::Rich);
    let compact_badges = header_status_badges(state, BadgeDensity::Compact);
    let minimal_badges = header_status_badges(state, BadgeDensity::Minimal);
    let candidates: [(TabLabels, &str, &Vec<(String, PillTone)>); 6] = [
        (TabLabels::Full, "◆ FLUX", &rich_badges),
        (TabLabels::Short, "◆ FLUX", &rich_badges),
        (TabLabels::Short, "◆ FLUX", &compact_badges),
        (TabLabels::Numbers, "◆ FLUX", &compact_badges),
        (TabLabels::Numbers, "◆", &compact_badges),
        (TabLabels::Numbers, "◆", &minimal_badges),
    ];
    let (labels, brand, badges) = candidates
        .iter()
        .find(|(labels, brand, badges)| {
            left_width(*labels, brand) + status_width(badges) <= area.width
        })
        .copied()
        .unwrap_or(candidates[5]);

    // Right cluster first: it is always shown in full; tabs take whatever is left.
    let status_w = status_width(badges).min(area.width);
    let status_x = area.right() - status_w;
    let mut right = PillRow::new(Rect::new(status_x, area.y, status_w, 1));
    for (label, tone) in badges {
        right.badge(label, *tone);
    }
    frame.render_widget(
        Paragraph::new(right.line()).style(style_panel()),
        Rect::new(status_x, area.y, status_w, 1),
    );

    let left_rect = Rect::new(area.x, area.y, status_x.saturating_sub(area.x), 1);
    let mut left = PillRow::new(left_rect);
    left.pill(
        state,
        brand,
        UiButtonAction::Screen(Screen::Monitor),
        PillTone::Primary,
    );
    if let Some((label, tone)) = mode_badge {
        left.badge(label, tone);
    }
    for (index, (screen, _, _)) in HEADER_TABS.iter().enumerate() {
        let screen = *screen;
        let active = screen == state.screen;
        let label = tab_label(index, active, labels);
        let tone = if active {
            PillTone::Active
        } else {
            PillTone::Normal
        };
        left.pill(state, &label, UiButtonAction::Screen(screen), tone);
    }
    frame.render_widget(Paragraph::new(left.line()).style(style_panel()), left_rect);
}

fn footer_hint(screen: Screen) -> &'static str {
    match screen {
        Screen::Monitor => "1-8 tabs · Tab cycle · / commands · b rail",
        Screen::Fluxnode => "FluxNode tiers · PoN readiness · benchmark",
        Screen::Peers => "↑↓ select · s sort · S reverse",
        Screen::Db => "Fjall storage telemetry",
        Screen::Mempool => "↑↓ select · s sort · S reverse · a advanced",
        Screen::Wallet => "[ ] mode · n new · x send · Enter QR · c copy",
        Screen::Logs => "f level · Space pause · / search · c clear",
        Screen::Stats => "Supply and validation latency",
    }
}

/// One-row footer: global action pills on the left, the most relevant notice on the right.
fn draw_footer(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    frame.render_widget(Block::default().style(style_panel()), area);
    let mut row = PillRow::new(area);

    if state.quit_confirm_active() {
        row.text(" Stop Flux node? ", style_warn());
        row.gap(1);
        row.pill(
            state,
            "Yes, stop (q)",
            UiButtonAction::ConfirmQuit,
            PillTone::Danger,
        );
        row.pill(
            state,
            "Cancel (Esc)",
            UiButtonAction::CancelQuit,
            PillTone::Normal,
        );
        frame.render_widget(Paragraph::new(row.line()).style(style_panel()), area);
        return;
    }

    let compact = breakpoint_for(area.width) == Breakpoint::Compact;
    let on_off = |flag: bool| if flag { "on" } else { "off" };
    let active_if = |flag: bool| {
        if flag {
            PillTone::Active
        } else {
            PillTone::Normal
        }
    };
    let rail = state.rail_visible();
    let pills: Vec<(String, UiButtonAction, PillTone)> = if compact {
        vec![
            (
                "/".to_string(),
                UiButtonAction::OpenCommands,
                PillTone::Normal,
            ),
            (
                "?".to_string(),
                UiButtonAction::ToggleHelp,
                PillTone::Normal,
            ),
            (
                "Setup".to_string(),
                UiButtonAction::ToggleSetup,
                PillTone::Normal,
            ),
            (
                "Adv".to_string(),
                UiButtonAction::ToggleAdvanced,
                active_if(state.advanced),
            ),
            (
                "Rail".to_string(),
                UiButtonAction::ToggleRail,
                active_if(rail),
            ),
            (
                "Priv".to_string(),
                UiButtonAction::TogglePrivacyMode,
                if state.privacy_mode {
                    PillTone::Warning
                } else {
                    PillTone::Normal
                },
            ),
            (
                "Quit".to_string(),
                UiButtonAction::PromptQuit,
                PillTone::Normal,
            ),
        ]
    } else {
        vec![
            (
                "⌘ Commands".to_string(),
                UiButtonAction::OpenCommands,
                PillTone::Normal,
            ),
            (
                "⚙ Setup".to_string(),
                UiButtonAction::ToggleSetup,
                PillTone::Normal,
            ),
            (
                format!("✦ Adv:{}", on_off(state.advanced)),
                UiButtonAction::ToggleAdvanced,
                active_if(state.advanced),
            ),
            (
                format!("▤ Rail:{}", on_off(rail)),
                UiButtonAction::ToggleRail,
                active_if(rail),
            ),
            (
                format!("Mouse:{}", on_off(state.mouse_capture)),
                UiButtonAction::ToggleMouse,
                active_if(state.mouse_capture),
            ),
            (
                format!("Privacy:{}", on_off(state.privacy_mode)),
                UiButtonAction::TogglePrivacyMode,
                if state.privacy_mode {
                    PillTone::Warning
                } else {
                    PillTone::Normal
                },
            ),
            (
                "? Help".to_string(),
                UiButtonAction::ToggleHelp,
                PillTone::Normal,
            ),
            (
                "⏻ Quit".to_string(),
                UiButtonAction::PromptQuit,
                PillTone::Normal,
            ),
        ]
    };
    for (label, action, tone) in pills {
        row.pill(state, &label, action, tone);
    }

    let (notice, style) = if let Some(err) = state.last_error.as_ref() {
        (format!("Error: {err}"), style_error())
    } else if let Some(status) = state.startup_status.as_ref() {
        (status.clone(), style_warn())
    } else {
        (footer_hint(state.screen).to_string(), style_muted())
    };
    let available = row.remaining().saturating_sub(2) as usize;
    if available >= 8 {
        let clipped = shorten(&notice, available);
        row.pad_to(area.right().saturating_sub(width_u16(&clipped) + 1));
        row.text(clipped, style);
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_panel()), area);
}

fn toast_style(tone: ToastTone) -> (Style, &'static str) {
    let theme = th();
    if is_mono() {
        let glyph = match tone {
            ToastTone::Info => "i",
            ToastTone::Success => "✓",
            ToastTone::Warning => "!",
            ToastTone::Error => "✗",
        };
        return (
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            glyph,
        );
    }
    match tone {
        ToastTone::Info => (
            Style::default()
                .fg(theme.accent)
                .bg(theme.accent_bg)
                .add_modifier(Modifier::BOLD),
            "●",
        ),
        ToastTone::Success => (
            Style::default()
                .fg(theme.success)
                .bg(theme.success_bg)
                .add_modifier(Modifier::BOLD),
            "✓",
        ),
        ToastTone::Warning => (
            Style::default()
                .fg(theme.warning)
                .bg(theme.warning_bg)
                .add_modifier(Modifier::BOLD),
            "!",
        ),
        ToastTone::Error => (
            Style::default()
                .fg(theme.text)
                .bg(theme.danger_bg)
                .add_modifier(Modifier::BOLD),
            "✗",
        ),
    }
}

/// Floating toast pills, newest at the bottom, stacked just above the footer on the right.
/// They are painted last and register no hit-boxes, so they never intercept input.
fn draw_toasts(frame: Frame<'_, '_>, state: &TuiState, footer: Rect) {
    let area = frame.area();
    if state.toasts.is_empty() || footer.y < 2 {
        return;
    }
    let max_width = area.width.saturating_sub(4).min(78) as usize;
    if max_width < 10 {
        return;
    }
    let visible = state
        .toasts
        .iter()
        .rev()
        .take(TOAST_MAX_VISIBLE)
        .collect::<Vec<_>>();
    for (slot, toast) in visible.into_iter().enumerate() {
        let Some(y) = footer.y.checked_sub(1 + slot as u16) else {
            break;
        };
        if y <= area.y {
            break;
        }
        let (style, glyph) = toast_style(toast.tone);
        let body = shorten(&toast.text, max_width.saturating_sub(4));
        let text = format!(" {glyph} {body} ");
        let width = width_u16(&text).min(area.width);
        let rect = Rect::new(area.right().saturating_sub(width + 1), y, width, 1);
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), rect);
    }
}

fn estimate_sync_eta(header_gap: i64, blocks_per_sec: Option<f64>) -> String {
    if header_gap <= 1 {
        return "Synced".to_string();
    }
    let Some(bps) = blocks_per_sec else {
        return "Estimating...".to_string();
    };
    if !bps.is_finite() || bps <= 0.05 {
        return "Estimating...".to_string();
    }
    let secs = (header_gap as f64 / bps).round().max(1.0) as u64;
    if secs < 60 {
        format!("ETA {secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("ETA {mins}m")
        } else {
            format!("ETA {mins}m {rem}s")
        }
    } else {
        let hours = secs as f64 / 3600.0;
        format!("ETA {hours:.1}h")
    }
}

struct PeerSummary {
    total: usize,
    outbound: usize,
    inbound: usize,
    v2: usize,
    bytes_recv: Option<u64>,
    bytes_sent: Option<u64>,
}

fn collect_peer_rows(state: &TuiState, peer_registry: &PeerRegistry) -> Vec<PeerRow> {
    if state.is_remote {
        state
            .remote_peers
            .iter()
            .map(|peer| PeerRow {
                kind: peer.kind.clone(),
                inbound: peer.inbound,
                addr: peer.addr.clone(),
                start_height: peer.start_height,
                version: peer.version,
                user_agent: peer.user_agent.clone(),
                bytes_recv: peer.bytes_recv,
                bytes_sent: peer.bytes_sent,
                rtt_ms: peer.rtt_ms,
                transport_v2: peer.transport_protocol_type.as_deref() == Some("v2"),
                v2_session_id: peer.v2_session_id.clone(),
            })
            .collect()
    } else {
        peer_registry
            .snapshot()
            .into_iter()
            .map(|peer| PeerRow {
                kind: peer_kind_label(peer.kind).to_string(),
                inbound: peer.inbound,
                addr: peer.display_addr(),
                start_height: peer.start_height,
                version: peer.version,
                user_agent: peer.user_agent,
                bytes_recv: peer.bytes_recv,
                bytes_sent: peer.bytes_sent,
                rtt_ms: None,
                transport_v2: peer.transport_protocol == TransportVersion::V2,
                v2_session_id: peer.v2_session_id,
            })
            .collect()
    }
}

fn peer_summary(
    state: &TuiState,
    rows: &[PeerRow],
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
) -> PeerSummary {
    let inbound = rows.iter().filter(|row| row.inbound).count();
    let v2 = if state.is_remote {
        rows.iter().filter(|row| row.is_v2()).count()
    } else {
        let transport = peer_registry.transport_summary();
        let _ = (transport.total, transport.v1);
        transport.v2
    };
    let (bytes_recv, bytes_sent) = if state.is_remote {
        let totals = state.remote_net_totals.as_ref();
        (
            totals.map(|totals| totals.bytes_recv),
            totals.map(|totals| totals.bytes_sent),
        )
    } else {
        let totals = net_totals.snapshot();
        (Some(totals.bytes_recv), Some(totals.bytes_sent))
    };
    PeerSummary {
        total: rows.len(),
        outbound: rows.len() - inbound,
        inbound,
        v2,
        bytes_recv,
        bytes_sent,
    }
}

/// Telemetry rail: always-on node vitals beside the active tab. Cards are click targets that
/// jump to the matching tab; the widescreen layout adds storage and network cards.
fn draw_rail(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
    area: Rect,
) {
    let theme = th();
    let wide = area.width >= 40;
    let meters_h: u16 = if area.height >= 30 { 7 } else { 6 };
    let mut constraints = vec![Constraint::Length(10), Constraint::Length(meters_h)];
    if wide && area.height >= 33 {
        constraints.push(Constraint::Length(6));
    }
    constraints.push(Constraint::Min(0));
    let chunks = Layout::vertical(constraints).split(area);
    let label_w = 9usize;

    // --- Node card -------------------------------------------------------------------------
    let node_hovered = state.is_hovered(chunks[0], UiButtonAction::Screen(Screen::Monitor));
    let node_block = panel_block_hover("Node", theme.brand, node_hovered);
    let node_inner = node_block.inner(chunks[0]);
    frame.render_widget(node_block, chunks[0]);
    state.register_button(chunks[0], UiButtonAction::Screen(Screen::Monitor));
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(snapshot) = state.last_snapshot.as_ref() {
        let bps = state.blocks_per_sec.unwrap_or(0.0);
        let hps = state.headers_per_sec.unwrap_or(0.0);
        let utxo_total = snapshot
            .utxo_cache_hits
            .saturating_add(snapshot.utxo_cache_misses);
        let cache = if utxo_total > 0 {
            format!(
                "{:.1}%",
                snapshot.utxo_cache_hits as f64 / utxo_total as f64 * 100.0
            )
        } else {
            NA.to_string()
        };
        let (state_glyph, state_style) = if is_synced(snapshot) {
            ("● ", style_ok())
        } else {
            ("◐ ", style_warn())
        };
        lines.push(kv_line(
            "Network",
            label_w,
            vec![
                Span::styled(snapshot.network.to_ascii_uppercase(), style_key()),
                Span::styled(format!(" · {}", snapshot.backend), style_muted()),
            ],
        ));
        lines.push(kv_line(
            "Uptime",
            label_w,
            vec![
                Span::styled(format_hms(snapshot.uptime_secs), style_text()),
                Span::styled(format!(" · v{}", env!("CARGO_PKG_VERSION")), style_muted()),
            ],
        ));
        lines.push(kv_line(
            "State",
            label_w,
            vec![
                Span::styled(format!("{state_glyph}{}", snapshot.sync_state), state_style),
                Span::styled(
                    format!(
                        " · {}",
                        estimate_sync_eta(snapshot.header_gap, state.blocks_per_sec)
                    ),
                    style_muted(),
                ),
            ],
        ));
        lines.push(kv_line(
            "Blocks",
            label_w,
            vec![
                Span::styled(
                    fmt_int(i64::from(snapshot.best_block_height)),
                    style_value(),
                ),
                Span::styled(" / ", style_muted()),
                Span::styled(
                    fmt_int(i64::from(snapshot.best_header_height)),
                    style_accent(),
                ),
            ],
        ));
        lines.push(kv_line(
            "Gap",
            label_w,
            vec![Span::styled(
                format!("{} blk", fmt_int(snapshot.header_gap.max(0))),
                style_text(),
            )],
        ));
        lines.push(kv_line(
            "Speed",
            label_w,
            vec![
                Span::styled(format!("{bps:.1} b/s"), style_accent()),
                Span::styled(" · ", style_muted()),
                Span::styled(format!("{hps:.1} h/s"), fg(theme.success)),
            ],
        ));
        lines.push(kv_line(
            "Memory",
            label_w,
            vec![
                Span::styled(
                    snapshot
                        .process_rss_bytes
                        .map(fmt_mib)
                        .unwrap_or_else(|| NA.to_string()),
                    style_text(),
                ),
                Span::styled(" · cache ", style_muted()),
                Span::styled(cache, fg(theme.success)),
            ],
        ));
        let (overlay, overlay_style) = if snapshot.ibd_overlay_active {
            (
                format!(
                    "active ({:.1} MiB)",
                    snapshot.ibd_overlay_dirty_bytes as f64 / (1024.0 * 1024.0)
                ),
                fg(theme.success),
            )
        } else if snapshot.ibd_overlay_flushes > 0 {
            (
                format!("{} flushes", fmt_int(snapshot.ibd_overlay_flushes as i64)),
                style_muted(),
            )
        } else {
            ("standby".to_string(), style_muted())
        };
        lines.push(kv_line(
            "IBD buf",
            label_w,
            vec![Span::styled(overlay, overlay_style)],
        ));
    } else {
        lines.push(Line::from(Span::styled(
            state
                .startup_status
                .clone()
                .unwrap_or_else(|| "Starting node...".to_string()),
            style_warn(),
        )));
    }
    render_lines(
        frame,
        node_inner,
        lines,
        if node_hovered {
            Style::default().fg(theme.text).bg(theme.raised)
        } else {
            style_panel()
        },
    );

    // --- Meters card -----------------------------------------------------------------------
    let meters_hovered = state.is_hovered(chunks[1], UiButtonAction::Screen(Screen::Mempool));
    let meters_block = panel_block_hover("Meters & Pulse", theme.accent, meters_hovered);
    let meters_inner = meters_block.inner(chunks[1]);
    frame.render_widget(meters_block, chunks[1]);
    state.register_button(chunks[1], UiButtonAction::Screen(Screen::Mempool));
    let bar_w = meters_inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(snapshot) = state.last_snapshot.as_ref() {
        let ratio = sync_ratio(snapshot);
        let sync_color = if ratio >= 0.999 {
            theme.success
        } else {
            theme.accent
        };
        lines.push(spread_line(
            "Sync",
            style_muted(),
            &format!("{:.1}%", ratio * 100.0),
            fg_bold(sync_color),
            bar_w,
        ));
        lines.push(Line::from(render_block_gauge(ratio, bar_w, sync_color)));
        let pool_ratio = if snapshot.mempool_max_bytes > 0 {
            snapshot.mempool_bytes as f64 / snapshot.mempool_max_bytes as f64
        } else {
            0.0
        };
        lines.push(spread_line(
            &format!("Pool {} tx", fmt_int(snapshot.mempool_size as i64)),
            style_muted(),
            &format!(
                "{:.1}/{:.0} MiB",
                snapshot.mempool_bytes as f64 / (1024.0 * 1024.0),
                snapshot.mempool_max_bytes as f64 / (1024.0 * 1024.0)
            ),
            style_text(),
            bar_w,
        ));
        lines.push(Line::from(render_block_gauge(
            pool_ratio,
            bar_w,
            load_color(pool_ratio),
        )));
        if snapshot.assumeutxo_mismatch {
            lines.push(Line::from(Span::styled(
                shorten("! ASSUMEUTXO MISMATCH · FAIL-CLOSED", bar_w),
                style_error(),
            )));
        } else if snapshot.assumeutxo_verified == Some(false) {
            if let Some(p) = snapshot.assumeutxo_progress {
                lines.push(spread_line(
                    "AssumeUTXO BG",
                    style_muted(),
                    &format!("{:.1}%", (p.clamp(0.0, 1.0)) * 100.0),
                    fg_bold(theme.success),
                    bar_w,
                ));
                lines.push(Line::from(render_block_gauge(p, bar_w, theme.success)));
            }
        } else if meters_inner.height >= 5 && bar_w >= 12 {
            // Live single-row Braille pulse showing recent block/sync cadence.
            let pulse_vals: Vec<f64> = if !state.recent_blocks.is_empty() {
                state
                    .recent_blocks
                    .iter()
                    .map(|b| f64::from(b.tx_count.unwrap_or(b.interval_secs.max(1))))
                    .collect()
            } else {
                state
                    .bps_history
                    .as_vec()
                    .into_iter()
                    .map(|(_, v)| v)
                    .collect()
            };
            let prefix = "Pulse ";
            let spark_w = bar_w.saturating_sub(prefix.len());
            let mut spans = vec![Span::styled(prefix, style_faint())];
            spans.extend(tui_visuals::render_mini_braille_spark(
                &pulse_vals,
                spark_w,
                (14, 126, 96),
                (92, 255, 206),
                theme.border,
                is_mono(),
                rgb,
            ));
            lines.push(Line::from(spans));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Waiting for telemetry...",
            style_muted(),
        )));
    }
    render_lines(
        frame,
        meters_inner,
        lines,
        if meters_hovered {
            Style::default().fg(theme.text).bg(theme.raised)
        } else {
            style_panel()
        },
    );

    let mut next = 2;
    // --- Network card (widescreen) -----------------------------------------------------------
    if chunks.len() == 4 {
        let rows = collect_peer_rows(state, peer_registry);
        let summary = peer_summary(state, &rows, peer_registry, net_totals);
        let net_hovered = state.is_hovered(chunks[next], UiButtonAction::Screen(Screen::Peers));
        let block = panel_block_hover("Network", theme.success, net_hovered);
        let inner = block.inner(chunks[next]);
        frame.render_widget(block, chunks[next]);
        state.register_button(chunks[next], UiButtonAction::Screen(Screen::Peers));
        let fmt_bytes =
            |value: Option<u64>| value.map(fmt_bytes_short).unwrap_or_else(|| NA.to_string());
        let peer_breakdown = if summary.v2 > 0 {
            format!(
                " · {} out · {} in · {} v2",
                summary.outbound, summary.inbound, summary.v2
            )
        } else {
            format!(" · {} out · {} in", summary.outbound, summary.inbound)
        };
        let lines = vec![
            kv_line(
                "Peers",
                label_w,
                vec![
                    Span::styled(summary.total.to_string(), style_value()),
                    Span::styled(peer_breakdown, style_muted()),
                ],
            ),
            kv_line(
                "Traffic",
                label_w,
                vec![
                    Span::styled(
                        format!("↓ {}", fmt_bytes(summary.bytes_recv)),
                        fg(theme.success),
                    ),
                    Span::styled(
                        format!("  ↑ {}", fmt_bytes(summary.bytes_sent)),
                        style_accent(),
                    ),
                ],
            ),
            kv_line(
                "Storage",
                label_w,
                vec![Span::styled(
                    state
                        .last_snapshot
                        .as_ref()
                        .map(|snap| {
                            format!(
                                "buf {} · {} compactions",
                                fmt_opt_mib(snap.db_write_buffer_bytes),
                                fmt_opt_u64(snap.db_compactions_completed)
                            )
                        })
                        .unwrap_or_else(|| NA.to_string()),
                    style_text(),
                )],
            ),
        ];
        render_lines(
            frame,
            inner,
            lines,
            if net_hovered {
                Style::default().fg(theme.text).bg(theme.raised)
            } else {
                style_panel()
            },
        );
        next += 1;
    }

    // --- FluxNode / privacy card -------------------------------------------------------------
    let fn_rect = chunks[next];
    let fn_block = panel_block_accent("FluxNode & PoN", theme.success);
    let fn_inner = fn_block.inner(fn_rect);
    frame.render_widget(fn_block, fn_rect);
    state.register_button(fn_rect, UiButtonAction::Screen(Screen::Fluxnode));
    if fn_inner.width < 6 || fn_inner.height == 0 {
        return;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(active) = crate::active_fluxnode() {
        let runtime = active.runtime_snapshot();
        let running = active.is_pon_minter_running();
        lines.push(kv_line(
            "Role",
            label_w,
            vec![Span::styled("● ACTIVE FLUXNODE", style_ok())],
        ));
        lines.push(kv_line(
            "Minter",
            label_w,
            vec![
                Span::styled(
                    if running { "RUNNING" } else { "STANDBY" },
                    if running { style_ok() } else { style_warn() },
                ),
                Span::styled(
                    format!(" · {} minted", active.pon_blocks_minted()),
                    style_muted(),
                ),
            ],
        ));
        lines.push(kv_line(
            "Slot",
            label_w,
            vec![Span::styled(
                format!(
                    "{} · rank {}",
                    if runtime.last_slot_checked > 0 {
                        format!("#{}", runtime.last_slot_checked)
                    } else {
                        NA.to_string()
                    },
                    runtime
                        .last_rank
                        .map(|rank| format!("#{rank}"))
                        .unwrap_or_else(|| NA.to_string())
                ),
                style_text(),
            )],
        ));
    } else {
        lines.push(kv_line(
            "Role",
            label_w,
            vec![Span::styled(
                if state.is_remote {
                    "● ATTACHED VIEW"
                } else {
                    "● FULL NODE"
                },
                style_key(),
            )],
        ));
        lines.push(kv_line(
            "PoN",
            label_w,
            vec![Span::styled("Validator (standby)", style_muted())],
        ));
    }
    lines.push(kv_line(
        "Proto",
        label_w,
        vec![Span::styled("170021 · BIP152", style_muted())],
    ));
    lines.push(kv_line(
        "Privacy",
        label_w,
        match state.proxy_endpoint() {
            Some(endpoint) => vec![
                Span::styled("● Tor ", style_violet()),
                Span::styled(endpoint, style_muted()),
            ],
            None if state.privacy_mode_active() => vec![
                Span::styled("● Tor ", style_violet()),
                Span::styled("proxy active", style_muted()),
            ],
            None => vec![Span::styled("clearnet", style_muted())],
        },
    ));
    let local_onion_opt = state
        .last_snapshot
        .as_ref()
        .and_then(|s| s.local_onion.clone());
    if let Some(onion) = local_onion_opt {
        let safe_onion = sanitize_terminal_text(&onion);
        let shown_onion = if state.onion_revealed {
            safe_onion
        } else {
            crate::tui_features::format_redacted_onion(&safe_onion)
        };
        let onion_y = fn_inner.y + lines.len() as u16;
        if onion_y < fn_inner.bottom() {
            let mut row = PillRow::new(Rect::new(fn_inner.x, onion_y, fn_inner.width, 1));
            row.text(pad_right("Onion", label_w), style_muted());
            let pill_label = if state.onion_revealed { "Hide" } else { "Show" };
            let max_onion_w =
                (fn_inner.width as usize).saturating_sub(label_w + pill_label.len() + 4);
            row.text(
                format!("{} ", shorten(&shown_onion, max_onion_w)),
                style_violet(),
            );
            row.pill(
                state,
                pill_label,
                UiButtonAction::ToggleOnionReveal,
                PillTone::Normal,
            );
            lines.push(row.line());
        }
    }
    if state.advanced {
        if let Some(snap) = state.last_snapshot.as_ref() {
            let mut svc_parts: Vec<&str> = Vec::new();
            if snap.dashboard_addr.is_some() {
                svc_parts.push("Explorer");
            }
            if snap.electrum_enabled {
                svc_parts.push("Electrum");
            }
            if snap.esplora_enabled {
                svc_parts.push("Esplora");
            }
            if snap.block_filter_index_enabled {
                svc_parts.push("BIP157");
            }
            let svc_text = if svc_parts.is_empty() {
                "RPC only".to_string()
            } else {
                svc_parts.join(" · ")
            };
            lines.push(kv_line(
                "Services",
                label_w,
                vec![Span::styled(
                    shorten(&svc_text, (fn_inner.width as usize).saturating_sub(label_w)),
                    fg(theme.accent),
                )],
            ));
        }
    }

    if fn_inner.height as usize > lines.len() + 1 {
        lines.push(Line::raw(""));
        let pill_y = fn_inner.y + lines.len() as u16;
        let mut row = PillRow::new(Rect::new(fn_inner.x, pill_y, fn_inner.width, 1));
        for (label, action, active) in [
            (
                "⬡ Node",
                UiButtonAction::Screen(Screen::Fluxnode),
                state.screen == Screen::Fluxnode,
            ),
            (
                "◈ Wallet",
                UiButtonAction::Screen(Screen::Wallet),
                state.screen == Screen::Wallet,
            ),
            ("⚙ Setup", UiButtonAction::ToggleSetup, false),
            (
                if state.advanced { "✦ Adv" } else { "Adv" },
                UiButtonAction::ToggleAdvanced,
                state.advanced,
            ),
        ] {
            let tone = if active {
                PillTone::Active
            } else {
                PillTone::Normal
            };
            row.pill(state, label, action, tone);
        }
        if state.local_explorer_url().is_some() {
            row.pill(
                state,
                "↗ Exp",
                UiButtonAction::OpenLocalExplorer,
                PillTone::Normal,
            );
        }
        lines.push(row.line());
    }
    render_lines(frame, fn_inner, lines, style_panel());
}

/// Vertical stack of one-row lines painted into `area`. A row that would fall below the area is
/// never created, so a pill can only be clickable where it is actually visible.
struct RowStack {
    area: Rect,
    lines: Vec<Line<'static>>,
}

impl RowStack {
    fn new(area: Rect) -> Self {
        Self {
            area,
            lines: Vec::new(),
        }
    }

    /// Screen rectangle of the next free row, or `None` when the stack is full.
    fn next_row(&self) -> Option<Rect> {
        let used = self.lines.len() as u16;
        (used < self.area.height && self.area.width > 0)
            .then(|| Rect::new(self.area.x, self.area.y + used, self.area.width, 1))
    }

    fn push(&mut self, line: Line<'static>) {
        if self.next_row().is_some() {
            self.lines.push(line);
        }
    }

    fn blank(&mut self) {
        self.push(Line::raw(""));
    }

    fn render(self, frame: Frame<'_, '_>, base: Style) {
        render_lines(frame, self.area, self.lines, base);
    }
}

const HELP_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Global",
        &[
            ("1-8", "Jump to tab"),
            ("Tab ← →", "Cycle tabs"),
            ("/  Ctrl+K", "Command palette"),
            ("?  h  F1", "This help"),
            ("s  F2", "Setup wizard"),
            ("a", "Advanced metrics"),
            ("b", "Telemetry rail"),
            ("Shift+P", "Privacy / streamer mode"),
            ("q", "Quit (asks first)"),
            ("Esc", "Back / close"),
            ("Ctrl+C ×2", "Graceful exit"),
        ],
    ),
    (
        "Modals & Input",
        &[
            ("Esc", "Close modal"),
            ("Tab ↑ ↓", "Next field"),
            ("Enter", "Submit"),
            ("Ctrl+F", "Fee / max toggle"),
            ("Ctrl+U", "Clear field"),
            ("Paste", "Into focused field"),
        ],
    ),
    (
        "Peers & Pool",
        &[
            ("↑ ↓ PgUp/Dn", "Select / page"),
            ("Home End", "First / last"),
            ("s", "Cycle sort column"),
            ("S", "Reverse order"),
        ],
    ),
    (
        "Logs",
        &[
            ("f", "Level filter"),
            ("Space", "Pause / follow"),
            ("/", "Live search"),
            ("c", "Clear"),
            ("↑ ↓ PgUp/Dn", "Scroll"),
            ("End", "Follow newest"),
        ],
    ),
    (
        "Wallet",
        &[
            ("[  ]", "Switch wallet mode"),
            ("↑ ↓ PgUp/Dn", "Select row"),
            ("Enter", "QR popup"),
            ("c  o", "Copy / explorer"),
            ("x", "Send / sweep"),
            ("n  N", "New address / vault"),
            ("i", "Watch-only (Standard)"),
            ("u", "UTXOs / Coin Control"),
            ("Space  x", "Lock / select UTXO"),
            ("T", "Focus txs (Standard)"),
            ("r  k", "Relay / QR step (2-of-2)"),
            ("v", "Show/hide pairing QR (2-of-2)"),
            ("S  R", "Seed / recover (PQ)"),
            ("z  u", "Archive / show archived"),
        ],
    ),
    (
        "Setup Wizard",
        &[
            ("↑ ↓ Enter", "Pick data dir"),
            ("n  p", "Network / profile"),
            ("t", "Tor privacy"),
            ("l  [  ]", "Header lead"),
            ("g  v", "RPC auth"),
            ("w", "Write flux.conf"),
            ("N r b d", "New/rescan/backup/delete"),
        ],
    ),
    (
        "Mouse",
        &[
            ("Click", "Pills, tabs, rows"),
            ("Right-click", "Open in explorer"),
            ("Wheel", "Scroll under cursor"),
        ],
    ),
    (
        "Shell",
        &[
            ("start", "fluxd-rust start"),
            ("status", "fluxd-rust status"),
            ("tui", "Attach to daemon"),
            ("stop", "fluxd-rust stop"),
        ],
    ),
];

/// One rendered help cell: a section heading, a `key  description` row, or a spacer.
enum HelpCell {
    Heading(&'static str),
    Entry(&'static str, &'static str),
    Blank,
}

fn help_columns() -> (Vec<HelpCell>, Vec<HelpCell>) {
    let total: usize = HELP_SECTIONS.iter().map(|(_, items)| items.len() + 2).sum();
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (title, items) in HELP_SECTIONS {
        // A section stays in the left column while its midpoint is in the first half; once the
        // right column has started, everything else follows it.
        let column = if right.is_empty() && left.len() * 2 + items.len() + 2 <= total {
            &mut left
        } else {
            &mut right
        };
        if !column.is_empty() {
            column.push(HelpCell::Blank);
        }
        column.push(HelpCell::Heading(title));
        for (key, description) in items.iter() {
            column.push(HelpCell::Entry(key, description));
        }
    }
    (left, right)
}

fn help_cell_spans(cell: Option<&HelpCell>, width: usize) -> Vec<Span<'static>> {
    const KEY_WIDTH: usize = 12;
    match cell {
        Some(HelpCell::Heading(title)) => vec![Span::styled(
            pad_right(&shorten(title, width), width),
            fg_bold(th().accent),
        )],
        Some(HelpCell::Entry(key, description)) => {
            let key_text = pad_right(&shorten(key, KEY_WIDTH), KEY_WIDTH);
            let rest = width.saturating_sub(KEY_WIDTH + 1);
            vec![
                Span::styled(key_text, style_value()),
                Span::raw(" "),
                Span::styled(pad_right(&shorten(description, rest), rest), style_muted()),
            ]
        }
        Some(HelpCell::Blank) | None => vec![Span::raw(" ".repeat(width))],
    }
}

/// Help overlay: scrollable two-column keybinding reference grouped by context.
fn draw_help(frame: Frame<'_, '_>, state: &mut TuiState) {
    let area = frame.area();
    let width = area.width.saturating_sub(4).min(100);
    let height = area.height.saturating_sub(2).min(34);
    let inner = begin_modal(
        frame,
        state,
        "Help · Keys & Mouse",
        th().accent,
        width,
        height,
        true,
    );
    if inner.width < 20 || inner.height < 3 {
        return;
    }
    let [body, hint] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let (content, bar) = split_scrollbar(body);
    state.hit.push_scroll(body, ScrollTarget::Help);

    let (left, right) = help_columns();
    let single_column = content.width < 56;
    let col_width = if single_column {
        content.width as usize
    } else {
        (content.width as usize).saturating_sub(2) / 2
    };
    let mut rows: Vec<Line<'static>> = Vec::new();
    if single_column {
        for cell in left
            .iter()
            .chain(std::iter::once(&HelpCell::Blank))
            .chain(right.iter())
        {
            rows.push(Line::from(help_cell_spans(Some(cell), col_width)));
        }
    } else {
        for index in 0..left.len().max(right.len()) {
            let mut spans = help_cell_spans(left.get(index), col_width);
            spans.push(Span::raw("  "));
            spans.extend(help_cell_spans(right.get(index), col_width));
            rows.push(Line::from(spans));
        }
    }

    let view = content.height as usize;
    let max_scroll = rows.len().saturating_sub(view);
    state.help_scroll = state.help_scroll.min(max_scroll);
    let top = state.help_scroll;
    let total = rows.len();
    let visible: Vec<Line<'static>> = rows.into_iter().skip(top).take(view).collect();
    render_lines(frame, content, visible, style_surface());
    render_vertical_scrollbar(frame, bar, total, top, view);

    let mut row = PillRow::new(hint);
    row.pill(
        state,
        "Close (Esc)",
        UiButtonAction::ModalClose,
        PillTone::Normal,
    );
    row.text(
        if max_scroll > 0 {
            "↑ ↓ PgUp PgDn scroll"
        } else {
            "? toggles this overlay"
        },
        style_muted(),
    );
    frame.render_widget(Paragraph::new(row.line()).style(style_surface()), hint);
}

/// Floating command palette: fuzzy search, arrow-key selection, Enter or a single click runs.
fn draw_command_palette(frame: Frame<'_, '_>, state: &mut TuiState) {
    let area = frame.area();
    let width = area.width.saturating_sub(6).min(76);
    let height = area.height.saturating_sub(4).min(17);
    let inner = begin_modal(
        frame,
        state,
        "Command Palette",
        th().accent,
        width,
        height,
        true,
    );
    if inner.width < 16 || inner.height < 3 {
        return;
    }
    let [input_area, list_area, hint_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let input = if state.command_input.is_empty() {
        "/".to_string()
    } else {
        state.command_input.clone()
    };
    let field_width = (input_area.width as usize).saturating_sub(2);
    render_lines(
        frame,
        input_area,
        vec![Line::from(vec![
            Span::styled("› ", style_key()),
            Span::styled(input_view(&input, true, field_width), style_value()),
        ])],
        style_surface(),
    );

    let suggestions = command_suggestions(&state.command_input);
    let (content, bar) = split_scrollbar(list_area);
    state.hit.push_scroll(list_area, ScrollTarget::Palette);
    let view = content.height.max(1) as usize;
    let selected = state
        .command_selected
        .min(suggestions.len().saturating_sub(1));
    state.command_selected = selected;
    let max_start = suggestions.len().saturating_sub(view);
    let start = selected.saturating_sub(view / 2).min(max_start);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    if suggestions.is_empty() {
        lines.push(Line::from(Span::styled(
            "No matching commands",
            style_muted(),
        )));
    }
    let command_width = 20usize.min((content.width as usize) / 2);
    for (offset, spec) in suggestions.iter().skip(start).take(view).enumerate() {
        let index = start + offset;
        let row_rect = Rect::new(content.x, content.y + offset as u16, content.width, 1);
        let action = UiButtonAction::PaletteRun(index);
        state.register_button(row_rect, action);
        let is_selected = index == selected;
        let hovered = state.is_hovered(row_rect, action);
        let rest = (content.width as usize).saturating_sub(command_width + 3);
        let detail = shorten(&format!("{} · {}", spec.category, spec.description), rest);
        let line = Line::from(vec![
            Span::styled(if is_selected { "▸ " } else { "  " }, style_key()),
            Span::styled(
                pad_right(&shorten(spec.command, command_width), command_width),
                style_key(),
            ),
            Span::raw(" "),
            Span::styled(pad_right(&detail, rest), style_muted()),
        ]);
        lines.push(if is_selected {
            line.style(style_selected())
        } else if hovered && !is_mono() {
            line.style(Style::default().bg(th().raised))
        } else {
            line
        });
    }
    let total = suggestions.len();
    render_lines(frame, content, lines, style_surface());
    render_vertical_scrollbar(frame, bar, total, start, view);

    render_lines(
        frame,
        hint_area,
        vec![Line::from(Span::styled(
            shorten(
                "type to search · ↑ ↓ select · Enter or click runs · Esc closes",
                hint_area.width as usize,
            ),
            style_faint(),
        ))],
        style_surface(),
    );
}

fn tor_default_label() -> String {
    format!(
        "Tor (127.0.0.1:{})",
        crate::socks5::DEFAULT_TOR_SOCKS_PORTS[0]
    )
}

fn tone_if(active: bool, on: PillTone) -> PillTone {
    if active {
        on
    } else {
        PillTone::Normal
    }
}

/// Setup wizard overlay. Every control is a clickable pill with a matching hotkey, and the
/// wizard traps all keyboard input while it is open.
fn draw_setup(frame: Frame<'_, '_>, state: &mut TuiState) {
    let area = frame.area();
    let width = area.width.saturating_sub(2).min(108);
    let height = area.height.saturating_sub(2).min(32);
    let inner = begin_modal(
        frame,
        state,
        "Setup Wizard · flux.conf",
        th().brand,
        width,
        height,
        false,
    );
    let Some(setup) = state.setup.clone() else {
        render_lines(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Setup wizard is unavailable in remote attach mode.",
                style_muted(),
            ))],
            style_surface(),
        );
        return;
    };
    if inner.width < 30 || inner.height < 8 {
        return;
    }
    let theme = th();
    let confirming = setup.delete_confirm.clone();

    let footer_rows: u16 = if confirming.is_some() { 4 } else { 3 };
    let [body, footer] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(footer_rows)]).areas(inner);
    let (list_area, config_area) = if body.width >= 72 {
        let [list, _gap, config] = Layout::horizontal([
            Constraint::Percentage(34),
            Constraint::Length(2),
            Constraint::Min(0),
        ])
        .areas(body);
        (list, config)
    } else {
        let list_rows = (setup.data_sets.len() as u16 + 1).clamp(2, 4);
        let [list, config] =
            Layout::vertical([Constraint::Length(list_rows), Constraint::Min(0)]).areas(body);
        (list, config)
    };

    // --- Data directories ------------------------------------------------------------------
    {
        let (content, bar) = split_scrollbar(list_area);
        let confirming_delete = setup.delete_confirm.is_some();
        if !confirming_delete {
            state
                .hit
                .push_scroll(list_area, ScrollTarget::SetupDataSets);
        }
        let mut stack = RowStack::new(content);
        stack.push(Line::from(vec![
            Span::styled("Data dirs", fg_bold(theme.accent)),
            Span::styled("  ✓ selected · ● running", style_faint()),
        ]));
        let total = setup.data_sets.len();
        let view = content.height.saturating_sub(1).max(1) as usize;
        let cursor = setup.data_set_index.min(total.saturating_sub(1));
        let start = cursor
            .saturating_sub(view / 2)
            .min(total.saturating_sub(view));
        if total == 0 {
            stack.push(Line::from(Span::styled(
                "No data dirs found",
                style_muted(),
            )));
        }
        for index in start..(start + view).min(total) {
            let Some(rect) = stack.next_row() else {
                break;
            };
            let path = &setup.data_sets[index];
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| path.display().to_string());
            let is_cursor = index == cursor;
            let marks = format!(
                "{}{} ",
                if path == &setup.data_dir { "✓" } else { " " },
                if path == &setup.active_data_dir {
                    "●"
                } else {
                    " "
                },
            );
            let name_width = (content.width as usize).saturating_sub(text_width(&marks) + 2);
            if !confirming_delete {
                state.register_button(rect, UiButtonAction::SetupSelectDataSet(index));
            }
            let line = Line::from(vec![
                Span::styled(if is_cursor { "▸ " } else { "  " }, style_key()),
                Span::styled(marks, fg(theme.success)),
                Span::styled(
                    pad_right(&shorten(&name, name_width), name_width),
                    style_text(),
                ),
            ]);
            stack.push(if is_cursor {
                line.style(style_selected())
            } else {
                line
            });
        }
        stack.render(frame, style_surface());
        render_vertical_scrollbar(
            frame,
            Rect::new(bar.x, bar.y + 1, bar.width, bar.height.saturating_sub(1)),
            total,
            start,
            view,
        );
    }

    // --- Configuration -----------------------------------------------------------------------
    {
        let format_setup_path = |path: &Path| -> String {
            if state.privacy_mode {
                crate::tui_features::abbreviate_home_path(path)
            } else {
                path.display().to_string()
            }
        };
        let label_w = 11usize;
        let value_w = (config_area.width as usize).saturating_sub(label_w);
        let mut stack = RowStack::new(config_area);
        stack.push(kv_line(
            "Data dir",
            label_w,
            vec![Span::styled(
                shorten_suffix(&format_setup_path(&setup.data_dir), value_w),
                style_value(),
            )],
        ));
        let conf_missing = !setup.conf_path.exists();
        stack.push(kv_line(
            "flux.conf",
            label_w,
            vec![Span::styled(
                if conf_missing {
                    "not written yet (press w)".to_string()
                } else {
                    shorten_suffix(&format_setup_path(&setup.conf_path), value_w)
                },
                if conf_missing {
                    style_warn()
                } else {
                    style_muted()
                },
            )],
        ));
        if setup.data_dir != setup.active_data_dir {
            stack.push(kv_line(
                "Running",
                label_w,
                vec![Span::styled(
                    shorten_suffix(&format_setup_path(&setup.active_data_dir), value_w),
                    style_muted(),
                )],
            ));
        }
        stack.blank();

        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Network", label_w), style_muted());
            for (index, (label, network)) in [
                ("mainnet", Network::Mainnet),
                ("testnet", Network::Testnet),
                ("regtest", Network::Regtest),
            ]
            .into_iter()
            .enumerate()
            {
                row.pill(
                    state,
                    label,
                    UiButtonAction::SetupSetNetwork(index as u8),
                    tone_if(setup.network == network, PillTone::Active),
                );
            }
            row.text("n", style_faint());
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Profile", label_w), style_muted());
            for (index, profile) in [RunProfile::Low, RunProfile::Default, RunProfile::High]
                .into_iter()
                .enumerate()
            {
                row.pill(
                    state,
                    profile.as_str(),
                    UiButtonAction::SetupSetProfile(index as u8),
                    tone_if(setup.profile == profile, PillTone::Active),
                );
            }
            row.text("p", style_faint());
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Tor Privacy", label_w), style_muted());
            row.pill(
                state,
                "Off",
                UiButtonAction::SetupSetTor(false),
                tone_if(!setup.tor_enabled, PillTone::Active),
            );
            row.pill(
                state,
                &tor_default_label(),
                UiButtonAction::SetupSetTor(true),
                tone_if(setup.tor_enabled, PillTone::Violet),
            );
            row.text("t", style_faint());
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Tor Onion", label_w), style_muted());
            row.pill(
                state,
                "Off",
                UiButtonAction::SetupSetTorListen(false),
                tone_if(!setup.tor_listen_enabled, PillTone::Active),
            );
            row.pill(
                state,
                "Auto v3",
                UiButtonAction::SetupSetTorListen(true),
                tone_if(setup.tor_listen_enabled, PillTone::Violet),
            );
            row.text("o", style_faint());
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Filters", label_w), style_muted());
            row.pill(
                state,
                "Off",
                UiButtonAction::SetupSetBlockFilterIndex(false),
                tone_if(!setup.block_filter_index_enabled, PillTone::Active),
            );
            row.pill(
                state,
                "BIP 157/158",
                UiButtonAction::SetupSetBlockFilterIndex(true),
                tone_if(setup.block_filter_index_enabled, PillTone::Active),
            );
            row.text("f", style_faint());
            stack.push(row.line());
        }
        let (probe_text, probe_style) = match &setup.tor_probe {
            TorProbe::Reachable(addr) => (
                format!("● Tor SOCKS5 reachable at {addr}"),
                fg(theme.success),
            ),
            TorProbe::Unreachable => (
                "○ No Tor SOCKS5 on 127.0.0.1:9050 / 9150".to_string(),
                style_warn(),
            ),
            TorProbe::Checking => ("◌ Checking local Tor SOCKS5...".to_string(), style_muted()),
            TorProbe::Unknown => (
                "◌ Tor readiness not checked yet (press r)".to_string(),
                style_muted(),
            ),
        };
        // The readiness line and the install hint use the full pane width (wrapped, never
        // clipped), and leave room for the controls that follow.
        let note_w = (config_area.width as usize).saturating_sub(2).max(1);
        let reserved = 3 + 2 * usize::from(setup.custom_proxy.is_some());
        let push_note = |stack: &mut RowStack, text: &str, style: Style, budget: usize| -> usize {
            let ranges = wrap_ranges(text, note_w, note_w);
            if ranges.len() > budget {
                return 0;
            }
            for &(start, end) in &ranges {
                stack.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(text[start..end].trim_start().to_string(), style),
                ]));
            }
            ranges.len()
        };
        let free_rows = |stack: &RowStack| {
            (config_area.height as usize).saturating_sub(stack.lines.len() + reserved)
        };
        let budget = free_rows(&stack).max(1);
        push_note(&mut stack, &probe_text, probe_style, budget);
        if setup.tor_probe == TorProbe::Unreachable {
            // Install hint: the OS-specific lines of the daemon's own Tor guidance, as many as
            // fit above the remaining controls.
            for hint in crate::socks5::tor_install_hint()
                .lines()
                .skip(1)
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                let budget = free_rows(&stack);
                if budget == 0 || push_note(&mut stack, hint, style_faint(), budget) == 0 {
                    break;
                }
            }
        }
        if let Some(proxy) = setup.custom_proxy.as_ref() {
            let note = format!("proxy={proxy} is set in flux.conf and takes precedence");
            let budget = (config_area.height as usize)
                .saturating_sub(stack.lines.len() + 3)
                .max(1);
            if push_note(&mut stack, &note, style_violet(), budget) == 0 {
                stack.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(shorten(&note, note_w), style_violet()),
                ]));
            }
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("Header lead", label_w), style_muted());
            row.pill(state, "−", UiButtonAction::SetupLeadDec, PillTone::Normal);
            let lead = if setup.header_lead == 0 {
                "unlimited".to_string()
            } else {
                fmt_int(i64::from(setup.header_lead))
            };
            row.text(format!("{lead} "), style_value());
            row.pill(state, "+", UiButtonAction::SetupLeadInc, PillTone::Normal);
            row.pill(
                state,
                "unlimited",
                UiButtonAction::SetupLeadToggle,
                tone_if(setup.header_lead == 0, PillTone::Active),
            );
            row.text("l [ ]", style_faint());
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("RPC user", label_w), style_muted());
            let shown_user = if state.privacy_mode {
                crate::tui_features::MASKED_SHORT.to_string()
            } else {
                shorten(&setup.rpc_user, 20)
            };
            row.text(format!("{shown_user} "), style_value());
            row.pill(
                state,
                "Regenerate (g)",
                UiButtonAction::SetupRegenAuth,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.text(pad_right("RPC pass", label_w), style_muted());
            let pass_width = value_w.saturating_sub(12).max(6);
            row.text(
                format!("{} ", shorten(&setup.masked_pass(), pass_width)),
                style_value(),
            );
            row.pill(
                state,
                if setup.show_pass {
                    "Hide (v)"
                } else {
                    "Show (v)"
                },
                UiButtonAction::SetupTogglePass,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        stack.render(frame, style_surface());
    }

    // --- Actions / delete confirmation / status ------------------------------------------------
    let mut stack = RowStack::new(footer);
    if let Some(confirm) = confirming {
        let confirm_target = if state.privacy_mode {
            crate::tui_features::abbreviate_home_path(&confirm.target)
        } else {
            confirm.target.display().to_string()
        };
        stack.push(Line::from(Span::styled(
            shorten(
                &format!("⚠ Permanently delete {confirm_target} and everything in it?"),
                footer.width as usize,
            ),
            style_error(),
        )));
        let prompt = format!("Type {} to confirm: ", confirm.expected);
        let field_width = (footer.width as usize).saturating_sub(text_width(&prompt));
        stack.push(Line::from(vec![
            Span::styled(prompt, style_warn()),
            Span::styled(input_view(&confirm.typed, true, field_width), style_value()),
        ]));
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "Delete forever (Enter)",
                UiButtonAction::SetupDeleteConfirm,
                tone_if(confirm.typed.trim() == confirm.expected, PillTone::Danger),
            );
            row.pill(
                state,
                "Cancel (Esc)",
                UiButtonAction::SetupDeleteCancel,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
    } else {
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "Write flux.conf (w)",
                UiButtonAction::SetupWrite,
                PillTone::Primary,
            );
            row.pill(
                state,
                "Use data dir (Enter)",
                UiButtonAction::SetupApply,
                PillTone::Active,
            );
            row.pill(
                state,
                "New (N)",
                UiButtonAction::SetupNewDataSet,
                PillTone::Normal,
            );
            row.pill(
                state,
                "Rescan (r)",
                UiButtonAction::SetupRescan,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "Backup wallet (b)",
                UiButtonAction::SetupBackupWallet,
                PillTone::Normal,
            );
            row.pill(
                state,
                "Delete (d)",
                UiButtonAction::SetupDelete,
                PillTone::Danger,
            );
            row.pill(
                state,
                "Close (Esc)",
                UiButtonAction::ModalClose,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
    }
    let raw_status = setup
        .status
        .clone()
        .unwrap_or_else(|| "Changes are written to flux.conf and apply on restart.".to_string());
    let status = if state.privacy_mode {
        crate::tui_features::redact_home_in_text(&raw_status)
    } else {
        raw_status
    };
    let status_style = match classify_status_tone(&status) {
        ToastTone::Error => style_error(),
        ToastTone::Warning => style_warn(),
        ToastTone::Success => style_ok(),
        ToastTone::Info => style_muted(),
    };
    stack.push(Line::from(Span::styled(
        shorten(&status, footer.width as usize),
        status_style,
    )));
    stack.render(frame, style_surface());
}

// ---------------------------------------------------------------------------------------------
// Rendering: Monitor
// ---------------------------------------------------------------------------------------------

/// One line of an activity feed, unified across the in-process capture ring and the attach-mode
/// `/logs` poll.
struct ActivityEntry {
    ts_ms: u64,
    level: logging::Level,
    msg: String,
}

/// Newest `limit` log lines at `Info` or above that satisfy `keep(target, message)`, oldest first.
fn collect_activity(
    state: &TuiState,
    limit: usize,
    keep: impl Fn(&str, &str) -> bool,
) -> Vec<ActivityEntry> {
    let mut out: Vec<ActivityEntry> = Vec::with_capacity(limit);
    let mut consider = |ts_ms: u64, level: logging::Level, target: &str, msg: &str| {
        if (level as u8) <= (logging::Level::Info as u8) && keep(target, msg) {
            let cleaned = sanitize_log_message(msg);
            let display_msg = if state.privacy_mode {
                crate::tui_features::redact_home_in_text(&cleaned)
            } else {
                cleaned
            };
            out.push(ActivityEntry {
                ts_ms,
                level,
                msg: display_msg,
            });
        }
        out.len() < limit
    };
    if limit > 0 {
        if state.is_remote {
            for entry in state.remote_logs.iter().rev() {
                if !consider(entry.ts_ms, entry.parsed_level(), &entry.target, &entry.msg) {
                    break;
                }
            }
        } else {
            for entry in state.logs.iter().rev() {
                if !consider(entry.ts_ms, entry.level, entry.target, &entry.msg) {
                    break;
                }
            }
        }
    }
    out.reverse();
    out
}

fn draw_activity_feed(
    frame: Frame<'_, '_>,
    area: Rect,
    title: &str,
    accent: Color,
    entries: &[ActivityEntry],
    empty_hint: &str,
) {
    let block = panel_block_accent(title, accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height == 0 {
        return;
    }
    let rows = inner.height as usize;
    let msg_budget = (inner.width as usize).saturating_sub(17).max(8);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);
    if entries.is_empty() {
        lines.push(Line::from(Span::styled(
            shorten(empty_hint, inner.width as usize),
            style_muted(),
        )));
    }
    for entry in entries.iter().skip(entries.len().saturating_sub(rows)) {
        let ts = format_log_ts(entry.ts_ms);
        let short_ts = ts.get(0..8).unwrap_or(&ts).to_string();
        lines.push(Line::from(vec![
            Span::styled(short_ts, style_faint()),
            Span::raw("  "),
            Span::styled(
                pad_right(entry.level.as_str(), 5),
                log_level_style(entry.level),
            ),
            Span::raw("  "),
            Span::styled(shorten(&entry.msg, msg_budget), style_text()),
        ]));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn format_rate(value: f64) -> String {
    if value >= 1000.0 {
        fmt_int(value.round() as i64)
    } else if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn format_span_secs(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "∞".to_string();
    }
    let seconds = seconds.max(0.0);
    if seconds >= 3600.0 {
        format!("{:.1}h", seconds / 3600.0)
    } else if seconds >= 60.0 {
        let secs = seconds.round() as u64;
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m{rem}s")
        }
    } else if seconds >= 1.0 {
        format!("{seconds:.0}s")
    } else {
        format!("{:.0}ms", seconds * 1000.0)
    }
}

/// Hero card: sync state, a full-width progress gauge, and the vitals that matter at a glance.
fn draw_sync_hero(frame: Frame<'_, '_>, state: &TuiState, summary: &PeerSummary, area: Rect) {
    let theme = th();
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        let block = panel_block_accent("Chain", theme.warning);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let mut lines = vec![Line::from(Span::styled(
            state
                .startup_status
                .clone()
                .unwrap_or_else(|| "Waiting for node telemetry...".to_string()),
            style_warn(),
        ))];
        lines.push(Line::from(render_block_gauge(
            0.0,
            inner.width as usize,
            theme.accent,
        )));
        if let Some(err) = state.last_error.as_ref() {
            lines.push(Line::from(Span::styled(
                shorten(err, inner.width as usize),
                style_error(),
            )));
        }
        render_lines(frame, inner, lines, style_panel());
        return;
    };

    let synced = is_synced(snapshot);
    let ratio = sync_ratio(snapshot);
    let accent = if synced { theme.success } else { theme.accent };
    let block = panel_block_accent(
        if synced {
            "Chain · Synced"
        } else {
            "Chain · Syncing"
        },
        accent,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 12 || inner.height == 0 {
        return;
    }

    let left = format!(
        "{} {} / {}",
        if synced { "●" } else { "◐" },
        fmt_int(i64::from(snapshot.best_block_height)),
        fmt_int(i64::from(snapshot.best_header_height)),
    );
    let right = format!(
        "{:.2}% · {}",
        ratio * 100.0,
        estimate_sync_eta(snapshot.header_gap, state.blocks_per_sec)
    );
    let mut lines = vec![
        spread_line(&left, style_value(), &right, fg_bold(accent), width),
        Line::from(render_block_gauge(ratio, width, accent)),
    ];
    if snapshot.assumeutxo_mismatch {
        lines.push(Line::from(Span::styled(
            shorten(
                "! ASSUMEUTXO MISMATCH: fail-closed shutdown active · wipe db/, blocks/, assumeutxo-verify/ & resync",
                width,
            ),
            style_error(),
        )));
    } else if let Some(err) = state.last_error.as_ref() {
        lines.push(Line::from(Span::styled(
            shorten(&format!("Error: {err}"), width),
            style_error(),
        )));
    } else {
        let au_tag = match (snapshot.assumeutxo_verified, snapshot.assumeutxo_progress) {
            (Some(true), _) => " · AssumeUTXO ✓".to_string(),
            (Some(false), Some(p)) => format!(" · AssumeUTXO {:.1}%", p.clamp(0.0, 1.0) * 100.0),
            _ => String::new(),
        };
        let vitals = format!(
            "gap {} · {} b/s · {} h/s · {} peers ({}↑ {}↓) · RSS {}{au_tag}",
            fmt_int(snapshot.header_gap.max(0)),
            format_rate(state.blocks_per_sec.unwrap_or(0.0)),
            format_rate(state.headers_per_sec.unwrap_or(0.0)),
            summary.total,
            summary.outbound,
            summary.inbound,
            snapshot
                .process_rss_bytes
                .map(fmt_mib)
                .unwrap_or_else(|| NA.to_string()),
        );
        lines.push(Line::from(Span::styled(
            shorten(&vitals, width),
            style_muted(),
        )));
    }
    render_lines(frame, inner, lines, style_panel());
}

/// Throughput sparkline with a gradient fill, a three-tick Y axis, and a relative time axis.
fn draw_throughput_panel(
    frame: Frame<'_, '_>,
    area: Rect,
    title: &str,
    history: &RateHistory,
    current: Option<f64>,
    accent: Color,
    low_rgb: (u8, u8, u8),
    high_rgb: (u8, u8, u8),
    show_interval: bool,
) {
    let points = history.as_vec();
    if points.is_empty() {
        let block = panel_block_accent(title, accent);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        render_lines(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Collecting live telemetry samples...",
                style_muted(),
            ))],
            style_panel(),
        );
        return;
    }

    let values: Vec<f64> = points.iter().map(|(_, value)| value.max(0.0)).collect();
    let peak = values.iter().copied().fold(0.0_f64, f64::max);
    let avg = values.iter().sum::<f64>() / values.len() as f64;
    let now = current.unwrap_or_else(|| values.last().copied().unwrap_or(0.0));

    let title_line = if area.width >= 76 {
        let interval = if show_interval {
            let per_block = if now <= 0.0 {
                "∞".to_string()
            } else {
                format_span_secs(1.0 / now)
            };
            format!(" ({per_block}/b)")
        } else {
            String::new()
        };
        format!(
            "{title} · now {}/s{interval} · avg {}/s · peak {}/s",
            format_rate(now),
            format_rate(avg),
            format_rate(peak),
        )
    } else {
        format!(
            "{title} · {}/s (peak {}/s)",
            format_rate(now),
            format_rate(peak)
        )
    };

    let block = panel_block_accent(title_line, accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    const AXIS_WIDTH: u16 = 9;
    let show_y_axis = inner.width >= 32 && inner.height >= 3;
    let show_x_axis = inner.width >= 32 && inner.height >= 4;
    let (chart_outer, x_axis_area) = if show_x_axis {
        let [chart, axis] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        (chart, Some(axis))
    } else {
        (inner, None)
    };
    let (y_axis_area, chart_area) = if show_y_axis && chart_outer.width > AXIS_WIDTH + 2 {
        let [axis, chart] =
            Layout::horizontal([Constraint::Length(AXIS_WIDTH), Constraint::Min(0)])
                .areas(chart_outer);
        (Some(axis), chart)
    } else {
        (None, chart_outer)
    };
    if chart_area.width == 0 || chart_area.height == 0 {
        return;
    }

    let width = chart_area.width as usize;
    let first_t = points.first().map(|(t, _)| *t).unwrap_or(0.0);
    let now_t = points.last().map(|(t, _)| *t).unwrap_or(0.0);
    // Adaptive window: fills the chart from the first seconds of uptime up to six minutes.
    let window_secs = (now_t - first_t).max(0.0).clamp(12.0, 360.0);
    let window_start_t = now_t - window_secs;
    // Sample directly at 2x horizontal sub-pixel resolution for flush 2x2 quadrant waveforms.
    let visible = resample_window_smooth(&points, window_start_t, window_secs, width * 2);

    let mut sorted = visible.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95 = sorted
        .get(sorted.len().saturating_sub(1) * 95 / 100)
        .copied()
        .unwrap_or(0.0);
    let display_max = p95.max(avg).max(now).max(1.0);

    let chart_max = display_max.max(1.0);
    let ridge_rgb = (
        high_rgb.0.saturating_add(72),
        high_rgb.1.saturating_add(58),
        high_rgb.2.saturating_add(64),
    );
    let theme = th();
    tui_visuals::render_braille_area_chart(
        frame,
        chart_area,
        &visible,
        chart_max,
        low_rgb,
        high_rgb,
        ridge_rgb,
        theme.border,
        theme.panel,
        is_mono(),
        rgb,
    );

    let has_y_axis = y_axis_area.is_some();
    if let Some(axis) = y_axis_area {
        let height = chart_area.height.max(1) as usize;
        let label_width = AXIS_WIDTH.saturating_sub(2) as usize;
        let max_label = format_rate(display_max);
        let mid_label = format_rate(display_max / 2.0);
        let lines: Vec<Line<'static>> = (0..height)
            .map(|row| {
                let (label, marker) = if row == 0 {
                    (max_label.as_str(), symbols::line::VERTICAL_RIGHT)
                } else if row == height / 2 {
                    (mid_label.as_str(), symbols::line::VERTICAL_RIGHT)
                } else if row + 1 == height {
                    ("0", symbols::line::VERTICAL_RIGHT)
                } else {
                    ("", symbols::line::VERTICAL)
                };
                Line::from(vec![
                    Span::styled(format!("{label:>label_width$}"), style_muted()),
                    Span::raw(" "),
                    Span::styled(marker, fg(theme.border)),
                ])
            })
            .collect();
        render_lines(frame, axis, lines, style_panel());
    }

    if let Some(axis) = x_axis_area {
        let total_width = axis.width.max(1) as usize;
        let axis_offset = if has_y_axis { AXIS_WIDTH as usize } else { 0 };
        let chart_width = total_width.saturating_sub(axis_offset);
        if chart_width >= 10 {
            let left = format!("-{}", format_span_secs(window_secs));
            let mid = format!("-{}", format_span_secs(window_secs / 2.0));
            let right = "now";
            let mut cells = vec![' '; total_width];
            for cell in cells.iter_mut().skip(axis_offset) {
                *cell = '─';
            }
            if axis_offset > 0 {
                cells[axis_offset - 1] = '└';
            }
            let write = |cells: &mut [char], start: usize, text: &str| {
                for (offset, ch) in text.chars().enumerate() {
                    if let Some(cell) = cells.get_mut(start + offset) {
                        *cell = ch;
                    }
                }
            };
            let left_pos = axis_offset + 1;
            write(&mut cells, left_pos, &left);
            let right_pos = total_width.saturating_sub(right.chars().count());
            if right_pos >= axis_offset {
                write(&mut cells, right_pos, right);
            }
            let mid_len = mid.chars().count();
            let mid_pos = (axis_offset + chart_width / 2).saturating_sub(mid_len / 2);
            if mid_pos > left_pos + left.chars().count()
                && mid_pos + mid_len < right_pos.saturating_sub(1)
            {
                write(&mut cells, mid_pos, &mid);
            }
            render_lines(
                frame,
                axis,
                vec![Line::from(Span::styled(
                    cells.into_iter().collect::<String>(),
                    style_muted(),
                ))],
                style_panel(),
            );
        }
    }
}

fn compact_count(value: u64) -> String {
    if value < 1000 {
        value.to_string()
    } else if value < 100_000 {
        format!("{}k", value / 1000)
    } else {
        "++".to_string()
    }
}

/// Bar chart over the newest blocks that fit: smooth 1/8th vertical sub-block gradient bars
/// with crisp value badges, last-three-digit height labels, and an optional PoN target guide.
fn draw_block_bar_chart(
    frame: Frame<'_, '_>,
    area: Rect,
    title: String,
    blocks: &[RecentBlock],
    value_of: impl Fn(&RecentBlock) -> u64,
    accent: Color,
    flag_outliers: bool,
) {
    let block = panel_block_accent(title, accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height < 3 || blocks.is_empty() {
        return;
    }
    const BAR_WIDTH: u16 = 2;
    const BAR_GAP: u16 = 1;
    let capacity = ((inner.width + BAR_GAP) / (BAR_WIDTH + BAR_GAP)).max(1) as usize;
    let shown = &blocks[blocks.len().saturating_sub(capacity)..];
    let values: Vec<u64> = shown.iter().map(&value_of).collect();
    let mut sorted = values.clone();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2].max(1);
    let max = sorted.last().copied().unwrap_or(1).max(1);
    let theme = th();

    let (low_rgb, high_rgb) = if accent == theme.violet {
        ((62, 74, 152), (186, 152, 255))
    } else if accent == theme.cyan {
        ((14, 114, 138), (82, 232, 248))
    } else {
        ((14, 126, 94), (92, 252, 202))
    };

    let items: Vec<GradientBarItem> = shown
        .iter()
        .zip(values.iter())
        .map(|(entry, &value)| GradientBarItem {
            value,
            label: format!("{:02}", entry.height.rem_euclid(100)),
            badge: compact_count(value),
            outlier: flag_outliers && value > median.saturating_mul(2).max(60),
        })
        .collect();

    let target_guide = if flag_outliers && max >= 30 {
        Some(30u64)
    } else {
        None
    };

    tui_visuals::render_gradient_bars(
        frame,
        inner,
        &items,
        max,
        target_guide,
        low_rgb,
        high_rgb,
        (178, 112, 18),
        (251, 198, 72),
        theme.text,
        theme.faint,
        theme.panel,
        is_mono(),
        rgb,
    );
}

/// Near-tip view: block interval and transactions-per-block bar charts.
fn draw_recent_blocks(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let blocks: Vec<RecentBlock> = state.recent_blocks.iter().cloned().collect();
    if blocks.is_empty() {
        let block = panel_block_accent("Recent Blocks", theme.accent);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let hint = if state.is_remote {
            "Block cadence appears here as the attached daemon connects new blocks."
        } else {
            "Waiting for the next block to chart block cadence."
        };
        render_wrapped(
            frame,
            inner,
            vec![Line::from(Span::styled(hint, style_muted()))],
            style_panel(),
        );
        return;
    }

    let avg_interval = blocks
        .iter()
        .map(|entry| u64::from(entry.interval_secs))
        .sum::<u64>()
        / blocks.len() as u64;
    let interval_title = format!("Block Interval · avg {avg_interval}s");
    let has_tx = blocks.iter().all(|entry| entry.tx_count.is_some());
    let tx_title = || {
        let total: u64 = blocks
            .iter()
            .map(|entry| u64::from(entry.tx_count.unwrap_or(0)))
            .sum();
        format!(
            "Tx per Block · avg {:.1}",
            total as f64 / blocks.len() as f64
        )
    };
    let tx_of = |entry: &RecentBlock| u64::from(entry.tx_count.unwrap_or(0));
    let interval_of = |entry: &RecentBlock| u64::from(entry.interval_secs);

    if has_tx && area.width >= 96 {
        let [left, _gap, right] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        draw_block_bar_chart(
            frame,
            left,
            interval_title,
            &blocks,
            interval_of,
            theme.accent,
            true,
        );
        draw_block_bar_chart(
            frame,
            right,
            tx_title(),
            &blocks,
            tx_of,
            theme.violet,
            false,
        );
    } else if has_tx && area.height >= 14 {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
        draw_block_bar_chart(
            frame,
            top,
            interval_title,
            &blocks,
            interval_of,
            theme.accent,
            true,
        );
        draw_block_bar_chart(
            frame,
            bottom,
            tx_title(),
            &blocks,
            tx_of,
            theme.violet,
            false,
        );
    } else {
        draw_block_bar_chart(
            frame,
            area,
            interval_title,
            &blocks,
            interval_of,
            theme.accent,
            true,
        );
    }
}

/// Live tip card shown beside the cadence charts once the node is at (or within a few blocks
/// of) the network tip.
fn draw_tip_card(frame: Frame<'_, '_>, state: &TuiState, summary: &PeerSummary, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Live Tip", theme.success);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        return;
    };
    if inner.width < 12 || inner.height == 0 {
        return;
    }
    let label_w = 9usize;
    let value_w = (inner.width as usize).saturating_sub(label_w);
    let mut lines = vec![
        kv_line(
            "Height",
            label_w,
            vec![Span::styled(
                fmt_int(i64::from(snapshot.best_block_height)),
                fg_bold(theme.success),
            )],
        ),
        kv_line(
            "Hash",
            label_w,
            vec![Span::styled(
                snapshot
                    .best_block_hash
                    .as_deref()
                    .map(|hash| shorten_middle(hash, value_w))
                    .unwrap_or_else(|| NA.to_string()),
                style_text(),
            )],
        ),
        kv_line(
            "Headers",
            label_w,
            vec![
                Span::styled(
                    fmt_int(i64::from(snapshot.best_header_height)),
                    style_accent(),
                ),
                Span::styled(
                    format!(" · gap {}", fmt_int(snapshot.header_gap.max(0))),
                    style_muted(),
                ),
            ],
        ),
    ];
    if let Some(last) = state.recent_blocks.back() {
        let count = state.recent_blocks.len() as u64;
        let avg = state
            .recent_blocks
            .iter()
            .map(|entry| u64::from(entry.interval_secs))
            .sum::<u64>()
            / count.max(1);
        lines.push(kv_line(
            "Interval",
            label_w,
            vec![
                Span::styled(format!("{}s", last.interval_secs), style_value()),
                Span::styled(format!(" · avg {avg}s ({count})"), style_muted()),
            ],
        ));
        if let Some(tx_count) = last.tx_count {
            lines.push(kv_line(
                "Tip txs",
                label_w,
                vec![Span::styled(fmt_int(i64::from(tx_count)), style_text())],
            ));
        }
    }
    lines.push(kv_line(
        "Pool",
        label_w,
        vec![
            Span::styled(
                format!("{} tx", fmt_int(snapshot.mempool_size as i64)),
                style_text(),
            ),
            Span::styled(
                format!(" · {}", fmt_bytes_short(snapshot.mempool_bytes)),
                style_muted(),
            ),
        ],
    ));
    lines.push(kv_line(
        "Peers",
        label_w,
        vec![
            Span::styled(summary.total.to_string(), style_text()),
            Span::styled(
                format!(" · {} out · {} in", summary.outbound, summary.inbound),
                style_muted(),
            ),
        ],
    ));
    lines.push(kv_line(
        "Traffic",
        label_w,
        vec![
            Span::styled(
                format!(
                    "↓ {}",
                    summary
                        .bytes_recv
                        .map(fmt_bytes_short)
                        .unwrap_or_else(|| NA.to_string())
                ),
                fg(theme.success),
            ),
            Span::styled(
                format!(
                    " · ↑ {}",
                    summary
                        .bytes_sent
                        .map(fmt_bytes_short)
                        .unwrap_or_else(|| NA.to_string())
                ),
                fg(theme.cyan),
            ),
        ],
    ));
    if state.advanced {
        let stages = latency_stages(snapshot);
        let script_avg = stages
            .get(1)
            .filter(|s| s.samples > 0)
            .map(|s| fmt_duration_us(s.total_us as f64 / s.samples as f64))
            .unwrap_or_else(|| NA.to_string());
        let connect_avg = stages
            .get(3)
            .filter(|s| s.samples > 0)
            .map(|s| fmt_duration_us(s.total_us as f64 / s.samples as f64))
            .unwrap_or_else(|| NA.to_string());
        lines.push(kv_line(
            "Pipeline",
            label_w,
            vec![
                Span::styled(format!("script {script_avg}"), style_accent()),
                Span::styled(format!(" · conn {connect_avg}"), style_muted()),
            ],
        ));
    }
    render_lines(frame, inner, lines, style_panel());
}

/// Four-tile interactive emerald KPI strip on the Monitor tab. Each tile highlights on mouse
/// hover and navigates directly to its corresponding screen on click.
fn draw_monitor_kpi_strip(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    summary: &PeerSummary,
    area: Rect,
) {
    let theme = th();
    let cols = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .split(area);

    let snapshot = state.last_snapshot.as_ref();
    let near_tip =
        snapshot.is_some_and(|snap| snap.header_gap <= NEAR_TIP_GAP && snap.best_header_height > 0);

    // Tile 1: PoN Cadence (near tip) or Sync Rate (IBD) -> FluxNode
    let tile1 = cols[0];
    let action1 = UiButtonAction::Screen(Screen::Fluxnode);
    let hov1 = state.is_hovered(tile1, action1);
    let inner_w1 = tile1.width.saturating_sub(4) as usize;
    let (title1, hero1, sub1) = if near_tip {
        let avg_s = if !state.recent_blocks.is_empty() {
            let sum: u64 = state
                .recent_blocks
                .iter()
                .map(|b| u64::from(b.interval_secs))
                .sum();
            sum / state.recent_blocks.len() as u64
        } else {
            30
        };
        let elapsed_slot = (unix_seconds() % 30) as f64;
        let slot_ratio = elapsed_slot / 30.0;
        let lbl = format!("slot {:02}s ", elapsed_slot as u64);
        let meter_w = inner_w1.saturating_sub(lbl.len());
        let mut spans = vec![Span::styled(lbl, style_muted())];
        spans.extend(render_block_gauge(slot_ratio, meter_w, theme.success));
        ("PoN Pulse", format!("{avg_s}s / 30s"), Line::from(spans))
    } else {
        let bps = state.blocks_per_sec.unwrap_or(0.0);
        let vals: Vec<f64> = state
            .bps_history
            .as_vec()
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        let spark = tui_visuals::render_mini_braille_spark(
            &vals,
            inner_w1,
            (14, 126, 94),
            (92, 255, 206),
            theme.border,
            is_mono(),
            rgb,
        );
        (
            "Sync Rate",
            format!("{} blk/s", format_rate(bps)),
            Line::from(spark),
        )
    };
    tui_visuals::render_kpi_tile(
        frame,
        tile1,
        title1,
        hero1,
        sub1,
        theme.success,
        theme.border,
        theme.panel,
        theme.raised,
        theme.text,
        hov1,
        is_mono(),
    );

    // Tile 2: Network Mesh -> Peers
    let tile2 = cols[2];
    let action2 = UiButtonAction::Screen(Screen::Peers);
    let hov2 = state.is_hovered(tile2, action2);
    let mesh_tag = if state.privacy_mode_active() {
        "TOR"
    } else if summary.v2 > 0 {
        "BIP324 v2"
    } else {
        "P2P"
    };
    let sub2 = Line::from(vec![
        Span::styled(
            format!("{}↑ {}↓ · ", summary.outbound, summary.inbound),
            style_muted(),
        ),
        Span::styled(
            mesh_tag,
            if state.privacy_mode_active() {
                style_violet()
            } else {
                fg_bold(theme.cyan)
            },
        ),
    ]);
    tui_visuals::render_kpi_tile(
        frame,
        tile2,
        "Network Mesh",
        format!("{} peers", summary.total),
        sub2,
        theme.cyan,
        theme.border,
        theme.panel,
        theme.raised,
        theme.text,
        hov2,
        is_mono(),
    );

    // Tile 3: Mempool -> Mempool
    let tile3 = cols[4];
    let action3 = UiButtonAction::Screen(Screen::Mempool);
    let hov3 = state.is_hovered(tile3, action3);
    let (hero3, sub3) = if let Some(snap) = snapshot {
        let ratio = if snap.mempool_max_bytes > 0 {
            (snap.mempool_bytes as f64 / snap.mempool_max_bytes as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sz = format!("{} ", fmt_bytes_short(snap.mempool_bytes));
        let bar_w = (tile3.width.saturating_sub(4) as usize).saturating_sub(sz.len());
        let mut spans = vec![Span::styled(sz, style_muted())];
        spans.extend(render_block_gauge(ratio, bar_w, load_color(ratio)));
        (
            format!("{} tx", fmt_int(snap.mempool_size as i64)),
            Line::from(spans),
        )
    } else {
        (
            NA.to_string(),
            Line::from(Span::styled("waiting...", style_faint())),
        )
    };
    tui_visuals::render_kpi_tile(
        frame,
        tile3,
        "Mempool",
        hero3,
        sub3,
        theme.violet,
        theme.border,
        theme.panel,
        theme.raised,
        theme.text,
        hov3,
        is_mono(),
    );

    // Tile 4: Footprint -> DB
    let tile4 = cols[6];
    let action4 = UiButtonAction::Screen(Screen::Db);
    let hov4 = state.is_hovered(tile4, action4);
    let (hero4, sub4) = if let Some(snap) = snapshot {
        let rss = snap
            .process_rss_bytes
            .map(fmt_mib)
            .unwrap_or_else(|| NA.to_string());
        let hits = snap.utxo_cache_hits;
        let total_cache = hits.saturating_add(snap.utxo_cache_misses);
        let cache_str = if total_cache > 0 {
            format!("cache {:.1}%", hits as f64 / total_cache as f64 * 100.0)
        } else {
            format!("backend {}", snap.backend)
        };
        (rss, Line::from(Span::styled(cache_str, style_muted())))
    } else {
        (
            NA.to_string(),
            Line::from(Span::styled("Fjall LSM", style_faint())),
        )
    };
    tui_visuals::render_kpi_tile(
        frame,
        tile4,
        "Footprint",
        hero4,
        sub4,
        theme.brand,
        theme.border,
        theme.panel,
        theme.raised,
        theme.text,
        hov4,
        is_mono(),
    );
    state.register_button(tile1, action1);
    state.register_button(tile2, action2);
    state.register_button(tile3, action3);
    state.register_button(tile4, action4);
}

/// Monitor tab. During initial block download it shows a hero sync bar above Braille throughput
/// waveforms; within `NEAR_TIP_GAP` blocks of the tip it switches to smooth gradient block-cadence
/// charts and a live tip card. A clickable four-tile emerald KPI strip and activity feed frame the
/// view whenever terminal height permits.
fn draw_monitor(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
    area: Rect,
) {
    if area.width < 20 || area.height < 5 {
        return;
    }
    let theme = th();
    let rows = collect_peer_rows(state, peer_registry);
    let summary = peer_summary(state, &rows, peer_registry, net_totals);
    let kpi_rows: u16 = if area.height >= 26 && area.width >= 74 {
        4
    } else {
        0
    };
    let feed_rows: u16 = if area.height >= 34 {
        8
    } else if area.height >= 22 {
        6
    } else {
        0
    };
    let [hero, kpi_area, middle, feed] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(kpi_rows),
        Constraint::Min(0),
        Constraint::Length(feed_rows),
    ])
    .areas(area);

    draw_sync_hero(frame, state, &summary, hero);
    if kpi_rows > 0 {
        draw_monitor_kpi_strip(frame, state, &summary, kpi_area);
    }

    let near_tip = state
        .last_snapshot
        .as_ref()
        .is_some_and(|snap| snap.header_gap <= NEAR_TIP_GAP && snap.best_header_height > 0);
    if middle.height >= 4 {
        if near_tip {
            if middle.width >= 72 {
                let card_width = if middle.width >= 100 {
                    36
                } else if middle.width >= 82 {
                    34
                } else {
                    31
                };
                let [charts, _gap, card] = Layout::horizontal([
                    Constraint::Min(0),
                    Constraint::Length(1),
                    Constraint::Length(card_width),
                ])
                .areas(middle);
                draw_recent_blocks(frame, state, charts);
                draw_tip_card(frame, state, &summary, card);
            } else {
                draw_recent_blocks(frame, state, middle);
            }
        } else {
            let block_chart = |frame: Frame<'_, '_>, rect: Rect| {
                draw_throughput_panel(
                    frame,
                    rect,
                    "Block Throughput",
                    &state.bps_history,
                    state.blocks_per_sec,
                    theme.brand,
                    (14, 114, 86),
                    (52, 240, 178),
                    true,
                );
            };
            let header_chart = |frame: Frame<'_, '_>, rect: Rect| {
                draw_throughput_panel(
                    frame,
                    rect,
                    "Header Throughput",
                    &state.hps_history,
                    state.headers_per_sec,
                    theme.cyan,
                    (16, 112, 138),
                    (66, 224, 242),
                    false,
                );
            };
            if middle.height >= 10 {
                let [top, bottom] =
                    Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                        .areas(middle);
                block_chart(frame, top);
                header_chart(frame, bottom);
            } else if middle.width >= 100 {
                let [left, _gap, right] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Length(1),
                    Constraint::Fill(1),
                ])
                .areas(middle);
                block_chart(frame, left);
                header_chart(frame, right);
            } else {
                block_chart(frame, middle);
            }
        }
    }

    if feed_rows > 0 {
        let entries = collect_activity(state, feed.height as usize, |_, _| true);
        draw_activity_feed(
            frame,
            feed,
            "Live Activity",
            theme.brand,
            &entries,
            "Listening for network and consensus events...",
        );
        state.register_button(feed, UiButtonAction::Screen(Screen::Logs));
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: FluxNode
// ---------------------------------------------------------------------------------------------

fn check_line(ok: bool, pending_glyph: &str, label: &str, detail: String) -> Line<'static> {
    let (glyph, style) = if ok {
        ("✓", style_ok())
    } else {
        (pending_glyph, style_warn())
    };
    Line::from(vec![
        Span::styled(format!("{glyph} "), style),
        Span::styled(pad_right(label, 12), style_text()),
        Span::styled(detail, style_muted()),
    ])
}

fn draw_fluxnode_tier_cards(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let tiers = state.fluxnode_tiers;
    let total = tiers.map(FluxnodeTierCounts::total).unwrap_or(0);
    let cards: [(&str, &str, Option<u64>, Color); 3] = [
        (
            "Cumulus",
            "1,000 FLUX",
            tiers.map(|t| t.cumulus),
            theme.accent,
        ),
        (
            "Nimbus",
            "12,500 FLUX",
            tiers.map(|t| t.nimbus),
            theme.success,
        ),
        (
            "Stratus",
            "40,000 FLUX",
            tiers.map(|t| t.stratus),
            theme.violet,
        ),
    ];
    let columns = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .split(area);
    for (slot, (name, collateral, count, color)) in cards.into_iter().enumerate() {
        let rect = columns[slot * 2];
        let block = panel_block_accent(name, color);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let width = inner.width as usize;
        if width < 6 || inner.height == 0 {
            continue;
        }
        let lines = match count {
            Some(count) => {
                let share = if total > 0 {
                    count as f64 / total as f64
                } else {
                    0.0
                };
                vec![
                    spread_line(
                        &fmt_int(count as i64),
                        fg_bold(color),
                        "nodes",
                        style_muted(),
                        width,
                    ),
                    Line::from(render_meter_spans(share, width, color)),
                    spread_line(
                        &format!("{:.1}%", share * 100.0),
                        style_text(),
                        collateral,
                        style_muted(),
                        width,
                    ),
                ]
            }
            None => vec![
                Line::from(Span::styled(NA, fg_bold(color))),
                Line::from(render_meter_spans(0.0, width, color)),
                Line::from(Span::styled(
                    shorten(
                        if state.is_remote {
                            "census needs in-process TUI"
                        } else {
                            "counting confirmed nodes..."
                        },
                        width,
                    ),
                    style_muted(),
                )),
            ],
        };
        render_lines(frame, inner, lines, style_panel());
    }
}

fn draw_fluxnode_readiness(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block_accent("PoN Validator Readiness", theme.success);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let width = inner.width as usize;
    let detail_w = width.saturating_sub(14);
    let snapshot = state.last_snapshot.as_ref();
    let active = crate::active_fluxnode();
    let mut lines: Vec<Line<'static>> = Vec::new();

    let synced = snapshot.is_some_and(is_synced);
    lines.push(check_line(
        synced,
        "◐",
        "Chain",
        match snapshot {
            Some(_) if synced => "synced to the network tip".to_string(),
            Some(snap) => format!("syncing, {} blocks behind", fmt_int(snap.header_gap.max(0))),
            None => "waiting for telemetry".to_string(),
        },
    ));
    if state.is_remote {
        lines.push(check_line(
            false,
            "○",
            "Operator",
            shorten("state lives in the attached daemon", detail_w),
        ));
    } else {
        lines.push(check_line(
            active.is_some(),
            "○",
            "Identity",
            shorten(
                if active.is_some() {
                    "operator key and collateral loaded"
                } else {
                    "not configured (validator only)"
                },
                detail_w,
            ),
        ));
    }
    let active_missing = active.is_none();
    if let Some(id) = active {
        let runtime = id.runtime_snapshot();
        let running = id.is_pon_minter_running();
        lines.push(check_line(
            running,
            if id.pon_minter_enabled { "◐" } else { "○" },
            "PoN minter",
            if running {
                "running".to_string()
            } else if id.pon_minter_enabled {
                "enabled, waiting for an eligible slot".to_string()
            } else {
                "disabled (ponminter=0)".to_string()
            },
        ));
        lines.push(check_line(
            runtime.last_slot_checked > 0,
            "○",
            "Slot",
            format!(
                "{} · rank {}",
                if runtime.last_slot_checked > 0 {
                    format!("#{}", fmt_int(i64::from(runtime.last_slot_checked)))
                } else {
                    "awaiting PoN tip".to_string()
                },
                runtime
                    .last_rank
                    .map(|rank| format!("#{rank}"))
                    .unwrap_or_else(|| NA.to_string())
            ),
        ));
        lines.push(check_line(
            id.pon_blocks_minted() > 0,
            "○",
            "Minted",
            format!(
                "{} block(s) this session",
                fmt_int(id.pon_blocks_minted() as i64)
            ),
        ));
    }

    // Activation guide (validator-only nodes) and the verification footer. When the panel is
    // short the guide collapses to packed directive rows so every directive stays visible.
    const DIRECTIVES: [(&str, &str); 5] = [
        ("fluxnode=1", "enable the active FluxNode"),
        ("fluxnodeprivkey=<WIF>", "operator key"),
        ("fluxnodeoutpoint=<TXID>", "collateral txid"),
        ("fluxnodeindex=<N>", "collateral output index"),
        ("ponminter=1", "produce PoN blocks"),
    ];
    let show_guide = active_missing && !state.is_remote;
    let guide_title = Line::from(Span::styled(
        shorten("Activate in flux.conf, then restart:", width),
        style_value(),
    ));
    let guide_full: Vec<Line<'static>> = DIRECTIVES
        .iter()
        .map(|(directive, note)| {
            Line::from(vec![
                Span::styled(format!("  {}", pad_right(directive, 24)), style_accent()),
                Span::styled(shorten(note, width.saturating_sub(27)), style_muted()),
            ])
        })
        .collect();
    let mut guide_compact: Vec<Line<'static>> = Vec::new();
    let mut packed = String::new();
    for (directive, _) in DIRECTIVES {
        if !packed.is_empty() && packed.len() + 2 + directive.len() > width {
            guide_compact.push(Line::from(Span::styled(
                std::mem::take(&mut packed),
                style_accent(),
            )));
        }
        packed.push_str("  ");
        packed.push_str(directive);
    }
    if !packed.is_empty() {
        guide_compact.push(Line::from(Span::styled(packed, style_accent())));
    }
    let verified = snapshot.map(|snap| {
        Line::from(Span::styled(
            shorten(
                &format!(
                    "Verified: {} PoN blocks · {} FluxNode sigs · {} payouts",
                    fmt_int(snap.pon_sig_blocks as i64),
                    fmt_int(snap.fluxnode_sig_checks as i64),
                    fmt_int(snap.payout_blocks as i64),
                ),
                width,
            ),
            style_faint(),
        ))
    });
    let compose = |compact: bool, with_verified: bool, spaced: bool| -> Vec<Line<'static>> {
        let mut out = lines.clone();
        if show_guide {
            if spaced {
                out.push(Line::raw(""));
            }
            out.push(guide_title.clone());
            out.extend(if compact {
                guide_compact.clone()
            } else {
                guide_full.clone()
            });
        }
        if let (true, Some(line)) = (with_verified, verified.as_ref()) {
            if spaced {
                out.push(Line::raw(""));
            }
            out.push(line.clone());
        }
        out
    };
    let rows = inner.height as usize;
    let lines = [
        (false, true, true),
        (false, false, true),
        (true, true, true),
        (true, true, false),
        (true, false, false),
    ]
    .into_iter()
    .map(|(compact, with_verified, spaced)| compose(compact, with_verified, spaced))
    .find(|candidate| candidate.len() <= rows)
    .unwrap_or_else(|| compose(true, false, false));
    render_lines(frame, inner, lines, style_panel());
}

fn draw_fluxnode_benchmark(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Benchmark & Operator", theme.accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let label_w = 11usize;
    let value_w = (inner.width as usize).saturating_sub(label_w);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(id) = crate::active_fluxnode() {
        let runtime = id.runtime_snapshot();
        let collateral = format!(
            "{}:{}",
            stats::hash256_to_hex(&id.collateral.hash),
            id.collateral.index
        );
        lines.push(kv_line(
            "Role",
            label_w,
            vec![Span::styled("● ACTIVE FLUXNODE", style_ok())],
        ));
        lines.push(kv_line(
            "Benchmark",
            label_w,
            vec![Span::styled(
                shorten(
                    if id.arcane {
                        "ArcaneOS (headless benchmark)"
                    } else {
                        "Standard (managed fluxbenchd)"
                    },
                    value_w,
                ),
                style_text(),
            )],
        ));
        lines.push(kv_line(
            "Collateral",
            label_w,
            vec![Span::styled(
                if state.privacy_mode {
                    crate::tui_features::MASKED_ID.to_string()
                } else {
                    shorten_middle(&collateral, value_w)
                },
                style_accent(),
            )],
        ));
        lines.push(kv_line(
            "Pubkey",
            label_w,
            vec![Span::styled(
                format!("{} bytes", id.public_key_bytes.len()),
                style_text(),
            )],
        ));
        lines.push(kv_line(
            "Confirm",
            label_w,
            vec![Span::styled(
                if runtime.last_tried_confirm_height >= 0 {
                    format!(
                        "last tried at {}",
                        fmt_int(i64::from(runtime.last_tried_confirm_height))
                    )
                } else {
                    "no confirm attempted yet".to_string()
                },
                style_text(),
            )],
        ));
        lines.push(kv_line(
            "Confirm tx",
            label_w,
            vec![Span::styled(
                runtime
                    .last_confirm_txid
                    .as_ref()
                    .map(|txid| {
                        if state.privacy_mode {
                            crate::tui_features::MASKED_ID.to_string()
                        } else {
                            shorten_middle(&stats::hash256_to_hex(txid), value_w)
                        }
                    })
                    .unwrap_or_else(|| "none yet".to_string()),
                style_muted(),
            )],
        ));
        lines.push(match runtime.last_error.as_deref() {
            Some(err) => kv_line(
                "Notice",
                label_w,
                vec![Span::styled(shorten(err, value_w), style_warn())],
            ),
            None => kv_line(
                "Health",
                label_w,
                vec![Span::styled(
                    shorten("● healthy, auto-confirm armed", value_w),
                    fg(theme.success),
                )],
            ),
        });
    } else {
        lines.push(kv_line(
            "Role",
            label_w,
            vec![Span::styled(
                if state.is_remote {
                    "● ATTACHED VIEW"
                } else {
                    "● FULL NODE"
                },
                style_key(),
            )],
        ));
        lines.push(kv_line(
            "Benchmark",
            label_w,
            vec![Span::styled(
                shorten("not required for validation", value_w),
                style_muted(),
            )],
        ));
        lines.push(kv_line(
            "",
            label_w,
            vec![Span::styled(
                shorten("fluxbenchd starts with fluxnode=1", value_w),
                style_faint(),
            )],
        ));
        if let Some(snap) = state.last_snapshot.as_ref() {
            lines.push(kv_line(
                "FN txs",
                label_w,
                vec![Span::styled(
                    fmt_int(snap.fluxnode_tx_count as i64),
                    style_text(),
                )],
            ));
            lines.push(kv_line(
                "PoN blocks",
                label_w,
                vec![Span::styled(
                    fmt_int(snap.pon_sig_blocks as i64),
                    style_text(),
                )],
            ));
        }
    }
    lines.push(kv_line(
        "Privacy",
        label_w,
        match state.proxy_endpoint() {
            Some(endpoint) => vec![
                Span::styled("● Tor ", style_violet()),
                Span::styled(shorten(&endpoint, value_w.saturating_sub(6)), style_muted()),
            ],
            None if state.privacy_mode_active() => vec![
                Span::styled("● Tor ", style_violet()),
                Span::styled("proxy active", style_muted()),
            ],
            None => vec![Span::styled("clearnet", style_muted())],
        },
    ));
    render_lines(frame, inner, lines, style_panel());
}

/// Renders the Fleet Watchtower panel inside the `2:FluxNode` tab, adapting gracefully across
/// narrow, standard, and wide terminal breakpoints.
fn draw_fluxnode_watchtower(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let snap = state.watchtower_snapshot.as_ref();
    let has_critical = snap.is_some_and(|s| s.summary.dos > 0 || s.summary.missing > 0);
    let has_expiring = snap.is_some_and(|s| {
        s.confirm_warn_blocks > 0
            && s.nodes.iter().any(|n| {
                matches!(
                    n.status,
                    WatchNodeStatus::Confirmed | WatchNodeStatus::Started
                ) && n
                    .blocks_until_confirm_expiry
                    .is_some_and(|ttl| ttl < s.confirm_warn_blocks)
            })
    });
    let accent = if has_critical {
        theme.danger
    } else if has_expiring {
        theme.warning
    } else if snap.is_some_and(|s| !s.nodes.is_empty()) {
        theme.success
    } else {
        theme.accent
    };

    let title = match snap {
        Some(s) if !s.nodes.is_empty() => {
            let mut parts = vec![format!("{} OK", fmt_int(s.summary.confirmed as i64))];
            if s.summary.dos > 0 {
                parts.push(format!("{} DOS", fmt_int(s.summary.dos as i64)));
            }
            if s.summary.missing > 0 {
                parts.push(format!("{} MISS", fmt_int(s.summary.missing as i64)));
            }
            if s.summary.started > 0 {
                parts.push(format!("{} START", fmt_int(s.summary.started as i64)));
            }
            format!(
                "Fleet Watchtower · {} ({})",
                fmt_int(s.nodes.len() as i64),
                parts.join(" · ")
            )
        }
        _ => "Fleet Watchtower".to_string(),
    };

    let block = panel_block_accent(title, accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let rows = inner.height as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);

    let Some(snap) = snap else {
        lines.push(Line::from(Span::styled(
            shorten("No watched FluxNodes configured.", width),
            style_muted(),
        )));
        if rows >= 2 {
            lines.push(Line::from(Span::styled(
                shorten(
                    "Use --watch-fluxnode <txid:vout|ip|addr> or RPC watchfluxnode add.",
                    width,
                ),
                style_faint(),
            )));
        }
        render_lines(frame, inner, lines, style_panel());
        return;
    };

    if snap.nodes.is_empty() && snap.alerts.is_empty() {
        lines.push(Line::from(Span::styled(
            shorten("No watched FluxNodes configured.", width),
            style_muted(),
        )));
        if rows >= 2 {
            lines.push(Line::from(Span::styled(
                shorten(
                    "Use --watch-fluxnode <txid:vout|ip|addr> or RPC watchfluxnode add.",
                    width,
                ),
                style_faint(),
            )));
        }
        if rows >= 3 && snap.webhook.configured {
            let wh_line = if snap.webhook.blocked_by_proxy {
                "Webhook: blocked in Tor/proxy mode (fail-closed)".to_string()
            } else {
                let endpoint = if state.privacy_mode {
                    "<hidden>"
                } else {
                    snap.webhook.endpoint.as_deref().unwrap_or("<configured>")
                };
                format!(
                    "Webhook: {} ({endpoint})",
                    snap.webhook.format.as_deref().unwrap_or("auto"),
                )
            };
            let style = if snap.webhook.blocked_by_proxy {
                style_warn()
            } else {
                style_muted()
            };
            lines.push(Line::from(Span::styled(shorten(&wh_line, width), style)));
        }
        render_lines(frame, inner, lines, style_panel());
        return;
    }

    // Reserve lines for recent watchtower alerts when present and height allows.
    let alert_rows = if snap.alerts.is_empty() || rows < 3 {
        0
    } else if rows >= 9 {
        snap.alerts.len().min(3)
    } else if rows >= 6 {
        snap.alerts.len().min(2)
    } else {
        1
    };

    // Optional column header + webhook indicator on comfortable heights.
    let show_header = rows >= 4 + usize::from(alert_rows > 0) && width >= 54;
    if show_header {
        let left_hdr = if width >= 88 {
            "NODE               TIER     STATUS      RANK           PAYOUT ETA       CONFIRM"
        } else {
            "NODE          TIER STATUS      RANK         ETA    TTL"
        };
        let wh_badge = if snap.webhook.configured {
            if snap.webhook.blocked_by_proxy {
                Some(("webhook:tor-blocked", style_warn()))
            } else if snap.webhook.enabled {
                Some(("webhook:armed", style_ok()))
            } else {
                Some(("webhook:off", style_muted()))
            }
        } else {
            None
        };
        if let Some((badge, bstyle)) = wh_badge {
            lines.push(spread_line(
                &shorten(left_hdr, width.saturating_sub(badge.len() + 2)),
                style_faint(),
                badge,
                bstyle,
                width,
            ));
        } else {
            lines.push(Line::from(Span::styled(
                shorten(left_hdr, width),
                style_faint(),
            )));
        }
    }

    let node_budget = rows.saturating_sub(lines.len()).saturating_sub(alert_rows);
    let total_nodes = snap.nodes.len();
    let max_node_lines = if total_nodes > node_budget && node_budget >= 2 {
        node_budget - 1
    } else {
        node_budget.min(total_nodes)
    };

    for (idx, node) in snap.nodes.iter().take(max_node_lines).enumerate() {
        let raw_name = if state.privacy_mode {
            format!("node #{} (hidden)", idx + 1)
        } else {
            crate::p2p::sanitize_terminal_text(&node.display_name())
        };
        let (pill_text, pill_tone) = match node.status {
            WatchNodeStatus::Confirmed => ("CONFIRMED", PillTone::Success),
            WatchNodeStatus::Started => ("STARTED", PillTone::Active),
            WatchNodeStatus::Dos => ("DOS", PillTone::Danger),
            WatchNodeStatus::Missing => ("MISSING", PillTone::Warning),
        };
        let rank_str = match (node.rank, node.tier_total) {
            (Some(r), Some(t)) => format!("#{} / {}", fmt_int(r as i64), fmt_int(t as i64)),
            _ => NA.to_string(),
        };
        let eta_str = match (node.est_seconds_to_payout, node.est_blocks_to_payout) {
            (Some(secs), Some(blocks)) if width >= 88 => {
                format!(
                    "~{} ({}b)",
                    format_eta_compact(secs),
                    fmt_int(blocks as i64)
                )
            }
            (Some(secs), _) => format!("~{}", format_eta_compact(secs)),
            _ => NA.to_string(),
        };
        let (ttl_str, ttl_style) = match (node.blocks_until_confirm_expiry, node.dos_eligible_in) {
            (Some(ttl), _) => {
                let st = if snap.confirm_warn_blocks > 0 && ttl < snap.confirm_warn_blocks {
                    style_warn()
                } else {
                    style_ok()
                };
                (format!("TTL {}b", fmt_int(i64::from(ttl))), st)
            }
            (None, Some(dos_rem)) => (
                format!("DOS {}b", fmt_int(i64::from(dos_rem))),
                style_error(),
            ),
            _ => (NA.to_string(), style_muted()),
        };

        if width >= 88 {
            let name_col = pad_right(&shorten_middle(&raw_name, 18), 19);
            let tier_col = pad_right(node.tier.as_str(), 8);
            let rank_col = pad_right(&rank_str, 14);
            let eta_col = pad_right(&eta_str, 16);
            let mut spans = vec![
                Span::styled(name_col, style_text()),
                Span::styled(tier_col, style_muted()),
                Span::styled(format!(" {pill_text} "), pill_style(pill_tone, false)),
                Span::raw(" "),
                Span::styled(rank_col, style_value()),
                Span::styled(eta_col, style_accent()),
                Span::styled(ttl_str, ttl_style),
            ];
            if width >= 112 && (node.observed_payouts > 0 || node.observed_pon_mints > 0) {
                spans.push(Span::styled(
                    format!(
                        "  P:{} M:{}",
                        node.observed_payouts, node.observed_pon_mints
                    ),
                    style_faint(),
                ));
            }
            lines.push(Line::from(spans));
        } else if width >= 54 {
            let name_col = pad_right(&shorten_middle(&raw_name, 12), 13);
            let tier_col = pad_right(node.tier.short_label(), 4);
            let rank_col = pad_right(&rank_str, 12);
            let eta_col = pad_right(&eta_str, 7);
            lines.push(Line::from(vec![
                Span::styled(name_col, style_text()),
                Span::styled(tier_col, style_muted()),
                Span::styled(format!(" {pill_text} "), pill_style(pill_tone, false)),
                Span::raw(" "),
                Span::styled(rank_col, style_value()),
                Span::styled(eta_col, style_accent()),
                Span::styled(ttl_str, ttl_style),
            ]));
        } else {
            let name_w = width.saturating_sub(pill_text.len() + 14).max(4);
            let tail = if rank_str != NA {
                format!(" {rank_str}")
            } else if ttl_str != NA {
                format!(" {ttl_str}")
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::styled(shorten_middle(&raw_name, name_w), style_text()),
                Span::raw(" "),
                Span::styled(format!(" {pill_text} "), pill_style(pill_tone, false)),
                Span::styled(
                    shorten(&tail, width.saturating_sub(name_w + pill_text.len() + 3)),
                    style_muted(),
                ),
            ]));
        }
    }

    if total_nodes > max_node_lines && lines.len() < rows.saturating_sub(alert_rows) {
        let hidden = total_nodes - max_node_lines;
        lines.push(Line::from(Span::styled(
            shorten(&format!("… +{hidden} more watched node(s)"), width),
            style_faint(),
        )));
    }

    if alert_rows > 0 {
        for alert in snap.alerts.iter().take(alert_rows) {
            if lines.len() >= rows {
                break;
            }
            let (glyph, glyph_style) = match alert.severity {
                AlertSeverity::Critical => ("! ", style_error()),
                AlertSeverity::Warning => ("▲ ", style_warn()),
                AlertSeverity::Info => ("• ", style_accent()),
            };
            let who = if state.privacy_mode {
                snap.nodes
                    .iter()
                    .position(|n| n.state_key == alert.node_key || n.target == alert.node_key)
                    .map(|i| format!("node #{} (hidden)", i + 1))
                    .unwrap_or_else(|| "node (hidden)".to_string())
            } else {
                crate::p2p::sanitize_terminal_text(
                    alert.label.as_deref().unwrap_or(&alert.node_key),
                )
            };
            let msg = crate::p2p::sanitize_terminal_text(&alert.message);
            let text = format!("Alert #{}: {who} — {msg}", alert.height);
            lines.push(Line::from(vec![
                Span::styled(glyph, glyph_style),
                Span::styled(shorten(&text, width.saturating_sub(2)), style_muted()),
            ]));
        }
    }

    render_lines(frame, inner, lines, style_panel());
}

/// FluxNode tab: tier census cards, PoN validator readiness, benchmark / operator state,
/// Fleet Watchtower panel, and a FluxNode-scoped activity feed.
fn draw_fluxnode(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    if area.width < 24 || area.height < 6 {
        return;
    }
    let has_watchtower_data = state
        .watchtower_snapshot
        .as_ref()
        .is_some_and(|s| !s.nodes.is_empty() || !s.alerts.is_empty());

    if area.height >= 26 {
        let feed_rows: u16 = if area.height >= 34 { 6 } else { 5 };
        let (middle_constraint, wt_constraint) = if has_watchtower_data {
            let mid_h: u16 = if area.height >= 38 { 12 } else { 10 };
            (Constraint::Length(mid_h), Constraint::Min(7))
        } else {
            (Constraint::Min(9), Constraint::Length(4))
        };
        let [tiers, middle, watchtower, feed] = Layout::vertical([
            Constraint::Length(5),
            middle_constraint,
            wt_constraint,
            Constraint::Length(feed_rows),
        ])
        .areas(area);

        draw_fluxnode_tier_cards(frame, state, tiers);

        if middle.height >= 3 {
            if middle.width >= 104 {
                let [left, _gap, right] = Layout::horizontal([
                    Constraint::Percentage(54),
                    Constraint::Length(1),
                    Constraint::Min(0),
                ])
                .areas(middle);
                draw_fluxnode_readiness(frame, state, left);
                draw_fluxnode_benchmark(frame, state, right);
            } else {
                let operator_rows: u16 = if crate::active_fluxnode().is_some() {
                    9
                } else {
                    7
                };
                let [top, bottom] = Layout::vertical([
                    Constraint::Min(4),
                    Constraint::Length(operator_rows.min(middle.height / 2)),
                ])
                .areas(middle);
                draw_fluxnode_readiness(frame, state, top);
                draw_fluxnode_benchmark(frame, state, bottom);
            }
        }

        if watchtower.height >= 3 {
            draw_fluxnode_watchtower(frame, state, watchtower);
        }

        if feed_rows > 0 {
            let entries = collect_activity(state, feed.height as usize, |target, msg| {
                let haystack = format!("{target} {msg}").to_ascii_lowercase();
                [
                    "fluxnode",
                    "pon",
                    "bench",
                    "confirm",
                    "minter",
                    "watchtower",
                ]
                .iter()
                .any(|needle| haystack.contains(needle))
            });
            draw_activity_feed(
                frame,
                feed,
                "FluxNode Activity",
                th().success,
                &entries,
                "No FluxNode or PoN events captured yet.",
            );
        }
        return;
    }

    // Compact terminal heights (< 26 rows, e.g. 80x24): preserve activation guide legibility
    // while giving Fleet Watchtower dedicated space whenever nodes are watched.
    let [tiers, body] = Layout::vertical([Constraint::Length(5), Constraint::Min(0)]).areas(area);
    draw_fluxnode_tier_cards(frame, state, tiers);
    if body.height < 3 {
        return;
    }

    if has_watchtower_data {
        let wt_rows = (body.height / 2).max(5).min(body.height.saturating_sub(3));
        let [top, watchtower] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(wt_rows)]).areas(body);
        if top.width >= 60 {
            let [left, _gap, right] = Layout::horizontal([
                Constraint::Percentage(54),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(top);
            draw_fluxnode_readiness(frame, state, left);
            draw_fluxnode_benchmark(frame, state, right);
        } else {
            draw_fluxnode_readiness(frame, state, top);
        }
        draw_fluxnode_watchtower(frame, state, watchtower);
    } else {
        let operator_rows: u16 = if crate::active_fluxnode().is_some() {
            10
        } else {
            8
        };
        let [top, bottom] = Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(operator_rows.min(body.height / 2)),
        ])
        .areas(body);
        draw_fluxnode_readiness(frame, state, top);
        if bottom.width >= 64 {
            let [left, _gap, right] = Layout::horizontal([
                Constraint::Percentage(50),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(bottom);
            draw_fluxnode_benchmark(frame, state, left);
            draw_fluxnode_watchtower(frame, state, right);
        } else {
            draw_fluxnode_benchmark(frame, state, bottom);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: Stats
// ---------------------------------------------------------------------------------------------

/// Compact FLUX amount for narrow cards (`440.12M`, `12.5K`, `3.25`).
fn fmt_flux_compact(zat: i64) -> String {
    let flux = zat as f64 / 100_000_000.0;
    let magnitude = flux.abs();
    if magnitude >= 1_000_000.0 {
        format!("{:.2}M", flux / 1_000_000.0)
    } else if magnitude >= 1_000.0 {
        format!("{:.1}K", flux / 1_000.0)
    } else {
        format!("{flux:.2}")
    }
}

fn fmt_duration_us(us: f64) -> String {
    if !us.is_finite() || us <= 0.0 {
        "0".to_string()
    } else if us >= 1_000_000.0 {
        format!("{:.2} s", us / 1_000_000.0)
    } else if us >= 1_000.0 {
        format!("{:.2} ms", us / 1_000.0)
    } else {
        format!("{us:.0} µs")
    }
}

struct LatencyStage {
    name: &'static str,
    detail: &'static str,
    unit: &'static str,
    total_us: u64,
    samples: u64,
    color: Color,
}

/// Cumulative validation latency by stage: header checks, script verification, shielded proof
/// verification, UTXO / index connect work, and storage (flat files plus commit).
fn latency_stages(snapshot: &StatsSnapshot) -> [LatencyStage; 5] {
    let theme = th();
    [
        LatencyStage {
            name: "header",
            detail: "header validation",
            unit: "hdr",
            total_us: snapshot.header_validate_us,
            samples: snapshot.header_validate_headers,
            color: theme.brand,
        },
        LatencyStage {
            name: "script",
            detail: "signature and script checks",
            unit: "blk",
            total_us: snapshot.script_us,
            samples: snapshot.script_blocks,
            color: theme.accent,
        },
        LatencyStage {
            name: "shielded",
            detail: "Sprout and Sapling proofs",
            unit: "tx",
            total_us: snapshot.shielded_us,
            samples: snapshot.shielded_txs,
            color: theme.violet,
        },
        LatencyStage {
            name: "connect",
            detail: "UTXO, index and anchor updates",
            unit: "blk",
            total_us: snapshot
                .utxo_us
                .saturating_add(snapshot.index_us)
                .saturating_add(snapshot.anchor_us),
            samples: snapshot.utxo_blocks,
            color: theme.success,
        },
        LatencyStage {
            name: "storage",
            detail: "flat files and commit",
            unit: "blk",
            total_us: snapshot.flatfile_us.saturating_add(snapshot.commit_us),
            samples: snapshot.commit_blocks.max(snapshot.flatfile_blocks),
            color: theme.warning,
        },
    ]
}

fn draw_stats_supply_cards(frame: Frame<'_, '_>, snapshot: Option<&StatsSnapshot>, area: Rect) {
    let theme = th();
    let total = snapshot.and_then(|snap| snap.supply_total_zat);
    let cards: [(&str, Option<i64>, Color); 4] = [
        ("Total Supply", total, theme.brand),
        (
            "Transparent",
            snapshot.and_then(|snap| snap.supply_transparent_zat),
            theme.accent,
        ),
        (
            "Sprout",
            snapshot.and_then(|snap| snap.supply_sprout_zat),
            theme.warning,
        ),
        (
            "Sapling",
            snapshot.and_then(|snap| snap.supply_sapling_zat),
            theme.violet,
        ),
    ];
    let columns = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .split(area);
    for (slot, (title, value, color)) in cards.into_iter().enumerate() {
        let rect = columns[slot * 2];
        let block = panel_block_accent(title, color);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let width = inner.width as usize;
        if width < 4 || inner.height == 0 {
            continue;
        }
        let amount = value
            .map(|zat| format!("{} FLUX", fmt_flux_compact(zat)))
            .unwrap_or_else(|| NA.to_string());
        let share = match (value, total) {
            (Some(value), Some(total)) if total > 0 && slot > 0 => {
                format!(
                    "{:.2}% of supply",
                    value.max(0) as f64 / total as f64 * 100.0
                )
            }
            _ if slot == 0 => "circulating".to_string(),
            _ => String::new(),
        };
        render_lines(
            frame,
            inner,
            vec![
                Line::from(Span::styled(shorten(&amount, width), fg_bold(color))),
                Line::from(Span::styled(shorten(&share, width), style_muted())),
            ],
            style_panel(),
        );
    }
}

fn draw_stats_distribution(frame: Frame<'_, '_>, snapshot: Option<&StatsSnapshot>, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Supply Distribution", theme.violet);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 12 || inner.height == 0 {
        return;
    }
    let pools: [(&str, Option<i64>, Color, &str); 3] = [
        (
            "Transparent",
            snapshot.and_then(|snap| snap.supply_transparent_zat),
            theme.accent,
            "public t-address outputs",
        ),
        (
            "Sprout",
            snapshot.and_then(|snap| snap.supply_sprout_zat),
            theme.warning,
            "legacy shielded pool (zc addresses)",
        ),
        (
            "Sapling",
            snapshot.and_then(|snap| snap.supply_sapling_zat),
            theme.violet,
            "current shielded pool (z addresses)",
        ),
    ];
    let sum: f64 = pools
        .iter()
        .map(|(_, value, _, _)| value.unwrap_or(0).max(0) as f64)
        .sum();

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(4);
    if sum > 0.0 {
        // Largest-remainder style fill: each pool gets its rounded share, the last absorbs drift.
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(3);
        let mut used = 0usize;
        for (index, (_, value, color, _)) in pools.iter().enumerate() {
            let amount = value.unwrap_or(0).max(0) as f64;
            let cells = if index + 1 == pools.len() {
                width.saturating_sub(used)
            } else {
                let mut cells = ((amount / sum) * width as f64).round() as usize;
                if amount > 0.0 && cells == 0 {
                    cells = 1;
                }
                cells.min(width.saturating_sub(used))
            };
            if cells > 0 {
                spans.push(Span::styled("█".repeat(cells), fg(*color)));
                used += cells;
            }
        }
        lines.push(Line::from(spans));
    } else {
        lines.push(Line::from(render_block_gauge(0.0, width, theme.border)));
    }
    for (name, value, color, note) in pools {
        let amount = value.map(fmt_flux).unwrap_or_else(|| NA.to_string());
        let percent = match value {
            Some(value) if sum > 0.0 => format!("{:>6.2}%", value.max(0) as f64 / sum * 100.0),
            _ => "     -".to_string(),
        };
        let fixed = 2 + 12 + text_width(&percent) + 2 + text_width(&amount);
        let note_w = width.saturating_sub(fixed + 2);
        let mut spans = vec![
            Span::styled("● ", fg(color)),
            Span::styled(pad_right(name, 12), style_text()),
            Span::styled(percent, fg_bold(color)),
            Span::raw("  "),
            Span::styled(amount, style_text()),
        ];
        if note_w >= 12 {
            spans.push(Span::styled(
                format!("  {}", shorten(note, note_w)),
                style_faint(),
            ));
        }
        lines.push(Line::from(spans));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_stats_latency(frame: Frame<'_, '_>, snapshot: Option<&StatsSnapshot>, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Validation Latency", theme.accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 20 || inner.height == 0 {
        return;
    }
    let Some(snapshot) = snapshot else {
        render_lines(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Waiting for validation telemetry...",
                style_muted(),
            ))],
            style_panel(),
        );
        return;
    };
    let stages = latency_stages(snapshot);
    let grand_total: u64 = stages
        .iter()
        .map(|stage| stage.total_us)
        .fold(0u64, u64::saturating_add);
    const NAME_W: usize = 9;
    const AVG_W: usize = 15;
    const TOTAL_W: usize = 10;
    const PCT_W: usize = 6;
    let fixed = NAME_W + AVG_W + TOTAL_W + PCT_W + 2;
    let bar_w = width.saturating_sub(fixed).min(28);
    let detail_w = width.saturating_sub(fixed + bar_w + 2);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(stages.len() + 1);
    lines.push(Line::from(Span::styled(
        shorten(
            &format!(
                "{}{}{}{}",
                pad_right("STAGE", NAME_W),
                pad_right("AVERAGE", AVG_W),
                pad_right("TOTAL", TOTAL_W),
                "SHARE"
            ),
            width,
        ),
        style_table_header(),
    )));
    for stage in stages {
        let average = if stage.samples > 0 {
            format!(
                "{}/{}",
                fmt_duration_us(stage.total_us as f64 / stage.samples as f64),
                stage.unit
            )
        } else {
            NA.to_string()
        };
        let share = if grand_total > 0 {
            stage.total_us as f64 / grand_total as f64
        } else {
            0.0
        };
        let mut spans = vec![
            Span::styled(pad_right(stage.name, NAME_W), fg_bold(stage.color)),
            Span::styled(
                pad_right(&shorten(&average, AVG_W - 1), AVG_W),
                style_text(),
            ),
            Span::styled(
                pad_right(&fmt_duration_us(stage.total_us as f64), TOTAL_W),
                style_muted(),
            ),
            Span::styled(
                pad_right(&format!("{:.1}%", share * 100.0), PCT_W),
                style_text(),
            ),
        ];
        if bar_w >= 6 {
            spans.push(Span::raw(" "));
            spans.extend(render_meter_spans(share, bar_w, stage.color));
        }
        if detail_w >= 12 {
            spans.push(Span::styled(
                format!("  {}", shorten(stage.detail, detail_w)),
                style_faint(),
            ));
        }
        lines.push(Line::from(spans));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_stats_chain(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let block = panel_block("Chain & Consensus");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let label_w = 10usize;
    let value_w = (inner.width as usize).saturating_sub(label_w);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match state.last_snapshot.as_ref() {
        Some(snapshot) => {
            lines.push(kv_line(
                "Tip",
                label_w,
                vec![
                    Span::styled(
                        fmt_int(i64::from(snapshot.best_block_height)),
                        style_value(),
                    ),
                    Span::styled(" / ", style_muted()),
                    Span::styled(
                        fmt_int(i64::from(snapshot.best_header_height)),
                        style_accent(),
                    ),
                    Span::styled(" headers", style_muted()),
                ],
            ));
            lines.push(kv_line(
                "Sync",
                label_w,
                vec![
                    Span::styled(
                        snapshot.sync_state.clone(),
                        if is_synced(snapshot) {
                            style_ok()
                        } else {
                            style_warn()
                        },
                    ),
                    Span::styled(
                        format!(" · gap {}", fmt_int(snapshot.header_gap.max(0))),
                        style_muted(),
                    ),
                ],
            ));
            lines.push(kv_line(
                "Uptime",
                label_w,
                vec![
                    Span::styled(format_hms(snapshot.uptime_secs), style_text()),
                    Span::styled(format!(" · {}", snapshot.backend), style_muted()),
                ],
            ));
            if let Some(hash) = snapshot.best_block_hash.as_deref() {
                lines.push(kv_line(
                    "Tip hash",
                    label_w,
                    vec![Span::styled(shorten_middle(hash, value_w), style_muted())],
                ));
            }
            lines.push(kv_line(
                "Consensus",
                label_w,
                vec![Span::styled(
                    shorten("PoN + Equihash · deterministic FluxNode tiers", value_w),
                    style_text(),
                )],
            ));
            lines.push(kv_line(
                "Proofs",
                label_w,
                vec![Span::styled(
                    shorten("embedded Groth16 verifying keys", value_w),
                    style_muted(),
                )],
            ));
            let filters_str = if snapshot.block_filter_index_enabled {
                match snapshot.block_filter_index_height {
                    Some(h) => format!("BIP157 #{}", fmt_int(i64::from(h))),
                    None => "BIP157 indexing".to_string(),
                }
            } else {
                "BIP157 off".to_string()
            };
            let electrum_str = if snapshot.electrum_enabled {
                snapshot
                    .electrum_addr
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "enabled".to_string())
            } else {
                "off".to_string()
            };
            let esplora_str = if snapshot.esplora_enabled {
                snapshot
                    .esplora_addr
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "enabled".to_string())
            } else {
                "off".to_string()
            };
            lines.push(kv_line(
                "Electrum",
                label_w,
                vec![Span::styled(
                    shorten(&electrum_str, value_w),
                    if snapshot.electrum_enabled {
                        style_accent()
                    } else {
                        style_muted()
                    },
                )],
            ));
            lines.push(kv_line(
                "Esplora",
                label_w,
                vec![Span::styled(
                    shorten(&esplora_str, value_w),
                    if snapshot.esplora_enabled {
                        style_accent()
                    } else {
                        style_muted()
                    },
                )],
            ));
            lines.push(kv_line(
                "Filters",
                label_w,
                vec![Span::styled(
                    shorten(&filters_str, value_w),
                    if snapshot.block_filter_index_enabled {
                        style_accent()
                    } else {
                        style_muted()
                    },
                )],
            ));
            if let Some(url) = state.local_explorer_url() {
                let row_y = inner.y + lines.len() as u16;
                if row_y < inner.bottom() {
                    let mut row = PillRow::new(Rect::new(inner.x, row_y, inner.width, 1));
                    row.text(pad_right("Explorer", label_w), style_muted());
                    row.pill(
                        state,
                        &format!("↗ Open {url}"),
                        UiButtonAction::OpenLocalExplorer,
                        PillTone::Active,
                    );
                    lines.push(row.line());
                }
            }
        }
        None => lines.push(Line::from(Span::styled(
            "Waiting for chain stats...",
            style_muted(),
        ))),
    }
    render_lines(frame, inner, lines, style_panel());
}

/// Stats tab: supply by pool (Transparent, Sprout, Sapling with an explicit legend), validation
/// latency by stage, and chain / consensus facts.
fn draw_stats(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if area.width < 24 || area.height < 6 {
        return;
    }
    let snapshot = state.last_snapshot.as_ref();
    let [cards, distribution, bottom] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(6),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_stats_supply_cards(frame, snapshot, cards);
    draw_stats_distribution(frame, snapshot, distribution);
    if bottom.height < 3 {
        return;
    }
    if bottom.width >= 110 {
        let [latency, _gap, chain] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(46),
        ])
        .areas(bottom);
        draw_stats_latency(frame, snapshot, latency);
        draw_stats_chain(frame, state, chain);
    } else if bottom.height >= 12 {
        let [latency, chain] =
            Layout::vertical([Constraint::Length(8), Constraint::Min(0)]).areas(bottom);
        draw_stats_latency(frame, snapshot, latency);
        draw_stats_chain(frame, state, chain);
    } else {
        draw_stats_latency(frame, snapshot, bottom);
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: Peers
// ---------------------------------------------------------------------------------------------

/// Clamps a table selection to `len` rows and returns the selected index.
fn clamp_table_selection(table: &mut TableState, len: usize) -> Option<usize> {
    if len == 0 {
        table.select(None);
        None
    } else {
        let selected = table.selected().unwrap_or(0).min(len - 1);
        table.select(Some(selected));
        Some(selected)
    }
}

/// Registers one hit-box per visible table row (rows start one line below `content.y`, under
/// the header) and returns the number of visible data rows.
fn register_table_rows(
    state: &mut TuiState,
    content: Rect,
    offset: usize,
    len: usize,
    action: impl Fn(usize) -> UiButtonAction,
) -> usize {
    let view = content.height.saturating_sub(1) as usize;
    for line in 0..view {
        let index = offset + line;
        if index >= len {
            break;
        }
        state.register_button(
            Rect::new(content.x, content.y + 1 + line as u16, content.width, 1),
            action(index),
        );
    }
    view
}

fn sort_arrow(descending: bool) -> &'static str {
    if descending {
        "▼"
    } else {
        "▲"
    }
}

/// `out 8 ██████████████░░░░░░ in 4` bar: outbound and inbound shares of the connection set.
fn peer_direction_bar(summary: &PeerSummary, width: usize) -> Line<'static> {
    let theme = th();
    let left = format!("out {} ", summary.outbound);
    let right = format!(" in {}", summary.inbound);
    let bar = width.saturating_sub(text_width(&left) + text_width(&right));
    let mut spans = vec![Span::styled(left, fg_bold(theme.cyan))];
    spans.extend(tui_visuals::render_stacked_bar(
        &[
            (summary.outbound as f64, theme.cyan),
            (summary.inbound as f64, theme.success),
        ],
        bar,
        theme.border,
        is_mono(),
    ));
    spans.push(Span::styled(right, fg_bold(theme.success)));
    Line::from(spans)
}

/// Shortens an onion address to `max` cells while keeping the `.onion:port` suffix readable.
fn shorten_onion(addr: &str, max: usize) -> String {
    if text_width(addr) <= max {
        return addr.to_string();
    }
    let Some(split) = addr.rfind(".onion") else {
        return shorten_middle(addr, max);
    };
    let (label, suffix) = addr.split_at(split);
    let suffix_w = text_width(suffix);
    if max < suffix_w + 4 {
        return shorten_middle(addr, max);
    }
    let head: String = label.chars().take(max - suffix_w - 1).collect();
    format!("{head}…{suffix}")
}

/// Peers tab: inbound / outbound summary bar and a sortable, scrollable peer table. `s` cycles
/// the sort column (Height, RTT, Role, Dir, Client) and `S` reverses it.
fn draw_peers(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
    area: Rect,
) {
    if area.width < 24 || area.height < 6 {
        return;
    }
    let theme = th();
    let mut rows = collect_peer_rows(state, peer_registry);
    let summary = peer_summary(state, &rows, peer_registry, net_totals);
    sort_peer_rows(&mut rows, state.peers_sort, state.peers_sort_desc);
    let sort = state.peers_sort;
    let arrow = sort_arrow(state.peers_sort_desc);
    let [summary_area, table_area] =
        Layout::vertical([Constraint::Length(4), Constraint::Min(0)]).areas(area);

    // --- Summary bar -------------------------------------------------------------------------
    let block = panel_block_accent("Network", theme.success);
    let inner = block.inner(summary_area);
    frame.render_widget(block, summary_area);
    if inner.width >= 12 && inner.height > 0 {
        let mut stack = RowStack::new(inner);
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            if rect.width >= 56 {
                for option in [
                    PeerSort::Height,
                    PeerSort::Rtt,
                    PeerSort::Role,
                    PeerSort::Dir,
                    PeerSort::Client,
                ] {
                    let active = option == sort;
                    let lbl = if active {
                        format!("{} {arrow}", option.label())
                    } else {
                        option.label().to_string()
                    };
                    row.pill(
                        state,
                        &lbl,
                        UiButtonAction::PeersSetSort(option),
                        if active {
                            PillTone::Active
                        } else {
                            PillTone::Normal
                        },
                    );
                }
            } else {
                let label = format!("Sort: {} {arrow} (s)", sort.label());
                row.pill(
                    state,
                    &label,
                    UiButtonAction::PeersCycleSort,
                    PillTone::Active,
                );
            }
            let fmt_bytes =
                |value: Option<u64>| value.map(fmt_bytes_short).unwrap_or_else(|| NA.to_string());
            row.text(
                format!(
                    "{} peers · {} v2 · ↓ {} ↑ {} · {} FluxdRust · {} onion",
                    summary.total,
                    summary.v2,
                    fmt_bytes(summary.bytes_recv),
                    fmt_bytes(summary.bytes_sent),
                    rows.iter().filter(|peer| peer.is_fluxd_rust()).count(),
                    rows.iter().filter(|peer| peer.is_onion()).count(),
                ),
                style_muted(),
            );
            stack.push(row.line());
        }
        stack.push(peer_direction_bar(&summary, inner.width as usize));
        stack.render(frame, style_panel());
    }

    // --- Table -------------------------------------------------------------------------------
    let show_rtt = rows.iter().any(|peer| peer.rtt_ms.is_some());
    let title = if sort == PeerSort::Rtt && !show_rtt {
        format!("Peers ({}) · RTT not reported, ordered by role", rows.len())
    } else {
        format!("Peers ({})", rows.len())
    };
    let block = panel_block(title);
    let inner = block.inner(table_area);
    frame.render_widget(block, table_area);
    if inner.width < 20 || inner.height < 2 {
        state.peers_view_rows = 1;
        return;
    }
    if rows.is_empty() {
        clamp_table_selection(&mut state.peers_table, 0);
        state.peers_view_rows = 1;
        let hint = if state.is_remote {
            "No peers reported by the attached daemon yet."
        } else {
            "No peers connected yet. Outbound connections start once the node is running."
        };
        render_wrapped(
            frame,
            inner,
            vec![Line::from(Span::styled(hint, style_muted()))],
            style_panel(),
        );
        return;
    }

    let (table_rect, detail_rect) = if inner.height >= 8 {
        let [table, detail] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        (table, Some(detail))
    } else {
        (inner, None)
    };
    let (content, bar) = split_scrollbar(table_rect);
    state.hit.push_scroll(table_rect, ScrollTarget::Peers);
    let show_bytes = content.width >= 96;

    let head = |label: &str, key: Option<PeerSort>| -> Cell<'static> {
        if key == Some(sort) {
            Cell::from(format!("{label} {arrow}"))
        } else {
            Cell::from(label.to_string())
        }
    };
    let mut header = vec![
        head("ROLE", Some(PeerSort::Role)),
        head("DIR", Some(PeerSort::Dir)),
        head("HEIGHT", Some(PeerSort::Height)),
    ];
    // Explicit column widths: the client column gets what its widest entry needs, the address
    // column takes the rest, so neither is clipped while the other has slack.
    let mut fixed: u16 = 6 + 6 + 9;
    let mut columns: u16 = 5;
    if show_rtt {
        fixed += 7;
        columns += 1;
    }
    if show_bytes {
        fixed += 18;
        columns += 2;
    }
    let flexible = content.width.saturating_sub(fixed + (columns - 1));
    let client_pref = rows
        .iter()
        .map(|peer| text_width(&peer.user_agent) + if peer.is_fluxd_rust() { 2 } else { 0 })
        .max()
        .unwrap_or(0)
        .clamp(8, 26) as u16;
    let client_w = client_pref
        .min(flexible.saturating_sub(21))
        .max(8)
        .min(flexible);
    let addr_w = flexible.saturating_sub(client_w);
    let mut widths = vec![
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(9),
    ];
    if show_rtt {
        header.push(head("RTT", Some(PeerSort::Rtt)));
        widths.push(Constraint::Length(7));
    }
    header.push(head("ADDRESS", None));
    widths.push(Constraint::Length(addr_w));
    header.push(head("CLIENT", Some(PeerSort::Client)));
    widths.push(Constraint::Length(client_w));
    if show_bytes {
        header.push(head("RECV", None));
        widths.push(Constraint::Length(9));
        header.push(head("SENT", None));
        widths.push(Constraint::Length(9));
    }

    let table_rows: Vec<Row<'static>> = rows
        .iter()
        .enumerate()
        .map(|(index, peer)| {
            let role_style = match peer.kind.as_str() {
                "block" => style_accent(),
                "header" => fg(theme.success),
                _ => style_muted(),
            };
            let dir_cell = if peer.is_v2() {
                Cell::from(Line::from(vec![
                    Span::styled(
                        if peer.inbound { "in " } else { "out " },
                        if peer.inbound {
                            fg(theme.success)
                        } else {
                            style_accent()
                        },
                    ),
                    Span::styled("v2", style_ok()),
                ]))
            } else {
                Cell::from(Span::styled(
                    if peer.inbound { "in" } else { "out" },
                    if peer.inbound {
                        fg(theme.success)
                    } else {
                        style_accent()
                    },
                ))
            };
            let mut cells = vec![
                Cell::from(Span::styled(peer.kind.clone(), role_style)),
                dir_cell,
                Cell::from(fmt_int(i64::from(peer.start_height))),
            ];
            if show_rtt {
                cells.push(Cell::from(
                    peer.rtt_ms
                        .map(|ms| format!("{ms} ms"))
                        .unwrap_or_else(|| NA.to_string()),
                ));
            }
            cells.push(if peer.is_onion() {
                Cell::from(Line::from(vec![
                    Span::styled("◆ ", style_violet()),
                    Span::styled(
                        shorten_onion(&peer.addr, (addr_w as usize).saturating_sub(2)),
                        style_violet(),
                    ),
                ]))
            } else {
                Cell::from(shorten_middle(&peer.addr, addr_w as usize))
            });
            cells.push(if peer.is_fluxd_rust() {
                Cell::from(Line::from(vec![
                    Span::styled("● ", style_ok()),
                    Span::styled(
                        shorten(&peer.user_agent, (client_w as usize).saturating_sub(2)),
                        style_ok(),
                    ),
                ]))
            } else {
                Cell::from(Span::styled(
                    shorten(&peer.user_agent, client_w as usize),
                    style_muted(),
                ))
            });
            if show_bytes {
                cells.push(Cell::from(fmt_bytes_short(peer.bytes_recv)));
                cells.push(Cell::from(fmt_bytes_short(peer.bytes_sent)));
            }
            let bg = if state.hovered_button == Some(UiButtonAction::PeerSelect(index)) {
                theme.raised
            } else {
                zebra_bg(index)
            };
            Row::new(cells).style(Style::default().fg(theme.text).bg(bg))
        })
        .collect();

    let selected = clamp_table_selection(&mut state.peers_table, rows.len());
    let table = Table::new(table_rows, widths)
        .header(Row::new(header).style(style_table_header()))
        .column_spacing(1)
        .row_highlight_style(style_selected())
        .style(style_panel());
    frame.render_stateful_widget(table, content, &mut state.peers_table);
    let offset = state.peers_table.offset();
    let view = register_table_rows(
        state,
        content,
        offset,
        rows.len(),
        UiButtonAction::PeerSelect,
    );
    state.peers_view_rows = view.max(1);
    render_vertical_scrollbar(
        frame,
        Rect::new(bar.x, bar.y + 1, bar.width, bar.height.saturating_sub(1)),
        rows.len(),
        offset,
        view,
    );

    if let (Some(detail), Some(peer)) = (detail_rect, selected.and_then(|index| rows.get(index))) {
        let transport = if peer.is_v2() {
            match peer.v2_session_id.as_deref() {
                Some(sid) => format!("v2 ({sid})"),
                None => "v2".to_string(),
            }
        } else {
            "v1".to_string()
        };
        let text = format!(
            "▸ {} · {} · {} · proto {} · ↓ {} ↑ {}",
            peer.addr,
            transport,
            if peer.user_agent.is_empty() {
                "unknown client"
            } else {
                peer.user_agent.as_str()
            },
            peer.version,
            fmt_bytes_short(peer.bytes_recv),
            fmt_bytes_short(peer.bytes_sent),
        );
        render_lines(
            frame,
            detail,
            vec![Line::from(Span::styled(
                shorten(&text, detail.width as usize),
                style_faint(),
            ))],
            style_panel(),
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: DB
// ---------------------------------------------------------------------------------------------

fn ratio_of(current: Option<u64>, max: Option<u64>) -> f64 {
    match (current, max) {
        (Some(current), Some(max)) if max > 0 => (current as f64 / max as f64).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

fn load_color(ratio: f64) -> Color {
    let theme = th();
    if ratio >= 0.9 {
        theme.danger
    } else if ratio >= 0.7 {
        theme.warning
    } else {
        theme.accent
    }
}

fn avg_us(total_us: u64, ops: u64) -> String {
    if ops == 0 {
        NA.to_string()
    } else {
        fmt_duration_us(total_us as f64 / ops as f64)
    }
}

fn draw_db_engine(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Fjall 3.1 LSM Engine", theme.brand);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 20 || inner.height == 0 {
        return;
    }
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        render_lines(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Waiting for database telemetry...",
                style_muted(),
            ))],
            style_panel(),
        );
        return;
    };

    let budget_ratio = ratio_of(
        snapshot.db_write_buffer_bytes,
        snapshot.db_max_write_buffer_bytes,
    );
    let journal_ratio = ratio_of(
        snapshot.db_journal_disk_space_bytes,
        snapshot.db_max_journal_bytes,
    );
    let label_w = 15usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    lines.push(spread_line(
        "Memory Budget",
        style_muted(),
        &format!(
            "{} / {} · {:.0}%",
            fmt_opt_mib(snapshot.db_write_buffer_bytes),
            fmt_opt_mib(snapshot.db_max_write_buffer_bytes),
            budget_ratio * 100.0
        ),
        style_value(),
        width,
    ));
    lines.push(Line::from(render_block_gauge(
        budget_ratio,
        width,
        load_color(budget_ratio),
    )));
    lines.push(spread_line(
        "Journal Disk Footprint",
        style_muted(),
        &format!(
            "{} / {} · {} file(s)",
            fmt_opt_mib(snapshot.db_journal_disk_space_bytes),
            fmt_opt_mib(snapshot.db_max_journal_bytes),
            fmt_opt_u64(snapshot.db_journal_count),
        ),
        style_text(),
        width,
    ));
    lines.push(Line::from(render_meter_spans(
        journal_ratio,
        width,
        load_color(journal_ratio),
    )));
    let compact_time = snapshot
        .db_time_compacting_us
        .map(|us| fmt_duration_us(us as f64))
        .unwrap_or_else(|| NA.to_string());
    let active_compactions = snapshot.db_active_compactions.unwrap_or(0);
    lines.push(kv_line(
        "Compactions",
        label_w,
        vec![
            Span::styled(
                format!("{active_compactions} active"),
                if active_compactions > 0 {
                    style_warn()
                } else {
                    style_text()
                },
            ),
            Span::styled(
                format!(
                    " · {} done · {compact_time} spent · {} flushes",
                    fmt_opt_u64(snapshot.db_compactions_completed),
                    fmt_opt_u64(snapshot.db_flushes_completed),
                ),
                style_muted(),
            ),
        ],
    ));
    let coalesced = if snapshot.ibd_overlay_absorbed_ops > 0 {
        format!(
            " · {:.0}% coalesced",
            snapshot.ibd_overlay_coalesced_ops as f64 / snapshot.ibd_overlay_absorbed_ops as f64
                * 100.0
        )
    } else {
        String::new()
    };
    lines.push(kv_line(
        "IBD Overlay",
        label_w,
        vec![
            Span::styled(
                if snapshot.ibd_overlay_active {
                    "● ACTIVE"
                } else {
                    "○ standby"
                },
                if snapshot.ibd_overlay_active {
                    style_ok()
                } else {
                    style_muted()
                },
            ),
            Span::styled(
                format!(
                    " · dirty {:.1} MiB · {} flushes{coalesced}",
                    snapshot.ibd_overlay_dirty_bytes as f64 / (1024.0 * 1024.0),
                    fmt_int(snapshot.ibd_overlay_flushes as i64),
                ),
                style_muted(),
            ),
        ],
    ));
    let lookups = snapshot
        .utxo_cache_hits
        .saturating_add(snapshot.utxo_cache_misses);
    lines.push(kv_line(
        "Process",
        label_w,
        vec![
            Span::styled(
                format!("RSS {}", fmt_opt_mib(snapshot.process_rss_bytes)),
                style_accent(),
            ),
            Span::styled(
                if lookups > 0 {
                    format!(
                        " · UTXO cache hit {:.1}%",
                        snapshot.utxo_cache_hits as f64 / lookups as f64 * 100.0
                    )
                } else {
                    " · UTXO cache idle".to_string()
                },
                style_muted(),
            ),
        ],
    ));
    let filter_status = if snapshot.block_filter_index_enabled {
        match snapshot.block_filter_index_height {
            Some(h) => (
                format!("● BIP 157/158 active (tip #{})", fmt_int(i64::from(h))),
                style_ok(),
            ),
            None => (
                "◐ BIP 157/158 enabled (awaiting tip)".to_string(),
                style_warn(),
            ),
        }
    } else {
        (
            "○ BIP 157/158 off (--blockfilterindex)".to_string(),
            style_muted(),
        )
    };
    let au_status = if snapshot.assumeutxo_mismatch {
        (" · AssumeUTXO MISMATCH!", style_error())
    } else {
        match (snapshot.assumeutxo_verified, snapshot.assumeutxo_progress) {
            (Some(true), _) => (" · AssumeUTXO verified", style_ok()),
            (Some(false), Some(_)) => (" · AssumeUTXO verifying", style_warn()),
            _ => (" · Genesis verified", style_muted()),
        }
    };
    lines.push(kv_line(
        "Indexes",
        label_w,
        vec![
            Span::styled(filter_status.0, filter_status.1),
            Span::styled(au_status.0, au_status.1),
        ],
    ));
    if let Some(err) = state.last_error.as_ref() {
        lines.push(Line::from(Span::styled(
            shorten(&format!("Error: {err}"), width),
            style_error(),
        )));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_db_keyspaces(frame: Frame<'_, '_>, snapshot: &StatsSnapshot, area: Rect) {
    let theme = th();
    let block = panel_block("LSM Keyspaces");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 24 || inner.height < 2 {
        return;
    }
    let keyspaces: [(&str, Option<u64>, Option<u64>); 6] = [
        (
            "utxo",
            snapshot.db_utxo_segments,
            snapshot.db_utxo_sealed_memtables,
        ),
        (
            "txindex",
            snapshot.db_tx_index_segments,
            snapshot.db_tx_index_sealed_memtables,
        ),
        (
            "spentindex",
            snapshot.db_spent_index_segments,
            snapshot.db_spent_index_sealed_memtables,
        ),
        (
            "address_outpoint",
            snapshot.db_address_outpoint_segments,
            snapshot.db_address_outpoint_sealed_memtables,
        ),
        (
            "address_delta",
            snapshot.db_address_delta_segments,
            snapshot.db_address_delta_sealed_memtables,
        ),
        (
            "header_index",
            snapshot.db_header_index_segments,
            snapshot.db_header_index_sealed_memtables,
        ),
    ];
    let max_segments = keyspaces
        .iter()
        .map(|(_, segments, _)| segments.unwrap_or(0))
        .max()
        .unwrap_or(0)
        .max(1);
    let total_segments: u64 = keyspaces.iter().fold(0u64, |acc, (_, segments, _)| {
        acc.saturating_add(segments.unwrap_or(0))
    });
    let total_sealed: u64 = keyspaces.iter().fold(0u64, |acc, (_, _, sealed)| {
        acc.saturating_add(sealed.unwrap_or(0))
    });
    let bar_w = (inner.width as usize)
        .saturating_sub(18 + 13 + 8 + 3)
        .min(40);

    let mut rows: Vec<Row<'static>> = keyspaces
        .iter()
        .enumerate()
        .map(|(index, (name, segments, sealed))| {
            let segments_value = segments.unwrap_or(0);
            let sealed_value = sealed.unwrap_or(0);
            Row::new(vec![
                Cell::from(Span::styled(*name, style_accent())),
                Cell::from(fmt_opt_u64(*segments)),
                Cell::from(Span::styled(
                    fmt_opt_u64(*sealed),
                    if sealed_value > 0 {
                        style_warn()
                    } else {
                        style_muted()
                    },
                )),
                Cell::from(Line::from(render_meter_spans(
                    segments_value as f64 / max_segments as f64,
                    bar_w,
                    theme.brand,
                ))),
            ])
            .style(Style::default().fg(theme.text).bg(zebra_bg(index)))
        })
        .collect();
    // Legend for the SEALED column, in the longest form the share column can hold unclipped.
    let share_w = (inner.width as usize).saturating_sub(18 + 13 + 8 + 3);
    let sealed_note = [
        "SEALED = memtables awaiting flush",
        "sealed = awaiting flush",
        "",
    ]
    .into_iter()
    .find(|note| text_width(note) <= share_w)
    .unwrap_or("");
    rows.push(
        Row::new(vec![
            Cell::from(Span::styled("total", style_value())),
            Cell::from(Span::styled(fmt_int(total_segments as i64), style_value())),
            Cell::from(Span::styled(fmt_int(total_sealed as i64), style_value())),
            Cell::from(Span::styled(sealed_note, style_faint())),
        ])
        .style(Style::default().fg(theme.text).bg(theme.panel)),
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(18),
            Constraint::Length(13),
            Constraint::Length(8),
            Constraint::Min(0),
        ],
    )
    .header(
        Row::new(vec!["KEYSPACE", "SST SEGMENTS", "SEALED", "SEGMENT SHARE"])
            .style(style_table_header()),
    )
    .column_spacing(1)
    .style(style_panel());
    frame.render_widget(table, inner);
}

fn draw_db_io(frame: Frame<'_, '_>, snapshot: &StatsSnapshot, area: Rect) {
    let block = panel_block_accent("Write Path", th().accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 20 || inner.height == 0 {
        return;
    }
    let label_w = 13usize;
    let row = |label: &str, value: String, note: String| {
        kv_line(
            label,
            label_w,
            vec![
                Span::styled(value, style_text()),
                Span::styled(note, style_muted()),
            ],
        )
    };
    let lines = vec![
        row(
            "UTXO get",
            fmt_int(snapshot.utxo_get_ops as i64),
            format!(" · {}", avg_us(snapshot.utxo_get_us, snapshot.utxo_get_ops)),
        ),
        row(
            "UTXO put",
            fmt_int(snapshot.utxo_put_ops as i64),
            format!(" · {}", avg_us(snapshot.utxo_put_us, snapshot.utxo_put_ops)),
        ),
        row(
            "UTXO delete",
            fmt_int(snapshot.utxo_delete_ops as i64),
            format!(
                " · {}",
                avg_us(snapshot.utxo_delete_us, snapshot.utxo_delete_ops)
            ),
        ),
        row(
            "Tx index",
            fmt_int(snapshot.tx_index_ops as i64),
            " ops".to_string(),
        ),
        row(
            "Spent index",
            fmt_int(snapshot.spent_index_ops as i64),
            " ops".to_string(),
        ),
        row(
            "Addr index",
            fmt_int(snapshot.address_index_inserts as i64),
            format!(
                " ins · {} del",
                fmt_int(snapshot.address_index_deletes as i64)
            ),
        ),
        row(
            "Addr deltas",
            fmt_int(snapshot.address_delta_inserts as i64),
            " ins".to_string(),
        ),
        row(
            "Header index",
            fmt_int(snapshot.header_index_ops as i64),
            format!(" ops · {} ts", fmt_int(snapshot.timestamp_index_ops as i64)),
        ),
        row(
            "Undo data",
            fmt_bytes_short(snapshot.undo_bytes),
            format!(
                " · append {}",
                fmt_duration_us(snapshot.undo_append_us as f64)
            ),
        ),
    ];
    render_lines(frame, inner, lines, style_panel());
}

/// DB tab: Fjall 3.1 telemetry. Memory budget and journal gauges, compaction and flush counters,
/// then SST segment and sealed-memtable counts per keyspace (plus write-path counters when wide).
fn draw_db(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    if area.width < 28 || area.height < 6 {
        return;
    }
    let engine_rows: u16 = if state.last_error.is_some() { 11 } else { 10 };
    let [engine, lower] =
        Layout::vertical([Constraint::Length(engine_rows), Constraint::Min(0)]).areas(area);
    draw_db_engine(frame, state, engine);
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        return;
    };
    if lower.height < 3 {
        return;
    }
    if lower.width >= 110 {
        let [keyspaces, _gap, io] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(42),
        ])
        .areas(lower);
        draw_db_keyspaces(frame, snapshot, keyspaces);
        draw_db_io(frame, snapshot, io);
    } else if state.advanced && lower.height >= 20 {
        let [keyspaces, io] =
            Layout::vertical([Constraint::Length(10), Constraint::Min(0)]).areas(lower);
        draw_db_keyspaces(frame, snapshot, keyspaces);
        draw_db_io(frame, snapshot, io);
    } else {
        draw_db_keyspaces(frame, snapshot, lower);
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: Pool
// ---------------------------------------------------------------------------------------------

/// Fee / size / age histogram over the mempool rows currently loaded.
struct PoolBreakdown {
    fee: [(&'static str, u64); 3],
    size: [(&'static str, u64); 3],
    age: [(&'static str, u64); 4],
}

fn pool_breakdown(rows: &[MempoolRow], now: u64) -> PoolBreakdown {
    let mut fee = [("free", 0u64), ("< 0.0001/kB", 0), ("≥ 0.0001/kB", 0)];
    let mut size = [("< 1 kB", 0u64), ("1-10 kB", 0), ("> 10 kB", 0)];
    let mut age = [
        ("< 1 min", 0u64),
        ("< 10 min", 0),
        ("< 1 h", 0),
        ("≥ 1 h", 0),
    ];
    for row in rows {
        let rate = row.fee_rate();
        let fee_slot = if row.fee <= 0 {
            0
        } else if rate < 10_000 {
            1
        } else {
            2
        };
        fee[fee_slot].1 += 1;
        let size_slot = if row.size < 1_000 {
            0
        } else if row.size <= 10_000 {
            1
        } else {
            2
        };
        size[size_slot].1 += 1;
        let secs = now.saturating_sub(row.time);
        let age_slot = if secs < 60 {
            0
        } else if secs < 600 {
            1
        } else if secs < 3600 {
            2
        } else {
            3
        };
        age[age_slot].1 += 1;
    }
    PoolBreakdown { fee, size, age }
}

fn breakdown_lines(
    title: &str,
    buckets: &[(&'static str, u64)],
    color: Color,
    width: usize,
) -> Vec<Line<'static>> {
    let total: u64 = buckets.iter().map(|(_, count)| *count).sum();
    let label_w = 13usize;
    let count_w = 6usize;
    let bar_w = width.saturating_sub(label_w + count_w + 1);
    let mut lines = vec![Line::from(Span::styled(
        title.to_string(),
        style_table_header(),
    ))];
    for (label, count) in buckets {
        let share = if total > 0 {
            *count as f64 / total as f64
        } else {
            0.0
        };
        let mut spans = vec![Span::styled(pad_right(label, label_w), style_muted())];
        spans.extend(render_meter_spans(share, bar_w, color));
        spans.push(Span::styled(
            format!(" {:>5}", compact_count(*count)),
            style_text(),
        ));
        lines.push(Line::from(spans));
    }
    lines
}

fn draw_pool_summary(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Transaction Pool", theme.success);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 20 || inner.height == 0 {
        return;
    }
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        render_lines(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Waiting for mempool stats...",
                style_muted(),
            ))],
            style_panel(),
        );
        return;
    };
    let ratio = if snapshot.mempool_max_bytes > 0 {
        (snapshot.mempool_bytes as f64 / snapshot.mempool_max_bytes as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let label_w = 9usize;
    let mut lines = vec![
        spread_line(
            &format!("{} tx", fmt_int(snapshot.mempool_size as i64)),
            style_value(),
            &format!(
                "{:.2} / {:.0} MiB · {:.1}% used",
                snapshot.mempool_bytes as f64 / (1024.0 * 1024.0),
                snapshot.mempool_max_bytes as f64 / (1024.0 * 1024.0),
                ratio * 100.0
            ),
            style_muted(),
            width,
        ),
        Line::from(render_block_gauge(ratio, width, load_color(ratio))),
    ];
    let detail = state.mempool_detail.as_ref();
    lines.push(kv_line(
        "Fees",
        label_w,
        vec![Span::styled(
            match detail {
                Some(detail) => format!(
                    "{} paying · {} free · ages {} / {} / {} (new / median / old)",
                    fmt_int(detail.fee_nonzero as i64),
                    fmt_int(detail.fee_zero as i64),
                    format_age(detail.age_secs.newest_secs),
                    format_age(detail.age_secs.median_secs),
                    format_age(detail.age_secs.oldest_secs),
                ),
                None => "collecting fee and age detail...".to_string(),
            },
            style_text(),
        )],
    ));
    lines.push(kv_line(
        "Accepted",
        label_w,
        vec![
            Span::styled(
                format!(
                    "RPC ✓ {} ✕ {}",
                    fmt_int(snapshot.mempool_rpc_accept as i64),
                    fmt_int(snapshot.mempool_rpc_reject as i64)
                ),
                style_text(),
            ),
            Span::styled(
                format!(
                    " · relay ✓ {} ✕ {}",
                    fmt_int(snapshot.mempool_relay_accept as i64),
                    fmt_int(snapshot.mempool_relay_reject as i64)
                ),
                style_text(),
            ),
            Span::styled(
                format!(
                    " · orphans {}",
                    state
                        .orphan_count
                        .map(|count| fmt_int(count as i64))
                        .unwrap_or_else(|| NA.to_string())
                ),
                style_muted(),
            ),
        ],
    ));
    if state.advanced {
        lines.push(kv_line(
            "Evicted",
            label_w,
            vec![Span::styled(
                format!(
                    "{} ({}) · loaded {} (rejected {}) · persisted {} writes, {}",
                    fmt_int(snapshot.mempool_evicted as i64),
                    fmt_bytes_short(snapshot.mempool_evicted_bytes),
                    fmt_int(snapshot.mempool_loaded as i64),
                    fmt_int(snapshot.mempool_load_reject as i64),
                    fmt_int(snapshot.mempool_persisted_writes as i64),
                    fmt_bytes_short(snapshot.mempool_persisted_bytes),
                ),
                style_muted(),
            )],
        ));
        if let Some(detail) = detail {
            let mut versions = detail.versions.clone();
            versions.sort_by_key(|entry| entry.version);
            lines.push(kv_line(
                "Versions",
                label_w,
                vec![Span::styled(
                    versions
                        .iter()
                        .map(|entry| format!("v{} × {}", entry.version, entry.count))
                        .collect::<Vec<_>>()
                        .join(" · "),
                    style_muted(),
                )],
            ));
        }
    }
    if let Some(err) = state.last_error.as_ref() {
        lines.push(Line::from(Span::styled(
            shorten(&format!("Error: {err}"), width),
            style_error(),
        )));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_pool_breakdown(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block_accent("Fee · Size · Age", theme.violet);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;
    if width < 24 || inner.height == 0 {
        return;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    if state.is_remote {
        match state.mempool_detail.as_ref() {
            Some(detail) => {
                lines.extend(breakdown_lines(
                    "FEE",
                    &[("free", detail.fee_zero), ("paying", detail.fee_nonzero)],
                    theme.success,
                    width,
                ));
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled("AGE", style_table_header())));
                for (label, secs) in [
                    ("newest", detail.age_secs.newest_secs),
                    ("median", detail.age_secs.median_secs),
                    ("oldest", detail.age_secs.oldest_secs),
                ] {
                    lines.push(kv_line(
                        label,
                        13,
                        vec![Span::styled(format_age(secs), style_text())],
                    ));
                }
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(
                    shorten(
                        &format!(
                            "{} tx · {}",
                            fmt_int(detail.size as i64),
                            fmt_bytes_short(detail.bytes)
                        ),
                        width,
                    ),
                    style_muted(),
                )));
            }
            None => lines.push(Line::from(Span::styled(
                "Waiting on the daemon's /mempool summary...",
                style_muted(),
            ))),
        }
    } else {
        let breakdown = pool_breakdown(state.sorted_mempool_rows(), unix_seconds());
        lines.extend(breakdown_lines(
            "FEE RATE",
            &breakdown.fee,
            theme.success,
            width,
        ));
        lines.push(Line::raw(""));
        lines.extend(breakdown_lines(
            "SIZE",
            &breakdown.size,
            theme.accent,
            width,
        ));
        lines.push(Line::raw(""));
        lines.extend(breakdown_lines("AGE", &breakdown.age, theme.violet, width));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_pool_table(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let total = state.mempool_rows.len();
    let pool_size = state
        .last_snapshot
        .as_ref()
        .map(|snapshot| snapshot.mempool_size as usize)
        .unwrap_or(total);
    let title = if pool_size > total && total > 0 {
        format!("Mempool Transactions (top {total} of {pool_size} by fee rate)")
    } else {
        format!("Mempool Transactions ({total})")
    };
    let block = panel_block(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 24 || inner.height < 2 {
        state.pool_view_rows = 1;
        return;
    }
    let [toolbar, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let sort = state.pool_sort;
    let arrow = sort_arrow(state.pool_sort_desc);
    {
        let mut row = PillRow::new(toolbar);
        if toolbar.width >= 42 {
            for option in [
                PoolSort::FeeRate,
                PoolSort::Fee,
                PoolSort::Size,
                PoolSort::Age,
            ] {
                let active = option == sort;
                let lbl = if active {
                    format!("{} {arrow}", option.label())
                } else {
                    option.label().to_string()
                };
                row.pill(
                    state,
                    &lbl,
                    UiButtonAction::PoolSetSort(option),
                    if active {
                        PillTone::Active
                    } else {
                        PillTone::Normal
                    },
                );
            }
        } else {
            let label = format!("Sort: {} {arrow} (s)", sort.label());
            row.pill(
                state,
                &label,
                UiButtonAction::PoolCycleSort,
                PillTone::Active,
            );
        }
        row.pill(
            state,
            "Dry-Run VM (m)",
            UiButtonAction::WalletOpenTxSimulate,
            PillTone::Normal,
        );
        row.text("click row to copy · right-click explorer", style_faint());
        frame.render_widget(Paragraph::new(row.line()).style(style_panel()), toolbar);
    }

    if total == 0 {
        clamp_table_selection(&mut state.pool_table, 0);
        state.pool_view_rows = 1;
        let hint = if state.is_remote {
            "Per-transaction rows need the in-process TUI. Attach mode shows pool totals above."
        } else if pool_size == 0 {
            "The mempool is empty."
        } else {
            "Loading mempool transactions..."
        };
        render_wrapped(
            frame,
            body,
            vec![Line::from(Span::styled(hint, style_muted()))],
            style_panel(),
        );
        return;
    }
    if body.height < 2 {
        state.pool_view_rows = 1;
        return;
    }

    let (content, bar) = split_scrollbar(body);
    state.hit.push_scroll(body, ScrollTarget::Pool);
    let now = unix_seconds();
    let txid_w = (content.width as usize).saturating_sub(12 + 10 + 9 + 5 + 3 + 5);
    let head = |label: &str, key: Option<PoolSort>| -> Cell<'static> {
        if key == Some(sort) {
            Cell::from(format!("{label} {arrow}"))
        } else {
            Cell::from(label.to_string())
        }
    };
    let table_rows: Vec<Row<'static>> = state
        .mempool_rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let txid = stats::hash256_to_hex(&row.txid);
            let row_bg = if state.hovered_button == Some(UiButtonAction::PoolSelect(index)) {
                theme.raised
            } else {
                zebra_bg(index)
            };
            Row::new(vec![
                Cell::from(Span::styled(
                    shorten_middle(&txid, txid_w.max(12)),
                    style_accent(),
                )),
                Cell::from(crate::format_amount(i128::from(row.fee))),
                Cell::from(Span::styled(
                    fmt_int(row.fee_rate()),
                    if row.fee > 0 {
                        fg(theme.success)
                    } else {
                        style_muted()
                    },
                )),
                Cell::from(fmt_int(row.size as i64)),
                Cell::from(format_age(now.saturating_sub(row.time))),
                Cell::from(Span::styled(format!("v{}", row.version), style_muted())),
            ])
            .style(Style::default().fg(theme.text).bg(row_bg))
        })
        .collect();
    clamp_table_selection(&mut state.pool_table, total);
    let table = Table::new(
        table_rows,
        [
            Constraint::Min(12),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(5),
            Constraint::Length(3),
        ],
    )
    .header(
        Row::new(vec![
            head("TXID", None),
            head("FEE (FLUX)", Some(PoolSort::Fee)),
            head("ZAT/KB", Some(PoolSort::FeeRate)),
            head("BYTES", Some(PoolSort::Size)),
            head("AGE", Some(PoolSort::Age)),
            head("VER", None),
        ])
        .style(style_table_header()),
    )
    .column_spacing(1)
    .row_highlight_style(style_selected())
    .style(style_panel());
    frame.render_stateful_widget(table, content, &mut state.pool_table);
    let offset = state.pool_table.offset();
    let view = register_table_rows(state, content, offset, total, UiButtonAction::PoolSelect);
    state.pool_view_rows = view.max(1);
    render_vertical_scrollbar(
        frame,
        Rect::new(bar.x, bar.y + 1, bar.width, bar.height.saturating_sub(1)),
        total,
        offset,
        view,
    );
}

/// Pool tab: utilization gauge and accept / reject counters, a sortable mempool table, and a
/// fee / size / age breakdown (side pane on wide terminals).
fn draw_mempool(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if area.width < 28 || area.height < 6 {
        return;
    }
    let mut summary_rows: u16 = 6;
    if state.advanced {
        summary_rows += 2;
    }
    if state.last_error.is_some() {
        summary_rows += 1;
    }
    let [summary, lower] =
        Layout::vertical([Constraint::Length(summary_rows), Constraint::Min(0)]).areas(area);
    draw_pool_summary(frame, state, summary);
    if lower.height < 3 {
        return;
    }
    if lower.width >= 104 {
        let [table, _gap, breakdown] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(40),
        ])
        .areas(lower);
        draw_pool_table(frame, state, table);
        draw_pool_breakdown(frame, state, breakdown);
    } else if lower.height >= 24 {
        let [table, breakdown] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(16)]).areas(lower);
        draw_pool_table(frame, state, table);
        draw_pool_breakdown(frame, state, breakdown);
    } else {
        draw_pool_table(frame, state, lower);
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: QR codes
// ---------------------------------------------------------------------------------------------

/// QR code modules including a `QR_QUIET_ZONE`-module quiet zone on every side.
struct QrMatrix {
    /// Modules per side, quiet zone included.
    size: usize,
    dark: Vec<bool>,
}

impl QrMatrix {
    fn encode(payload: &str) -> Option<Self> {
        let level = if payload.len() > 64 {
            qrcode::EcLevel::L
        } else {
            qrcode::EcLevel::M
        };
        let code = QrCode::with_error_correction_level(payload.as_bytes(), level).ok()?;
        let modules = code.width();
        let colors = code.to_colors();
        let size = modules + 2 * QR_QUIET_ZONE;
        let mut dark = vec![false; size * size];
        for y in 0..modules {
            for x in 0..modules {
                if colors.get(y * modules + x) == Some(&qrcode::Color::Dark) {
                    dark[(y + QR_QUIET_ZONE) * size + x + QR_QUIET_ZONE] = true;
                }
            }
        }
        Some(Self { size, dark })
    }

    /// Terminal columns needed (one cell per module).
    fn cols(&self) -> u16 {
        u16::try_from(self.size).unwrap_or(u16::MAX)
    }

    /// Terminal rows needed (two modules per cell, using half blocks).
    fn rows(&self) -> u16 {
        u16::try_from(self.size.div_ceil(2)).unwrap_or(u16::MAX)
    }

    fn fits(&self, width: u16, height: u16) -> bool {
        self.cols() <= width && self.rows() <= height
    }

    fn is_dark(&self, x: usize, y: usize) -> bool {
        y < self.size && self.dark[y * self.size + x]
    }

    fn lines(&self) -> Vec<Line<'static>> {
        // Dark modules on a light field. Without color (`NO_COLOR`) the cells are drawn reversed,
        // which yields the same polarity on a dark terminal.
        let style = if is_mono() {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().fg(th().qr_dark).bg(th().qr_light)
        };
        (0..self.size.div_ceil(2))
            .map(|row| {
                let text: String = (0..self.size)
                    .map(
                        |x| match (self.is_dark(x, row * 2), self.is_dark(x, row * 2 + 1)) {
                            (true, true) => '█',
                            (true, false) => '▀',
                            (false, true) => '▄',
                            (false, false) => ' ',
                        },
                    )
                    .collect();
                Line::from(Span::styled(text, style))
            })
            .collect()
    }
}

/// Draws `payload` as a QR code centered in `area`. When the code and its quiet zone do not fit,
/// a centered prompt is shown instead: a cropped QR is never drawn. Returns whether it was drawn.
fn draw_qr_fitted(
    frame: Frame<'_, '_>,
    area: Rect,
    payload: &str,
    inline: bool,
    base: Style,
) -> bool {
    if area.width == 0 || area.height == 0 {
        return false;
    }
    let Some(matrix) = QrMatrix::encode(payload) else {
        let rect = centered_fixed(area.width, 1, area);
        render_lines(
            frame,
            rect,
            vec![centered_line(
                "This payload is too long for a QR code.",
                style_warn(),
            )],
            base,
        );
        return false;
    };
    if matrix.fits(area.width, area.height) {
        let rect = centered_fixed(matrix.cols(), matrix.rows(), area);
        frame.render_widget(Paragraph::new(matrix.lines()), rect);
        return true;
    }
    let lines = if inline {
        vec![
            centered_line(
                format!("QR needs {}×{} cells", matrix.cols(), matrix.rows()),
                style_muted(),
            ),
            centered_line("Press Enter for the full-size QR", style_key()),
        ]
    } else {
        vec![
            centered_line("Terminal too small for this QR", style_warn()),
            centered_line(
                format!(
                    "needs {}×{} cells, {}×{} available",
                    matrix.cols(),
                    matrix.rows(),
                    area.width,
                    area.height
                ),
                style_muted(),
            ),
            centered_line("Enlarge the window, or press c to copy", style_key()),
        ]
    };
    let rect = centered_fixed(area.width, (lines.len() as u16).min(area.height), area);
    render_lines(frame, rect, lines, base);
    false
}

/// Draws a deterministic, greyed-out synthetic QR mosaic filling `area` with a crisp centered
/// clickable button pill overlaid in the middle. Never encodes or inspects any real QR payload.
fn draw_dimmed_qr_placeholder(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    area: Rect,
    button_label: &str,
    button_action: UiButtonAction,
    button_tone: PillTone,
    base: Style,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = th();
    frame.render_widget(Block::default().style(base), area);

    let max_mods_w = usize::from(area.width.saturating_sub(2));
    let max_mods_h = usize::from(area.height) * 2;
    let size = max_mods_w.min(max_mods_h).min(35);
    if size >= 15 {
        let cols = size as u16;
        let rows = size.div_ceil(2) as u16;
        let qr_rect = centered_fixed(cols, rows, area);
        let mosaic_style = if is_mono() {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default()
                .fg(theme.border)
                .bg(theme.panel)
                .add_modifier(Modifier::DIM)
        };
        let lines: Vec<Line<'static>> = (0..size.div_ceil(2))
            .map(|row| {
                let text: String = (0..size)
                    .map(|x| {
                        let top = crate::tui_features::synthetic_qr_module(x, row * 2, size);
                        let bot = crate::tui_features::synthetic_qr_module(x, row * 2 + 1, size);
                        match (top, bot) {
                            (true, true) => '█',
                            (true, false) => '▀',
                            (false, true) => '▄',
                            (false, false) => ' ',
                        }
                    })
                    .collect();
                Line::from(Span::styled(text, mosaic_style))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), qr_rect);
    }

    let label = shorten(button_label, usize::from(area.width));
    let btn_w = width_u16(&label).min(area.width).max(1);
    let halo_w = (btn_w + 2).min(area.width);
    let halo_h: u16 = if area.height >= 3 { 3 } else { 1 };
    let halo_rect = centered_fixed(halo_w, halo_h, area);
    frame.render_widget(Block::default().style(base), halo_rect);

    let btn_rect = centered_fixed(btn_w, 1, area);
    let hovered = state.is_hovered(btn_rect, button_action);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            label,
            pill_style(button_tone, hovered),
        ))),
        btn_rect,
    );
    state.register_button(btn_rect, button_action);
}

// ---------------------------------------------------------------------------------------------
// Rendering: Wallet
// ---------------------------------------------------------------------------------------------

/// First visible index that keeps `selected` roughly centered within `view` rows.
fn list_window_start(selected: usize, len: usize, view: usize) -> usize {
    selected
        .saturating_sub(view / 2)
        .min(len.saturating_sub(view))
}

fn panel_message(frame: Frame<'_, '_>, area: Rect, lines: Vec<Line<'static>>) {
    render_wrapped(frame, area, lines, style_panel());
}

fn muted_line(text: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(text.into(), style_muted()))
}

/// Wallet tab: mode selector, then the Standard (t/z), 2-of-2 Mobile Multisig, or Post Quantum
/// Hash Vault view.
fn draw_wallet(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if area.width < 30 || area.height < 8 {
        return;
    }
    let banner_rows = u16::from(state.ssp_vault_error.is_some());
    let [mode_bar, banner, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(banner_rows),
        Constraint::Min(0),
    ])
    .areas(area);
    draw_wallet_mode_bar(frame, state, mode_bar);
    if let Some(message) = state.ssp_vault_error.as_ref() {
        let style = if is_mono() {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .fg(th().text)
                .bg(th().danger_bg)
                .add_modifier(Modifier::BOLD)
        };
        let text = pad_right(
            &shorten(&format!(" ⚠ {message}"), banner.width as usize),
            banner.width as usize,
        );
        render_lines(
            frame,
            banner,
            vec![Line::from(Span::styled(text, style))],
            style_base(),
        );
    }
    match state.wallet_mode {
        WalletMode::Standard => draw_wallet_standard(frame, state, body),
        WalletMode::SspMultisig => draw_wallet_ssp(frame, state, body),
        WalletMode::PqVault => draw_wallet_pq(frame, state, body),
    }
}

fn draw_wallet_mode_bar(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    frame.render_widget(Block::default().style(style_base()), area);
    // Canonical names when they fit, abbreviated selector labels otherwise.
    let use_full = pills_width(WalletMode::ALL.iter().map(|mode| mode.label())) <= area.width;
    let active = state.wallet_mode;
    let mut row = PillRow::new(area);
    for mode in WalletMode::ALL {
        let label = if use_full {
            mode.label()
        } else {
            mode.short_label()
        };
        let tone = match (mode == active, mode) {
            (false, _) => PillTone::Normal,
            (true, WalletMode::PqVault) => PillTone::Violet,
            (true, WalletMode::Standard) => PillTone::Primary,
            (true, WalletMode::SspMultisig) => PillTone::Active,
        };
        row.pill(state, label, UiButtonAction::WalletSetMode(mode), tone);
    }
    if row.remaining() >= 12 {
        row.text("[ ] switch", style_faint());
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_base()), area);
}

// --- Standard (t/z) --------------------------------------------------------------------------

fn draw_wallet_standard(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let show_error = state.wallet_detail_error.is_some() && !state.is_remote;
    let [summary_area, lower] = Layout::vertical([
        Constraint::Length(6 + u16::from(show_error)),
        Constraint::Min(0),
    ])
    .areas(area);

    let block = panel_block_accent("Standard Wallet (t/z)", theme.brand);
    let inner = block.inner(summary_area);
    frame.render_widget(block, summary_area);
    if inner.width >= 20 && inner.height > 0 {
        let label_w = 12usize;
        let now = unix_seconds();
        let unlocked_until = state.wallet_unlocked_until.unwrap_or(0);
        let (badge, badge_style) = match state.wallet_encrypted {
            Some(false) => ("○ Unencrypted".to_string(), style_warn()),
            Some(true) if unlocked_until > now => (
                format!("● Unlocked ({}s)", unlocked_until - now),
                style_ok(),
            ),
            Some(true) => ("● Locked".to_string(), style_error()),
            None => (NA.to_string(), style_muted()),
        };
        let count = |value: Option<usize>| {
            value
                .map(|value| value.to_string())
                .unwrap_or_else(|| NA.to_string())
        };
        let mut stack = RowStack::new(inner);
        stack.push(kv_line(
            "Keys",
            label_w,
            vec![
                Span::styled(badge, badge_style),
                Span::styled(
                    format!(
                        " · {} keys (pool {}) · {} txs · fee {}",
                        count(state.wallet_key_count),
                        count(state.wallet_keypool_size),
                        count(state.wallet_tx_count),
                        state
                            .wallet_pay_tx_fee_per_kb
                            .map(|value| format!("{value} zat/kB"))
                            .unwrap_or_else(|| NA.to_string()),
                    ),
                    style_muted(),
                ),
            ],
        ));
        let transparent = state.wallet_transparent.as_ref();
        let masked_flux = crate::tui_features::MASKED_FLUX;
        stack.push(kv_line(
            "Transparent",
            label_w,
            vec![
                Span::styled(
                    if state.privacy_mode {
                        masked_flux.to_string()
                    } else {
                        format!(
                            "{} FLUX",
                            fmt_opt_amount(transparent.map(|bucket| bucket.confirmed))
                        )
                    },
                    fg_bold(theme.accent),
                ),
                Span::styled(
                    if state.privacy_mode {
                        format!(
                            " · unconfirmed {masked_flux} · immature {masked_flux} · watch-only {masked_flux}"
                        )
                    } else {
                        format!(
                            " · unconfirmed {} · immature {} · watch-only {}",
                            fmt_opt_amount(transparent.map(|bucket| bucket.unconfirmed)),
                            fmt_opt_amount(transparent.map(|bucket| bucket.immature)),
                            fmt_opt_amount(
                                state
                                    .wallet_transparent_watchonly
                                    .as_ref()
                                    .map(|bucket| bucket.confirmed)
                            ),
                        )
                    },
                    style_muted(),
                ),
            ],
        ));
        stack.push(kv_line(
            "Shielded",
            label_w,
            vec![
                Span::styled(
                    if state.privacy_mode {
                        masked_flux.to_string()
                    } else {
                        format!("{} FLUX", fmt_opt_amount(state.wallet_sapling_spendable))
                    },
                    fg_bold(theme.violet),
                ),
                Span::styled(
                    format!(
                        " · watch-only {} · {} notes · scanned to {}",
                        if state.privacy_mode {
                            masked_flux.to_string()
                        } else {
                            fmt_opt_amount(state.wallet_sapling_watchonly)
                        },
                        count(state.wallet_sapling_note_count),
                        state
                            .wallet_sapling_scan_height
                            .filter(|height| *height >= 0)
                            .map(|height| fmt_int(i64::from(height)))
                            .unwrap_or_else(|| NA.to_string()),
                    ),
                    style_muted(),
                ),
            ],
        ));
        if state.is_remote {
            stack.push(kv_line(
                "Note",
                label_w,
                vec![Span::styled(
                    "wallet controls need the in-process TUI",
                    style_warn(),
                )],
            ));
        } else if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "+ t-addr (n)",
                UiButtonAction::WalletNewTransparent,
                PillTone::Primary,
            );
            row.pill(
                state,
                "+ z-addr (N)",
                UiButtonAction::WalletNewSapling,
                PillTone::Violet,
            );
            row.pill(
                state,
                if state.wallet_coin_control_open {
                    "Send (S)"
                } else {
                    "Send (x)"
                },
                UiButtonAction::WalletOpenSend,
                PillTone::Active,
            );
            row.pill(
                state,
                "UTXOs (u)",
                UiButtonAction::WalletToggleCoinControl,
                tone_if(state.wallet_coin_control_open, PillTone::Active),
            );
            row.pill(
                state,
                "Watch (i)",
                UiButtonAction::WalletOpenWatch,
                PillTone::Normal,
            );
            row.pill(
                state,
                "QR (Enter)",
                UiButtonAction::WalletExpandQr,
                PillTone::Normal,
            );
            row.pill(
                state,
                "Dry-Run VM (m)",
                UiButtonAction::WalletOpenTxSimulate,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        if show_error {
            if let Some(err) = state.wallet_detail_error.as_ref() {
                stack.push(Line::from(Span::styled(
                    shorten(&format!("Wallet: {err}"), inner.width as usize),
                    style_error(),
                )));
            }
        }
        stack.render(frame, style_panel());
    }

    if lower.height < 3 {
        return;
    }
    if state.wallet_coin_control_open {
        draw_wallet_coin_control(frame, state, lower);
        return;
    }
    if lower.width >= 96 {
        let [left, _gap, right] = Layout::horizontal([
            Constraint::Percentage(58),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(lower);
        let [addresses, txs] =
            Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)]).areas(left);
        draw_wallet_addresses(frame, state, addresses);
        draw_wallet_txs(frame, state, txs);
        let ops_rows: u16 = if right.height >= 28 { 7 } else { 0 };
        let [qr, ops] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(ops_rows)]).areas(right);
        draw_wallet_receive_qr(frame, state, qr);
        if ops_rows > 0 {
            draw_wallet_ops(frame, state, ops);
        }
    } else {
        let tx_rows: u16 = if lower.height >= 12 { 6 } else { 0 };
        let [addresses, txs] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(tx_rows)]).areas(lower);
        draw_wallet_addresses(frame, state, addresses);
        if tx_rows > 0 {
            draw_wallet_txs(frame, state, txs);
        }
    }
}

fn draw_wallet_addresses(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let visible = state.wallet_visible_indices();
    let focused = state.wallet_pane == WalletPane::Addresses;
    let block = panel_block_focus(
        format!("Addresses ({})", visible.len()),
        theme.accent,
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    state.register_button(area, UiButtonAction::WalletFocusPane(WalletPane::Addresses));
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if state.is_remote {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Remote attach mode: wallet keys stay on the node.",
            )],
        );
        return;
    }
    if visible.is_empty() {
        panel_message(
            frame,
            inner,
            vec![
                muted_line("No wallet addresses yet."),
                muted_line("Press n to generate a receive address."),
            ],
        );
        return;
    }

    let (content, bar) = split_scrollbar(inner);
    state.hit.push_scroll(inner, ScrollTarget::WalletAddresses);
    let view = content.height as usize;
    if focused {
        state.wallet_view_rows = view.max(1);
    }
    let selected_pos = visible
        .iter()
        .position(|index| *index == state.wallet_selected_address)
        .unwrap_or(0);
    let start = list_window_start(selected_pos, visible.len(), view);
    let width = content.width as usize;
    const KIND_W: usize = 8;

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    let mut hits: Vec<(Rect, UiButtonAction)> = Vec::with_capacity(view);
    for (offset, &index) in visible.iter().skip(start).take(view).enumerate() {
        let row = &state.wallet_addresses[index];
        let selected = index == state.wallet_selected_address;
        let total = row
            .transparent_balance
            .as_ref()
            .map(WalletBalanceBucket::total)
            .unwrap_or(0);
        let balance = if row.kind.is_transparent() && (total != 0 || selected) {
            if state.privacy_mode {
                crate::tui_features::MASKED_FLUX.to_string()
            } else {
                crate::format_amount(i128::from(total))
            }
        } else {
            String::new()
        };
        let balance_w = text_width(&balance);
        let budget = width.saturating_sub(2 + KIND_W + 1 + balance_w + 1);
        let display_addr = if state.privacy_mode {
            crate::tui_features::mask_address(&row.address)
        } else {
            row.address.clone()
        };
        let raw_label = if state.privacy_mode {
            None
        } else {
            row.label
                .as_deref()
                .map(str::trim)
                .filter(|label| !label.is_empty())
        };
        let addr_w = text_width(&display_addr);
        let label = match raw_label {
            // Room beside the full address: the label shrinks, the address never does.
            Some(text) if budget >= addr_w + 5 => {
                format!(" ({})", shorten(text, (budget - addr_w - 3).min(14)))
            }
            // Otherwise the address is shortened in the middle; keep the label while a
            // readable part of the address still fits.
            Some(text) => {
                let label = format!(" ({})", shorten(text, 14));
                if budget >= text_width(&label) + 20 {
                    label
                } else {
                    String::new()
                }
            }
            None => String::new(),
        };
        let address = shorten_middle(&display_addr, budget.saturating_sub(text_width(&label)));
        let pad = budget.saturating_sub(text_width(&address) + text_width(&label));
        let line = Line::from(vec![
            Span::styled(if selected { "▸ " } else { "  " }, style_key()),
            Span::styled(pad_right(row.kind.label(), KIND_W), style_muted()),
            Span::raw(" "),
            Span::styled(
                address,
                if row.kind.is_transparent() {
                    style_text()
                } else {
                    fg(theme.violet)
                },
            ),
            Span::styled(label, style_muted()),
            Span::raw(" ".repeat(pad + 1)),
            Span::styled(balance, fg(theme.success)),
        ]);
        let hovered = state.hovered_button == Some(UiButtonAction::WalletSelectAddress(index));
        lines.push(if selected {
            line.style(style_selected())
        } else if hovered {
            line.style(Style::default().fg(theme.text).bg(theme.raised))
        } else {
            line
        });
        hits.push((
            Rect::new(content.x, content.y + offset as u16, content.width, 1),
            UiButtonAction::WalletSelectAddress(index),
        ));
    }
    for (rect, action) in hits {
        state.register_button(rect, action);
    }
    render_lines(frame, content, lines, style_panel());
    render_vertical_scrollbar(frame, bar, visible.len(), start, view);
}

fn draw_wallet_txs(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let total = state.wallet_recent_txs.len();
    let focused = state.wallet_pane == WalletPane::Transactions;
    let block = panel_block_focus(
        format!("Recent Transactions ({total}) · T focus"),
        theme.accent,
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    state.register_button(
        area,
        UiButtonAction::WalletFocusPane(WalletPane::Transactions),
    );
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if total == 0 {
        panel_message(
            frame,
            inner,
            vec![muted_line(if state.is_remote {
                "Remote attach mode: wallet history stays on the node."
            } else {
                "No wallet transactions yet."
            })],
        );
        return;
    }
    let (content, bar) = split_scrollbar(inner);
    state.hit.push_scroll(inner, ScrollTarget::WalletTxs);
    let view = content.height as usize;
    if focused {
        state.wallet_view_rows = view.max(1);
    }
    let selected = state.wallet_tx_selected.min(total - 1);
    state.wallet_tx_selected = selected;
    let start = list_window_start(selected, total, view);
    let now = unix_seconds();
    let txid_w = (content.width as usize).saturating_sub(2 + 6);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    for (offset, entry) in state
        .wallet_recent_txs
        .iter()
        .skip(start)
        .take(view)
        .enumerate()
    {
        let index = start + offset;
        let is_selected = index == selected && focused;
        let txid_display = if state.privacy_mode {
            crate::tui_features::MASKED_ID.to_string()
        } else {
            shorten_middle(&stats::hash256_to_hex(&entry.txid), txid_w)
        };
        let line = Line::from(vec![
            Span::styled(if is_selected { "▸ " } else { "  " }, style_key()),
            Span::styled(
                pad_right(&format_age(now.saturating_sub(entry.received_at)), 6),
                style_muted(),
            ),
            Span::styled(txid_display, style_text()),
        ]);
        let hovered = state.hovered_button == Some(UiButtonAction::WalletSelectTx(index));
        lines.push(if is_selected {
            line.style(style_selected())
        } else if hovered {
            line.style(Style::default().fg(theme.text).bg(theme.raised))
        } else {
            line
        });
    }
    for offset in 0..lines.len() {
        state.register_button(
            Rect::new(content.x, content.y + offset as u16, content.width, 1),
            UiButtonAction::WalletSelectTx(start + offset),
        );
    }
    render_lines(frame, content, lines, style_panel());
    render_vertical_scrollbar(frame, bar, total, start, view);
}

fn draw_wallet_receive_qr(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let hovered = state.is_hovered(area, UiButtonAction::WalletExpandQr);
    let block = panel_block_hover("Receive QR (click to zoom)", th().accent, hovered);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height < 2 {
        return;
    }
    if state.is_remote {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Remote attach mode: wallet keys stay on the node.",
            )],
        );
        return;
    }
    let Some((_, payload)) = state.active_wallet_qr_payload() else {
        panel_message(
            frame,
            inner,
            vec![muted_line("Press n to generate a receive address.")],
        );
        return;
    };
    let [label, qr] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    if state.privacy_mode {
        render_lines(
            frame,
            label,
            vec![centered_line(
                shorten("Hidden in Privacy Mode (Shift+P)", label.width as usize),
                style_muted(),
            )],
            style_panel(),
        );
        draw_dimmed_qr_placeholder(
            frame,
            state,
            qr,
            "[ Privacy Mode (P) ]",
            UiButtonAction::TogglePrivacyMode,
            PillTone::Warning,
            style_panel(),
        );
        return;
    }
    state.register_button(area, UiButtonAction::WalletExpandQr);
    render_lines(
        frame,
        label,
        vec![centered_line(
            shorten_middle(&payload, label.width as usize),
            style_key(),
        )],
        style_panel(),
    );
    draw_qr_fitted(frame, qr, &payload, true, style_panel());
}

fn draw_wallet_ops(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let theme = th();
    let block = panel_block("Async Operations");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if state.wallet_pending_ops.is_empty() {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Shielded RPC jobs (z_sendmany, z_shieldcoinbase) appear here.",
            )],
        );
        return;
    }
    let now = unix_seconds();
    let lines: Vec<Line<'static>> = state
        .wallet_pending_ops
        .iter()
        .take(inner.height as usize)
        .map(|entry| {
            let status_style = match entry.status.as_str() {
                "queued" => style_warn(),
                "executing" => fg_bold(theme.accent),
                "failed" => style_error(),
                "success" => style_ok(),
                _ => style_text(),
            };
            let age_base = entry
                .finished_time
                .or(entry.started_time)
                .unwrap_or(entry.creation_time);
            Line::from(vec![
                Span::styled(pad_right(&shorten(&entry.status, 9), 10), status_style),
                Span::styled(pad_right(&shorten(&entry.method, 14), 15), style_text()),
                Span::styled(
                    pad_right(&format_age(now.saturating_sub(age_base)), 5),
                    style_muted(),
                ),
                Span::styled(shorten_suffix(&entry.operationid, 14), style_faint()),
            ])
        })
        .collect();
    render_lines(frame, inner, lines, style_panel());
}

fn format_compact_flux(value_zat: i64) -> String {
    let full = crate::format_amount(i128::from(value_zat));
    if let Some((whole, frac)) = full.split_once('.') {
        let trimmed = frac.trim_end_matches('0');
        let kept = if trimmed.len() < 2 {
            &frac[..2]
        } else {
            trimmed
        };
        format!("{whole}.{kept}")
    } else {
        full
    }
}

fn draw_wallet_coin_control(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let total = state.wallet_utxos.len();
    let title = if area.width >= 68 {
        format!("UTXOs & Coin Control ({total}) · Space lock · x select · u back")
    } else {
        format!("UTXOs ({total}) · u back")
    };
    let block = panel_block_focus(title, theme.accent, true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if state.is_remote {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Remote attach mode: coin control stays on the node.",
            )],
        );
        return;
    }

    let header_rows: u16 = if inner.height >= 5 {
        2
    } else if inner.height >= 3 {
        1
    } else {
        0
    };
    let [header_area, list_area] =
        Layout::vertical([Constraint::Length(header_rows), Constraint::Min(0)]).areas(inner);

    if header_rows > 0 {
        let health = &state.wallet_utxo_health;
        let spendable_str = if state.privacy_mode {
            crate::tui_features::MASKED_FLUX.to_string()
        } else {
            format!("{} FLUX", format_compact_flux(health.spendable_balance_zat))
        };
        let locked_str = if state.privacy_mode {
            crate::tui_features::MASKED_FLUX.to_string()
        } else {
            format!("{} FLUX", format_compact_flux(health.locked_balance_zat))
        };
        let locked_style = if health.locked_count > 0 {
            style_warn()
        } else {
            style_muted()
        };
        let dust_style = if health.dust_count > 0 {
            style_warn()
        } else {
            style_muted()
        };

        let meter_rect = Rect::new(header_area.x, header_area.y, header_area.width, 1);
        let meter_line = Line::from(vec![
            Span::styled("Spendable ", style_muted()),
            Span::styled(spendable_str, fg_bold(theme.success)),
            Span::styled(" · Locked/Collateral ", style_muted()),
            Span::styled(
                format!("{locked_str} ({})", health.locked_count),
                locked_style,
            ),
            Span::styled(" · Dust UTXOs ", style_muted()),
            Span::styled(health.dust_count.to_string(), dust_style),
        ]);
        render_lines(frame, meter_rect, vec![meter_line], style_panel());

        if header_rows >= 2 {
            let controls_rect = Rect::new(header_area.x, header_area.y + 1, header_area.width, 1);
            let mut row = PillRow::new(controls_rect);
            let auto_label = if state.wallet_auto_lock_collaterals {
                "Auto-Lock Collaterals: ON"
            } else {
                "Auto-Lock Collaterals: OFF"
            };
            row.pill(
                state,
                auto_label,
                UiButtonAction::WalletToggleAutoLock,
                if state.wallet_auto_lock_collaterals {
                    PillTone::Success
                } else {
                    PillTone::Warning
                },
            );
            let (selected_count, selected_total) = state.wallet_selected_inputs_summary();
            if selected_count > 0 {
                let selected_flux = if state.privacy_mode {
                    crate::tui_features::MASKED_FLUX.to_string()
                } else {
                    format!("{} FLUX", format_compact_flux(selected_total))
                };
                row.text(
                    format!("Selected: {selected_count} ({selected_flux}) "),
                    fg_bold(theme.success),
                );
                row.pill(
                    state,
                    "Send (S)",
                    UiButtonAction::WalletOpenSend,
                    PillTone::Primary,
                );
                row.pill(
                    state,
                    "Clear (C)",
                    UiButtonAction::WalletClearSelectedInputs,
                    PillTone::Normal,
                );
            } else if row.remaining() >= 14 {
                row.text("(A) auto-lock · Space lock · x select", style_faint());
            }
            frame.render_widget(
                Paragraph::new(row.line()).style(style_panel()),
                controls_rect,
            );
        }
    }

    if list_area.height == 0 {
        return;
    }
    if total == 0 {
        panel_message(
            frame,
            list_area,
            vec![muted_line("No transparent wallet UTXOs found.")],
        );
        return;
    }

    let (content, bar) = split_scrollbar(list_area);
    state.hit.push_scroll(list_area, ScrollTarget::WalletUtxos);
    let view = content.height as usize;
    state.wallet_view_rows = view.max(1);

    let selected = state.wallet_utxo_selected.min(total - 1);
    state.wallet_utxo_selected = selected;
    let start = list_window_start(selected, total, view);
    let width = content.width as usize;

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    let mut hits: Vec<(Rect, UiButtonAction)> = Vec::with_capacity(view);
    for (offset, row) in state.wallet_utxos.iter().skip(start).take(view).enumerate() {
        let index = start + offset;
        let is_cursor = index == selected;
        let key = OutPointKey::from_outpoint(&row.outpoint);
        let is_selected_input = state.wallet_selected_inputs.contains(&key);
        let is_locked = row.lock_reason.is_some();

        let amount_text = if state.privacy_mode {
            crate::tui_features::MASKED_FLUX.to_string()
        } else {
            format!("{} FLUX", format_compact_flux(row.value_zat))
        };
        let amount_col_w = if width >= 72 { 15 } else { 12 };
        let amount_padded = pad_left(&shorten(&amount_text, amount_col_w), amount_col_w);
        let conf_text = if row.confirmations <= 0 {
            "0c".to_string()
        } else {
            format!("{}c", row.confirmations)
        };
        let conf_padded = pad_left(&conf_text, 6);

        let mut badge_spans: Vec<Span<'static>> = Vec::new();
        let mut badge_width: usize = 0;
        if let Some(tier) = row.collateral_kind.and_then(CollateralKind::tier) {
            let badge = tier.badge();
            let style = match tier {
                crate::coin_control::CollateralTier::Cumulus => fg_bold(theme.brand),
                crate::coin_control::CollateralTier::Nimbus => fg_bold(theme.violet),
                crate::coin_control::CollateralTier::Stratus => fg_bold(theme.accent),
            };
            badge_spans.push(Span::raw(" "));
            badge_spans.push(Span::styled(badge, style));
            badge_width += 1 + text_width(badge);
        }
        if is_locked {
            badge_spans.push(Span::raw(" "));
            badge_spans.push(Span::styled("[LOCKED]", style_warn()));
            badge_width += 1 + text_width("[LOCKED]");
        }
        if is_selected_input {
            badge_spans.push(Span::raw(" "));
            badge_spans.push(Span::styled("[SELECTED]", style_ok()));
            badge_width += 1 + text_width("[SELECTED]");
        }

        let fixed_left = 2 + amount_col_w + 1 + 6 + 1;
        let addr_budget = width.saturating_sub(fixed_left + badge_width + 1);
        let short_addr = if addr_budget >= 6 {
            if state.privacy_mode {
                shorten(
                    &crate::tui_features::mask_address(&row.address),
                    addr_budget,
                )
            } else {
                shorten_middle(&row.address, addr_budget)
            }
        } else {
            String::new()
        };
        let addr_pad = addr_budget.saturating_sub(text_width(&short_addr));

        let mut spans = vec![
            Span::styled(if is_cursor { "▸ " } else { "  " }, style_key()),
            Span::styled(
                amount_padded,
                if is_locked {
                    style_warn()
                } else {
                    fg(theme.success)
                },
            ),
            Span::raw(" "),
            Span::styled(conf_padded, style_muted()),
            Span::raw(" "),
            Span::styled(short_addr, style_text()),
        ];
        if addr_pad > 0 {
            spans.push(Span::raw(" ".repeat(addr_pad)));
        }
        spans.extend(badge_spans);

        let line = Line::from(spans);
        lines.push(if is_cursor {
            line.style(style_selected())
        } else {
            line
        });
        hits.push((
            Rect::new(content.x, content.y + offset as u16, content.width, 1),
            UiButtonAction::WalletSelectUtxo(index),
        ));
    }
    for (rect, action) in hits {
        state.register_button(rect, action);
    }
    render_lines(frame, content, lines, style_panel());
    render_vertical_scrollbar(frame, bar, total, start, view);
}

fn pad_left(text: &str, width: usize) -> String {
    let w = text_width(text);
    if w >= width {
        text.to_string()
    } else {
        format!("{}{text}", " ".repeat(width - w))
    }
}

// --- 2-of-2 Mobile Multisig (SSP-Compatible) -------------------------------------------------

fn draw_wallet_ssp(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    if !state.can_use_ssp() {
        let block = panel_block_accent(WALLET_MODE_SSP, theme.accent);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        panel_message(
            frame,
            inner,
            vec![
                Line::from(Span::styled(
                    "Remote attach mode: the 2-of-2 keys stay on the node.",
                    style_warn(),
                )),
                Line::raw(""),
                muted_line(
                    "Stop the daemon and run `fluxd-rust start` for the in-process wallet, or use \
                     `fluxd-rust ssp init` and `fluxd-rust ssp pair` from a shell.",
                ),
            ],
        );
        return;
    }

    let vault = state.ssp_vault.clone();
    let relay = vault
        .as_ref()
        .map(|vault| vault.relay_url.clone())
        .unwrap_or_else(crate::configured_ssp_relay_url);
    let relay_kind = ssp_relay_kind_label(&relay);
    let public_relay = is_public_ssp_relay(&relay);
    let paired = vault.as_ref().is_some_and(|vault| vault.is_paired_flux());
    let awaiting_wk_confirm = vault
        .as_ref()
        .is_some_and(|vault| vault.is_paired_identity() && !vault.wk_identity_confirmed);
    let awaiting_flux_confirm = vault
        .as_ref()
        .is_some_and(|vault| vault.is_awaiting_flux_confirmation());
    let awaiting_confirm = awaiting_wk_confirm || awaiting_flux_confirm;
    let pending = state.ssp_pending_tx.clone();
    let (badge, badge_style) = match vault.as_ref() {
        None => ("○ NOT INITIALIZED", style_muted()),
        Some(_) if pending.is_some() => ("◐ AWAITING PHONE APPROVAL", style_warn()),
        Some(vault) if vault.is_paired_flux() => ("● PAIRED · 2-of-2 READY", style_ok()),
        Some(_) if awaiting_wk_confirm => ("⚠ VERIFY FINGERPRINT (V/X)", style_warn()),
        Some(_) if awaiting_flux_confirm => ("⚠ VERIFY FLUX ADDR #0 (V/X)", style_warn()),
        Some(vault) if vault.is_paired_identity() => {
            ("◐ IDENTITY PAIRED · FLUX KEY PENDING", style_warn())
        }
        Some(_) => ("◐ WAITING FOR PHONE SCAN", style_warn()),
    };

    let [summary_area, lower] =
        Layout::vertical([Constraint::Length(6), Constraint::Min(0)]).areas(area);
    let block = panel_block_accent(WALLET_MODE_SSP, theme.accent);
    let inner = block.inner(summary_area);
    frame.render_widget(block, summary_area);
    if inner.width >= 20 && inner.height > 0 {
        let label_w = 8usize;
        let width = inner.width as usize;
        let mut stack = RowStack::new(inner);
        let mut status = vec![Span::styled(badge, badge_style)];
        if let Some(balance) = state.ssp_balance_zat {
            status.push(Span::styled(" · ", style_muted()));
            let bal_str = if state.privacy_mode {
                crate::tui_features::MASKED_FLUX.to_string()
            } else {
                fmt_flux(balance)
            };
            status.push(Span::styled(bal_str, fg_bold(theme.success)));
        }
        stack.push(kv_line("Status", label_w, status));
        stack.push(kv_line(
            "Relay",
            label_w,
            vec![
                Span::styled(
                    shorten(&relay, width.saturating_sub(label_w + relay_kind.len() + 4)),
                    style_accent(),
                ),
                Span::styled(
                    format!(" ({relay_kind})"),
                    if public_relay {
                        style_warn()
                    } else {
                        fg(theme.success)
                    },
                ),
            ],
        ));
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            if paired {
                row.pill(
                    state,
                    "Send (x)",
                    UiButtonAction::SspOpenSend,
                    PillTone::Primary,
                );
                row.pill(
                    state,
                    "+ Address (n)",
                    UiButtonAction::SspInitOrNewAddr,
                    PillTone::Active,
                );
            } else if awaiting_confirm {
                row.pill(
                    state,
                    "Confirm (V)",
                    UiButtonAction::SspConfirmFingerprint,
                    PillTone::Primary,
                );
                row.pill(
                    state,
                    "Reject (X)",
                    UiButtonAction::SspRejectFingerprint,
                    PillTone::Danger,
                );
                row.pill(
                    state,
                    "Sync (N)",
                    UiButtonAction::SspPollRelay,
                    PillTone::Active,
                );
            } else {
                row.pill(
                    state,
                    if vault.is_some() {
                        "Pairing QR (n)"
                    } else {
                        "Initialize (n)"
                    },
                    UiButtonAction::SspInitOrNewAddr,
                    PillTone::Primary,
                );
                row.pill(
                    state,
                    "Sync (N)",
                    UiButtonAction::SspPollRelay,
                    PillTone::Active,
                );
            }
            row.pill(
                state,
                "Relay (r)",
                UiButtonAction::SspToggleRelay,
                PillTone::Normal,
            );
            let qr_label = match state.ssp_qr_step {
                0 => "QR: Step 1 (k)",
                1 => "QR: Step 2 (k)",
                3 => "QR: Offline (k)",
                _ => "QR: Receive (k)",
            };
            row.pill(
                state,
                qr_label,
                UiButtonAction::SspCycleQr,
                PillTone::Normal,
            );
            row.pill(
                state,
                "Show QR (Enter)",
                UiButtonAction::WalletExpandQr,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        let (label, text, style) = match pending.as_ref() {
            Some(pending) => (
                "Phone",
                if state.privacy_mode {
                    format!(
                        "approve in your SSP Key app: {} (fee {}) → {} · {}s",
                        crate::tui_features::MASKED_FLUX,
                        crate::tui_features::MASKED_SHORT,
                        crate::tui_features::mask_address(&pending.to_address),
                        pending.started_at.elapsed().as_secs(),
                    )
                } else {
                    format!(
                        "approve in your SSP Key app: {} (fee {}) → {} · {}s",
                        fmt_flux(pending.amount_zat),
                        crate::format_amount(i128::from(pending.fee_zat)),
                        shorten_middle(&pending.to_address, 16),
                        pending.started_at.elapsed().as_secs(),
                    )
                },
                style_warn(),
            ),
            None if paired => (
                "Guide",
                "x sends with phone approval · n derives a fresh 2-of-2 receive address"
                    .to_string(),
                style_muted(),
            ),
            None if vault.is_some() => (
                "Guide",
                "scan the Step 1 QR in your SSP Key app, then press N to sync the Flux key"
                    .to_string(),
                style_muted(),
            ),
            None => (
                "Guide",
                "press n to create the node-side key and the pairing QR".to_string(),
                style_muted(),
            ),
        };
        stack.push(kv_line(
            label,
            label_w,
            vec![Span::styled(
                shorten(&text, width.saturating_sub(label_w)),
                style,
            )],
        ));
        stack.render(frame, style_panel());
    }

    if lower.height < 3 {
        return;
    }
    let derived = vault
        .as_ref()
        .and_then(|vault| vault.derive_flux_receive_addresses(state.network).ok())
        .unwrap_or_default();
    let addresses: Vec<(u32, String)> = derived
        .iter()
        .map(|item| (item.address_index, item.address.clone()))
        .collect();

    if lower.width >= 96 {
        let [left, _gap, right] = Layout::horizontal([
            Constraint::Percentage(48),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(lower);
        let [identity, list] =
            Layout::vertical([Constraint::Length(9), Constraint::Min(0)]).areas(left);
        draw_ssp_identity(frame, state, vault.as_ref(), identity);
        draw_ssp_addresses(frame, state, &addresses, vault.is_some(), list);
        draw_ssp_qr(frame, state, vault.as_ref(), right);
    } else {
        let identity_rows: u16 = if lower.height >= 14 { 8 } else { 0 };
        let [identity, list] =
            Layout::vertical([Constraint::Length(identity_rows), Constraint::Min(0)]).areas(lower);
        if identity_rows > 0 {
            draw_ssp_identity(frame, state, vault.as_ref(), identity);
        }
        draw_ssp_addresses(frame, state, &addresses, vault.is_some(), list);
    }
}

fn draw_ssp_identity(
    frame: Frame<'_, '_>,
    state: &TuiState,
    vault: Option<&crate::ssp::SspVaultState>,
    area: Rect,
) {
    let theme = th();
    let block = panel_block("Identity & Pairing");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let Some(vault) = vault else {
        panel_message(
            frame,
            inner,
            vec![
                Line::from(Span::styled(
                    "2-of-2 multisig: this node holds one key, your phone holds the other.",
                    style_key(),
                )),
                muted_line("• BIP 48 path m/48'/19167'/0'/0', standard 2-of-2 P2SH"),
                muted_line("• Works with SSP-compatible key apps"),
                muted_line(format!(
                    "• Uses {SSP_PUBLIC_RELAY_HOST} (a third-party public relay) or your own relay"
                )),
                muted_line("Press n to generate keys and the pairing QR."),
            ],
        );
        return;
    };
    let label_w = 11usize;
    let value_w = (inner.width as usize).saturating_sub(label_w);
    let step = |done: bool, done_text: &str, todo_text: &str| {
        if done {
            Span::styled(format!("✓ {done_text}"), fg(theme.success))
        } else {
            Span::styled(format!("○ {todo_text}"), style_text())
        }
    };
    let is_pairing = !vault.is_paired_flux();
    let redact_identity = state.privacy_mode || (is_pairing && !state.ssp_pairing_qr_revealed);
    let wallet_id_span = if state.privacy_mode {
        Span::styled(
            shorten(crate::tui_features::MASKED_ID, value_w),
            style_muted(),
        )
    } else if is_pairing && !state.ssp_pairing_qr_revealed {
        Span::styled(shorten("hidden (press v to show)", value_w), style_muted())
    } else {
        Span::styled(
            shorten_middle(&vault.wallet_identity, value_w),
            style_accent(),
        )
    };
    let paired_key_span = match vault.wk_identity.as_deref() {
        Some(identity) if !vault.wk_identity_confirmed => {
            if state.privacy_mode {
                Span::styled(
                    shorten("VERIFY: •••• (Privacy Mode on)", value_w),
                    style_warn(),
                )
            } else if !state.ssp_pairing_qr_revealed {
                Span::styled(
                    shorten("VERIFY: hidden (press v to verify)", value_w),
                    style_warn(),
                )
            } else {
                Span::styled(format!("VERIFY: {identity}"), style_warn())
            }
        }
        Some(identity) => {
            if redact_identity {
                Span::styled(
                    shorten(crate::tui_features::MASKED_ID, value_w),
                    style_muted(),
                )
            } else {
                Span::styled(shorten_middle(identity, value_w), style_ok())
            }
        }
        None => Span::styled("pending phone scan", style_warn()),
    };
    let step2_span = if vault.is_paired_flux() {
        step(true, "Flux 2-of-2 key synced", "")
    } else if vault.is_awaiting_flux_confirmation() {
        let pending_addr = vault
            .pending_flux_address_0(state.network)
            .ok()
            .flatten()
            .map(|a| a.address)
            .unwrap_or_else(|| "-".to_string());
        if state.privacy_mode {
            Span::styled(
                shorten("VERIFY Flux #0: •••• (Privacy Mode on)", value_w),
                style_warn(),
            )
        } else if !state.ssp_pairing_qr_revealed {
            Span::styled(
                shorten("VERIFY Flux #0: hidden (press v to verify)", value_w),
                style_warn(),
            )
        } else {
            Span::styled(
                format!("VERIFY Flux #0: {pending_addr} (Shift+V/X)"),
                style_warn(),
            )
        }
    } else {
        step(false, "", "scan the Step 2 QR or press N to sync")
    };
    let lines = vec![
        kv_line(
            "Path",
            label_w,
            vec![Span::styled(
                shorten("m/48'/19167'/0'/0' · 2-of-2 P2SH", value_w),
                style_text(),
            )],
        ),
        kv_line("Wallet ID", label_w, vec![wallet_id_span]),
        kv_line("Paired key", label_w, vec![paired_key_span]),
        kv_line(
            "Step 1",
            label_w,
            vec![step(
                vault.is_wk_identity_confirmed(),
                "identity verified",
                if vault.is_paired_identity() {
                    "verify wkIdentity on phone: Shift+V confirm / Shift+X reject"
                } else {
                    "scan the Step 1 QR in your key app"
                },
            )],
        ),
        kv_line("Step 2", label_w, vec![step2_span]),
        kv_line(
            "Self-host",
            label_w,
            vec![match crate::built_in_ssp_relay_addr() {
                Some(addr) => Span::styled(
                    shorten(&format!("built-in relay live at http://{addr}"), value_w),
                    fg(theme.success),
                ),
                None => Span::styled(
                    shorten(
                        "--ssp-relay-server 0.0.0.0:3080 runs your own relay",
                        value_w,
                    ),
                    style_faint(),
                ),
            }],
        ),
    ];
    render_lines(frame, inner, lines, style_panel());
}

fn draw_ssp_addresses(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    addresses: &[(u32, String)],
    initialized: bool,
    area: Rect,
) {
    let block = panel_block(format!("2-of-2 Receive Addresses ({})", addresses.len()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if addresses.is_empty() {
        panel_message(
            frame,
            inner,
            if initialized {
                vec![
                    muted_line("No 2-of-2 addresses derived yet."),
                    muted_line("Pair your phone (Enter shows the QR), then press N to sync."),
                ]
            } else {
                vec![muted_line("Initialize the vault first (press n).")]
            },
        );
        return;
    }
    let (content, bar) = split_scrollbar(inner);
    state.hit.push_scroll(inner, ScrollTarget::SspAddresses);
    let view = content.height as usize;
    state.wallet_view_rows = view.max(1);
    let selected = state.ssp_selected_addr.min(addresses.len() - 1);
    let start = list_window_start(selected, addresses.len(), view);
    let address_w = (content.width as usize).saturating_sub(2 + 7);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    for (offset, (address_index, address)) in addresses.iter().skip(start).take(view).enumerate() {
        let index = start + offset;
        let is_selected = index == selected;
        let addr_display = if state.privacy_mode {
            shorten(&crate::tui_features::mask_address(address), address_w)
        } else {
            shorten_middle(address, address_w)
        };
        let line = Line::from(vec![
            Span::styled(if is_selected { "▸ " } else { "  " }, style_key()),
            Span::styled(pad_right(&format!("#{address_index}"), 7), style_muted()),
            Span::styled(addr_display, style_text()),
        ]);
        let hovered = state.hovered_button == Some(UiButtonAction::SspSelectAddress(index));
        lines.push(if is_selected {
            line.style(style_selected())
        } else if hovered {
            line.style(Style::default().fg(th().text).bg(th().raised))
        } else {
            line
        });
        state.register_button(
            Rect::new(content.x, content.y + offset as u16, content.width, 1),
            UiButtonAction::SspSelectAddress(index),
        );
    }
    render_lines(frame, content, lines, style_panel());
    render_vertical_scrollbar(frame, bar, addresses.len(), start, view);
}

fn draw_ssp_qr(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    vault: Option<&crate::ssp::SspVaultState>,
    area: Rect,
) {
    let payload = state.active_wallet_qr_payload();
    let title = payload
        .as_ref()
        .map(|(title, _)| title.clone())
        .unwrap_or_else(|| "Pairing QR".to_string());
    let block = panel_block_accent(title, th().accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height < 2 {
        return;
    }
    let Some((_, payload)) = payload else {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Press n to initialize the vault and show its pairing QR.",
            )],
        );
        return;
    };
    let pairing = vault.is_some_and(|vault| !vault.is_paired_flux() || state.ssp_qr_step <= 1)
        && !(state.ssp_qr_step == 3 && state.ssp_pending_tx.is_some());
    let [label, qr] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    if state.privacy_mode {
        render_lines(
            frame,
            label,
            vec![centered_line(
                shorten("Hidden in Privacy Mode (Shift+P)", label.width as usize),
                style_muted(),
            )],
            style_panel(),
        );
        draw_dimmed_qr_placeholder(
            frame,
            state,
            qr,
            "[ Privacy Mode (P) ]",
            UiButtonAction::TogglePrivacyMode,
            PillTone::Warning,
            style_panel(),
        );
        return;
    }
    if pairing && !state.ssp_pairing_qr_revealed {
        render_lines(
            frame,
            label,
            vec![centered_line(
                shorten(
                    "⚠ Private pairing QR hidden · press v to reveal",
                    label.width as usize,
                ),
                style_warn(),
            )],
            style_panel(),
        );
        draw_dimmed_qr_placeholder(
            frame,
            state,
            qr,
            "[ Show Pairing QR (v) ]",
            UiButtonAction::SspTogglePairingQrReveal,
            PillTone::Primary,
            style_panel(),
        );
        return;
    }
    state.register_button(qr, UiButtonAction::WalletExpandQr);
    if pairing {
        let mut row = PillRow::new(label);
        let hide_label = "[ Hide (v) ]";
        let warn_budget = (label.width as usize).saturating_sub(hide_label.len() + 3);
        if warn_budget >= 8 {
            row.text(
                format!(
                    "{} ",
                    shorten(
                        "⚠ Private pairing QR: scan with your phone only",
                        warn_budget
                    )
                ),
                style_warn(),
            );
        }
        row.pill(
            state,
            hide_label,
            UiButtonAction::SspTogglePairingQrReveal,
            PillTone::Normal,
        );
        frame.render_widget(Paragraph::new(row.line()).style(style_panel()), label);
    } else {
        render_lines(
            frame,
            label,
            vec![centered_line(
                shorten_middle(&payload, label.width as usize),
                style_key(),
            )],
            style_panel(),
        );
    }
    draw_qr_fitted(frame, qr, &payload, true, style_panel());
}

// --- Post Quantum Hash Vaults ----------------------------------------------------------------

fn pq_vault_badge(record: &crate::ssp::PqVaultRecord) -> (&'static str, Style) {
    if record.spent_txid.is_some() {
        ("SPENT", style_error())
    } else if record.archived {
        ("ARCH ", style_muted())
    } else if record.kind == "pq_2of2_multisig" {
        ("2of2 ", style_violet())
    } else {
        ("1of1 ", style_key())
    }
}

fn draw_wallet_pq(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let vaults: Vec<crate::ssp::PqVaultRecord> = state
        .pq_vault
        .as_ref()
        .map(|store| store.vaults.clone())
        .unwrap_or_default();
    let visible = state.visible_pq_vault_indices();
    let active_count = vaults.iter().filter(|record| !record.archived).count();
    let archived_count = vaults.len() - active_count;
    let (confirmed, unconfirmed) = vaults.iter().fold((0i64, 0i64), |acc, record| {
        let balance = state.pq_balance_for(&record.address);
        (
            acc.0.saturating_add(balance.confirmed_zat),
            acc.1.saturating_add(balance.unconfirmed_zat),
        )
    });
    let selected_pos = state.pq_selected.min(visible.len().saturating_sub(1));
    let selected = visible
        .get(selected_pos)
        .and_then(|&index| vaults.get(index))
        .cloned();
    let selected_funded = selected.as_ref().is_some_and(|record| {
        state.pq_balance_for(&record.address).total_zat() > VAULT_SPEND_FEE_ZAT
    });
    let selected_archived = selected.as_ref().is_some_and(|record| record.archived);

    let [summary_area, lower] =
        Layout::vertical([Constraint::Length(6), Constraint::Min(0)]).areas(area);
    let block = panel_block_accent(WALLET_MODE_PQ, theme.violet);
    let inner = block.inner(summary_area);
    frame.render_widget(block, summary_area);
    if inner.width >= 20 && inner.height > 0 {
        let label_w = 9usize;
        let mut stack = RowStack::new(inner);
        let mut balance = vec![Span::styled(
            if state.privacy_mode {
                crate::tui_features::MASKED_FLUX.to_string()
            } else {
                fmt_flux(confirmed)
            },
            fg_bold(theme.success),
        )];
        if unconfirmed > 0 {
            balance.push(Span::styled(
                if state.privacy_mode {
                    format!(" (+{} pending)", crate::tui_features::MASKED_FLUX)
                } else {
                    format!(
                        " (+{} pending)",
                        crate::format_amount(i128::from(unconfirmed))
                    )
                },
                fg(theme.warning),
            ));
        }
        balance.push(Span::styled(
            format!(" · {active_count} active · {archived_count} archived"),
            style_muted(),
        ));
        stack.push(kv_line("Balance", label_w, balance));
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "Sweep (x)",
                UiButtonAction::PqOpenSweep,
                if selected_funded {
                    PillTone::Primary
                } else {
                    PillTone::Normal
                },
            );
            row.pill(
                state,
                "+ 1-of-1 (n)",
                UiButtonAction::PqNewSingle,
                PillTone::Violet,
            );
            row.pill(
                state,
                "+ 2-of-2 (N)",
                UiButtonAction::PqNewMultisig,
                PillTone::Violet,
            );
            row.pill(
                state,
                "QR (Enter)",
                UiButtonAction::WalletExpandQr,
                PillTone::Normal,
            );
            row.pill(
                state,
                "Dry-Run VM (m)",
                UiButtonAction::WalletOpenTxSimulate,
                PillTone::Normal,
            );
            stack.push(row.line());
        }
        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            row.pill(
                state,
                "Seed (S)",
                UiButtonAction::PqOpenSeed,
                PillTone::Warning,
            );
            row.pill(
                state,
                "Recover (R)",
                UiButtonAction::PqOpenRecover,
                PillTone::Normal,
            );
            row.pill(
                state,
                if selected_archived {
                    "Unarchive (z)"
                } else {
                    "Archive (z)"
                },
                UiButtonAction::PqToggleArchive,
                PillTone::Normal,
            );
            let show_archived = state.pq_show_archived;
            row.pill(
                state,
                if show_archived {
                    "Archived: shown (u)"
                } else {
                    "Archived: hidden (u)"
                },
                UiButtonAction::PqToggleShowArchived,
                if show_archived {
                    PillTone::Active
                } else {
                    PillTone::Normal
                },
            );
            let tl_count = state.pq_timelock_snapshot.rows.len();
            let tl_alerts = state.pq_timelock_snapshot.alerts.len();
            let tl_label = if tl_alerts > 0 {
                format!("! Timelock ({tl_alerts} alarm) (k)")
            } else if tl_count > 0 {
                format!("Timelock ({tl_count}) (k)")
            } else {
                "Timelock (k)".to_string()
            };
            row.pill(
                state,
                &tl_label,
                UiButtonAction::PqToggleTimelock,
                if tl_alerts > 0 {
                    PillTone::Danger
                } else if state.pq_timelock_open {
                    PillTone::Primary
                } else {
                    PillTone::Normal
                },
            );
            stack.push(row.line());
        }
        stack.push(kv_line(
            "Policy",
            label_w,
            vec![Span::styled(
                shorten(
                    "single-use vaults: a sweep reveals the preimage, so the vault is archived",
                    (inner.width as usize).saturating_sub(label_w),
                ),
                style_muted(),
            )],
        ));
        stack.render(frame, style_panel());
    }

    if lower.height < 3 {
        return;
    }
    if state.pq_timelock_open {
        draw_pq_timelock_view(frame, state, lower);
        return;
    }
    if lower.width >= 96 {
        let [left, _gap, right] = Layout::horizontal([
            Constraint::Percentage(58),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(lower);
        let [inventory, details] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(left);
        draw_pq_inventory(frame, state, &vaults, &visible, selected_pos, inventory);
        draw_pq_details(frame, state, selected.as_ref(), details);
        draw_pq_qr(frame, state, selected.as_ref(), right);
    } else {
        let detail_rows: u16 = if lower.height >= 13 { 7 } else { 0 };
        let [inventory, details] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(detail_rows)]).areas(lower);
        draw_pq_inventory(frame, state, &vaults, &visible, selected_pos, inventory);
        if detail_rows > 0 {
            draw_pq_details(frame, state, selected.as_ref(), details);
        }
    }
}

fn draw_pq_timelock_view(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let snap = state.pq_timelock_snapshot.clone();
    let title = if !snap.alerts.is_empty() {
        format!(
            "Time-Locked Vaults ({} · ! {} ACTIVE ALARM)",
            snap.rows.len(),
            snap.alerts.len()
        )
    } else if snap.expired_count > 0 {
        format!(
            "Time-Locked Vaults ({} · {} unlocked/expired)",
            snap.rows.len(),
            snap.expired_count
        )
    } else {
        format!(
            "Time-Locked Vaults · Inheritance & Clawback ({})",
            snap.rows.len()
        )
    };
    let border_accent = if !snap.alerts.is_empty() {
        theme.danger
    } else if snap.expired_count > 0 {
        theme.warning
    } else {
        theme.violet
    };
    let block = panel_block_accent(title, border_accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 20 || inner.height < 2 {
        return;
    }

    if state.is_remote {
        render_wrapped(
            frame,
            inner,
            vec![Line::from(Span::styled(
                "Remote attach mode: timelock vault records stay on the node. Use the in-process TUI or `fluxd-cli listpqtimelockvaults`.",
                style_warn(),
            ))],
            style_panel(),
        );
        return;
    }
    if let Some(err) = snap.error.as_deref() {
        let safe_err = sanitize_terminal_text(err);
        render_wrapped(
            frame,
            inner,
            vec![Line::from(Span::styled(
                format!("Failed to load pq_timelock_vaults.json: {safe_err}"),
                style_error(),
            ))],
            style_panel(),
        );
        return;
    }
    if snap.rows.is_empty() {
        render_wrapped(
            frame,
            inner,
            vec![
                Line::from(Span::styled(
                    "No Post Quantum Time-Locked Vaults tracked in this data directory yet.",
                    style_muted(),
                )),
                Line::raw(""),
                Line::from(Span::styled(
                    "Create one via RPC (`createpqinheritancevault` / `createpqclawbackvault`) or import an offline recovery kit (`importpqtimelockvault`).",
                    style_faint(),
                )),
            ],
            style_panel(),
        );
        return;
    }

    let detail_h: u16 = if inner.height >= 12 { 6 } else { 0 };
    let [list_area, detail_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(detail_h)]).areas(inner);

    let selected_idx = state
        .pq_timelock_selected
        .min(snap.rows.len().saturating_sub(1));
    state.pq_timelock_selected = selected_idx;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let addr_w = (list_area.width as usize).saturating_sub(42).clamp(14, 38);
    lines.push(Line::from(vec![
        Span::styled(pad_right("KIND", 12), style_table_header()),
        Span::styled(pad_right("ADDRESS", addr_w + 1), style_table_header()),
        Span::styled(pad_right("LOCKTIME", 18), style_table_header()),
        Span::styled("STATUS", style_table_header()),
    ]));
    let max_rows = list_area.height.saturating_sub(1) as usize;
    let start = selected_idx.saturating_sub(max_rows.saturating_sub(1));
    for (offset, row) in snap.rows.iter().skip(start).take(max_rows).enumerate() {
        let idx = start + offset;
        let row_rect = Rect::new(
            list_area.x,
            list_area.y + 1 + offset as u16,
            list_area.width,
            1,
        );
        let action = UiButtonAction::PqSelectTimelockVault(idx);
        state.register_button(row_rect, action);
        let is_selected = idx == selected_idx;
        let hovered = state.is_hovered(row_rect, action);

        let (kind_str, kind_style) = match row.kind {
            crate::pq_timelock::PqTimelockVaultKind::Inheritance => ("INHERIT", style_accent()),
            crate::pq_timelock::PqTimelockVaultKind::Clawback => ("CLAWBACK", style_violet()),
        };
        let (status_str, status_style) = if row.active_alert.is_some() {
            ("ALARM!", style_error())
        } else if row.spent_txid.is_some() {
            ("SPENT", style_muted())
        } else if row.archived {
            ("ARCHIVED", style_muted())
        } else if row.expired {
            ("UNLOCKED · NO DEP", style_warn())
        } else {
            ("LOCKED", style_ok())
        };
        let row_addr = if state.privacy_mode {
            shorten(&crate::tui_features::mask_address(&row.address), addr_w)
        } else {
            shorten_middle(&row.address, addr_w)
        };
        let line = Line::from(vec![
            Span::styled(
                if is_selected { "▸ " } else { "  " },
                if is_selected {
                    style_key()
                } else {
                    style_faint()
                },
            ),
            Span::styled(pad_right(kind_str, 10), kind_style),
            Span::styled(pad_right(&row_addr, addr_w + 1), style_text()),
            Span::styled(
                pad_right(&shorten(&row.countdown_label, 17), 18),
                if row.expired {
                    style_warn()
                } else {
                    style_muted()
                },
            ),
            Span::styled(status_str, status_style),
        ]);
        lines.push(if is_selected {
            line.style(style_selected())
        } else if hovered && !is_mono() {
            line.style(Style::default().bg(theme.raised))
        } else {
            line
        });
    }
    render_lines(frame, list_area, lines, style_panel());

    if detail_h > 0 {
        if let Some(sel) = snap.rows.get(selected_idx) {
            let mut dlines: Vec<Line<'static>> = Vec::new();
            let w = detail_area.width as usize;
            dlines.push(Line::from(Span::styled("─".repeat(w), fg(theme.border))));
            if let Some(alert) = sel.active_alert.as_ref() {
                let safe_msg = sanitize_terminal_text(&alert.message);
                let shown_txid = if state.privacy_mode {
                    crate::tui_features::MASKED_ID.to_string()
                } else {
                    shorten_middle(&alert.txid, 18)
                };
                dlines.push(Line::from(Span::styled(
                    shorten(
                        &format!(
                            "! ALARM: {} spend tx {} detected ({safe_msg})",
                            alert.branch.as_str(),
                            shown_txid,
                        ),
                        w,
                    ),
                    style_error(),
                )));
            } else if let Some(warn) = sel.expired_warning.as_deref() {
                let safe_warn = sanitize_terminal_text(warn);
                dlines.push(Line::from(Span::styled(
                    shorten(&format!("! {safe_warn}"), w),
                    style_warn(),
                )));
            }
            let safe_label = if state.privacy_mode {
                String::new()
            } else {
                sel.label
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default()
            };
            let shown_vault_addr = if state.privacy_mode {
                crate::tui_features::mask_address(&sel.address)
            } else {
                sanitize_terminal_text(&sel.address)
            };
            let lock_mode = match sel.locktime_kind {
                crate::pq_timelock::LocktimeKind::BlockHeight => "height",
                crate::pq_timelock::LocktimeKind::UnixTimestamp => "unix",
            };
            let spent_tail = sel
                .spent_branch
                .map(|b| format!(" · spent via {}", b.as_str()))
                .unwrap_or_default();
            dlines.push(kv_line(
                "Vault",
                8,
                vec![
                    Span::styled(
                        shorten(
                            &format!("{shown_vault_addr}{safe_label}"),
                            w.saturating_sub(30),
                        ),
                        style_value(),
                    ),
                    Span::styled(
                        format!(
                            " · {}B · {lock_mode} {}{spent_tail}",
                            sel.redeem_script_len, sel.locktime
                        ),
                        style_muted(),
                    ),
                ],
            ));
            let spend_cmd = crate::tui_features::safe_timelock_spend_hint(sel);
            dlines.push(kv_line(
                "Spend",
                8,
                vec![Span::styled(
                    shorten(&spend_cmd, w.saturating_sub(8)),
                    style_faint(),
                )],
            ));
            render_lines(frame, detail_area, dlines, style_panel());
        }
    }
}

fn draw_pq_inventory(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    vaults: &[crate::ssp::PqVaultRecord],
    visible: &[usize],
    selected_pos: usize,
    area: Rect,
) {
    let theme = th();
    let title = if state.pq_show_archived {
        format!("Vault Inventory (all {})", visible.len())
    } else {
        format!("Vault Inventory (active {})", visible.len())
    };
    let block = panel_block(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    if visible.is_empty() {
        let lines = if vaults.is_empty() {
            vec![
                muted_line("No Post Quantum Hash Vaults yet."),
                muted_line("n creates a 1-of-1 vault · N creates a 2-of-2 vault"),
            ]
        } else {
            vec![
                muted_line(format!(
                    "All {} vault(s) are archived or spent.",
                    vaults.len()
                )),
                muted_line("n creates a fresh single-use vault · u shows archived vaults"),
            ]
        };
        panel_message(frame, inner, lines);
        return;
    }
    let (content, bar) = split_scrollbar(inner);
    state.hit.push_scroll(inner, ScrollTarget::PqVaults);
    let view = content.height as usize;
    state.wallet_view_rows = view.max(1);
    let start = list_window_start(selected_pos, visible.len(), view);
    let width = content.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(view);
    for (offset, &real_index) in visible.iter().skip(start).take(view).enumerate() {
        let position = start + offset;
        let Some(record) = vaults.get(real_index) else {
            continue;
        };
        let is_selected = position == selected_pos;
        let balance = state.pq_balance_for(&record.address);
        let (badge, badge_style) = pq_vault_badge(record);
        let amount = if state.privacy_mode {
            crate::tui_features::MASKED_FLUX.to_string()
        } else if balance.unconfirmed_zat > 0 && balance.confirmed_zat == 0 {
            format!(
                "{}*",
                crate::format_amount(i128::from(balance.unconfirmed_zat))
            )
        } else {
            crate::format_amount(i128::from(balance.total_zat()))
        };
        let amount_style = if balance.confirmed_zat > 0 {
            fg(theme.success)
        } else if balance.total_zat() > 0 {
            fg(theme.warning)
        } else {
            style_muted()
        };
        let budget = width.saturating_sub(2 + 6 + text_width(&amount) + 1);
        let address = if state.privacy_mode {
            shorten(&crate::tui_features::mask_address(&record.address), budget)
        } else {
            shorten_middle(&record.address, budget)
        };
        let pad = budget.saturating_sub(text_width(&address));
        let line = Line::from(vec![
            Span::styled(if is_selected { "▸ " } else { "  " }, style_key()),
            Span::styled(format!("{badge} "), badge_style),
            Span::styled(
                address,
                if record.archived {
                    style_muted()
                } else {
                    style_text()
                },
            ),
            Span::raw(" ".repeat(pad + 1)),
            Span::styled(amount, amount_style),
        ]);
        let hovered = state.hovered_button == Some(UiButtonAction::PqSelectVault(position));
        lines.push(if is_selected {
            line.style(style_selected())
        } else if hovered {
            line.style(Style::default().fg(theme.text).bg(theme.raised))
        } else {
            line
        });
        state.register_button(
            Rect::new(content.x, content.y + offset as u16, content.width, 1),
            UiButtonAction::PqSelectVault(position),
        );
    }
    render_lines(frame, content, lines, style_panel());
    render_vertical_scrollbar(frame, bar, visible.len(), start, view);
}

fn draw_pq_details(
    frame: Frame<'_, '_>,
    state: &TuiState,
    selected: Option<&crate::ssp::PqVaultRecord>,
    area: Rect,
) {
    let theme = th();
    let block = panel_block("Vault Details");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 16 || inner.height == 0 {
        return;
    }
    let Some(record) = selected else {
        panel_message(
            frame,
            inner,
            vec![
                Line::from(Span::styled(
                    "How Post Quantum Hash Vaults work",
                    style_violet(),
                )),
                muted_line("OP_SHA256 <32-byte commit> OP_EQUALVERIFY <pubkey> OP_CHECKSIG"),
                muted_line("Deposit to the t3 address, then press x to sweep. A spent vault is"),
                muted_line("archived automatically and must never be reused."),
            ],
        );
        return;
    };
    let label_w = 10usize;
    let value_w = (inner.width as usize).saturating_sub(label_w);
    let balance = state.pq_balance_for(&record.address);
    let mut lines = vec![kv_line(
        "Balance",
        label_w,
        vec![
            Span::styled(
                if state.privacy_mode {
                    crate::tui_features::MASKED_FLUX.to_string()
                } else {
                    fmt_flux(balance.confirmed_zat)
                },
                if balance.confirmed_zat > 0 {
                    fg_bold(theme.success)
                } else {
                    style_muted()
                },
            ),
            Span::styled(
                if balance.unconfirmed_zat > 0 {
                    if state.privacy_mode {
                        format!(
                            " (+{} unconfirmed) · {} UTXO",
                            crate::tui_features::MASKED_FLUX,
                            balance.utxo_count
                        )
                    } else {
                        format!(
                            " (+{} unconfirmed) · {} UTXO",
                            crate::format_amount(i128::from(balance.unconfirmed_zat)),
                            balance.utxo_count
                        )
                    }
                } else {
                    format!(" · {} UTXO", balance.utxo_count)
                },
                style_muted(),
            ),
        ],
    )];
    if let Some(txid) = record.spent_txid.as_ref() {
        lines.push(kv_line(
            "Status",
            label_w,
            vec![Span::styled(
                shorten("⚠ SPENT and auto-archived, do not reuse", value_w),
                style_error(),
            )],
        ));
        lines.push(kv_line(
            "Spend tx",
            label_w,
            vec![Span::styled(
                if state.privacy_mode {
                    shorten(crate::tui_features::MASKED_ID, value_w)
                } else {
                    shorten_middle(txid, value_w)
                },
                style_muted(),
            )],
        ));
    } else if record.archived {
        lines.push(kv_line(
            "Status",
            label_w,
            vec![Span::styled("ARCHIVED (z restores it)", style_warn())],
        ));
    } else {
        lines.push(kv_line(
            "Type",
            label_w,
            vec![Span::styled(
                shorten(
                    if record.kind == "pq_2of2_multisig" {
                        "2-of-2 Post Quantum Hash Vault (141-byte P2SH)"
                    } else {
                        "1-of-1 Post Quantum Hash Vault (70-byte P2SH)"
                    },
                    value_w,
                ),
                style_violet(),
            )],
        ));
    }
    lines.push(kv_line(
        "Address",
        label_w,
        vec![Span::styled(
            if state.privacy_mode {
                shorten(&crate::tui_features::mask_address(&record.address), value_w)
            } else {
                shorten_middle(&record.address, value_w)
            },
            style_text(),
        )],
    ));
    lines.push(kv_line(
        "Recovery",
        label_w,
        vec![match record.derivation_index {
            Some(index) => Span::styled(
                shorten(
                    &format!("deterministic, seed index #{index} (S shows the 24 words)"),
                    value_w,
                ),
                fg(theme.success),
            ),
            None => Span::styled(
                shorten(
                    "legacy random: back up wallet.dat and pq_vault.json",
                    value_w,
                ),
                style_warn(),
            ),
        }],
    ));
    for (index, commit) in record.commits_hex.iter().enumerate() {
        lines.push(kv_line(
            &format!("Commit {index}"),
            label_w,
            vec![Span::styled(
                if state.privacy_mode {
                    shorten(crate::tui_features::MASKED_ID, value_w)
                } else {
                    shorten_middle(commit, value_w)
                },
                style_faint(),
            )],
        ));
    }
    render_lines(frame, inner, lines, style_panel());
}

fn draw_pq_qr(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    selected: Option<&crate::ssp::PqVaultRecord>,
    area: Rect,
) {
    let block = panel_block_accent("Vault Receive QR", th().violet);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 12 || inner.height < 2 {
        return;
    }
    let Some(record) = selected else {
        panel_message(
            frame,
            inner,
            vec![muted_line(
                "Create a 1-of-1 or 2-of-2 vault to show its deposit QR.",
            )],
        );
        return;
    };
    if record.archived {
        panel_message(
            frame,
            inner,
            vec![
                Line::from(Span::styled(
                    if record.spent_txid.is_some() {
                        "⚠ Spent and auto-archived vault"
                    } else {
                        "Archived vault"
                    },
                    style_error(),
                )),
                Line::raw(""),
                Line::from(Span::styled(
                    "The deposit QR is intentionally disabled.",
                    style_warn(),
                )),
                muted_line(
                    "Spending reveals the SHA-256 preimage and public key on-chain, so a vault \
                     must never receive funds again after it was swept.",
                ),
                Line::raw(""),
                muted_line("Press n to create a fresh single-use vault."),
            ],
        );
        return;
    }
    let [label, qr] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    if state.privacy_mode {
        render_lines(
            frame,
            label,
            vec![centered_line(
                shorten("Hidden in Privacy Mode (Shift+P)", label.width as usize),
                style_muted(),
            )],
            style_panel(),
        );
        draw_dimmed_qr_placeholder(
            frame,
            state,
            qr,
            "[ Privacy Mode (P) ]",
            UiButtonAction::TogglePrivacyMode,
            PillTone::Warning,
            style_panel(),
        );
        return;
    }
    state.register_button(area, UiButtonAction::WalletExpandQr);
    render_lines(
        frame,
        label,
        vec![centered_line(
            shorten_middle(&record.address, label.width as usize),
            style_violet(),
        )],
        style_panel(),
    );
    draw_qr_fitted(frame, qr, &record.address, true, style_panel());
}

// ---------------------------------------------------------------------------------------------
// Rendering: wallet modals
//
// Every modal starts with `begin_modal`, which dims the frame and discards all background
// hit-boxes and wheel zones, so only the modal's own controls can receive pointer input.
// ---------------------------------------------------------------------------------------------

const FORM_LABEL_W: usize = 13;

struct ModalAreas {
    body: Rect,
    status: Rect,
    actions: Rect,
}

fn modal_areas(inner: Rect) -> ModalAreas {
    let [body, status, actions] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(inner);
    ModalAreas {
        body,
        status,
        actions,
    }
}

fn modal_dimensions(frame_area: Rect, max_width: u16, height: u16) -> (u16, u16) {
    (
        frame_area.width.saturating_sub(4).min(max_width),
        frame_area.height.saturating_sub(2).min(height),
    )
}

fn field_style(focused: bool) -> Style {
    let theme = th();
    if is_mono() {
        if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::UNDERLINED)
        }
    } else if focused {
        Style::default()
            .fg(theme.text)
            .bg(theme.select)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text).bg(theme.raised)
    }
}

/// One labelled single-line input. The caret is always visible (the head of long values is
/// elided) and clicking anywhere on the row focuses the field.
fn push_form_field(
    stack: &mut RowStack,
    state: &mut TuiState,
    label: &str,
    value: &str,
    focused: bool,
    field: u8,
    suffix: &str,
) {
    let Some(rect) = stack.next_row() else {
        return;
    };
    let suffix_w = if suffix.is_empty() {
        0
    } else {
        text_width(suffix) + 1
    };
    let field_w = (rect.width as usize)
        .saturating_sub(FORM_LABEL_W + suffix_w)
        .max(4);
    let text_w = field_w.saturating_sub(2);
    let text = format!(
        " {} ",
        pad_right(&input_view(value, focused, text_w), text_w)
    );
    let mut spans = vec![
        Span::styled(pad_right(label, FORM_LABEL_W), style_muted()),
        Span::styled(text, field_style(focused)),
    ];
    if !suffix.is_empty() {
        spans.push(Span::styled(format!(" {suffix}"), style_muted()));
    }
    state.register_button(rect, UiButtonAction::ModalFocusField(field));
    stack.push(Line::from(spans));
}

fn draw_modal_status(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let Some(status) = state.wallet_status.as_ref() else {
        return;
    };
    let style = match classify_status_tone(status) {
        ToastTone::Error => style_error(),
        ToastTone::Warning => style_warn(),
        ToastTone::Success => style_ok(),
        ToastTone::Info => style_muted(),
    };
    render_wrapped(
        frame,
        area,
        vec![Line::from(Span::styled(status.clone(), style))],
        style_surface(),
    );
}

fn draw_modal_actions(
    frame: Frame<'_, '_>,
    state: &mut TuiState,
    area: Rect,
    actions: &[(&str, UiButtonAction, PillTone)],
    hint: &str,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let mut row = PillRow::new(area);
    for (label, action, tone) in actions {
        row.pill(state, label, *action, *tone);
    }
    if !hint.is_empty() && row.remaining() as usize >= text_width(hint) {
        row.text(hint, style_faint());
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_surface()), area);
}

fn modal_note(text: &str, width: usize, style: Style) -> Line<'static> {
    Line::from(Span::styled(shorten(text, width), style))
}

fn draw_wallet_send_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 78, 13);
    let inner = begin_modal(frame, state, "Send FLUX", th().brand, width, height, false);
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    if state.is_remote {
        render_wrapped(
            frame,
            areas.body,
            vec![Line::from(Span::styled(
                "Remote attach mode: sending needs the in-process TUI.",
                style_warn(),
            ))],
            style_surface(),
        );
        draw_modal_actions(
            frame,
            state,
            areas.actions,
            &[("Close (Esc)", UiButtonAction::ModalClose, PillTone::Normal)],
            "",
        );
        return;
    }
    let form = state.wallet_send_form.clone();
    let body_w = areas.body.width as usize;
    let mut stack = RowStack::new(areas.body);
    let (selected_count, selected_total) = state.wallet_selected_inputs_summary();
    let from_summary = if selected_count > 0 {
        format!(
            "Manual Coin Control · {selected_count} selected ({} FLUX)",
            crate::format_amount(i128::from(selected_total))
        )
    } else {
        let spendable_zat = if state.wallet_utxo_health.total_utxos > 0 {
            Some(state.wallet_utxo_health.spendable_balance_zat)
        } else {
            state
                .wallet_transparent
                .as_ref()
                .map(|bucket| bucket.confirmed)
        };
        format!(
            "Standard wallet · {} FLUX spendable",
            fmt_opt_amount(spendable_zat)
        )
    };
    stack.push(kv_line(
        "From",
        FORM_LABEL_W,
        vec![Span::styled(
            shorten(&from_summary, body_w.saturating_sub(FORM_LABEL_W)),
            style_text(),
        )],
    ));
    stack.blank();
    push_form_field(
        &mut stack,
        state,
        "To",
        &form.to,
        form.focus == WalletSendField::To,
        0,
        "",
    );
    push_form_field(
        &mut stack,
        state,
        "Amount",
        &form.amount,
        form.focus == WalletSendField::Amount,
        1,
        "FLUX",
    );
    if let Some(rect) = stack.next_row() {
        let mut row = PillRow::new(rect);
        row.text(pad_right("Fee", FORM_LABEL_W), style_muted());
        row.pill(
            state,
            if form.subtract_fee {
                "Subtract fee from amount: yes (Ctrl+F)"
            } else {
                "Subtract fee from amount: no (Ctrl+F)"
            },
            UiButtonAction::ModalToggleOption,
            tone_if(form.subtract_fee, PillTone::Active),
        );
        stack.push(row.line());
    }
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Send (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Tab switches field",
    );
}

fn draw_wallet_confirm_collateral_unlock_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 76, 14);
    let inner = begin_modal(
        frame,
        state,
        "Unlock FluxNode Collateral?",
        th().warning,
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    let mut stack = RowStack::new(areas.body);
    stack.push(Line::from(Span::styled(
        shorten(
            "WARNING: Unlocking a FluxNode collateral allows it to be spent.",
            body_w,
        ),
        style_warn(),
    )));
    stack.push(Line::from(Span::styled(
        shorten(
            "Spending an active collateral takes your FluxNode offline.",
            body_w,
        ),
        style_muted(),
    )));
    stack.blank();
    if let Some(prompt) = state.wallet_confirm_unlock_collateral.as_ref() {
        let tier_label = prompt
            .collateral_kind
            .tier()
            .map(|tier| format!("{} {}", tier.label(), tier.badge()))
            .unwrap_or_else(|| "FluxNode Collateral".to_string());
        let protection = match prompt.collateral_kind {
            CollateralKind::ActiveFluxNodeCollateral { .. } => "Active on-chain FluxNode",
            CollateralKind::ExactTierAmountCollateral { .. } => "Exact tier collateral amount",
        };
        let outpoint_str = format!(
            "{}:{}",
            stats::hash256_to_hex(&prompt.outpoint.hash),
            prompt.outpoint.index
        );
        stack.push(kv_line(
            "Tier",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten(
                    &format!("{tier_label} ({protection})"),
                    body_w.saturating_sub(FORM_LABEL_W),
                ),
                style_text(),
            )],
        ));
        stack.push(kv_line(
            "Amount",
            FORM_LABEL_W,
            vec![Span::styled(
                format!(
                    "{} FLUX",
                    crate::format_amount(i128::from(prompt.value_zat))
                ),
                style_warn(),
            )],
        ));
        stack.push(kv_line(
            "OutPoint",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten_middle(&outpoint_str, body_w.saturating_sub(FORM_LABEL_W)),
                style_muted(),
            )],
        ));
        stack.push(kv_line(
            "Address",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten_middle(&prompt.address, body_w.saturating_sub(FORM_LABEL_W)),
                style_text(),
            )],
        ));
    }
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Unlock Collateral (y)",
                UiButtonAction::ModalSubmit,
                PillTone::Danger,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Press y to confirm unlock",
    );
}

fn draw_wallet_ssp_send_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 80, 15);
    let inner = begin_modal(
        frame,
        state,
        "Send from 2-of-2 Multisig (Phone Approval)",
        th().accent,
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    let form = state.wallet_send_form.clone();
    let body_w = areas.body.width as usize;
    let relay = state
        .ssp_vault
        .as_ref()
        .map(|vault| vault.relay_url.clone())
        .unwrap_or_else(crate::configured_ssp_relay_url);
    let relay_kind = ssp_relay_kind_label(&relay);
    let mut stack = RowStack::new(areas.body);
    stack.push(kv_line(
        "Balance",
        FORM_LABEL_W,
        vec![Span::styled(
            fmt_flux(state.ssp_balance_zat.unwrap_or(0)),
            fg_bold(th().success),
        )],
    ));
    stack.push(kv_line(
        "Relay",
        FORM_LABEL_W,
        vec![
            Span::styled(
                shorten(
                    &relay,
                    body_w.saturating_sub(FORM_LABEL_W + relay_kind.len() + 3),
                ),
                style_accent(),
            ),
            Span::styled(
                format!(" ({relay_kind})"),
                if is_public_ssp_relay(&relay) {
                    style_warn()
                } else {
                    style_muted()
                },
            ),
        ],
    ));
    stack.blank();
    push_form_field(
        &mut stack,
        state,
        "To",
        &form.to,
        form.focus == WalletSendField::To,
        0,
        "",
    );
    push_form_field(
        &mut stack,
        state,
        "Amount",
        &form.amount,
        form.focus == WalletSendField::Amount,
        1,
        "FLUX",
    );
    if let Some(rect) = stack.next_row() {
        let mut row = PillRow::new(rect);
        row.text(pad_right("Fee", FORM_LABEL_W), style_muted());
        row.text(
            format!(
                "{} FLUX ",
                crate::format_amount(i128::from(VAULT_SPEND_FEE_ZAT))
            ),
            style_text(),
        );
        row.pill(
            state,
            "Max (Ctrl+F)",
            UiButtonAction::ModalToggleOption,
            PillTone::Normal,
        );
        stack.push(row.line());
    }
    stack.push(modal_note(
        "The node signs its half, then your phone is asked to approve.",
        body_w,
        style_faint(),
    ));
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Request approval (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Tab switches field",
    );
}

/// Sweep modal for one Post Quantum Hash Vault. The source vault shown here is the identity
/// captured in `PqSweepForm` when the modal opened, never the live list selection. Editing is
/// followed by a read-only review step; only an explicit confirmation broadcasts.
fn draw_wallet_pq_sweep_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let form = state.pq_sweep_form.clone();
    let theme = th();
    let review = form.stage == PqSweepStage::Review;
    let (width, height) = modal_dimensions(frame.area(), 84, if review { 16 } else { 15 });
    let inner = begin_modal(
        frame,
        state,
        if review {
            "Confirm Post Quantum Hash Vault Sweep"
        } else {
            "Sweep Post Quantum Hash Vault"
        },
        if review { theme.danger } else { theme.violet },
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    let value_w = body_w.saturating_sub(FORM_LABEL_W);
    let fee = crate::format_amount(i128::from(VAULT_SPEND_FEE_ZAT));
    let mut stack = RowStack::new(areas.body);

    if review {
        let (
            display_amount,
            display_fee,
            display_change,
            dust_absorbed,
            inputs_note,
            will_archive,
            remaining_utxos,
        ) = if let Some(plan) = form.review_plan.as_ref() {
            (
                plan.sent_zat,
                plan.fee_zat,
                plan.change_zat,
                plan.dust_absorbed_zat,
                format!("{} of {} UTXO(s)", plan.inputs_swept, plan.total_utxos),
                plan.will_archive,
                plan.remaining_utxos,
            )
        } else {
            let raw_change = form
                .available_zat
                .saturating_sub(form.review_amount_zat)
                .saturating_sub(VAULT_SPEND_FEE_ZAT);
            let (chg, dust, eff_fee) = if raw_change >= 546 {
                (raw_change, 0, VAULT_SPEND_FEE_ZAT)
            } else {
                (
                    0,
                    raw_change,
                    VAULT_SPEND_FEE_ZAT.saturating_add(raw_change),
                )
            };
            (
                form.review_amount_zat,
                eff_fee,
                chg,
                dust,
                format!("{} UTXO(s)", form.utxo_count.max(1)),
                true,
                0,
            )
        };
        stack.push(modal_note(
            "Review carefully. Nothing has been broadcast yet.",
            body_w,
            style_warn(),
        ));
        stack.push(kv_line(
            "Source vault",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten_middle(&form.source_address, value_w),
                style_violet(),
            )],
        ));
        stack.push(kv_line(
            "Vault type",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten(
                    &match form.source_derivation_index {
                        Some(index) => format!(
                            "{} · seed index #{index} · {inputs_note}",
                            form.kind_label()
                        ),
                        None => format!("{} · legacy random · {inputs_note}", form.kind_label()),
                    },
                    value_w,
                ),
                style_muted(),
            )],
        ));
        stack.push(kv_line(
            "Destination",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten_middle(&form.to, value_w),
                style_value(),
            )],
        ));
        stack.push(kv_line(
            "Amount",
            FORM_LABEL_W,
            vec![Span::styled(
                fmt_flux(display_amount),
                fg_bold(theme.success),
            )],
        ));
        stack.push(kv_line(
            "Network fee",
            FORM_LABEL_W,
            vec![
                Span::styled(
                    format!("{} FLUX", crate::format_amount(i128::from(display_fee))),
                    style_text(),
                ),
                Span::styled(
                    if dust_absorbed > 0 {
                        format!(
                            " (includes {} FLUX sub-dust remainder)",
                            crate::format_amount(i128::from(dust_absorbed))
                        )
                    } else if form.review_plan.is_some() {
                        " exact (size-scaled)".to_string()
                    } else {
                        " estimated".to_string()
                    },
                    style_faint(),
                ),
            ],
        ));
        stack.push(kv_line(
            "Change",
            FORM_LABEL_W,
            vec![Span::styled(
                shorten(
                    &if display_change > 0 {
                        format!(
                            "{} FLUX to a fresh Standard wallet change address",
                            crate::format_amount(i128::from(display_change))
                        )
                    } else if dust_absorbed > 0 {
                        "none (sub-dust remainder absorbed into fee)".to_string()
                    } else {
                        "none (full sweep)".to_string()
                    },
                    value_w,
                ),
                style_muted(),
            )],
        ));
        stack.blank();
        stack.push(modal_note(
            "⚠ Single-use burn: this spend reveals the vault preimage and public key.",
            body_w,
            style_error(),
        ));
        let archive_note = if will_archive {
            "  The vault is archived afterwards and must never receive funds again.".to_string()
        } else {
            format!(
                "  {remaining_utxos} UTXO(s) remain after this tx — vault stays open until swept; do not deposit more."
            )
        };
        stack.push(modal_note(&archive_note, body_w, style_warn()));
        stack.render(frame, style_surface());
        draw_modal_status(frame, state, areas.status);
        draw_modal_actions(
            frame,
            state,
            areas.actions,
            &[
                (
                    "Broadcast sweep (y)",
                    UiButtonAction::PqSweepConfirm,
                    PillTone::Danger,
                ),
                ("Back (Esc)", UiButtonAction::PqSweepBack, PillTone::Normal),
                ("Cancel", UiButtonAction::ModalClose, PillTone::Normal),
            ],
            "",
        );
        state.pq_sweep_review_visible = true;
        return;
    }

    stack.push(kv_line(
        "Source vault",
        FORM_LABEL_W,
        vec![Span::styled(
            shorten_middle(&form.source_address, value_w),
            style_violet(),
        )],
    ));
    stack.push(kv_line(
        "Available",
        FORM_LABEL_W,
        vec![
            Span::styled(fmt_flux(form.available_zat), fg_bold(theme.success)),
            Span::styled(
                format!(
                    " · {} UTXO · {} · locked to this vault",
                    form.utxo_count,
                    if form.source_kind == "pq_2of2_multisig" {
                        "2-of-2"
                    } else {
                        "1-of-1"
                    }
                ),
                style_muted(),
            ),
        ],
    ));
    stack.blank();
    push_form_field(
        &mut stack,
        state,
        "To",
        &form.to,
        form.focus == WalletSendField::To,
        0,
        "",
    );
    push_form_field(
        &mut stack,
        state,
        "Amount",
        &form.amount,
        form.focus == WalletSendField::Amount,
        1,
        "FLUX",
    );
    if let Some(rect) = stack.next_row() {
        let mut row = PillRow::new(rect);
        row.text(pad_right("Fee", FORM_LABEL_W), style_muted());
        row.text(format!("{fee} FLUX "), style_text());
        row.pill(
            state,
            "Max (Ctrl+F)",
            UiButtonAction::ModalToggleOption,
            PillTone::Normal,
        );
        row.text("blank amount sweeps everything", style_faint());
        stack.push(row.line());
    }
    stack.push(modal_note(
        "Single-use: sweeping reveals the preimage and archives this vault.",
        body_w,
        style_warn(),
    ));
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Review (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Tab switches field",
    );
}

fn draw_wallet_pq_seed_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let theme = th();
    let revealed = state.pq_seed_revealed;
    let confirming = state.pq_seed_confirm_rotate;
    let (title, accent) = if !revealed {
        (
            "⚠ Post Quantum Master Seed · Security Warning",
            theme.danger,
        )
    } else if confirming {
        ("⚠ Confirm New Post Quantum Seed", theme.danger)
    } else {
        ("Post Quantum Master Seed (24-word BIP-39)", theme.warning)
    };
    let (width, height) = modal_dimensions(frame.area(), 92, 22);
    let inner = begin_modal(frame, state, title, accent, width, height, false);
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let [body, actions] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let raw_vault_path = crate::pq_vault::PqVaultStore::path_for(&state.data_dir);
    let vault_path = if state.privacy_mode {
        crate::tui_features::abbreviate_home_path(&raw_vault_path)
    } else {
        raw_vault_path.display().to_string()
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    let buttons: Vec<(&str, UiButtonAction, PillTone)>;

    if !revealed {
        lines.push(Line::from(Span::styled(
            "STOP. Read this before revealing your private master seed.",
            style_error(),
        )));
        lines.push(Line::raw(""));
        for text in [
            "• The 24-word phrase controls every deterministic 1-of-1 and 2-of-2 vault.",
            "• Anyone who sees it can rebuild the preimages and signing keys and take the funds.",
            "• Make sure nobody is watching and you are not screen-sharing or recording.",
            "• Write the words down offline. Never paste them into chat, notes, or websites.",
        ] {
            lines.push(Line::from(Span::styled(text, style_text())));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Vault file  ", style_muted()),
            Span::styled(vault_path, style_text()),
        ]));
        lines.push(muted_line("(kept separate from ssp_vault.json)"));
        buttons = vec![
            (
                "I understand, show seed (Enter)",
                UiButtonAction::PqSeedReveal,
                PillTone::Danger,
            ),
            (
                "Cancel (Esc)",
                UiButtonAction::PqSeedClose,
                PillTone::Normal,
            ),
        ];
    } else if confirming {
        let deterministic = state
            .pq_vault
            .as_ref()
            .map(|store| {
                store
                    .vaults
                    .iter()
                    .filter(|record| record.derivation_index.is_some())
                    .count()
            })
            .unwrap_or(0);
        lines.push(Line::from(Span::styled(
            "Generate a brand-new, independent 256-bit Post Quantum seed?",
            style_error(),
        )));
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!("• Deterministic vaults on the current seed: {deterministic}"),
            style_text(),
        )));
        for text in [
            "• Future vaults start again at seed index #0 on the new seed.",
            "• If any existing deterministic vault holds FLUX, write down the current 24 words \
             first. They are the only way to recover it.",
            "• Legacy random vaults (keys in wallet.dat) and the 2-of-2 multisig vault are not \
             affected.",
        ] {
            lines.push(Line::from(Span::styled(text, style_text())));
        }
        buttons = vec![
            (
                "Confirm new seed (Enter)",
                UiButtonAction::PqSeedConfirmRotate,
                PillTone::Danger,
            ),
            (
                "Keep current seed (Esc)",
                UiButtonAction::PqSeedCancelRotate,
                PillTone::Normal,
            ),
        ];
    } else if let Some(store) = state.pq_vault.as_ref() {
        if store.is_sealed() {
            lines.push(Line::from(Span::styled(
                "Wallet is locked — Post Quantum seed is sealed on disk.",
                style_warn(),
            )));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "Unlock the wallet (`walletpassphrase`) and reopen this screen to view your 24-word recovery phrase.",
                style_text(),
            )));
            buttons = vec![("Close (Esc)", UiButtonAction::PqSeedClose, PillTone::Active)];
        } else {
            lines.push(Line::from(Span::styled(
                "⚠ PRIVATE. Do not screenshot or share. Write these 24 words down in order:",
                style_warn(),
            )));
            lines.push(Line::raw(""));
            match store.mnemonic_24() {
                Ok(words) if words.len() == 24 => {
                    // Column-major grid sized to the modal so no word is ever cut off.
                    let columns = ((body.width as usize) / 16).clamp(1, 4);
                    let rows = 24usize.div_ceil(columns);
                    for row in 0..rows {
                        let mut spans = Vec::with_capacity(columns * 2);
                        for column in 0..columns {
                            let index = column * rows + row;
                            if let Some(word) = words.get(index) {
                                spans.push(Span::styled(
                                    format!("{:>2}. ", index + 1),
                                    style_muted(),
                                ));
                                spans.push(Span::styled(pad_right(word, 12), style_key()));
                            }
                        }
                        lines.push(Line::from(spans));
                    }
                }
                Ok(_) | Err(_) => lines.push(Line::from(Span::styled(
                    "Custom seed that is not 256 bits: back up the raw hex below.",
                    style_warn(),
                ))),
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::styled("Raw hex  ", style_muted()),
                Span::styled(store.master_seed_hex.clone(), style_text()),
            ]));
            let deterministic = store
                .vaults
                .iter()
                .filter(|record| record.derivation_index.is_some())
                .count();
            lines.push(Line::from(vec![
                Span::styled("File     ", style_muted()),
                Span::styled(
                    format!(
                        "{vault_path} ({deterministic} deterministic, {} legacy)",
                        store.vaults.len() - deterministic
                    ),
                    style_faint(),
                ),
            ]));
            buttons = vec![
                (
                    "New seed (g)",
                    UiButtonAction::PqSeedPromptRotate,
                    PillTone::Warning,
                ),
                ("Hide (h)", UiButtonAction::PqSeedHide, PillTone::Normal),
                ("Close (Esc)", UiButtonAction::PqSeedClose, PillTone::Active),
            ];
        }
    } else {
        lines.push(Line::from(Span::styled(
            "The Post Quantum vault store is not loaded.",
            style_warn(),
        )));
        buttons = vec![("Close (Esc)", UiButtonAction::PqSeedClose, PillTone::Normal)];
    }

    render_wrapped(frame, body, lines, style_surface());
    draw_modal_actions(frame, state, actions, &buttons, "");
}

fn draw_wallet_pq_recover_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 88, 15);
    let inner = begin_modal(
        frame,
        state,
        "Recover Post Quantum Hash Vaults from Seed",
        th().violet,
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    let seed = Zeroizing::new((*state.pq_recover_seed_input).clone());
    let words = seed.split_whitespace().count();
    let display_seed = if state.privacy_mode && !seed.is_empty() {
        Zeroizing::new("•".repeat(seed.chars().count()))
    } else {
        Zeroizing::new((*seed).clone())
    };
    let mut stack = RowStack::new(areas.body);
    stack.push(modal_note(
        "Rebuilds deterministic 1-of-1 and 2-of-2 vaults (keys and preimages) from a seed.",
        body_w,
        style_text(),
    ));
    stack.blank();
    stack.push(modal_note(
        "• Leave the field blank to rescan this node's own seed (gap limit 20).",
        body_w,
        style_muted(),
    ));
    stack.push(modal_note(
        "• Or type / paste a 24-word BIP-39 phrase or a 64-character hex seed.",
        body_w,
        style_muted(),
    ));
    stack.blank();
    push_form_field(&mut stack, state, "Seed", &display_seed, true, 0, "");
    stack.push(kv_line(
        "",
        FORM_LABEL_W,
        vec![Span::styled(
            if seed.trim().is_empty() {
                "blank: rescan the existing seed".to_string()
            } else {
                format!("{words} word(s) · {} characters", seed.chars().count())
            },
            style_faint(),
        )],
    ));
    stack.push(modal_note(
        "Legacy random vaults and the 2-of-2 multisig vault are left untouched.",
        body_w,
        style_faint(),
    ));
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Recover (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "paste is supported",
    );
}

fn draw_wallet_import_watch_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 78, 12);
    let inner = begin_modal(
        frame,
        state,
        "Watch-Only Address · Standard (t/z)",
        th().brand,
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 4 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    if state.is_remote {
        render_wrapped(
            frame,
            areas.body,
            vec![Line::from(Span::styled(
                "Remote attach mode: the wallet stays on the node.",
                style_warn(),
            ))],
            style_surface(),
        );
        draw_modal_actions(
            frame,
            state,
            areas.actions,
            &[("Close (Esc)", UiButtonAction::ModalClose, PillTone::Normal)],
            "",
        );
        return;
    }
    let form = state.wallet_import_watch_form.clone();
    let mut stack = RowStack::new(areas.body);
    stack.push(modal_note(
        "Track an address you do not hold the key for (visible, not spendable).",
        body_w,
        style_text(),
    ));
    stack.blank();
    push_form_field(
        &mut stack,
        state,
        "Address",
        &form.address,
        form.focus == WalletImportWatchField::Address,
        0,
        "",
    );
    push_form_field(
        &mut stack,
        state,
        "Label",
        &form.label,
        form.focus == WalletImportWatchField::Label,
        1,
        "",
    );
    stack.push(modal_note(
        "RPC importaddress offers rescan and script options.",
        body_w,
        style_faint(),
    ));
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Watch (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Tab switches field",
    );
}

fn draw_wallet_tx_simulate_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let theme = th();
    let (width, height) = modal_dimensions(frame.area(), 88, 22);
    let inner = begin_modal(
        frame,
        state,
        "Consensus VM Dry-Run Simulator (read-only · never broadcasts)",
        theme.cyan,
        width,
        height,
        false,
    );
    if inner.width < 28 || inner.height < 6 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    let mut stack = RowStack::new(areas.body);
    stack.push(modal_note(
        "Paste raw signed transaction hex and press Enter to execute real consensus script VM, sigop, locktime, and policy checks.",
        body_w,
        style_muted(),
    ));
    let hex_buf = state.tx_sim_hex_input.clone();
    push_form_field(&mut stack, state, "Raw TX Hex", &hex_buf, true, 0, "hex");
    stack.blank();

    if let Some(err) = state.tx_sim_error.as_deref() {
        let safe_err = sanitize_terminal_text(err);
        stack.push(Line::from(Span::styled(
            shorten(&format!("✗ {safe_err}"), body_w),
            style_error(),
        )));
    } else if let Some(report) = state.tx_sim_result.as_ref() {
        let pass = report.standard_valid && report.consensus_valid;
        let badge_style = if pass { style_ok() } else { style_error() };
        let fee_str = report
            .fee_zat
            .map(|zat| {
                let rate = report
                    .fee_rate_sat_per_byte
                    .map(|r| format!(" ({r:.1} zat/B)"))
                    .unwrap_or_default();
                format!("{}{rate}", fmt_flux(zat))
            })
            .unwrap_or_else(|| "unknown".to_string());
        stack.push(kv_line(
            "Verdict",
            10,
            vec![
                Span::styled(
                    format!(
                        "{} {}",
                        if pass { "✓" } else { "✗" },
                        sanitize_terminal_text(&report.verdict)
                    ),
                    badge_style,
                ),
                Span::styled(
                    format!(
                        " · {}B · sigops {}/{} · locktime {}",
                        report.size_bytes,
                        report.sigops,
                        report.max_standard_sigops,
                        if report.locktime_ready {
                            "ready"
                        } else {
                            "not final"
                        }
                    ),
                    style_muted(),
                ),
            ],
        ));
        stack.push(kv_line(
            "Txid",
            10,
            vec![
                Span::styled(shorten_middle(&report.txid, 26), style_text()),
                Span::styled(format!(" · fee {fee_str}"), style_accent()),
            ],
        ));
        for inp in report.inputs.iter().take(4) {
            let status_style =
                if inp.vm_error.is_none() && inp.vm_status.to_ascii_lowercase().contains("pass") {
                    style_ok()
                } else {
                    style_warn()
                };
            let val_str = inp
                .value_zat
                .map(|v| format!("{} ", fmt_flux(v)))
                .unwrap_or_default();
            let err_tail = inp
                .vm_error
                .as_deref()
                .map(|e| format!(" · {}", sanitize_terminal_text(e)))
                .unwrap_or_default();
            stack.push(Line::from(vec![
                Span::styled(format!("  in#{:<2} ", inp.index), style_faint()),
                Span::styled(pad_right(&inp.script_type, 14), style_text()),
                Span::styled(pad_right(&val_str, 16), style_muted()),
                Span::styled(
                    shorten(
                        &format!("{}{err_tail}", sanitize_terminal_text(&inp.vm_status)),
                        body_w.saturating_sub(38),
                    ),
                    status_style,
                ),
            ]));
        }
        for rej in report.rejections.iter().take(2) {
            stack.push(Line::from(Span::styled(
                shorten(&format!("  ! {}", sanitize_terminal_text(rej)), body_w),
                style_error(),
            )));
        }
        for warn in report.warnings.iter().take(1) {
            stack.push(Line::from(Span::styled(
                shorten(&format!("  * {}", sanitize_terminal_text(warn)), body_w),
                style_warn(),
            )));
        }
    } else {
        stack.push(Line::from(Span::styled(
            "Tip: bracketed paste works directly here, or run `fluxd-rust tx simulate <hex>` from CLI.",
            style_faint(),
        )));
    }
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Run VM Dry-Run (Enter)",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Close (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Ctrl+U clears · paste supported",
    );
}

/// Full-size QR popup. It renders the payload frozen when the popup opened, so a background
/// refresh or a selection change can never swap the code mid-scan. The code always carries a
/// four-module quiet zone, and if it cannot fit the terminal a resize prompt is shown instead of
/// a cropped code.
fn draw_wallet_qr_modal(frame: Frame<'_, '_>, state: &mut TuiState) {
    let area = frame.area();
    let (title, payload, is_multiframe) = state.active_qr_modal_display();
    let (qr_cols, qr_rows) = if state.qr_frames.len() > 1 {
        state
            .qr_frames
            .iter()
            .filter_map(|f| QrMatrix::encode(f))
            .fold((0u16, 0u16), |(max_c, max_r), m| {
                (max_c.max(m.cols()), max_r.max(m.rows()))
            })
    } else {
        QrMatrix::encode(&payload)
            .map(|matrix| (matrix.cols(), matrix.rows()))
            .unwrap_or((0, 0))
    };
    // Border (2) + padding (2) around the code; payload row and action row above and below it.
    let width = qr_cols.saturating_add(4).max(54).min(area.width);
    let height = qr_rows.saturating_add(4).max(9).min(area.height);
    let inner = begin_modal(frame, state, &title, th().accent, width, height, true);
    if inner.width < 16 || inner.height < 3 {
        return;
    }
    let [label, qr, actions] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(inner);
    render_lines(
        frame,
        label,
        vec![centered_line(
            shorten_middle(&payload, label.width as usize),
            style_key(),
        )],
        style_surface(),
    );
    if payload.is_empty() {
        render_lines(
            frame,
            qr,
            vec![centered_line("Nothing to show yet.", style_muted())],
            style_surface(),
        );
    } else {
        draw_qr_fitted(frame, qr, &payload, false, style_surface());
    }
    state.register_button(qr, UiButtonAction::QrCopy);
    let hint = if is_multiframe {
        if state.qr_paused {
            "Space resume · ←/→ step"
        } else {
            "Space pause · ←/→ step"
        }
    } else if is_transparent_address(&payload) {
        "o opens the explorer"
    } else {
        ""
    };
    draw_modal_actions(
        frame,
        state,
        actions,
        &[
            ("Copy (c)", UiButtonAction::QrCopy, PillTone::Primary),
            ("Close (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        hint,
    );
}

// ---------------------------------------------------------------------------------------------
// Rendering: Logs
// ---------------------------------------------------------------------------------------------

/// Byte ranges of every ASCII-case-insensitive occurrence of `needle` in `haystack`. Ranges
/// always fall on character boundaries because non-ASCII bytes must match exactly.
fn find_ascii_ci(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let hay = haystack.as_bytes();
    let pat = needle.as_bytes();
    let mut out = Vec::new();
    if pat.is_empty() || pat.len() > hay.len() {
        return out;
    }
    let mut index = 0usize;
    while index + pat.len() <= hay.len() {
        if hay[index..index + pat.len()].eq_ignore_ascii_case(pat) {
            out.push((index, index + pat.len()));
            index += pat.len();
        } else {
            index += 1;
        }
    }
    out
}

/// Pre-wraps `text` into byte ranges, one per visual row: at most `first` cells on the first row
/// and `rest` cells on each following row, measured by display width. Rows break at a space when
/// one sits in the back half of the row, otherwise mid-word. Because every returned range is
/// rendered as exactly one unwrapped line, scroll math over these rows is exact.
fn wrap_ranges(text: &str, first: usize, rest: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut limit = first.max(1);
    loop {
        if start >= text.len() {
            if out.is_empty() {
                out.push((start, start));
            }
            break;
        }
        let mut width = 0usize;
        let mut cut = start;
        let mut space_cut: Option<usize> = None;
        let mut overflowed = false;
        for (offset, ch) in text[start..].char_indices() {
            let ch_width = char_width(ch);
            if width + ch_width > limit {
                overflowed = true;
                break;
            }
            width += ch_width;
            if ch == ' ' {
                space_cut = Some(start + offset);
            }
            cut = start + offset + ch.len_utf8();
        }
        if !overflowed {
            out.push((start, text.len()));
            break;
        }
        if cut == start {
            // A single glyph wider than the row: emit it alone rather than loop forever.
            cut = start
                + text[start..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1);
        }
        match space_cut {
            Some(space) if space > start && (space - start) * 2 >= cut - start => {
                out.push((start, space));
                start = space + 1;
            }
            _ => {
                out.push((start, cut));
                start = cut;
            }
        }
        limit = rest.max(1);
    }
    out
}

/// Appends `text[start..end]` as spans, switching to the search-hit style inside `matches`
/// while advancing `match_idx` monotonically across wrapped rows (`O(N)` total).
fn push_highlighted(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    start: usize,
    end: usize,
    matches: &[(usize, usize)],
    match_idx: &mut usize,
    base: Style,
) {
    let mut cursor = start;
    while *match_idx < matches.len() && matches[*match_idx].1 <= start {
        *match_idx += 1;
    }
    let mut idx = *match_idx;
    while idx < matches.len() {
        let (match_start, match_end) = matches[idx];
        if match_start >= end {
            break;
        }
        let from = match_start.max(cursor);
        let to = match_end.min(end);
        if from > cursor {
            spans.push(Span::styled(text[cursor..from].to_string(), base));
        }
        if to > from {
            spans.push(Span::styled(text[from..to].to_string(), style_search_hit()));
        }
        cursor = to;
        if match_end <= end {
            idx += 1;
            *match_idx = idx;
        } else {
            break;
        }
    }
    if cursor < end {
        spans.push(Span::styled(text[cursor..end].to_string(), base));
    }
}

/// One captured log line, borrowed from either the in-process ring or the attach-mode buffer.
struct LogEntryView<'a> {
    ts_ms: u64,
    level: logging::Level,
    target: &'a str,
    file: &'a str,
    line: u32,
    msg: &'a str,
}

struct LogRows {
    /// One element per visual row (already wrapped to the viewport width).
    rows: Vec<Line<'static>>,
    /// Log entries that passed the level and search filters.
    entries: usize,
    /// Search hits highlighted across all rows.
    hits: usize,
}

fn build_log_rows(state: &TuiState, width: usize) -> LogRows {
    let theme = th();
    let needle = state.logs_search.trim();
    let needle = (!needle.is_empty()).then_some(needle);
    let show_target = width >= 96 || state.advanced;
    let indent = if width >= 40 { 13 } else { 2 };
    let min_level = state.logs_min_level as u8;

    let views: Vec<LogEntryView<'_>> = if state.is_remote {
        state
            .remote_logs
            .iter()
            .map(|entry| LogEntryView {
                ts_ms: entry.ts_ms,
                level: entry.parsed_level(),
                target: &entry.target,
                file: &entry.file,
                line: entry.line,
                msg: &entry.msg,
            })
            .collect()
    } else {
        state
            .logs
            .iter()
            .map(|entry| LogEntryView {
                ts_ms: entry.ts_ms,
                level: entry.level,
                target: entry.target,
                file: entry.file,
                line: entry.line,
                msg: &entry.msg,
            })
            .collect()
    };

    let mut out = LogRows {
        rows: Vec::with_capacity(views.len()),
        entries: 0,
        hits: 0,
    };
    for view in views {
        if (view.level as u8) > min_level {
            continue;
        }
        let sanitized = sanitize_log_message(view.msg);
        let msg = if state.privacy_mode {
            crate::tui_features::redact_home_in_text(&sanitized)
        } else {
            sanitized
        };
        let matches = match needle {
            Some(needle) => {
                let matches = find_ascii_ci(&msg, needle);
                if matches.is_empty() && find_ascii_ci(view.target, needle).is_empty() {
                    continue;
                }
                matches
            }
            None => Vec::new(),
        };
        out.entries += 1;
        out.hits += matches.len();

        let mut prefix = vec![
            Span::styled(format_log_ts(view.ts_ms), style_faint()),
            Span::raw(" "),
            Span::styled(
                pad_right(view.level.as_str(), 5),
                log_level_style(view.level),
            ),
            Span::raw(" "),
        ];
        let mut prefix_w = 12 + 1 + 5 + 1;
        if show_target {
            let target = shorten_suffix(view.target, 22);
            prefix_w += text_width(&target) + 1;
            prefix.push(Span::styled(target, fg(theme.violet)));
            prefix.push(Span::raw(" "));
        }
        if state.advanced {
            let location = format!("{}:{}", shorten_suffix(view.file, 20), view.line);
            prefix_w += text_width(&location) + 1;
            prefix.push(Span::styled(location, style_faint()));
            prefix.push(Span::raw(" "));
        }
        let message_style = match view.level {
            logging::Level::Error => fg(theme.danger),
            logging::Level::Warn => fg(theme.warning),
            logging::Level::Info => style_text(),
            logging::Level::Debug | logging::Level::Trace => style_muted(),
        };
        let first = width.saturating_sub(prefix_w).max(8);
        let rest = width.saturating_sub(indent).max(8);
        let mut match_idx = 0usize;
        for (index, (start, end)) in wrap_ranges(&msg, first, rest).into_iter().enumerate() {
            let mut spans = if index == 0 {
                prefix.clone()
            } else {
                vec![Span::raw(" ".repeat(indent))]
            };
            push_highlighted(
                &mut spans,
                &msg,
                start,
                end,
                &matches,
                &mut match_idx,
                message_style,
            );
            out.rows.push(Line::from(spans));
        }
    }
    out
}

/// One-row toolbar: level filter, follow / pause, live search, and clear.
fn draw_logs_toolbar(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    frame.render_widget(Block::default().style(style_base()), area);
    let mut row = PillRow::new(area);
    let level = format!("Level: {} (f)", state.logs_min_level.as_str());
    row.pill(
        state,
        &level,
        UiButtonAction::LogsCycleLevel,
        PillTone::Active,
    );
    let (follow_label, follow_tone) = if state.logs_paused {
        ("Paused (Space)", PillTone::Warning)
    } else if state.logs_follow {
        ("Follow (Space)", PillTone::Success)
    } else {
        ("Scrolled (End follows)", PillTone::Normal)
    };
    row.pill(
        state,
        follow_label,
        UiButtonAction::LogsTogglePause,
        follow_tone,
    );
    if state.logs_search_active {
        row.text("Search / ", style_key());
        let field_w = (row.remaining() as usize).saturating_sub(24).clamp(8, 28);
        let text = format!(
            " {} ",
            pad_right(&input_view(&state.logs_search, true, field_w), field_w)
        );
        row.text(text, field_style(true));
        row.gap(1);
    } else {
        let has_search = !state.logs_search.trim().is_empty();
        let search = if has_search {
            format!("Search: {} (/)", shorten(state.logs_search.trim(), 16))
        } else {
            "Search (/)".to_string()
        };
        row.pill(
            state,
            &search,
            UiButtonAction::LogsSearch,
            tone_if(has_search, PillTone::Warning),
        );
    }
    row.pill(
        state,
        "Clear (c)",
        UiButtonAction::LogsClear,
        PillTone::Normal,
    );
    frame.render_widget(Paragraph::new(row.line()).style(style_base()), area);
}

/// Logs tab: a compact toolbar above a scrollable, pre-wrapped log view. Wrapping happens here
/// by display width (one `Line` per visual row), so the scroll range, paging, and scrollbar are
/// exact for any terminal width. `/` filters live and highlights matches.
fn draw_logs(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if area.width < 24 || area.height < 4 {
        return;
    }
    let [toolbar, panel] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    // Borders and padding are fixed, so the content width is known before the title is built.
    let inner = panel_block("").inner(panel);
    let (content, bar) = split_scrollbar(inner);
    let log_rows = build_log_rows(state, content.width as usize);
    let mut title = format!(
        "{} · {} lines",
        if state.is_remote {
            "Logs · attached daemon"
        } else {
            "Logs"
        },
        fmt_int(log_rows.entries as i64)
    );
    if !state.logs_search.trim().is_empty() {
        let _ = write!(title, " · {} hits", fmt_int(log_rows.hits as i64));
    }

    draw_logs_toolbar(frame, state, toolbar);
    frame.render_widget(panel_block(title), panel);
    if content.width == 0 || content.height == 0 {
        state.logs_max_scroll = 0;
        state.logs_view_rows = 1;
        return;
    }
    state.hit.push_scroll(panel, ScrollTarget::Logs);

    let view = content.height as usize;
    let total = log_rows.rows.len();
    state.logs_view_rows = view.max(1);
    state.logs_max_scroll = total.saturating_sub(view);
    state.logs_scroll = state.logs_scroll.min(state.logs_max_scroll);
    let top = state.logs_top();

    if total == 0 {
        let hint = if state.is_remote && !state.remote_logs_supported {
            "The attached daemon does not serve /logs yet. Update it, or run `fluxd-rust logs -f`."
        } else if !state.logs_search.trim().is_empty() {
            "No log lines match the current search. Esc clears it."
        } else {
            "No captured log lines at this level yet."
        };
        render_wrapped(
            frame,
            content,
            vec![Line::from(Span::styled(hint, style_muted()))],
            style_panel(),
        );
        return;
    }
    let visible: Vec<Line<'static>> = log_rows.rows.into_iter().skip(top).take(view).collect();
    render_lines(frame, content, visible, style_panel());
    render_vertical_scrollbar(frame, bar, total, top, view);
}

fn resample_window_max(
    points: &[(f64, f64)],
    window_start_t: f64,
    window_secs: f64,
    width: usize,
) -> Vec<f64> {
    let mut out = vec![0.0; width];
    if width == 0 || points.is_empty() || !window_secs.is_finite() || window_secs <= 0.0 {
        return out;
    }

    let window_start_idx = points
        .iter()
        .position(|(t, _)| *t >= window_start_t)
        .unwrap_or(points.len());
    if window_start_idx >= points.len() {
        return out;
    }

    for (t, value) in points[window_start_idx..].iter() {
        let rel = (*t - window_start_t) / window_secs;
        if !rel.is_finite() {
            continue;
        }

        let mut idx = (rel * width as f64).floor() as isize;
        if idx < 0 {
            idx = 0;
        } else if idx as usize >= width {
            idx = width as isize - 1;
        }

        let idx = idx as usize;
        out[idx] = out[idx].max(value.max(0.0));
    }

    out
}

fn resample_window_smooth(
    points: &[(f64, f64)],
    window_start_t: f64,
    window_secs: f64,
    width: usize,
) -> Vec<f64> {
    if width == 0 || points.is_empty() || !window_secs.is_finite() || window_secs <= 0.0 {
        return vec![0.0; width];
    }
    let raw_max = resample_window_max(points, window_start_t, window_secs, width);

    // Always linearly interpolate across every sub-column between observed samples while
    // preserving direct bucket peaks so waveforms never drop to zero-gaps between samples.
    let first_t = points.first().map(|(t, _)| *t).unwrap_or(window_start_t);
    let last_t = points.last().map(|(t, _)| *t).unwrap_or(window_start_t);
    let mut out = vec![0.0; width];
    let step = window_secs / width as f64;
    for (col, slot) in out.iter_mut().enumerate() {
        let t_col = window_start_t + (col as f64 + 0.5) * step;
        if t_col < first_t || t_col > last_t + step {
            continue;
        }
        // Preserve any direct spike that landed in this sub-column.
        let mut val = raw_max[col];
        let idx = points.partition_point(|(t, _)| *t < t_col);
        let interp = if idx == 0 {
            points[0].1.max(0.0)
        } else if idx >= points.len() {
            points[points.len() - 1].1.max(0.0)
        } else {
            let (t0, v0) = points[idx - 1];
            let (t1, v1) = points[idx];
            let dt = (t1 - t0).max(1e-6);
            let alpha = ((t_col - t0) / dt).clamp(0.0, 1.0);
            (v0.max(0.0) + (v1.max(0.0) - v0.max(0.0)) * alpha).max(0.0)
        };
        if interp > val {
            val = interp;
        }
        *slot = val;
    }
    out
}

fn wallet_address_kind_sort_key(kind: WalletAddressKind) -> u8 {
    match kind {
        WalletAddressKind::TransparentReceive => 0,
        WalletAddressKind::TransparentChange => 1,
        WalletAddressKind::TransparentWatch => 2,
        WalletAddressKind::Sapling => 3,
        WalletAddressKind::SaplingWatch => 4,
    }
}

fn peer_kind_label(kind: PeerKind) -> &'static str {
    match kind {
        PeerKind::Block => "block",
        PeerKind::Header => "header",
        PeerKind::Relay => "relay",
    }
}

fn format_log_ts(ts_ms: u64) -> String {
    const SECS_PER_DAY: u64 = 86_400;
    let secs = ts_ms / 1000;
    let millis = ts_ms % 1000;
    let secs_of_day = secs % SECS_PER_DAY;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{hour:02}:{minute:02}:{second:02}.{millis:03}")
}

fn sanitize_log_message(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for ch in msg.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if crate::p2p::is_unsafe_terminal_char(c) => {}
            _ => out.push(ch),
        }
    }
    out
}

fn fmt_opt_u64(value: Option<u64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn fmt_opt_mib(value: Option<u64>) -> String {
    value
        .map(|bytes| bytes as f64 / (1024.0 * 1024.0))
        .map(|mib| format!("{mib:.0} MiB"))
        .unwrap_or_else(|| "-".to_string())
}

fn unix_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn compute_mempool_detail(mempool: &Mutex<Mempool>) -> Option<RemoteMempoolSummary> {
    let now = unix_seconds();
    let guard = mempool.lock().ok()?;

    let mut fee_zero = 0u64;
    let mut fee_nonzero = 0u64;
    let mut versions: BTreeMap<i32, u64> = BTreeMap::new();
    let mut ages: Vec<u64> = Vec::with_capacity(guard.size());

    for entry in guard.entries() {
        if entry.fee == 0 {
            fee_zero = fee_zero.saturating_add(1);
        } else {
            fee_nonzero = fee_nonzero.saturating_add(1);
        }
        *versions.entry(entry.tx.version).or_insert(0) += 1;
        ages.push(now.saturating_sub(entry.time));
    }

    ages.sort_unstable();
    let newest_secs = ages.first().copied().unwrap_or(0);
    let oldest_secs = ages.last().copied().unwrap_or(0);
    let median_secs = ages.get(ages.len() / 2).copied().unwrap_or(0);

    Some(RemoteMempoolSummary {
        size: guard.size() as u64,
        bytes: guard.bytes() as u64,
        fee_zero,
        fee_nonzero,
        versions: versions
            .into_iter()
            .map(|(version, count)| RemoteMempoolVersionCount { version, count })
            .collect(),
        age_secs: RemoteMempoolAgeSecs {
            newest_secs,
            median_secs,
            oldest_secs,
        },
    })
}

fn fmt_opt_amount(value: Option<i64>) -> String {
    value
        .map(|value| crate::format_amount(value as i128))
        .unwrap_or_else(|| "-".to_string())
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = hours / 24;
    format!("{days}d")
}

fn format_hms(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let secs = secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

fn log_level_style(level: logging::Level) -> Style {
    let theme = th();
    match level {
        logging::Level::Error => fg_bold(theme.danger),
        logging::Level::Warn => fg_bold(theme.warning),
        logging::Level::Info => fg(theme.accent),
        logging::Level::Debug => fg(theme.violet),
        logging::Level::Trace => style_muted(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use std::sync::atomic::AtomicUsize;

    static TEMP_SERIAL: AtomicUsize = AtomicUsize::new(0);

    fn unique_temp_dir(name: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "fluxd-rust-{name}-{}-{nanos}-{serial}",
            std::process::id()
        ))
    }

    fn bare_wizard(active: PathBuf, profile: RunProfile, header_lead: i32) -> SetupWizard {
        let conf_path = active.join("flux.conf");
        SetupWizard {
            data_dir: active.clone(),
            active_conf_path: conf_path.clone(),
            conf_path,
            active_data_dir: active,
            data_sets: Vec::new(),
            data_set_index: 0,
            delete_confirm: None,
            network: Network::Mainnet,
            profile,
            header_lead,
            rpc_user: "rpcuser".to_string(),
            rpc_pass: "rpcpass".to_string(),
            show_pass: false,
            tor_enabled: false,
            tor_listen_enabled: false,
            block_filter_index_enabled: false,
            custom_proxy: None,
            tor_probe: TorProbe::Unknown,
            status: None,
        }
    }

    /// Minimal in-memory node/wallet fixture so tests exercise the real production
    /// `wallet_ops` lock-ordered, wallet-encryption-aware vault paths.
    struct TestWalletEnv {
        chainstate: Arc<ChainState<Store>>,
        store: Arc<Store>,
        sync_metrics: Arc<SyncMetrics>,
        header_metrics: Arc<HeaderMetrics>,
        validation_metrics: Arc<ValidationMetrics>,
        connect_metrics: Arc<ConnectMetrics>,
        mempool: Arc<Mutex<Mempool>>,
        mempool_policy: Arc<MempoolPolicy>,
        mempool_metrics: Arc<MempoolMetrics>,
        fee_estimator: Arc<Mutex<FeeEstimator>>,
        mempool_flags: ValidationFlags,
        wallet: Arc<Mutex<Wallet>>,
        chain_params: ChainParams,
        tx_announce: broadcast::Sender<Hash256>,
        data_dir: PathBuf,
    }

    impl TestWalletEnv {
        fn new(data_dir: &Path, network: Network) -> Self {
            let store = Arc::new(Store::Memory(
                fluxd_storage::overlay::WriteOverlayStore::new(
                    fluxd_storage::memory::MemoryStore::new(),
                ),
            ));
            let chain_params = fluxd_consensus::params::chain_params(network);
            let blocks = fluxd_chainstate::flatfiles::FlatFileStore::new(
                data_dir.join("blocks"),
                1024 * 1024,
            )
            .expect("open test block flatfiles");
            let undo =
                fluxd_chainstate::flatfiles::FlatFileStore::new(data_dir.join("undo"), 1024 * 1024)
                    .expect("open test undo flatfiles");
            let chainstate = Arc::new(ChainState::new(Arc::clone(&store), blocks, undo));
            let wallet = Arc::new(Mutex::new(
                Wallet::load_or_create(data_dir, network).expect("open test wallet"),
            ));
            let (tx_announce, _) = broadcast::channel(8);
            Self {
                chainstate,
                store,
                sync_metrics: Arc::new(SyncMetrics::default()),
                header_metrics: Arc::new(HeaderMetrics::default()),
                validation_metrics: Arc::new(ValidationMetrics::default()),
                connect_metrics: Arc::new(ConnectMetrics::default()),
                mempool: Arc::new(Mutex::new(Mempool::new(64 * 1024 * 1024))),
                mempool_policy: Arc::new(MempoolPolicy::standard(100, true)),
                mempool_metrics: Arc::new(MempoolMetrics::default()),
                fee_estimator: Arc::new(Mutex::new(FeeEstimator::new(100))),
                mempool_flags: ValidationFlags::default(),
                wallet,
                chain_params,
                tx_announce,
                data_dir: data_dir.to_path_buf(),
            }
        }

        fn ops(&self) -> InProcessWalletOps<'_> {
            InProcessWalletOps {
                chainstate: self.chainstate.as_ref(),
                mempool: self.mempool.as_ref(),
                mempool_policy: self.mempool_policy.as_ref(),
                mempool_metrics: self.mempool_metrics.as_ref(),
                fee_estimator: self.fee_estimator.as_ref(),
                tx_confirm_target: 2,
                mempool_flags: &self.mempool_flags,
                wallet: self.wallet.as_ref(),
                chain_params: &self.chain_params,
                tx_announce: &self.tx_announce,
            }
        }

        fn to_tui_init(&self) -> TuiInit {
            let (_tx, rx) = crossbeam_channel::bounded(1);
            TuiInit {
                chainstate: Arc::clone(&self.chainstate),
                store: Arc::clone(&self.store),
                sync_metrics: Arc::clone(&self.sync_metrics),
                header_metrics: Arc::clone(&self.header_metrics),
                validation_metrics: Arc::clone(&self.validation_metrics),
                connect_metrics: Arc::clone(&self.connect_metrics),
                mempool: Arc::clone(&self.mempool),
                mempool_policy: Arc::clone(&self.mempool_policy),
                mempool_metrics: Arc::clone(&self.mempool_metrics),
                fee_estimator: Arc::clone(&self.fee_estimator),
                tx_confirm_target: 2,
                mempool_flags_rx: rx,
                wallet: Arc::clone(&self.wallet),
                tx_announce: self.tx_announce.clone(),
                watchtower: Arc::new(WatchtowerEngine::load_or_new(
                    self.data_dir.clone(),
                    crate::watchtower::WatchtowerConfig::default(),
                )),
            }
        }
    }

    /// A `TuiState` rooted in its own temp directory (`<root>/data-active`), with the splash
    /// dismissed and a shutdown channel to observe quit requests. Nothing here touches a real
    /// data directory or a running node.
    struct Harness {
        state: TuiState,
        shutdown_tx: watch::Sender<bool>,
        shutdown_rx: watch::Receiver<bool>,
        root: PathBuf,
        data_dir: PathBuf,
        wallet_env: Option<TestWalletEnv>,
    }

    impl Harness {
        fn new(name: &str) -> Self {
            set_color_mode(ColorMode::TrueColor);
            let root = unique_temp_dir(name);
            let data_dir = root.join("data-active");
            fs::create_dir_all(&data_dir).expect("create temp data dir");
            let mut state = TuiState::new();
            state.data_dir = data_dir.clone();
            state.network = Network::Mainnet;
            assert!(state.dismiss_splash());
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            Self {
                state,
                shutdown_tx,
                shutdown_rx,
                root,
                data_dir,
                wallet_env: None,
            }
        }

        fn with_wallet(mut self) -> Self {
            self.wallet_env = Some(TestWalletEnv::new(&self.data_dir, self.state.network));
            self
        }

        fn with_setup(mut self) -> Self {
            self.state.setup = Some(SetupWizard::new(
                self.data_dir.clone(),
                self.data_dir.join("flux.conf"),
                Network::Mainnet,
                0,
            ));
            self
        }

        fn key_mod(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
            let ops = self.wallet_env.as_ref().map(TestWalletEnv::ops);
            handle_key(
                KeyEvent::new(code, modifiers),
                &mut self.state,
                &self.shutdown_tx,
                ops.as_ref(),
            )
            .expect("handle_key")
        }

        fn key(&mut self, code: KeyCode) -> bool {
            self.key_mod(code, KeyModifiers::NONE)
        }

        fn type_text(&mut self, text: &str) {
            for ch in text.chars() {
                assert!(!self.key(KeyCode::Char(ch)), "typing {ch:?} must not quit");
            }
        }

        fn paste(&mut self, text: &str) {
            let ops = self.wallet_env.as_ref().map(TestWalletEnv::ops);
            let outcome = dispatch_event(
                Event::Paste(text.to_string()),
                &mut self.state,
                &self.shutdown_tx,
                ops.as_ref(),
            )
            .expect("paste event");
            assert!(!outcome.quit, "a paste must never quit");
        }

        fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) -> bool {
            let ops = self.wallet_env.as_ref().map(TestWalletEnv::ops);
            handle_mouse(
                MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &mut self.state,
                &self.shutdown_tx,
                ops.as_ref(),
            )
            .expect("handle_mouse")
        }

        fn click(&mut self, column: u16, row: u16) -> bool {
            self.mouse(MouseEventKind::Down(MouseButton::Left), column, row)
        }

        fn action(&mut self, action: UiButtonAction) -> bool {
            let ops = self.wallet_env.as_ref().map(TestWalletEnv::ops);
            execute_ui_button(action, &mut self.state, &self.shutdown_tx, ops.as_ref())
                .expect("execute_ui_button")
        }

        fn action_without_wallet(&mut self, action: UiButtonAction) -> bool {
            execute_ui_button(action, &mut self.state, &self.shutdown_tx, None)
                .expect("execute_ui_button")
        }

        fn render(&mut self, width: u16, height: u16) -> String {
            render_state(&mut self.state, width, height)
        }

        fn shutdown_requested(&self) -> bool {
            *self.shutdown_rx.borrow()
        }

        fn focused_text(&mut self) -> String {
            self.state
                .focused_input()
                .map(|(_, buf)| buf.clone())
                .expect("a text field should own the keyboard")
        }

        fn button_rect(&self, action: UiButtonAction) -> Rect {
            self.state
                .hit
                .buttons
                .iter()
                .rev()
                .find(|button| button.action == action)
                .map(|button| button.rect)
                .unwrap_or_else(|| panic!("no hit-box registered for {action:?}"))
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn render_state(state: &mut TuiState, width: u16, height: u16) -> String {
        let registry = PeerRegistry::default();
        let totals = NetTotals::default();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, state, &registry, &totals))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn rect_inside(inner: Rect, outer: Rect) -> bool {
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }

    const MIB: u64 = 1024 * 1024;

    fn sample_snapshot(gap: i64) -> StatsSnapshot {
        let headers = 2_100_000i32;
        let blocks = headers - gap as i32;
        StatsSnapshot {
            network: "mainnet".to_string(),
            backend: "fjall".to_string(),
            best_header_height: headers,
            best_block_height: blocks,
            best_block_hash: Some("00000000deadbeef".repeat(4)),
            header_count: headers as u64,
            block_count: blocks as u64,
            header_gap: gap,
            uptime_secs: 3_600,
            unix_time_secs: 1_700_000_000,
            sync_state: if gap <= 1 { "synced" } else { "syncing" }.to_string(),
            mempool_size: 420,
            mempool_bytes: 3 * MIB,
            mempool_max_bytes: 300 * MIB,
            mempool_rpc_accept: 12,
            mempool_relay_accept: 3_400,
            mempool_relay_reject: 17,
            supply_transparent_zat: Some(431_000_000 * 100_000_000),
            supply_sprout_zat: Some(12_345 * 100_000_000),
            supply_sapling_zat: Some(1_234_567 * 100_000_000),
            supply_shielded_zat: Some(1_246_912 * 100_000_000),
            supply_total_zat: Some(432_246_912 * 100_000_000),
            header_validate_us: 9_000_000,
            header_validate_headers: headers as u64,
            script_us: 40_000_000,
            script_blocks: blocks as u64,
            shielded_us: 12_000_000,
            shielded_txs: 9_000,
            utxo_us: 30_000_000,
            utxo_blocks: blocks as u64,
            index_us: 8_000_000,
            anchor_us: 1_000_000,
            flatfile_us: 5_000_000,
            flatfile_blocks: blocks as u64,
            commit_us: 7_000_000,
            commit_blocks: blocks as u64,
            utxo_get_us: 900_000,
            utxo_get_ops: 1_000_000,
            utxo_cache_hits: 900_000,
            utxo_cache_misses: 100_000,
            utxo_put_ops: 500_000,
            utxo_put_us: 400_000,
            pon_sig_blocks: 5_000,
            fluxnode_sig_checks: 80_000,
            payout_blocks: 5_000,
            db_write_buffer_bytes: Some(192 * MIB),
            db_max_write_buffer_bytes: Some(256 * MIB),
            db_journal_count: Some(3),
            db_journal_disk_space_bytes: Some(700 * MIB),
            db_max_journal_bytes: Some(1024 * MIB),
            db_flushes_completed: Some(321),
            db_active_compactions: Some(1),
            db_compactions_completed: Some(88),
            db_time_compacting_us: Some(42_000_000),
            db_utxo_segments: Some(17),
            db_utxo_sealed_memtables: Some(2),
            db_tx_index_segments: Some(9),
            db_tx_index_sealed_memtables: Some(0),
            db_spent_index_segments: Some(5),
            db_address_outpoint_segments: Some(11),
            db_address_delta_segments: Some(12),
            db_header_index_segments: Some(3),
            process_rss_bytes: Some(812 * MIB),
            ibd_overlay_active: gap > 1,
            ibd_overlay_dirty_bytes: 64 * MIB,
            ibd_overlay_flushes: 12,
            ibd_overlay_coalesced_ops: 400,
            ibd_overlay_absorbed_ops: 1_000,
            ..StatsSnapshot::default()
        }
    }

    fn sample_address(index: usize) -> String {
        format!("t1{index:0>33}")
    }

    /// Fills every data source the renderer reads so all panels take their populated code paths.
    fn populate(state: &mut TuiState, gap: i64) {
        state.update_snapshot(sample_snapshot(gap));
        for step in 1..=3u64 {
            let mut next = sample_snapshot(gap);
            next.unix_time_secs += step;
            next.uptime_secs += step;
            next.block_count += 25 * step;
            next.header_count += 120 * step;
            state.update_snapshot(next);
        }
        let levels = [
            logging::Level::Info,
            logging::Level::Warn,
            logging::Level::Error,
            logging::Level::Debug,
        ];
        state.logs = (0..60u64)
            .map(|index| logging::CapturedLog {
                ts_ms: 1_700_000_000_000 + index * 250,
                level: levels[index as usize % levels.len()],
                target: "fluxd::sync",
                file: "crates/node/src/sync.rs",
                line: 10 + index as u32,
                msg: format!(
                    "connected block {index} fluxnode confirm: a deliberately long message that \
                     has to wrap on narrow terminals {}",
                    "wide-tail ".repeat(index as usize % 6)
                ),
            })
            .collect();
        state.remote_logs = state
            .logs
            .iter()
            .map(|entry| RemoteLogEntry {
                ts_ms: entry.ts_ms,
                level: entry.level.as_str().to_string(),
                target: entry.target.to_string(),
                file: entry.file.to_string(),
                line: entry.line,
                msg: entry.msg.clone(),
            })
            .collect();
        state.remote_logs_supported = true;
        state.recent_blocks = (0..40)
            .map(|index| RecentBlock {
                height: 2_099_960 + index,
                interval_secs: 20 + (index as u32 * 7) % 90,
                tx_count: Some(1 + index as u32 % 5),
            })
            .collect();
        state.fluxnode_tiers = Some(FluxnodeTierCounts {
            cumulus: 5_100,
            nimbus: 2_050,
            stratus: 930,
        });
        state.set_mempool_rows(
            (0..80usize)
                .map(|index| MempoolRow {
                    txid: [index as u8; 32],
                    fee: 1_000 * index as i64,
                    size: 250 + 311 * index,
                    time: unix_seconds().saturating_sub(45 * index as u64),
                    version: 4,
                })
                .collect(),
        );
        state.mempool_detail = Some(RemoteMempoolSummary {
            size: 420,
            bytes: 3 * MIB,
            fee_zero: 20,
            fee_nonzero: 400,
            versions: vec![
                RemoteMempoolVersionCount {
                    version: 4,
                    count: 400,
                },
                RemoteMempoolVersionCount {
                    version: 1,
                    count: 20,
                },
            ],
            age_secs: RemoteMempoolAgeSecs {
                newest_secs: 2,
                median_secs: 140,
                oldest_secs: 9_000,
            },
        });
        state.update_orphans(Some(3), Some(4_096));
        state.remote_peers = (0..30)
            .map(|index| RemotePeerInfo {
                addr: if index % 7 == 0 {
                    format!("{}.onion:16125", "a".repeat(56))
                } else {
                    format!("203.0.113.{index}:16125")
                },
                kind: ["block", "header", "relay"][index % 3].to_string(),
                inbound: index % 4 == 0,
                version: 170_021,
                start_height: 2_099_000 + index as i32,
                user_agent: if index % 5 == 0 {
                    "/FluxdRust:0.1.0/".to_string()
                } else {
                    "/Flux:9.1.0/".to_string()
                },
                bytes_recv: 1_000_000 * index as u64,
                bytes_sent: 400_000 * index as u64,
                rtt_ms: (index % 2 == 0).then_some(20 + index as u32),
                transport_protocol_type: Some(if index % 5 == 0 { "v2" } else { "v1" }.to_string()),
                v2_session_id: (index % 5 == 0)
                    .then(|| format!("{:016x}", 0xdead_beef_0000 + index)),
            })
            .collect();
        state.remote_net_totals = Some(RemoteNetTotals {
            bytes_recv: 5_000_000_000,
            bytes_sent: 1_200_000_000,
        });
        state.update_wallet(
            Some(true),
            Some(unix_seconds() + 600),
            Some(120),
            Some(100),
            Some(42),
            Some(1_000),
            Some(true),
        );
        state.wallet_transparent = Some(WalletBalanceBucket {
            confirmed: 12_345_678_900,
            unconfirmed: 100_000_000,
            immature: 0,
        });
        state.wallet_sapling_spendable = Some(250_000_000);
        state.wallet_sapling_note_count = Some(3);
        state.wallet_sapling_scan_height = Some(2_099_990);
        state.update_wallet_addresses(
            (0..24usize)
                .map(|index| WalletAddressRow {
                    kind: if index % 6 == 5 {
                        WalletAddressKind::Sapling
                    } else {
                        WalletAddressKind::TransparentReceive
                    },
                    address: sample_address(index),
                    label: (index % 4 == 0).then(|| format!("savings {index}")),
                    transparent_balance: Some(WalletBalanceBucket {
                        confirmed: index as i64 * 150_000_000,
                        unconfirmed: 0,
                        immature: 0,
                    }),
                })
                .collect(),
        );
        state.wallet_recent_txs = (0..12u8)
            .map(|index| WalletTxRow {
                txid: [index; 32],
                received_at: unix_seconds().saturating_sub(600 * u64::from(index)),
            })
            .collect();
    }

    fn paired_ssp_vault() -> crate::ssp::SspVaultState {
        let mut vault =
            crate::ssp::SspVaultState::from_seed(&[0x11; 32], Some("https://relay.sspwallet.io"))
                .expect("wallet-side vault");
        let phone = crate::ssp::SspVaultState::from_seed(&[0x22; 32], None).expect("phone vault");
        vault
            .pair_btc_key_xpub(&phone.wallet_btc_xpub)
            .expect("pair identity");
        vault
            .pair_flux_key_xpub(&phone.wallet_flux_xpub, Network::Mainnet)
            .expect("pair flux");
        vault
    }

    /// Creates two funded Post Quantum Hash Vaults via the real wallet-guarded path and returns
    /// their records.
    fn funded_pq_vaults(h: &mut Harness) -> Vec<crate::ssp::PqVaultRecord> {
        let env = TestWalletEnv::new(&h.data_dir, h.state.network);
        let ops = env.ops();
        h.state.set_screen(Screen::Wallet);
        h.state.wallet_mode = WalletMode::PqVault;
        execute_ui_button(
            UiButtonAction::PqNewSingle,
            &mut h.state,
            &h.shutdown_tx,
            Some(&ops),
        )
        .expect("create pq 1");
        execute_ui_button(
            UiButtonAction::PqNewSingle,
            &mut h.state,
            &h.shutdown_tx,
            Some(&ops),
        )
        .expect("create pq 2");
        let vaults = h
            .state
            .pq_vault
            .as_ref()
            .expect("pq vault store")
            .vaults
            .clone();
        assert_eq!(vaults.len(), 2);
        for record in &vaults {
            h.state.pq_balances.insert(
                record.address.clone(),
                crate::rpc::PqVaultBalance {
                    confirmed_zat: 500_000_000,
                    unconfirmed_zat: 0,
                    utxo_count: 1,
                },
            );
        }
        vaults
    }

    // --- retained behavior ---------------------------------------------------------------------

    #[test]
    fn setup_create_new_dataset_writes_starter_config() {
        let root = unique_temp_dir("tui-setup");
        let active = root.join("data-active");
        fs::create_dir_all(&active).expect("create active");

        let mut setup = bare_wizard(active, RunProfile::High, 123);
        setup.create_new_data_set().expect("create dataset");

        let conf_path = root.join("data-new").join("flux.conf");
        let contents = fs::read_to_string(&conf_path).expect("read config");
        assert!(contents.contains("profile=fast"));
        assert!(contents.contains("rpcuser=rpcuser"));
        assert!(contents.contains("rpcpassword=rpcpass"));
        assert!(contents.contains("headerlead=123"));
        assert!(!contents.contains("tor="), "Tor stays off unless toggled");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_write_config_for_data_dir_is_noop_when_config_exists() {
        let root = unique_temp_dir("tui-setup-existing");
        let active = root.join("data-active");
        fs::create_dir_all(&active).expect("create active");
        let existing = root.join("data-existing");
        fs::create_dir_all(&existing).expect("create existing");
        let existing_conf = existing.join("flux.conf");
        fs::write(&existing_conf, "sentinel=1\n").expect("write sentinel");

        let mut setup = bare_wizard(active, RunProfile::High, 0);
        setup
            .write_config_for_data_dir(existing.clone())
            .expect("write_config_for_data_dir");

        let contents = fs::read_to_string(&existing_conf).expect("read config");
        assert_eq!(contents, "sentinel=1\n");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn monitor_resample_window_max_maps_full_six_minutes() {
        let width = 180;
        let window_secs = 6.0 * 60.0;
        let now_t = window_secs;
        let window_start_t = now_t - window_secs;

        let mut points = Vec::new();
        for t in 1..=window_secs as u64 {
            let value = if t % 30 == 0 { 1.0 } else { 0.0 };
            points.push((t as f64, value));
        }

        let buckets = resample_window_max(&points, window_start_t, window_secs, width);
        assert_eq!(buckets.len(), width);
        assert_eq!(buckets[width - 1], 1.0);
        assert_eq!(buckets.iter().filter(|v| **v > 0.0).count(), 12);
        assert_eq!(buckets[width / 2], 1.0);
    }

    #[test]
    fn estimate_sync_eta_formats_synced_and_durations() {
        assert_eq!(estimate_sync_eta(0, Some(50.0)), "Synced");
        assert_eq!(estimate_sync_eta(1, Some(50.0)), "Synced");
        assert_eq!(estimate_sync_eta(100, None), "Estimating...");
        assert_eq!(estimate_sync_eta(100, Some(0.0)), "Estimating...");
        assert_eq!(estimate_sync_eta(45, Some(1.0)), "ETA 45s");
        assert_eq!(estimate_sync_eta(125, Some(1.0)), "ETA 2m 5s");
        assert_eq!(estimate_sync_eta(7200, Some(1.0)), "ETA 2.0h");
    }

    #[test]
    fn tui_splash_esc_navigation_quit_confirm_and_button_hit_testing() {
        let mut state = TuiState::new();
        assert!(
            state.mouse_capture,
            "mouse capture should be enabled by default"
        );
        assert!(state.splash_active(), "startup splash should start active");
        assert!(state.dismiss_splash());
        assert!(!state.splash_active());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // Esc on a secondary screen returns to Monitor instead of stopping the daemon.
        state.screen = Screen::Logs;
        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("esc from logs");
        assert!(!quit);
        assert_eq!(state.screen, Screen::Monitor);
        assert!(!*shutdown_rx.borrow());

        // First 'q' on Monitor triggers confirmation rather than immediate shutdown.
        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("first q");
        assert!(!quit);
        assert!(state.quit_confirm_active());
        assert!(!*shutdown_rx.borrow());

        // Clicking Cancel dismisses the quit confirmation.
        state.register_button(Rect::new(20, 10, 14, 1), UiButtonAction::CancelQuit);
        assert_eq!(state.button_at(25, 10), Some(UiButtonAction::CancelQuit));
        assert!(state.update_hover(25, 10));
        assert!(
            !state.update_hover(26, 10),
            "hover within same button must not redraw"
        );
        let quit = execute_ui_button(UiButtonAction::CancelQuit, &mut state, &shutdown_tx, None)
            .expect("cancel quit");
        assert!(!quit);
        assert!(!state.quit_confirm_active());

        // Clicking ConfirmQuit shuts down cleanly.
        let quit = execute_ui_button(UiButtonAction::ConfirmQuit, &mut state, &shutdown_tx, None)
            .expect("confirm quit");
        assert!(quit);
        assert!(*shutdown_rx.borrow());
    }

    #[test]
    fn tui_wallet_mode_selector_ssp_and_pq_multisig_vaults() {
        let mut h = Harness::new("wallet-modes").with_wallet();
        h.state.screen = Screen::Wallet;
        assert_eq!(h.state.wallet_mode, WalletMode::Standard);

        // Cycle mode with `]` -> 2-of-2 multisig.
        h.key(KeyCode::Char(']'));
        assert_eq!(h.state.wallet_mode, WalletMode::SspMultisig);

        // Init the vault via its button action, verify pairing QR and relay toggle.
        h.action(UiButtonAction::SspInitOrNewAddr);
        let (_, qr0) = h.state.active_wallet_qr_payload().expect("btc pairing qr");
        assert!(qr0.starts_with("btc:xpub"));

        h.action(UiButtonAction::SspCycleQr);
        let (_, qr1) = h.state.active_wallet_qr_payload().expect("flux pairing qr");
        assert!(qr1.starts_with("flux:xpub"));

        h.action(UiButtonAction::SspToggleRelay);
        assert!(h
            .state
            .ssp_vault
            .as_ref()
            .unwrap()
            .relay_url
            .starts_with("http://127.0.0.1"));

        // Switch to Post Quantum Hash Vaults via `]`, create a 1-of-1 and a 2-of-2 vault.
        h.key(KeyCode::Char(']'));
        assert_eq!(h.state.wallet_mode, WalletMode::PqVault);
        h.action(UiButtonAction::PqNewSingle);
        h.action(UiButtonAction::PqNewMultisig);

        let vaults = h.state.pq_vault.as_ref().unwrap().vaults.clone();
        assert_eq!(vaults.len(), 2);
        assert_eq!(vaults[0].kind, "pq_1of1");
        assert_eq!(vaults[0].derivation_index, Some(0));
        assert_eq!(vaults[1].kind, "pq_2of2_multisig");
        assert_eq!(vaults[1].derivation_index, Some(0));
        assert!(vaults[1].address.starts_with("t3"));
        assert_ne!(
            h.state.pq_vault.as_ref().unwrap().master_seed_hex,
            h.state.ssp_vault.as_ref().unwrap().master_seed_hex,
            "PQ vault seed must be independent of the 2-of-2 vault seed"
        );
        let (label, qr_pq) = h.state.active_wallet_qr_payload().expect("pq qr");
        assert!(label.contains("2-of-2"));
        assert_eq!(qr_pq, vaults[1].address);

        // Archiving hides the vault from the active list; showing archived keeps its QR disabled.
        h.action(UiButtonAction::PqToggleArchive);
        assert_eq!(h.state.visible_pq_vault_indices().len(), 1);
        assert!(h.state.pq_vault.as_ref().unwrap().vaults[1].archived);

        h.action(UiButtonAction::PqToggleShowArchived);
        assert_eq!(h.state.visible_pq_vault_indices().len(), 2);
        h.state.pq_selected = 1;
        assert!(
            h.state.active_wallet_qr_payload().is_none(),
            "archived PQ vault must disable deposit QR"
        );
        let text = h.render(160, 48);
        assert!(text.contains("The deposit QR is intentionally disabled."));
        assert!(text.contains("ARCH"), "archived vaults carry a badge");

        // Unarchiving re-enables the QR and active inventory membership.
        h.action(UiButtonAction::PqToggleArchive);
        assert!(!h.state.pq_vault.as_ref().unwrap().vaults[1].archived);
        assert!(h.state.active_wallet_qr_payload().is_some());

        // Seed modal opens behind a warning gate, reveals on consent, and re-locks on close.
        let orig_seed = h.state.pq_vault.as_ref().unwrap().master_seed_hex.clone();
        h.action(UiButtonAction::PqOpenSeed);
        assert_eq!(h.state.wallet_modal, Some(WalletModal::PqSeed));
        assert!(!h.state.pq_seed_revealed);
        let text = h.render(120, 32);
        assert!(text.contains("Security Warning"));
        assert!(
            !text.contains(&orig_seed),
            "seed stays hidden until consent"
        );
        h.action(UiButtonAction::PqSeedReveal);
        assert!(h.state.pq_seed_revealed);
        let text = h.render(120, 32);
        assert!(text.contains(" 1. ") && text.contains("24. "));
        h.action(UiButtonAction::PqSeedPromptRotate);
        assert!(h.state.pq_seed_confirm_rotate);
        h.action_without_wallet(UiButtonAction::PqSeedConfirmRotate);
        assert!(!h.state.pq_seed_confirm_rotate);
        // Without an in-process wallet to check balances and lock state, rotation fails closed.
        assert_eq!(
            h.state.pq_vault.as_ref().unwrap().master_seed_hex,
            orig_seed
        );
        assert!(h
            .state
            .wallet_status
            .as_deref()
            .unwrap_or("")
            .contains("active local wallet"));
        h.action(UiButtonAction::PqSeedClose);
        assert_eq!(h.state.wallet_modal, None);
        assert!(!h.state.pq_seed_revealed);
    }

    #[test]
    fn tui_fluxnode_tab_and_visual_helpers() {
        set_color_mode(ColorMode::TrueColor);
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(999), "999");
        assert_eq!(fmt_int(1_234_567), "1,234,567");
        assert_eq!(fmt_int(-42_000), "-42,000");

        for ratio in [0.0, 0.33, 0.5, 0.999, 1.0, f64::NAN, 7.0] {
            let meter: String = render_meter_spans(ratio, 10, th().accent)
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(text_width(&meter), 10);
            let gauge: String = render_block_gauge(ratio, 10, th().accent)
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(text_width(&gauge), 10);
        }

        let mut h = Harness::new("fluxnode-tab");
        assert_eq!(h.state.screen, Screen::Monitor);
        h.key(KeyCode::Char('2'));
        assert_eq!(h.state.screen, Screen::Fluxnode);
        h.state.cycle_screen();
        assert_eq!(h.state.screen, Screen::Peers);
        h.state.cycle_screen_reverse();
        assert_eq!(h.state.screen, Screen::Fluxnode);

        populate(&mut h.state, 0);
        let text = h.render(160, 48);
        for needle in [
            "Cumulus",
            "Nimbus",
            "Stratus",
            "PoN Validator Readiness",
            "Benchmark & Operator",
            "Fleet Watchtower",
            "FluxNode Activity",
        ] {
            assert!(text.contains(needle), "FluxNode tab should show {needle}");
        }
    }

    #[test]
    fn tui_fluxnode_tab_renders_fleet_watchtower_across_breakpoints() {
        use crate::watchtower::{
            FleetSummary, WatchAlertKind, WatchTier, WatchedNodeSnapshot, WatchtowerAlert,
            WebhookStatusSnapshot,
        };

        let mut h = Harness::new("fluxnode-watchtower");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Fluxnode);
        h.state.watchtower_snapshot = Some(WatchtowerSnapshot {
            tip_height: 2_100_000,
            tip_time: 1_760_000_000,
            pon_active: true,
            block_spacing_seconds: 30,
            confirm_warn_blocks: 60,
            watched_targets: 3,
            summary: FleetSummary {
                total_nodes: 3,
                confirmed: 1,
                started: 0,
                dos: 1,
                missing: 1,
            },
            nodes: vec![
                WatchedNodeSnapshot {
                    state_key: format!("{}:0", "aa".repeat(32)),
                    target: format!("{}:0", "aa".repeat(32)),
                    label: Some("stratus-eu".to_string()),
                    collateral: Some(format!("{}:0", "aa".repeat(32))),
                    ip: Some("198.51.100.1:16125".to_string()),
                    payment_address: None,
                    tier: WatchTier::Stratus,
                    status: WatchNodeStatus::Confirmed,
                    rank: Some(42),
                    tier_total: Some(1_800),
                    est_blocks_to_payout: Some(42),
                    est_seconds_to_payout: Some(1_260),
                    est_payout_zatoshi: Some(900_000_000),
                    blocks_until_confirm_expiry: Some(510),
                    dos_eligible_in: None,
                    start_height: Some(2_090_000),
                    confirmed_height: Some(2_090_010),
                    last_confirmed_height: Some(2_099_869),
                    last_paid_height: Some(2_098_200),
                    observed_payouts: 2,
                    observed_pon_mints: 1,
                    last_pon_mint_height: Some(2_099_950),
                },
                WatchedNodeSnapshot {
                    state_key: format!("{}:0", "bb".repeat(32)),
                    target: format!("{}:0", "bb".repeat(32)),
                    label: Some("nimbus-us".to_string()),
                    collateral: Some(format!("{}:0", "bb".repeat(32))),
                    ip: Some("198.51.100.2:16125".to_string()),
                    payment_address: None,
                    tier: WatchTier::Nimbus,
                    status: WatchNodeStatus::Dos,
                    rank: None,
                    tier_total: Some(2_400),
                    est_blocks_to_payout: None,
                    est_seconds_to_payout: None,
                    est_payout_zatoshi: None,
                    blocks_until_confirm_expiry: None,
                    dos_eligible_in: Some(120),
                    start_height: Some(2_099_400),
                    confirmed_height: None,
                    last_confirmed_height: None,
                    last_paid_height: None,
                    observed_payouts: 0,
                    observed_pon_mints: 0,
                    last_pon_mint_height: None,
                },
                WatchedNodeSnapshot {
                    state_key: format!("{}:0", "cc".repeat(32)),
                    target: format!("{}:0", "cc".repeat(32)),
                    label: Some("cumulus-ap".to_string()),
                    collateral: Some(format!("{}:0", "cc".repeat(32))),
                    ip: None,
                    payment_address: None,
                    tier: WatchTier::Unknown,
                    status: WatchNodeStatus::Missing,
                    rank: None,
                    tier_total: None,
                    est_blocks_to_payout: None,
                    est_seconds_to_payout: None,
                    est_payout_zatoshi: None,
                    blocks_until_confirm_expiry: None,
                    dos_eligible_in: None,
                    start_height: None,
                    confirmed_height: None,
                    last_confirmed_height: None,
                    last_paid_height: None,
                    observed_payouts: 0,
                    observed_pon_mints: 0,
                    last_pon_mint_height: None,
                },
            ],
            alerts: vec![WatchtowerAlert {
                id: 1,
                timestamp: 1_760_000_000,
                height: 2_100_000,
                kind: WatchAlertKind::EnteredDos,
                severity: AlertSeverity::Critical,
                node_key: format!("{}:0", "bb".repeat(32)),
                label: Some("nimbus-us".to_string()),
                tier: WatchTier::Nimbus,
                message: "entered DOS list (eligible for removal in 120 blocks)".to_string(),
                webhook_dispatched: false,
            }],
            webhook: WebhookStatusSnapshot {
                configured: true,
                enabled: false,
                format: Some("discord".to_string()),
                endpoint: Some("https://discord.com/<redacted>".to_string()),
                blocked_by_proxy: true,
                blocked_reason: Some("blocked under Tor".to_string()),
                ..Default::default()
            },
        });

        // Wide & standard breakpoints display full Fleet Watchtower details + pills + alerts.
        for (width, height) in [(160u16, 48u16), (120, 32)] {
            let text = h.render(width, height);
            for needle in [
                "Fleet Watchtower",
                "stratus-eu",
                "CONFIRMED",
                "#42 / 1,800",
                "~21m",
                "TTL 510b",
                "nimbus-us",
                "DOS",
                "cumulus-ap",
                "MISSING",
                "entered DOS list",
                "webhook:tor-blocked",
            ] {
                assert!(
                    text.contains(needle),
                    "Fleet Watchtower missing '{needle}' at {width}x{height}"
                );
            }
        }

        // Narrow (80x24) and ultra-compact (40x12, 24x8) breakpoints render cleanly with zero panics.
        let narrow = h.render(80, 24);
        assert!(narrow.contains("Fleet Watchtower"));
        assert!(narrow.contains("CONFIRMED"));
        assert!(narrow.contains("#42 / 1,800"));
        let _ = h.render(40, 12);
        let _ = h.render(24, 8);
    }

    #[test]
    fn tui_ssp_auto_pairing_one_tap_sync_and_phone_approval_drain() {
        let dir = unique_temp_dir("tui-ssp-auto");
        fs::create_dir_all(&dir).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (relay_stop_tx, relay_stop_rx) = watch::channel(false);
        let bound = rt
            .block_on(crate::ssp_relay::spawn_ssp_relay_server(
                "127.0.0.1:0".parse().unwrap(),
                relay_stop_rx,
            ))
            .expect("spawn built-in ssp relay");
        let base_url = format!("http://{bound}");

        let mut state = TuiState::new();
        state.data_dir = dir.clone();
        state.network = Network::Mainnet;
        state.screen = Screen::Wallet;
        state.wallet_mode = WalletMode::SspMultisig;
        let wallet_vault =
            crate::ssp::SspVaultState::from_seed(&[0x11; 32], Some(&base_url)).unwrap();
        wallet_vault.save(&dir).unwrap();
        state.ssp_vault = Some(wallet_vault.clone());

        let phone = crate::ssp::SspVaultState::from_seed(&[0x22; 32], Some(&base_url)).unwrap();
        let mut tmp_pair = wallet_vault.clone();
        let wk_id = tmp_pair.pair_btc_key_xpub(&phone.wallet_btc_xpub).unwrap();
        let ws_hex = tmp_pair.wk_witness_script_hex.clone();
        let (p_sk, p_pk) = phone.identity_signing_key().unwrap();
        let client = crate::ssp_relay::SspRelayClient::new(&base_url);

        // 1. The phone scans the Step 1 QR and posts its identity sync record.
        let btc_sync = crate::ssp_relay::SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: wallet_vault.wallet_identity.clone(),
            key_xpub: phone.wallet_btc_xpub.clone(),
            wk_identity: wk_id.clone(),
            generated_address: None,
            wallet_xpub: Some(wallet_vault.wallet_btc_xpub.clone()),
            redeem_script: None,
            witness_script: ws_hex.clone(),
            key_xpub_signature: None,
        };
        client
            .post_sync(&btc_sync, &p_sk, &p_pk, ws_hex.as_deref())
            .expect("phone posts btc sync");

        // 2. The background poll picks up the identity sync and requests the Flux key.
        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        let env = TestWalletEnv::new(&dir, Network::Mainnet);
        let tui_init = env.to_tui_init();
        spawn_ssp_sync_poll(&mut state, true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ssp_poll_inflight && Instant::now() < deadline {
            let _ = drain_ssp_async_events(&mut state, Some(&tui_init), None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(state.ssp_vault.as_ref().unwrap().is_paired_identity());
        assert!(
            !state.ssp_vault.as_ref().unwrap().wk_identity_confirmed,
            "TOFU relay pairing must require explicit fingerprint confirmation"
        );
        assert_eq!(state.ssp_qr_step, 1);

        // 3. The phone posts the Flux sync; polling BEFORE operator confirmation must NOT pair Flux.
        let flux_sync = crate::ssp_relay::SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: wallet_vault.wallet_identity.clone(),
            key_xpub: phone.wallet_flux_xpub.clone(),
            wk_identity: wk_id.clone(),
            generated_address: None,
            wallet_xpub: Some(wallet_vault.wallet_flux_xpub.clone()),
            redeem_script: None,
            witness_script: ws_hex.clone(),
            key_xpub_signature: None,
        };
        client
            .post_sync(&flux_sync, &p_sk, &p_pk, ws_hex.as_deref())
            .expect("phone posts flux sync");

        spawn_ssp_sync_poll(&mut state, true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ssp_poll_inflight && Instant::now() < deadline {
            let _ = drain_ssp_async_events(&mut state, Some(&tui_init), None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !state.ssp_vault.as_ref().unwrap().is_paired_flux(),
            "Flux pairing must stay blocked until operator confirms TOFU wkIdentity fingerprint"
        );

        // Operator confirms the wkIdentity fingerprint (Shift+V), which persists confirmation and
        // automatically triggers the Flux sync poll to fetch the Flux cosigner xpub in TOFU mode.
        let ops = env.ops();
        tui_ssp_confirm_fingerprint(&mut state, Some(&ops));
        assert!(state.ssp_vault.as_ref().unwrap().wk_identity_confirmed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ssp_poll_inflight && Instant::now() < deadline {
            let _ = drain_ssp_async_events(&mut state, Some(&tui_init), None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            state
                .ssp_vault
                .as_ref()
                .unwrap()
                .is_awaiting_flux_confirmation(),
            "Pass-2 Flux sync must require explicit Flux address #0 confirmation"
        );
        assert!(!state.ssp_vault.as_ref().unwrap().is_paired_flux());
        // Operator confirms Flux 2-of-2 address #0 (Shift+V), completing pairing!
        tui_ssp_confirm_fingerprint(&mut state, Some(&ops));
        assert!(state.ssp_vault.as_ref().unwrap().is_paired_flux());
        assert_eq!(state.ssp_qr_step, 2);

        // 4. A pending send waits on the phone; the phone posts the txid; the TUI drains it.
        state.ssp_pending_tx = Some(SspPendingApproval {
            to_address: "t1ReceiverExample".to_string(),
            amount_zat: 100_000_000,
            fee_zat: 10_000,
            started_at: Instant::now(),
            offline_qr: "flux:0-0:deadbeef".to_string(),
            proposal: None,
        });
        let approved_txid = "b".repeat(64);
        let approved = crate::ssp_relay::SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: wk_id,
            action: "txid".to_string(),
            payload: approved_txid.clone(),
            utxos: None,
        };
        client
            .post_action(state.ssp_vault.as_ref().unwrap(), &approved)
            .expect("phone posts txid");

        spawn_ssp_action_poll(&mut state);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ssp_poll_inflight && Instant::now() < deadline {
            let _ = drain_ssp_async_events(&mut state, None, None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(state.ssp_pending_tx.is_none());
        assert!(state
            .wallet_status
            .as_deref()
            .unwrap_or("")
            .contains(&approved_txid));

        assert_eq!(parse_flux_zatoshis("1.25").unwrap(), 125_000_000);
        assert_eq!(parse_flux_zatoshis("0.0001").unwrap(), 10_000);
        assert!(parse_flux_zatoshis("0").is_err());

        let _ = relay_stop_tx.send(true);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_remote_host_port_strips_paths_and_defaults_to_dashboard_port() {
        assert_eq!(
            parse_remote_host_port("http://127.0.0.1:18081/stats").unwrap(),
            ("127.0.0.1".to_string(), 18081)
        );
        // Never silently downgrade https:// to plaintext HTTP.
        assert!(
            parse_remote_host_port("https://node.example.org:8443/v1/stats/").is_err(),
            "https:// must be rejected rather than silently downgraded to HTTP"
        );
        assert_eq!(
            parse_remote_host_port("http://node.example.org:8443/v1/stats/").unwrap(),
            ("node.example.org".to_string(), 8443)
        );
        assert!(is_loopback_endpoint("http://127.0.0.1:18080"));
        assert!(is_loopback_endpoint("[::1]:18080"));
        assert!(!is_loopback_endpoint("http://node.example.org:18080"));

        // Strict HTTP framing: chunked decodes cleanly, premature Content-Length EOF fails.
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"a\":\r\n2\r\n1}\r\n0\r\n\r\n";
        assert_eq!(decode_http_response_body(chunked).unwrap(), "{\"a\":1}");
        let truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"a\":1}";
        assert!(decode_http_response_body(truncated).is_err());
        let bad_status = b"HTTP/1.1 500 200ms timeout\r\n\r\n{}";
        assert!(decode_http_response_body(bad_status).is_err());
        assert_eq!(
            parse_remote_host_port("127.0.0.1:18080").unwrap(),
            ("127.0.0.1".to_string(), 18080)
        );
        assert_eq!(DEFAULT_ATTACH_PORT, 18080);
        assert_eq!(
            parse_remote_host_port("127.0.0.1").unwrap(),
            ("127.0.0.1".to_string(), DEFAULT_ATTACH_PORT)
        );
        assert_eq!(
            parse_remote_host_port("[::1]:18082").unwrap(),
            ("[::1]".to_string(), 18082)
        );
        assert_eq!(
            parse_remote_host_port("[::1]").unwrap(),
            ("[::1]".to_string(), DEFAULT_ATTACH_PORT)
        );
        assert_eq!(
            parse_remote_host_port("::1").unwrap(),
            ("[::1]".to_string(), DEFAULT_ATTACH_PORT)
        );
        assert!(parse_remote_host_port("127.0.0.1\r\nX-Evil: 1").is_err());
        assert!(parse_remote_host_port("   ").is_err());
    }

    // --- rendering -----------------------------------------------------------------------------

    #[test]
    fn renders_all_tabs_and_overlays_at_every_breakpoint_without_panicking() {
        for (width, height) in [(80u16, 24u16), (120, 32), (160, 48)] {
            for remote in [false, true] {
                for gap in [0i64, 60_000] {
                    let mut h = Harness::new("render-matrix").with_setup();
                    h.state.is_remote = remote;
                    h.state.local_ssp_enabled = remote;
                    populate(&mut h.state, gap);

                    for advanced in [false, true] {
                        h.state.advanced = advanced;
                        for rail in [None, Some(true), Some(false)] {
                            h.state.rail_override = rail;
                            for (screen, _, _) in HEADER_TABS {
                                h.state.set_screen(*screen);
                                let text = h.render(width, height);
                                assert_eq!(text.lines().count(), usize::from(height));
                                assert!(
                                    h.state.hit.modal.is_none(),
                                    "no modal should be open on {screen:?}"
                                );
                                assert_eq!(
                                    h.state.button_at(0, 0),
                                    Some(UiButtonAction::Screen(Screen::Monitor)),
                                    "the Flux badge is always clickable"
                                );
                            }
                        }
                    }
                    h.state.rail_override = None;

                    // Wallet modes, with and without vault data.
                    h.state.set_screen(Screen::Wallet);
                    h.state.ssp_vault = Some(paired_ssp_vault());
                    h.state.ssp_balance_zat = Some(750_000_000);
                    for mode in WalletMode::ALL {
                        h.state.wallet_mode = mode;
                        h.render(width, height);
                    }
                    h.state.is_remote = false;
                    funded_pq_vaults(&mut h);
                    h.render(width, height);
                    h.state.is_remote = remote;

                    // Every overlay.
                    h.state.help_open = true;
                    h.state.help_scroll = usize::MAX;
                    h.render(width, height);
                    h.state.help_open = false;

                    h.state.setup_open = true;
                    h.render(width, height);
                    if let Some(setup) = h.state.setup.as_mut() {
                        setup.tor_probe = TorProbe::Unreachable;
                        setup.tor_enabled = true;
                        setup.delete_confirm = Some(DeleteConfirm {
                            target: PathBuf::from("/nonexistent/data-old"),
                            expected: "data-old".to_string(),
                            typed: "data".to_string(),
                        });
                    }
                    h.render(width, height);
                    h.state.close_top_layer();

                    h.state.open_palette();
                    h.render(width, height);
                    h.state.command_input = "/zzzz-no-match".to_string();
                    h.render(width, height);
                    h.state.close_palette();

                    for payload in [
                        sample_address(1),
                        format!("btc:xpub{}", "A".repeat(107)),
                        "x".repeat(4_000),
                    ] {
                        h.state.qr_frozen = Some(("Receive Address".to_string(), payload));
                        h.state.wallet_qr_expanded = true;
                        h.render(width, height);
                        h.state.close_qr_popup();
                    }

                    for modal in [
                        WalletModal::Send,
                        WalletModal::SspSend,
                        WalletModal::PqSweep,
                        WalletModal::PqSeed,
                        WalletModal::PqRecover,
                        WalletModal::ImportWatch,
                        WalletModal::ConfirmCollateralUnlock,
                    ] {
                        h.state.wallet_modal = Some(modal);
                        h.state.wallet_status = Some("Invalid amount: example status".to_string());
                        h.render(width, height);
                        if modal == WalletModal::PqSweep {
                            h.state.pq_sweep_form.stage = PqSweepStage::Review;
                            h.render(width, height);
                            h.state.pq_sweep_form.stage = PqSweepStage::Edit;
                        }
                        if modal == WalletModal::PqSeed {
                            h.state.pq_seed_revealed = true;
                            h.render(width, height);
                            h.state.pq_seed_confirm_rotate = true;
                            h.render(width, height);
                        }
                        h.state.close_top_layer();
                    }

                    // Toasts and the quit prompt float above everything.
                    h.state.toast(ToastTone::Error, "x".repeat(300));
                    h.state.toast(ToastTone::Success, "Saved");
                    h.state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
                    h.render(width, height);
                }
            }
        }
    }

    #[test]
    fn renders_empty_state_splash_and_degenerate_terminal_sizes() {
        for mode in [ColorMode::TrueColor, ColorMode::Ansi256, ColorMode::Mono] {
            for (width, height) in [
                (1u16, 1u16),
                (10, 3),
                (47, 12),
                (48, 12),
                (60, 14),
                (80, 24),
                (96, 20),
                (140, 30),
                (220, 70),
            ] {
                // Splash, before any telemetry exists.
                set_color_mode(mode);
                let mut splash = TuiState::new();
                splash.startup_status = Some("Opening database...".to_string());
                render_state(&mut splash, width, height);

                // Every tab with no snapshot at all.
                let mut h = Harness::new("render-empty").with_setup();
                set_color_mode(mode);
                for (screen, _, _) in HEADER_TABS {
                    h.state.set_screen(*screen);
                    h.render(width, height);
                }
                for wallet_mode in WalletMode::ALL {
                    h.state.set_screen(Screen::Wallet);
                    h.state.wallet_mode = wallet_mode;
                    h.render(width, height);
                }
                h.state.help_open = true;
                h.render(width, height);
                h.state.help_open = false;
                h.state.setup_open = true;
                h.render(width, height);
                h.state.setup_open = false;
                h.state.open_palette();
                h.render(width, height);
                h.state.close_palette();

                // And fully populated.
                populate(&mut h.state, 3);
                for (screen, _, _) in HEADER_TABS {
                    h.state.set_screen(*screen);
                    h.render(width, height);
                }
            }
        }
        set_color_mode(ColorMode::TrueColor);
    }

    #[test]
    fn header_fits_eighty_columns_and_shows_tor_badge_when_proxy_is_active() {
        let mut h = Harness::new("header");
        populate(&mut h.state, 0);

        for width in [80u16, 96, 120, 160] {
            let text = h.render(width, 24);
            let header = text.lines().next().expect("header row");
            assert_eq!(text_width(header), usize::from(width));
            assert!(header.contains("◆"), "Flux badge at {width} columns");
            assert!(header.contains("SYNCED"), "sync pill at {width} columns");
            assert!(
                !header.contains("TOR"),
                "no TOR badge on clearnet at {width} columns"
            );
            // All eight tabs stay reachable (digits at the narrowest sizes).
            for (screen, _, _) in HEADER_TABS {
                let tab = h
                    .state
                    .hit
                    .buttons
                    .iter()
                    .filter(|button| button.rect.y == 0 && button.rect.x > 0)
                    .find(|button| button.action == UiButtonAction::Screen(*screen))
                    .unwrap_or_else(|| panic!("{screen:?} tab missing at {width} columns"));
                assert!(tab.rect.right() <= width);
            }
            let footer = text.lines().last().expect("footer row");
            assert_eq!(text_width(footer), usize::from(width));
        }

        // Attach mode learns privacy mode from the daemon's non-sensitive `StatsSnapshot.tor_active`
        // flag while `/stats` JSON omits the underlying `proxy` endpoint string.
        let mut snapshot = sample_snapshot(0);
        snapshot.tor_active = true;
        h.state.is_remote = true;
        h.state.update_snapshot(snapshot);
        assert!(h.state.privacy_mode_active());
        for width in [80u16, 120, 160] {
            let text = h.render(width, 32);
            let header = text.lines().next().expect("header row");
            assert!(header.contains("TOR"), "TOR badge at {width} columns");
            assert!(header.contains("SYNCED"));
        }

        // The stats JSON omits `proxy`, round-trips `tor_active`, and older daemons without it still parse.
        let json = sample_snapshot(0).to_json();
        assert!(!json.contains("\"proxy\""));
        let parsed: StatsSnapshot = serde_json::from_str(&json).expect("parse stats json");
        assert_eq!(parsed.proxy, None);
        assert!(!parsed.tor_active);
        let mut with_proxy = sample_snapshot(0);
        with_proxy.proxy = Some("127.0.0.1:9150".to_string());
        let with_proxy_json = with_proxy.to_json();
        assert!(!with_proxy_json.contains("127.0.0.1:9150"));
        assert!(!with_proxy_json.contains("\"proxy\""));
        let parsed: StatsSnapshot =
            serde_json::from_str(&with_proxy_json).expect("parse stats json");
        assert_eq!(parsed.proxy, None);
        assert!(parsed.tor_active);
        let legacy = json.replace(",\"tor_active\":false", "");
        assert!(!legacy.contains("tor_active"));
        let parsed: StatsSnapshot = serde_json::from_str(&legacy).expect("parse legacy json");
        assert_eq!(parsed.proxy, None);
        assert!(!parsed.tor_active);
    }

    #[test]
    fn telemetry_rail_follows_breakpoints_and_drops_the_v2_badge() {
        let mut h = Harness::new("rail");
        populate(&mut h.state, 0);
        assert_eq!(breakpoint_for(80), Breakpoint::Compact);
        assert_eq!(breakpoint_for(96), Breakpoint::Standard);
        assert_eq!(breakpoint_for(139), Breakpoint::Standard);
        assert_eq!(breakpoint_for(140), Breakpoint::Wide);

        // Compact: hidden by default, `b` shows it.
        let text = h.render(80, 24);
        assert!(!text.contains("170021 · BIP152"));
        h.key(KeyCode::Char('b'));
        let text = h.render(80, 24);
        assert!(text.contains("170021 · BIP152"));
        h.state.rail_override = None;

        // Standard and wide: shown by default, `b` hides it.
        for width in [120u16, 160] {
            let text = h.render(width, 40);
            assert!(text.contains("170021 · BIP152"));
            assert!(
                !text.contains(concat!("BIP152 · ", "v2")),
                "the BIP 324 badge is gone"
            );
            assert!(text.contains("clearnet"));
            h.key(KeyCode::Char('b'));
            let text = h.render(width, 40);
            assert!(!text.contains("170021 · BIP152"));
            h.state.rail_override = None;
        }
    }

    #[test]
    fn monitor_switches_from_ibd_throughput_to_recent_block_charts_near_tip() {
        let mut h = Harness::new("monitor");
        populate(&mut h.state, 60_000);
        let text = h.render(160, 48);
        assert!(text.contains("Chain · Syncing"));
        assert!(text.contains("Block Throughput"));
        assert!(text.contains("Header Throughput"));
        assert!(!text.contains("Block Interval"));

        populate(&mut h.state, NEAR_TIP_GAP);
        let text = h.render(160, 48);
        assert!(text.contains("Block Interval"));
        assert!(text.contains("Tx per Block"));
        assert!(text.contains("Live Tip"));
        assert!(text.contains("Live Activity"));
        assert!(!text.contains("Block Throughput"));

        // Attach mode has no transaction counts: only the interval chart is drawn.
        h.state.is_remote = true;
        for block in h.state.recent_blocks.iter_mut() {
            block.tx_count = None;
        }
        let text = h.render(160, 48);
        assert!(text.contains("Block Interval"));
        assert!(!text.contains("Tx per Block"));
        assert!(
            text.contains("connected block"),
            "attach mode feeds activity from /logs"
        );
    }

    #[test]
    fn stats_db_pool_and_peers_show_their_headline_panels() {
        let mut h = Harness::new("panels");
        h.state.is_remote = true;
        populate(&mut h.state, 0);

        h.state.set_screen(Screen::Stats);
        let text = h.render(160, 48);
        for needle in [
            "Transparent",
            "Sprout",
            "Sapling",
            "legacy shielded pool",
            "Validation Latency",
            "header",
            "script",
            "shielded",
            "connect",
            "storage",
        ] {
            assert!(text.contains(needle), "Stats tab should show {needle:?}");
        }

        h.state.set_screen(Screen::Db);
        let text = h.render(160, 48);
        for needle in [
            "Fjall 3.1 LSM Engine",
            "Memory Budget",
            "Journal Disk Footprint",
            "Compactions",
            "SST SEGMENTS",
            "SEALED",
            "address_outpoint",
        ] {
            assert!(text.contains(needle), "DB tab should show {needle:?}");
        }

        h.state.set_screen(Screen::Mempool);
        h.state.is_remote = false;
        let text = h.render(160, 48);
        for needle in [
            "Transaction Pool",
            "Mempool Transactions",
            "ZAT/KB",
            "FEE RATE",
            "SIZE",
            "AGE",
        ] {
            assert!(text.contains(needle), "Pool tab should show {needle:?}");
        }
        assert_eq!(h.state.pool_sort, PoolSort::FeeRate);
        let rates: Vec<i64> = h
            .state
            .sorted_mempool_rows()
            .iter()
            .map(MempoolRow::fee_rate)
            .collect();
        assert!(rates.windows(2).all(|pair| pair[0] >= pair[1]));
        h.key(KeyCode::Char('s'));
        assert_eq!(h.state.pool_sort, PoolSort::Fee);
        h.key(KeyCode::Char('S'));
        let fees: Vec<i64> = h
            .state
            .sorted_mempool_rows()
            .iter()
            .map(|row| row.fee)
            .collect();
        assert!(fees.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(
            !h.state.setup_open,
            "`s` sorts on Pool instead of opening Setup"
        );

        h.state.set_screen(Screen::Peers);
        h.state.is_remote = true;
        let text = h.render(160, 48);
        for needle in [
            "HEIGHT ▼",
            "RTT",
            "ADDRESS",
            "CLIENT",
            "FluxdRust",
            ".onion",
        ] {
            assert!(text.contains(needle), "Peers tab should show {needle:?}");
        }
        assert!(text.contains("out ") && text.contains(" in "));
        let mut seen = vec![h.state.peers_sort];
        for _ in 0..4 {
            h.key(KeyCode::Char('s'));
            seen.push(h.state.peers_sort);
        }
        assert_eq!(
            seen,
            vec![
                PeerSort::Height,
                PeerSort::Rtt,
                PeerSort::Role,
                PeerSort::Dir,
                PeerSort::Client
            ]
        );
        h.key(KeyCode::Char('s'));
        assert_eq!(h.state.peers_sort, PeerSort::Height);
        assert!(
            !h.state.setup_open,
            "`s` sorts on Peers instead of opening Setup"
        );

        // Table navigation stays in range and the selection is clickable.
        h.render(160, 48);
        h.key(KeyCode::End);
        h.render(160, 48);
        assert_eq!(h.state.peers_table.selected(), Some(29));
        h.key(KeyCode::Home);
        h.key(KeyCode::PageDown);
        h.render(160, 48);
        assert!(h.state.peers_table.selected().is_some_and(|row| row < 30));
        let row = h.button_rect(UiButtonAction::PeerSelect(3));
        h.click(row.x + 2, row.y);
        assert_eq!(h.state.peers_table.selected(), Some(3));
    }

    // --- modal keyboard safety -------------------------------------------------------------------

    #[test]
    fn printable_keys_in_text_modals_edit_input_and_never_quit() {
        for modal in [
            WalletModal::Send,
            WalletModal::SspSend,
            WalletModal::ImportWatch,
            WalletModal::PqSweep,
            WalletModal::PqRecover,
        ] {
            let mut h = Harness::new("modal-keys").with_setup();
            h.state.set_screen(Screen::Wallet);
            h.state.wallet_modal = Some(modal);
            if modal == WalletModal::PqSweep {
                h.state.pq_sweep_form = PqSweepForm {
                    source_address: "t3SourceVault".to_string(),
                    available_zat: 500_000_000,
                    ..PqSweepForm::default()
                };
            }

            // Every one of these is a hotkey on some tab; inside a modal they are just text.
            h.type_text("qfQFsbhwa");
            assert!(!h.shutdown_requested(), "{modal:?}: no shutdown");
            assert!(!h.state.quit_confirm_active(), "{modal:?}: no quit prompt");
            assert_eq!(h.state.wallet_modal, Some(modal));
            assert_eq!(h.state.screen, Screen::Wallet);
            assert!(!h.state.setup_open && !h.state.help_open && !h.state.advanced);
            assert_eq!(h.state.rail_override, None);
            assert_eq!(h.focused_text(), "qfQFsbhwa", "{modal:?}");
            assert!(
                !h.state.wallet_send_form.subtract_fee,
                "{modal:?}: bare f must not toggle the fee option"
            );
            let text = h.render(100, 30);
            assert!(text.contains("qfQFsbhwa▌"), "{modal:?}: input is visible");

            // Digits and navigation keys are not tab switches either.
            h.type_text("12");
            assert_eq!(h.state.screen, Screen::Wallet);
            assert!(!h.key(KeyCode::Left) && !h.key(KeyCode::Right));
            assert_eq!(h.state.screen, Screen::Wallet);

            // Backspace edits; Esc closes only the modal.
            assert!(!h.key(KeyCode::Backspace));
            assert!(h.focused_text().ends_with('1'));
            assert!(!h.key(KeyCode::Esc));
            assert_eq!(h.state.wallet_modal, None);
            assert_eq!(h.state.screen, Screen::Wallet);
            assert!(!h.shutdown_requested());
        }
    }

    #[test]
    fn ctrl_f_toggles_fee_option_and_ctrl_c_exits_gracefully_from_a_modal() {
        let mut h = Harness::new("modal-chords");
        h.state.set_screen(Screen::Wallet);
        open_send_modal(&mut h.state);
        h.type_text("t1abc");

        assert!(!h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(h.state.wallet_send_form.subtract_fee);
        assert_eq!(h.focused_text(), "t1abc", "Ctrl+F is not text");
        assert!(!h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(!h.state.wallet_send_form.subtract_fee);

        // Amount fields reject letters without leaking them anywhere else.
        assert!(!h.key(KeyCode::Tab));
        h.type_text("q1.5f.0");
        assert_eq!(h.state.wallet_send_form.amount, "1.50");
        assert_eq!(h.state.wallet_send_form.to, "t1abc");
        assert!(!h.state.quit_confirm_active());

        // Ctrl+U clears the focused field.
        assert!(!h.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(h.state.wallet_send_form.amount, "");

        // Ctrl+C: first press arms, second press requests a graceful shutdown.
        assert!(!h.key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!h.shutdown_requested());
        assert_eq!(h.state.wallet_modal, Some(WalletModal::Send));
        assert!(h.key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(h.shutdown_requested());
    }

    #[test]
    fn palette_log_search_and_delete_confirmation_capture_printable_keys() {
        // Command palette.
        let mut h = Harness::new("text-layers").with_setup();
        h.key(KeyCode::Char('/'));
        assert_eq!(h.state.layer(), Layer::Palette);
        h.type_text("qf");
        assert_eq!(h.state.command_input, "/qf");
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());
        h.key(KeyCode::Esc);
        assert_eq!(h.state.layer(), Layer::Base);

        // `Ctrl+K` and `:` also open it, from any tab.
        h.state.set_screen(Screen::Logs);
        h.key_mod(KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(h.state.layer(), Layer::Palette);
        h.key(KeyCode::Esc);
        h.key(KeyCode::Char(':'));
        assert_eq!(h.state.layer(), Layer::Palette);
        h.key(KeyCode::Esc);

        // Log search: `/` on the Logs tab opens the filter instead of the palette.
        h.key(KeyCode::Char('/'));
        assert!(h.state.logs_search_active);
        assert_eq!(h.state.layer(), Layer::Base);
        h.type_text("qfc ");
        assert_eq!(h.state.logs_search, "qfc ");
        assert_eq!(h.state.logs_min_level, logging::Level::Info, "f is text");
        assert!(!h.state.logs_paused, "space is text");
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());
        h.key(KeyCode::Enter);
        assert!(!h.state.logs_search_active);
        assert_eq!(h.state.logs_search, "qfc ", "Enter keeps the filter");
        h.key(KeyCode::Esc);
        assert_eq!(h.state.logs_search, "", "Esc clears the filter first");
        assert_eq!(h.state.screen, Screen::Logs);

        // Setup wizard: keys are trapped, and the typed delete confirmation takes text.
        h.key(KeyCode::F(2));
        assert_eq!(h.state.layer(), Layer::Setup);
        for ch in ['q', '1', '7', 'a', 'x', '/', '?'] {
            assert!(!h.key(KeyCode::Char(ch)));
        }
        assert_eq!(h.state.layer(), Layer::Setup, "Setup traps stray keys");
        assert_eq!(h.state.screen, Screen::Logs);
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());
        if let Some(setup) = h.state.setup.as_mut() {
            setup.delete_confirm = Some(DeleteConfirm {
                target: PathBuf::from("/nonexistent/data-old"),
                expected: "data-old".to_string(),
                typed: String::new(),
            });
        }
        h.type_text("qfdnptw");
        assert_eq!(h.focused_text(), "qfdnptw");
        assert_eq!(h.state.layer(), Layer::Setup);
        h.key(KeyCode::Esc);
        assert!(h
            .state
            .setup
            .as_ref()
            .is_some_and(|setup| setup.delete_confirm.is_none()));
        assert_eq!(
            h.state.layer(),
            Layer::Setup,
            "Esc cancels the delete first"
        );
    }

    #[test]
    fn watch_only_import_is_scoped_to_the_standard_wallet() {
        let mut h = Harness::new("watch-scope");
        h.state.set_screen(Screen::Wallet);
        for mode in [WalletMode::SspMultisig, WalletMode::PqVault] {
            h.state.wallet_mode = mode;
            h.key(KeyCode::Char('i'));
            assert_eq!(h.state.wallet_modal, None, "{mode:?}: `i` must do nothing");
            h.action(UiButtonAction::WalletOpenWatch);
            assert_eq!(h.state.wallet_modal, None, "{mode:?}: no watch-only import");
        }
        h.state.wallet_mode = WalletMode::Standard;
        h.key(KeyCode::Char('i'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::ImportWatch));
        h.key(KeyCode::Esc);

        // `i` is inert on every other tab.
        for (screen, _, _) in HEADER_TABS {
            if *screen == Screen::Wallet {
                continue;
            }
            h.state.set_screen(*screen);
            h.key(KeyCode::Char('i'));
            assert_eq!(h.state.wallet_modal, None);
        }
    }

    // --- bracketed paste -------------------------------------------------------------------------

    #[test]
    fn bracketed_paste_fills_the_focused_input_and_is_never_replayed_as_keys() {
        let mut h = Harness::new("paste");
        h.state.set_screen(Screen::Wallet);

        // Send: address field strips line breaks, amount field keeps only a valid number.
        open_send_modal(&mut h.state);
        h.paste("  t1PastedAddressQ\r\n");
        assert_eq!(h.state.wallet_send_form.to, "t1PastedAddressQ");
        h.key(KeyCode::Tab);
        h.paste("12.5\n");
        assert_eq!(h.state.wallet_send_form.amount, "12.5");
        assert_eq!(h.state.wallet_modal, Some(WalletModal::Send));
        h.key(KeyCode::Esc);

        // Watch-only import: address, then a free-text label.
        open_watch_modal(&mut h.state);
        h.paste("t1WatchMeq\n");
        assert_eq!(h.state.wallet_import_watch_form.address, "t1WatchMeq");
        h.key(KeyCode::Tab);
        h.paste("cold\tstorage\r\nfund");
        assert_eq!(h.state.wallet_import_watch_form.label, "cold storage fund");
        h.key(KeyCode::Esc);

        // Vault sweep destination.
        h.state.wallet_modal = Some(WalletModal::PqSweep);
        h.state.pq_sweep_form = PqSweepForm {
            source_address: "t3SourceVault".to_string(),
            available_zat: 500_000_000,
            ..PqSweepForm::default()
        };
        h.paste("t3DestinationQf\n");
        assert_eq!(h.state.pq_sweep_form.to, "t3DestinationQf");
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Edit);
        h.key(KeyCode::Esc);

        // Seed recovery: a phrase pasted across lines keeps its word boundaries.
        tui_pq_open_recover_modal(&mut h.state);
        h.paste("abandon ability\r\nable   about\n");
        assert_eq!(
            h.state.pq_recover_seed_input.as_str(),
            "abandon ability able about "
        );
        h.key(KeyCode::Esc);
        assert_eq!(
            h.state.pq_recover_seed_input.as_str(),
            "",
            "closing wipes the seed"
        );

        // Command palette and log search.
        h.state.open_palette();
        h.paste("lo\ngs");
        assert_eq!(h.state.command_input, "/lo gs");
        h.state.close_palette();
        h.state.set_screen(Screen::Logs);
        h.state.open_logs_search();
        h.paste("peer\r\nerror");
        assert_eq!(h.state.logs_search, "peer error");
        h.key(KeyCode::Esc);

        // With no text field focused a paste is dropped: "q" must not quit, "5" must not
        // switch tabs, and nothing leaks into hidden forms.
        h.state.set_screen(Screen::Monitor);
        h.paste("q5x\n/quit\n");
        assert_eq!(h.state.screen, Screen::Monitor);
        assert!(!h.state.quit_confirm_active());
        assert!(!h.shutdown_requested());
        assert_eq!(h.state.layer(), Layer::Base);
        assert_eq!(h.state.command_input, "");

        // Read-only review screens take no text either.
        h.state.wallet_modal = Some(WalletModal::PqSweep);
        h.state.pq_sweep_form.stage = PqSweepStage::Review;
        h.paste("y\n");
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Review);
        assert_eq!(h.state.pq_sweep_form.to, "t3DestinationQf");

        // Ambiguous pasted amounts (like "1,50" or "1.2.3abc") are rejected without mutating
        // the existing field; plain decimal amounts paste cleanly.
        let mut amount = "5".to_string();
        assert!(input_paste_checked(InputKind::Amount, &mut amount, "1,50").is_err());
        assert!(input_paste_checked(InputKind::Amount, &mut amount, "1.2.3abc").is_err());
        assert_eq!(amount, "5");
        amount.clear();
        assert_eq!(
            input_paste_checked(InputKind::Amount, &mut amount, " 12.34\n").unwrap(),
            5
        );
        assert_eq!(amount, "12.34");
        let mut address = String::new();
        input_paste(InputKind::Address, &mut address, &"a".repeat(10_000));
        assert_eq!(address.len(), InputKind::Address.max_chars());
    }

    // --- pointer isolation -----------------------------------------------------------------------

    #[test]
    fn modal_layers_swallow_background_clicks_and_mouse_wheel() {
        let mut h = Harness::new("modal-isolation").with_setup();
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Logs);
        h.state.logs_follow = false;
        h.state.logs_scroll = 5;
        h.render(120, 32);
        let peers_tab = h.button_rect(UiButtonAction::Screen(Screen::Peers));
        let (logs_zone, _) = *h
            .state
            .hit
            .scroll_zones
            .iter()
            .find(|(_, target)| *target == ScrollTarget::Logs)
            .expect("logs wheel zone");
        assert_eq!(
            h.state.hit.scroll_target_at(logs_zone.x, logs_zone.y),
            Some(ScrollTarget::Logs)
        );

        // Informational overlay: the background is inert, a backdrop click only dismisses it.
        h.state.toggle_help();
        h.render(120, 32);
        let modal = h.state.hit.modal.expect("help registers its bounds");
        assert!(!rect_contains(modal, peers_tab.x, peers_tab.y));
        assert!(!rect_contains(modal, logs_zone.x, logs_zone.y));
        assert_eq!(h.state.button_at(peers_tab.x, peers_tab.y), None);
        assert_eq!(h.state.hit.scroll_target_at(logs_zone.x, logs_zone.y), None);
        h.mouse(MouseEventKind::ScrollUp, logs_zone.x, logs_zone.y);
        h.mouse(MouseEventKind::ScrollDown, logs_zone.x, logs_zone.y);
        assert_eq!(h.state.logs_scroll, 5, "wheel must not reach the log view");
        // Wheel inside the overlay scrolls the overlay only.
        h.mouse(MouseEventKind::ScrollDown, modal.x + 4, modal.y + 3);
        assert_eq!(h.state.logs_scroll, 5);
        assert!(!h.click(peers_tab.x, peers_tab.y));
        assert_eq!(
            h.state.screen,
            Screen::Logs,
            "the click never reached the tab"
        );
        assert!(
            !h.state.help_open,
            "backdrop click dismissed the help overlay"
        );

        // Form modal: backdrop clicks neither navigate nor close it, the wheel does nothing.
        h.state.set_screen(Screen::Wallet);
        open_send_modal(&mut h.state);
        h.type_text("t1abc");
        h.render(120, 32);
        let selected = h.state.wallet_selected_address;
        for (column, row) in [(peers_tab.x, peers_tab.y), (1, 10), (118, 30), (60, 31)] {
            assert!(!h.click(column, row));
            h.mouse(MouseEventKind::ScrollDown, column, row);
            h.mouse(MouseEventKind::ScrollUp, column, row);
        }
        assert_eq!(h.state.screen, Screen::Wallet);
        assert_eq!(h.state.wallet_modal, Some(WalletModal::Send));
        assert_eq!(h.state.wallet_send_form.to, "t1abc");
        assert_eq!(h.state.wallet_selected_address, selected);
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());

        // The modal's own controls work: focus a field, toggle the option, cancel.
        let amount = h.button_rect(UiButtonAction::ModalFocusField(1));
        h.click(amount.x + 20, amount.y);
        assert_eq!(h.state.wallet_send_form.focus, WalletSendField::Amount);
        let option = h.button_rect(UiButtonAction::ModalToggleOption);
        h.click(option.x + 1, option.y);
        assert!(h.state.wallet_send_form.subtract_fee);
        let cancel = h.button_rect(UiButtonAction::ModalClose);
        h.click(cancel.x + 1, cancel.y);
        assert_eq!(h.state.wallet_modal, None);
    }

    #[test]
    fn every_overlay_resets_the_hit_map_and_keeps_controls_inside_its_bounds() {
        type Opener = fn(&mut TuiState);
        let overlays: [(&str, Opener); 11] = [
            ("help", |state| state.help_open = true),
            ("setup", |state| state.setup_open = true),
            ("palette", |state| state.open_palette()),
            ("qr", |state| {
                state.qr_frozen = Some(("Receive Address".to_string(), sample_address(7)));
                state.wallet_qr_expanded = true;
            }),
            ("send", |state| state.wallet_modal = Some(WalletModal::Send)),
            ("ssp-send", |state| {
                state.wallet_modal = Some(WalletModal::SspSend)
            }),
            ("pq-sweep", |state| {
                state.wallet_modal = Some(WalletModal::PqSweep)
            }),
            ("pq-sweep-review", |state| {
                state.wallet_modal = Some(WalletModal::PqSweep);
                state.pq_sweep_form.stage = PqSweepStage::Review;
            }),
            ("pq-seed", |state| {
                state.wallet_modal = Some(WalletModal::PqSeed)
            }),
            ("pq-recover", |state| {
                state.wallet_modal = Some(WalletModal::PqRecover)
            }),
            ("watch", |state| {
                state.wallet_modal = Some(WalletModal::ImportWatch)
            }),
        ];
        for (name, open) in overlays {
            for (width, height) in [(80u16, 24u16), (120, 32), (160, 48)] {
                let mut h = Harness::new("overlay-bounds").with_setup();
                populate(&mut h.state, 0);
                for (screen, _, _) in HEADER_TABS {
                    h.state.set_screen(*screen);
                    h.render(width, height);
                    assert!(
                        h.state.hit.buttons.len() > 8,
                        "{name}: the base layer registers tabs and pills"
                    );

                    open(&mut h.state);
                    h.render(width, height);
                    let modal = h
                        .state
                        .hit
                        .modal
                        .unwrap_or_else(|| panic!("{name}: modal bounds missing"));
                    assert!(rect_inside(modal, Rect::new(0, 0, width, height)));
                    assert!(
                        !h.state.hit.buttons.is_empty(),
                        "{name}: overlays offer at least a close control"
                    );
                    for button in &h.state.hit.buttons {
                        assert!(
                            rect_inside(button.rect, modal),
                            "{name} at {width}x{height} on {screen:?}: {:?} escapes the modal",
                            button.action
                        );
                        assert!(
                            !matches!(button.action, UiButtonAction::Screen(_)),
                            "{name}: a background tab hit-box survived"
                        );
                    }
                    for (zone, target) in &h.state.hit.scroll_zones {
                        assert!(
                            rect_inside(*zone, modal),
                            "{name}: wheel zone {target:?} escapes the modal"
                        );
                    }
                    // The corners of the screen are always dead while an overlay is open.
                    for (column, row) in [(0, 0), (width - 1, 0), (0, height - 1)] {
                        assert_eq!(h.state.button_at(column, row), None);
                        assert_eq!(h.state.hit.scroll_target_at(column, row), None);
                    }

                    while h.state.layer() != Layer::Base {
                        h.state.close_top_layer();
                    }
                    h.state.pq_sweep_form = PqSweepForm::default();
                }
            }
        }
    }

    // --- Post Quantum Hash Vault sweep -----------------------------------------------------------

    #[test]
    fn pq_sweep_locks_the_source_vault_and_requires_explicit_confirmation() {
        let mut h = Harness::new("pq-sweep");
        let vaults = funded_pq_vaults(&mut h);
        let (first, second) = (vaults[0].clone(), vaults[1].clone());

        h.state.pq_selected = 0;
        h.key(KeyCode::Char('x'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::PqSweep));
        assert_eq!(h.state.pq_sweep_form.source_address, first.address);
        assert_eq!(
            h.state.pq_sweep_form.source_redeem_script_hex,
            first.redeem_script_hex
        );
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Edit);

        // The list moves on underneath the modal: selection changes, a refresh reloads the
        // store from disk, and the archived filter flips.
        h.state.pq_selected = 1;
        h.state.reload_ssp_vault();
        h.state.pq_show_archived = !h.state.pq_show_archived;
        h.state.pq_selected = 1;
        assert_eq!(
            h.state.selected_pq_vault().map(|rec| rec.address.clone()),
            Some(second.address.clone()),
            "the list selection really did move to the other vault"
        );
        assert_eq!(h.state.pq_sweep_form.source_address, first.address);
        assert_eq!(
            h.state
                .pq_sweep_source_record()
                .map(|record| record.address.clone()),
            Ok(first.address.clone()),
            "the sweep still resolves the vault it was opened for"
        );

        // Enter only moves from editing to the review step.
        h.paste(&second.address);
        assert_eq!(h.state.pq_sweep_form.to, second.address);
        assert!(!h.key(KeyCode::Enter));
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Review);
        let amount = h.state.pq_sweep_form.review_amount_zat;
        assert_eq!(amount, 500_000_000 - VAULT_SPEND_FEE_ZAT);

        for (width, height) in [(80u16, 24u16), (120, 32)] {
            let text = h.render(width, height);
            for needle in [
                "Confirm Post Quantum Hash Vault Sweep",
                "Nothing has been broadcast yet",
                "Source vault",
                first.address.as_str(),
                "Destination",
                second.address.as_str(),
                fmt_flux(amount).as_str(),
                "Network fee",
                "0.00010000 FLUX",
                "Single-use burn",
                "Broadcast sweep (y)",
            ] {
                assert!(
                    text.contains(needle),
                    "review at {width}x{height} must show {needle:?}"
                );
            }
        }

        // The review step is read-only, and Enter never broadcasts.
        assert!(h.state.focused_input().is_none());
        for code in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char('q')] {
            assert!(!h.key(code));
        }
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Review);
        assert_eq!(h.state.wallet_modal, Some(WalletModal::PqSweep));
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());

        // Only `y` (or the Broadcast pill) reaches the spend path. With no in-process wallet it
        // fails closed; nothing is archived or marked spent.
        h.key(KeyCode::Char('y'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::PqSweep));
        let store = h.state.pq_vault.as_ref().expect("store");
        assert!(store
            .vaults
            .iter()
            .all(|rec| rec.spent_txid.is_none() && !rec.archived));

        // Esc steps back to editing, then closes.
        h.key(KeyCode::Esc);
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Edit);
        assert_eq!(h.state.wallet_modal, Some(WalletModal::PqSweep));

        // A destination equal to the source, or an invalid one, never reaches review.
        h.state.pq_sweep_form.to = first.address.clone();
        h.key(KeyCode::Enter);
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Edit);
        h.state.pq_sweep_form.to = "not-an-address".to_string();
        h.key(KeyCode::Enter);
        assert_eq!(h.state.pq_sweep_form.stage, PqSweepStage::Edit);

        // If the vault behind the form changes identity or is already spent, the sweep is
        // refused instead of falling back to whatever is selected.
        h.state.pq_sweep_form.to = second.address.clone();
        h.state.pq_sweep_form.source_redeem_script_hex = second.redeem_script_hex.clone();
        assert!(h.state.pq_sweep_source_record().is_err());
        h.state.pq_sweep_form.source_redeem_script_hex = first.redeem_script_hex.clone();
        assert!(h.state.pq_sweep_source_record().is_ok());
        if let Some(store) = h.state.pq_vault.as_mut() {
            store.vaults[0].spent_txid = Some("ab".repeat(32));
        }
        assert!(h.state.pq_sweep_source_record().is_err());
        h.state.pq_sweep_form.source_address = "t3Unknown".to_string();
        assert!(h.state.pq_sweep_source_record().is_err());
        h.state.pq_sweep_form = PqSweepForm::default();
        assert!(h.state.pq_sweep_source_record().is_err());

        // Spent vaults cannot open the sweep modal at all.
        h.state.wallet_modal = None;
        h.state.pq_show_archived = true;
        h.state.pq_selected = 0;
        h.key(KeyCode::Char('x'));
        assert_eq!(h.state.wallet_modal, None);
    }

    // --- QR --------------------------------------------------------------------------------------

    #[test]
    fn qr_popup_is_frozen_keeps_a_quiet_zone_and_never_draws_a_cropped_code() {
        // Four clear modules on every side, then the finder pattern.
        for payload in [sample_address(3), format!("btc:xpub{}", "B".repeat(107))] {
            let matrix = QrMatrix::encode(&payload).expect("encode");
            let size = matrix.size;
            for band in 0..QR_QUIET_ZONE {
                for offset in 0..size {
                    assert!(!matrix.is_dark(offset, band));
                    assert!(!matrix.is_dark(offset, size - 1 - band));
                    assert!(!matrix.is_dark(band, offset));
                    assert!(!matrix.is_dark(size - 1 - band, offset));
                }
            }
            assert!(matrix.is_dark(QR_QUIET_ZONE, QR_QUIET_ZONE));
            assert!(matrix.is_dark(size - 1 - QR_QUIET_ZONE, QR_QUIET_ZONE));
            let lines = matrix.lines();
            assert_eq!(lines.len(), usize::from(matrix.rows()));
            assert!(lines
                .iter()
                .all(|line| line.width() == usize::from(matrix.cols())));
            assert!(matrix.fits(matrix.cols(), matrix.rows()));
            assert!(!matrix.fits(matrix.cols(), matrix.rows() - 1));
            assert!(!matrix.fits(matrix.cols() - 1, matrix.rows()));
        }

        let mut h = Harness::new("qr");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state.wallet_selected_address = 2;
        h.key(KeyCode::Enter);
        assert_eq!(h.state.layer(), Layer::Qr);
        let frozen = h.state.qr_frozen.clone().expect("payload frozen on open");
        assert_eq!(frozen.1, sample_address(2));

        // Selection changes and wallet refreshes behind the popup cannot swap the code.
        h.state.wallet_selected_address = 9;
        h.state.update_wallet_addresses(Vec::new());
        assert_eq!(h.state.active_wallet_qr_payload(), None);
        assert_eq!(h.state.qr_frozen, Some(frozen.clone()));

        let matrix = QrMatrix::encode(&frozen.1).expect("encode");
        let half_blocks = |text: &str| {
            text.lines()
                .filter(|line| line.contains('▀') || line.contains('▄'))
                .count()
        };

        // Enough room: the whole code is drawn.
        let text = h.render(80, 40);
        assert!(text.contains(&frozen.1));
        assert!(!text.contains("Terminal too small for this QR"));
        assert!(half_blocks(&text) + 2 * QR_QUIET_ZONE >= usize::from(matrix.rows()));
        let text = h.render(80, 24);
        assert!(
            !text.contains("Terminal too small for this QR"),
            "a transparent address still fits 80x24"
        );

        // Too short: a centered prompt replaces the code. Nothing is cropped.
        for (width, height) in [(80u16, 16u16), (80, 20), (48, 12), (160, 14)] {
            let text = h.render(width, height);
            assert!(
                text.contains("Terminal too small for this QR"),
                "{width}x{height} should show the resize prompt"
            );
            assert_eq!(
                half_blocks(&text),
                0,
                "{width}x{height} must not draw part of a QR"
            );
        }

        // A pairing payload needs more rows than an 80x24 terminal has.
        h.state.qr_frozen = Some((
            "Step 1 · Identity Pairing QR".to_string(),
            format!("btc:xpub{}", "C".repeat(107)),
        ));
        let text = h.render(80, 24);
        assert!(text.contains("Terminal too small for this QR"));
        assert_eq!(half_blocks(&text), 0);
        let text = h.render(100, 40);
        assert!(!text.contains("Terminal too small for this QR"));

        // Keys are trapped by the popup; Esc closes it and drops the frozen payload.
        for ch in ['q', 'x', 'n', '1'] {
            assert!(!h.key(KeyCode::Char(ch)));
        }
        assert_eq!(h.state.layer(), Layer::Qr);
        assert_eq!(h.state.screen, Screen::Wallet);
        assert!(!h.state.quit_confirm_active());
        h.key(KeyCode::Esc);
        assert_eq!(h.state.layer(), Layer::Base);
        assert_eq!(h.state.qr_frozen, None);

        // Inline panels use the same guard: no partial code on a cramped layout.
        populate(&mut h.state, 0);
        h.state.wallet_mode = WalletMode::Standard;
        for (width, height) in [(80u16, 24u16), (120, 24), (160, 26), (160, 48)] {
            let text = h.render(width, height);
            let rows = half_blocks(&text);
            assert!(
                rows == 0 || rows + 2 * QR_QUIET_ZONE >= usize::from(matrix.rows()),
                "{width}x{height}: inline QR is all or nothing (got {rows} rows)"
            );
        }
    }

    #[test]
    fn animated_fxqr_modal_steps_pauses_auto_advances_and_never_crops() {
        let payload = b"flux-airgap-animated-qr-test-".repeat(16); // 464 bytes -> 3 FXQR frames
        let frames = crate::airgap_qr::encode_fxqr_payload_frames(
            &payload,
            crate::airgap_qr::DEFAULT_FXQR_CHUNK_BYTES,
        )
        .expect("encode multi-frame fxqr");
        assert_eq!(frames.len(), 3);

        // Every FXQR frame carries a 4-module quiet zone on all four sides.
        for frame in &frames {
            let matrix = QrMatrix::encode(frame).expect("encode fxqr matrix");
            let size = matrix.size;
            for band in 0..QR_QUIET_ZONE {
                for offset in 0..size {
                    assert!(!matrix.is_dark(offset, band));
                    assert!(!matrix.is_dark(offset, size - 1 - band));
                    assert!(!matrix.is_dark(band, offset));
                    assert!(!matrix.is_dark(size - 1 - band, offset));
                }
            }
        }

        let mut h = Harness::new("fxqr-anim");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state
            .open_qr_frames("Air-Gap Unsigned Tx".to_string(), frames.clone());
        assert_eq!(h.state.layer(), Layer::Qr);
        assert_eq!(h.state.qr_frames, frames);

        // Background wallet refresh cannot mutate the frozen multi-frame list.
        h.state.update_wallet_addresses(Vec::new());
        assert_eq!(h.state.qr_frames, frames);

        let half_blocks = |text: &str| {
            text.lines()
                .filter(|line| line.contains('▀') || line.contains('▄'))
                .count()
        };

        // Large terminal renders [Frame 1/3] with full QR (never cropped).
        let text = h.render(100, 48);
        assert!(text.contains("[Frame 1/3]"));
        assert!(text.contains("Space pause"));
        assert!(!text.contains("Terminal too small for this QR"));
        assert!(half_blocks(&text) > 0);

        // Manual forward step (Right arrow) -> Frame 2/3, then Frame 3/3, then wraps to 1/3.
        h.key(KeyCode::Right);
        assert_eq!(h.state.qr_frame_index, 1);
        assert!(h.render(100, 48).contains("[Frame 2/3]"));
        h.key(KeyCode::Right);
        assert_eq!(h.state.qr_frame_index, 2);
        assert!(h.render(100, 48).contains("[Frame 3/3]"));
        h.key(KeyCode::Right);
        assert_eq!(h.state.qr_frame_index, 0);
        assert!(h.render(100, 48).contains("[Frame 1/3]"));

        // Manual backward step (Left arrow) wraps from Frame 1/3 -> Frame 3/3.
        h.key(KeyCode::Left);
        assert_eq!(h.state.qr_frame_index, 2);
        assert!(h.render(100, 48).contains("[Frame 3/3]"));

        // Auto-advance after 650ms moves Frame 3/3 -> Frame 1/3.
        let base = Instant::now();
        h.state.qr_last_advance = Some(base);
        assert!(!h
            .state
            .advance_qr_animation_if_due(base + Duration::from_millis(649)));
        assert_eq!(h.state.qr_frame_index, 2);
        assert!(h
            .state
            .advance_qr_animation_if_due(base + QR_ANIMATION_INTERVAL));
        assert_eq!(h.state.qr_frame_index, 0);

        // Space pauses auto-advance and updates the title & hint.
        h.key(KeyCode::Char(' '));
        assert!(h.state.qr_paused);
        let paused_text = h.render(100, 48);
        assert!(paused_text.contains("[Frame 1/3] · Paused"));
        assert!(paused_text.contains("Space resume"));
        let paused_base = Instant::now();
        h.state.qr_last_advance = Some(paused_base);
        assert!(!h
            .state
            .advance_qr_animation_if_due(paused_base + Duration::from_secs(5)));
        assert_eq!(h.state.qr_frame_index, 0);

        // Space resumes auto-advance.
        h.key(KeyCode::Char(' '));
        assert!(!h.state.qr_paused);
        let resumed_base = Instant::now();
        h.state.qr_last_advance = Some(resumed_base);
        assert!(h
            .state
            .advance_qr_animation_if_due(resumed_base + QR_ANIMATION_INTERVAL));
        assert_eq!(h.state.qr_frame_index, 1);

        // Cramped terminals show the resize prompt and NEVER draw a cropped QR.
        for (width, height) in [(80u16, 24u16), (60, 20), (48, 12)] {
            let cramped = h.render(width, height);
            assert!(
                cramped.contains("Terminal too small for this QR"),
                "{width}x{height} must show resize prompt for dense FXQR frame"
            );
            assert_eq!(
                half_blocks(&cramped),
                0,
                "{width}x{height} must never draw a cropped QR"
            );
        }

        // Esc closes modal and clears frozen frames.
        h.key(KeyCode::Esc);
        assert_eq!(h.state.layer(), Layer::Base);
        assert!(h.state.qr_frames.is_empty());
        assert_eq!(h.state.qr_frozen, None);
    }

    // --- Setup wizard ----------------------------------------------------------------------------

    #[test]
    fn setup_tor_toggle_writes_and_removes_tor_preserving_operator_settings() {
        let mut h = Harness::new("setup-tor");
        let conf = h.data_dir.join("flux.conf");
        let original = "# my node notes\n\
                        addnode=198.51.100.7\n\
                        proxy=127.0.0.1:9150 # custom proxy\n\
                        ; legacy comment\n\
                        fluxnode=1\n\
                        zmqpubhashblock=tcp://127.0.0.1:28332\n\
                        customsetting=keep me\n\
                        # tor=1 (commented out, must survive)\n\
                        rpcuser=olduser\n\
                        rpcpassword=oldpass\n";
        fs::write(&conf, original).expect("write flux.conf");
        let preserved = [
            "# my node notes",
            "addnode=198.51.100.7",
            "proxy=127.0.0.1:9150 # custom proxy",
            "; legacy comment",
            "fluxnode=1",
            "zmqpubhashblock=tcp://127.0.0.1:28332",
            "customsetting=keep me",
            "# tor=1 (commented out, must survive)",
        ];
        let has_line = |text: &str, wanted: &str| text.lines().any(|line| line == wanted);
        let active_tor = |text: &str| {
            text.lines()
                .filter(|line| conf_line_key(line).as_deref() == Some("tor"))
                .count()
        };

        h = h.with_setup();
        {
            let setup = h.state.setup.as_ref().expect("wizard");
            assert!(!setup.tor_enabled, "a commented tor line is not active");
            assert_eq!(setup.rpc_user, "olduser");
            assert_eq!(setup.custom_proxy.as_deref(), Some("127.0.0.1:9150"));
        }

        // `t` toggles it from the keyboard; the pills show both states.
        h.key(KeyCode::F(2));
        assert_eq!(h.state.layer(), Layer::Setup);
        let text = h.render(120, 40);
        assert!(text.contains("Tor Privacy"));
        assert!(text.contains(" Off "));
        assert!(text.contains("Tor (127.0.0.1:9050)"));
        assert!(text.contains("proxy=127.0.0.1:9150 is set in flux.conf"));
        h.key(KeyCode::Char('t'));
        assert!(h.state.setup.as_ref().unwrap().tor_enabled);
        h.key(KeyCode::Char('w'));
        let written = fs::read_to_string(&conf).expect("read flux.conf");
        assert_eq!(active_tor(&written), 1);
        assert!(has_line(&written, "tor=1"));
        assert!(has_line(&written, "rpcuser=olduser"));
        assert!(has_line(&written, "rpcpassword=oldpass"));
        for line in preserved {
            assert!(has_line(&written, line), "enable must preserve {line:?}");
        }
        let backups = fs::read_dir(&h.data_dir)
            .expect("list data dir")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("flux.conf.bak.")
            })
            .count();
        assert!(backups >= 1, "the previous flux.conf is backed up");

        // A fresh wizard reads the toggle back; the clickable pill turns it off again.
        let mut h2 = Harness::new("setup-tor-reload");
        fs::write(h2.data_dir.join("flux.conf"), &written).expect("seed flux.conf");
        h2 = h2.with_setup();
        assert!(h2.state.setup.as_ref().unwrap().tor_enabled);
        h2.state.setup_open = true;
        h2.render(120, 40);
        let off = h2.button_rect(UiButtonAction::SetupSetTor(false));
        h2.click(off.x + 1, off.y);
        assert!(!h2.state.setup.as_ref().unwrap().tor_enabled);
        let write = h2.button_rect(UiButtonAction::SetupWrite);
        h2.click(write.x + 1, write.y);
        let rewritten = fs::read_to_string(h2.data_dir.join("flux.conf")).expect("read flux.conf");
        assert_eq!(active_tor(&rewritten), 0, "disable removes tor=");
        for line in preserved {
            assert!(has_line(&rewritten, line), "disable must preserve {line:?}");
        }
        assert!(has_line(&rewritten, "rpcuser=olduser"));

        // Bare `tor` and spaced `tor = 1` forms are recognized and removed as well.
        let mut h3 = Harness::new("setup-tor-bare");
        fs::write(
            h3.data_dir.join("flux.conf"),
            "tor\n tor = 1 \naddnode=203.0.113.9\n",
        )
        .expect("seed flux.conf");
        h3 = h3.with_setup();
        let setup = h3.state.setup.as_mut().expect("wizard");
        assert!(setup.tor_enabled, "a bare `tor` key means tor=1");
        setup.set_tor(false);
        setup.write_config().expect("write config");
        let cleaned = fs::read_to_string(h3.data_dir.join("flux.conf")).expect("read flux.conf");
        assert_eq!(active_tor(&cleaned), 0);
        assert!(has_line(&cleaned, "addnode=203.0.113.9"));
    }

    #[test]
    fn setup_delete_refuses_the_active_data_dir_and_needs_typed_confirmation() {
        let mut h = Harness::new("setup-delete");
        let old = h.root.join("data-old");
        fs::create_dir_all(old.join("db")).expect("create data-old");
        fs::write(old.join("flux.conf"), "sentinel=1\n").expect("write sentinel");
        let busy = h.root.join("data-busy");
        fs::create_dir_all(&busy).expect("create data-busy");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(busy.join(crate::DATA_DIR_LOCK_FILE_NAME))
            .expect("create lock file");
        lock_file.lock().expect("hold the data-dir lock");

        h = h.with_setup();
        h.key(KeyCode::F(2));
        let canonical = |path: &Path| fs::canonicalize(path).expect("canonicalize");
        let (active, old, busy) = (canonical(&h.data_dir), canonical(&old), canonical(&busy));
        let select = |h: &mut Harness, target: &Path| {
            let setup = h.state.setup.as_mut().expect("wizard");
            setup.data_set_index = setup
                .data_sets
                .iter()
                .position(|path| path == target)
                .unwrap_or_else(|| panic!("{} should be listed", target.display()));
        };
        let status = |h: &Harness| {
            h.state
                .setup
                .as_ref()
                .and_then(|setup| setup.status.clone())
                .unwrap_or_default()
        };
        let confirming = |h: &Harness| {
            h.state
                .setup
                .as_ref()
                .is_some_and(|setup| setup.delete_confirm.is_some())
        };

        // The directory this node is running from can never be deleted.
        select(&mut h, &active);
        h.key(KeyCode::Char('d'));
        assert!(!confirming(&h));
        assert!(status(&h).contains("Refusing to delete the active data dir"));
        assert!(active.exists());
        h.action(UiButtonAction::SetupDeleteConfirm);
        assert!(active.exists());

        // Neither can a directory whose lock is held by a running node.
        select(&mut h, &busy);
        h.key(KeyCode::Char('d'));
        assert!(!confirming(&h));
        assert!(status(&h).contains("a running node holds its lock"));
        assert!(busy.exists());

        // Another directory: `d` only opens the typed confirmation.
        select(&mut h, &old);
        h.key(KeyCode::Char('d'));
        assert!(confirming(&h));
        assert!(old.exists(), "nothing is deleted on the first step");
        let text = h.render(120, 40);
        assert!(text.contains("Type data-old to confirm"));

        // A second `d`, Enter with nothing typed, or a wrong name deletes nothing.
        h.key(KeyCode::Char('d'));
        assert_eq!(h.focused_text(), "d", "`d` is text while confirming");
        h.key(KeyCode::Enter);
        assert!(old.exists());
        assert!(status(&h).contains("Name does not match"));
        h.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
        h.key(KeyCode::Enter);
        assert!(old.exists());

        // Esc cancels cleanly.
        h.key(KeyCode::Esc);
        assert!(!confirming(&h));
        assert!(old.exists());
        assert_eq!(h.state.layer(), Layer::Setup);

        // Typing the exact name and pressing Enter deletes that directory and only that one.
        select(&mut h, &old);
        h.key(KeyCode::Char('d'));
        h.paste("data-old\n");
        assert_eq!(h.focused_text(), "data-old");
        h.key(KeyCode::Enter);
        assert!(!old.exists(), "confirmed delete removes the directory");
        assert!(active.exists() && busy.exists());
        assert!(status(&h).contains("Deleted"));

        // A lock acquired after the confirmation opened is still honored.
        let late = h.root.join("data-late");
        fs::create_dir_all(&late).expect("create data-late");
        fs::write(late.join("flux.conf"), "mainnet=1\n").expect("write late marker");
        let late = canonical(&late);
        h.action(UiButtonAction::SetupRescan);
        select(&mut h, &late);
        h.key(KeyCode::Char('d'));
        assert!(confirming(&h));
        let late_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(late.join(crate::DATA_DIR_LOCK_FILE_NAME))
            .expect("create late lock");
        late_lock.lock().expect("hold late lock");
        h.type_text("data-late");
        h.key(KeyCode::Enter);
        assert!(
            late.exists(),
            "re-validation refuses a directory now in use"
        );
        assert!(status(&h).contains("a running node holds its lock"));

        drop(late_lock);
        drop(lock_file);
    }

    // --- 2-of-2 vault file safety ----------------------------------------------------------------

    #[test]
    fn corrupt_ssp_vault_is_reported_and_never_overwritten() {
        for garbage in [
            &b"{ \"master_seed_hex\": \"deadbeef\", truncated"[..],
            &b""[..],
            &b"\xff\xfe not utf-8 \x00"[..],
        ] {
            let mut h = Harness::new("ssp-corrupt");
            let path = crate::ssp::SspVaultState::path_for(&h.data_dir);
            fs::write(&path, garbage).expect("write corrupt vault");
            assert!(matches!(
                probe_ssp_vault_disk(&h.data_dir),
                SspVaultDisk::Unreadable(_)
            ));

            // Opening the wallet mode surfaces the problem and does not create a new seed.
            h.state.set_screen(Screen::Wallet);
            h.key(KeyCode::Char(']'));
            assert_eq!(h.state.wallet_mode, WalletMode::SspMultisig);
            assert!(h.state.ssp_vault.is_none());
            let error = h.state.ssp_vault_error.clone().expect("error is recorded");
            assert!(error.contains("ssp_vault.json could not be loaded"));
            assert!(error.contains("left untouched"));
            assert!(
                h.state
                    .toasts
                    .iter()
                    .any(|toast| toast.tone == ToastTone::Error
                        && toast.text.contains("ssp_vault.json")),
                "an error toast is raised"
            );
            let text = h.render(160, 40);
            assert!(text.contains("ssp_vault.json could not be loaded"));

            // Every action that would normally write the vault is refused.
            for action in [
                UiButtonAction::SspInitOrNewAddr,
                UiButtonAction::SspToggleRelay,
                UiButtonAction::SspPollRelay,
                UiButtonAction::SspCycleQr,
                UiButtonAction::SspOpenSend,
            ] {
                h.action(action);
                assert!(
                    h.state.ssp_vault.is_none(),
                    "{action:?} must not mint a seed"
                );
                assert_eq!(
                    fs::read(&path).expect("vault still readable as bytes"),
                    garbage,
                    "{action:?} must leave the file byte-for-byte intact"
                );
            }
            assert!(h
                .state
                .wallet_status
                .as_deref()
                .unwrap_or("")
                .contains("2-of-2"));
            h.key(KeyCode::Char('n'));
            h.state.reload_ssp_vault();
            assert_eq!(fs::read(&path).expect("read vault"), garbage);

            // With an in-memory vault from before the corruption, saves are still blocked.
            h.state.ssp_vault = Some(paired_ssp_vault());
            let index_before = h.state.ssp_vault.as_ref().unwrap().next_receive_index;
            h.action(UiButtonAction::SspInitOrNewAddr);
            h.action(UiButtonAction::SspToggleRelay);
            assert_eq!(fs::read(&path).expect("read vault"), garbage);
            assert_eq!(
                h.state.ssp_vault.as_ref().unwrap().next_receive_index,
                index_before
            );
            assert!(is_public_ssp_relay(
                &h.state.ssp_vault.as_ref().unwrap().relay_url
            ));

            // No stray temp or replacement files appear next to it.
            let names: Vec<String> = fs::read_dir(&h.data_dir)
                .expect("list data dir")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("ssp_vault"))
                .collect();
            assert_eq!(names, vec!["ssp_vault.json".to_string()]);
        }

        // A missing file is the normal first-run case and may be initialized with an unlocked wallet.
        let mut h = Harness::new("ssp-missing").with_wallet();
        assert_eq!(probe_ssp_vault_disk(&h.data_dir), SspVaultDisk::Missing);
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::SspMultisig);
        assert!(h.state.ssp_vault_error.is_none());
        h.action(UiButtonAction::SspInitOrNewAddr);
        assert!(h.state.ssp_vault.is_some());
        assert_eq!(probe_ssp_vault_disk(&h.data_dir), SspVaultDisk::Present);

        // Once the file is repaired the error clears on the next reload.
        let good = fs::read(crate::ssp::SspVaultState::path_for(&h.data_dir)).expect("read vault");
        let mut h2 = Harness::new("ssp-repaired");
        let path = crate::ssp::SspVaultState::path_for(&h2.data_dir);
        fs::write(&path, b"not json").expect("write corrupt vault");
        h2.state.set_wallet_mode(WalletMode::SspMultisig);
        assert!(h2.state.ssp_vault_error.is_some());
        fs::write(&path, &good).expect("restore vault");
        h2.state.reload_ssp_vault();
        assert!(h2.state.ssp_vault_error.is_none());
        assert!(h2.state.ssp_vault.is_some());
    }

    #[test]
    fn wallet_views_use_clean_room_wording_and_label_the_public_relay() {
        let mut h = Harness::new("wording");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        let mut all = String::new();

        let text = h.render(160, 48);
        for label in [WALLET_MODE_STANDARD, WALLET_MODE_SSP, WALLET_MODE_PQ] {
            assert!(text.contains(label), "mode selector shows {label:?}");
        }
        all.push_str(&text);
        // Narrow terminals abbreviate the selector but keep all three modes clickable.
        h.render(80, 24);
        for mode in WalletMode::ALL {
            h.button_rect(UiButtonAction::WalletSetMode(mode));
        }

        h.state.wallet_mode = WalletMode::SspMultisig;
        all.push_str(&h.render(160, 48));
        h.state.ssp_vault = Some(paired_ssp_vault());
        let text = h.render(160, 48);
        assert!(text.contains("https://relay.sspwallet.io"));
        assert!(text.contains("third-party public relay"));
        all.push_str(&text);
        h.state.wallet_modal = Some(WalletModal::SspSend);
        let text = h.render(160, 48);
        assert!(text.contains("third-party public relay"));
        all.push_str(&text);
        h.state.wallet_modal = None;

        h.state.wallet_mode = WalletMode::PqVault;
        all.push_str(&h.render(160, 48));
        funded_pq_vaults(&mut h);
        all.push_str(&h.render(160, 48));
        h.state.help_open = true;
        all.push_str(&h.render(160, 48));
        h.state.help_open = false;

        // Needles are assembled so the retired wording never appears verbatim in the source.
        for banned in [
            concat!("Zero", "-Fork"),
            "RunOnFlux",
            "official",
            "Official",
        ] {
            assert!(!all.contains(banned), "wallet copy must not say {banned:?}");
        }
        assert!(all.contains("Post Quantum Hash Vault"));
        assert_eq!(
            ssp_relay_kind_label("https://relay.sspwallet.io"),
            "third-party public relay"
        );
    }

    // --- command palette -------------------------------------------------------------------------

    #[test]
    fn command_palette_is_fuzzy_keyboard_driven_and_single_click() {
        // Fuzzy ranking: exact, prefix, substring, then subsequence.
        let first = |input: &str| {
            command_suggestions(input)
                .first()
                .map(|spec| spec.command)
                .unwrap_or("")
        };
        assert_eq!(first("/logs"), "/logs");
        assert_eq!(first("/wal"), "/wallet");
        assert_eq!(first("/mntr"), "/monitor", "subsequence match");
        assert_eq!(first("/flxnd"), "/fluxnode");
        assert_eq!(first("/sidebar"), "/rail", "aliases match");
        assert!(command_suggestions("/zzzzqq").is_empty());
        assert!(fuzzy_score("monitor", "mntr").is_some());
        assert!(fuzzy_score("monitor", "xyz").is_none());
        assert!(fuzzy_score("logs", "logs") > fuzzy_score("log-clear", "logs"));
        assert!(
            !command_suggestions("/").is_empty(),
            "blank query lists quick commands"
        );

        // Keyboard: arrows move the highlight, Enter runs it, Esc dismisses.
        let mut h = Harness::new("palette");
        populate(&mut h.state, 0);
        h.key(KeyCode::Char('/'));
        h.type_text("pe");
        let suggestions = command_suggestions(&h.state.command_input);
        assert!(suggestions.len() >= 2);
        assert_eq!(suggestions[0].command, "/peers");
        h.key(KeyCode::Down);
        assert_eq!(h.state.command_selected, 1);
        h.key(KeyCode::Up);
        assert_eq!(h.state.command_selected, 0);
        h.key(KeyCode::Up);
        assert_eq!(h.state.command_selected, 0, "selection clamps at the top");
        let text = h.render(120, 32);
        assert!(text.contains("Command Palette"));
        assert!(text.contains("▸ /peers"));
        let modal = h.state.hit.modal.expect("floating palette");
        assert!(modal.x > 0 && modal.y > 0, "the palette floats, centered");
        assert!(modal.right() < 120 && modal.bottom() < 32);
        assert!(!h.key(KeyCode::Enter));
        assert_eq!(h.state.screen, Screen::Peers);
        assert_eq!(h.state.layer(), Layer::Base);

        h.key_mod(KeyCode::Char('k'), KeyModifiers::CONTROL);
        h.type_text("zz");
        h.key(KeyCode::Esc);
        assert_eq!(h.state.layer(), Layer::Base);
        assert_eq!(h.state.screen, Screen::Peers, "Esc runs nothing");
        assert_eq!(h.state.command_input, "");

        // Mouse: one click on a row runs that row, whatever is highlighted.
        h.state.open_palette();
        h.type_text("lo");
        h.render(120, 32);
        let suggestions = command_suggestions(&h.state.command_input);
        let target = suggestions
            .iter()
            .position(|spec| spec.command == "/logs")
            .expect("/logs is suggested");
        let row = h.button_rect(UiButtonAction::PaletteRun(target));
        assert!(!h.click(row.x + 3, row.y));
        assert_eq!(h.state.screen, Screen::Logs);
        assert_eq!(h.state.layer(), Layer::Base);

        // Clicking outside the palette dismisses it without running anything.
        h.state.open_palette();
        h.render(120, 32);
        h.click(0, 31);
        assert_eq!(h.state.layer(), Layer::Base);
        assert_eq!(h.state.screen, Screen::Logs);
        assert!(!h.shutdown_requested());
    }

    // --- logs ------------------------------------------------------------------------------------

    #[test]
    fn log_rows_are_prewrapped_so_scrolling_is_exact() {
        // Wrapping never exceeds the row width and never loses text.
        for (first, rest) in [(10usize, 14usize), (1, 1), (5, 80), (40, 40)] {
            for text in [
                "",
                "short",
                "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
                "nospacesatallinthisverylongtokenwhichmustbreakmidword",
                "宽字符 wide glyphs 日本語テキスト mixed with ascii",
                "trailing space at the boundary ",
            ] {
                let ranges = wrap_ranges(text, first, rest);
                assert!(!ranges.is_empty());
                let mut rebuilt = String::new();
                for (index, (start, end)) in ranges.iter().enumerate() {
                    let chunk = &text[*start..*end];
                    let limit = if index == 0 { first } else { rest };
                    assert!(
                        text_width(chunk) <= limit.max(2),
                        "{chunk:?} exceeds {limit} cells"
                    );
                    rebuilt.push_str(chunk);
                }
                assert_eq!(
                    rebuilt.replace(' ', ""),
                    text.replace(' ', ""),
                    "wrapping must keep every non-space character"
                );
            }
        }
        assert_eq!(find_ascii_ci("Peer PEER peer", "peer").len(), 3);
        assert_eq!(
            find_ascii_ci("日本語 Error 日本語", "error"),
            vec![(10, 15)]
        );
        assert!(find_ascii_ci("abc", "").is_empty());

        let mut h = Harness::new("logs-scroll");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Logs);

        for (width, height) in [(80u16, 24u16), (120, 32), (160, 48)] {
            h.state.logs_follow = true;
            h.state.logs_paused = false;
            let text = h.render(width, height);
            let view = h.state.logs_view_rows;
            let max = h.state.logs_max_scroll;
            assert!(max > 0, "the sample log overflows the viewport");
            // The rows on screen are exactly the last `view` wrapped rows.
            let (zone, _) = *h
                .state
                .hit
                .scroll_zones
                .iter()
                .find(|(_, target)| *target == ScrollTarget::Logs)
                .expect("logs wheel zone");
            // Same derivation as `draw_logs`: panel borders and padding, then the scrollbar gutter.
            let content_width = usize::from(split_scrollbar(panel_block("").inner(zone)).0.width);
            let rows = build_log_rows(&h.state, content_width).rows;
            assert_eq!(rows.len(), max + view);
            assert!(rows.iter().all(|row| row.width() <= content_width));
            let last_row: String = rows
                .last()
                .expect("rows")
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(
                text.contains(last_row.trim_end()),
                "following shows the newest wrapped row at {width}x{height}"
            );

            // Scrolling up by one page moves exactly one page; the top is reachable and stable.
            h.key(KeyCode::PageUp);
            assert!(!h.state.logs_follow);
            assert_eq!(h.state.logs_top(), max - (view.max(2) - 1).min(max));
            h.key(KeyCode::Home);
            h.render(width, height);
            assert_eq!(h.state.logs_top(), 0);
            let first_row: String = rows[0]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            let text = h.render(width, height);
            assert!(text.contains(first_row.trim_end()));
            h.key(KeyCode::Up);
            assert_eq!(h.state.logs_top(), 0);

            // Paging down to the end resumes following; it never overshoots.
            for _ in 0..(max / view.max(1) + 3) {
                h.key(KeyCode::PageDown);
            }
            assert_eq!(h.state.logs_top(), max);
            assert!(h.state.logs_follow);

            // The wheel scrolls the log view when the pointer is over it.
            h.render(width, height);
            h.mouse(
                MouseEventKind::ScrollUp,
                zone.x + zone.width / 2,
                zone.y + zone.height / 2,
            );
            assert_eq!(h.state.logs_top(), max - MOUSE_WHEEL_STEP.min(max));
            h.key(KeyCode::End);
            assert!(h.state.logs_follow);
        }
    }

    #[test]
    fn logs_toolbar_search_filter_highlight_and_unified_clear() {
        let mut h = Harness::new("logs-toolbar");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Logs);

        // Compact one-row toolbar with all four controls, even at 80 columns.
        let text = h.render(80, 24);
        let toolbar = text.lines().nth(1).expect("toolbar row");
        for needle in [
            "Level: INFO (f)",
            "Follow (Space)",
            "Search (/)",
            "Clear (c)",
        ] {
            assert!(toolbar.contains(needle), "toolbar shows {needle:?}");
        }
        for action in [
            UiButtonAction::LogsCycleLevel,
            UiButtonAction::LogsTogglePause,
            UiButtonAction::LogsSearch,
            UiButtonAction::LogsClear,
        ] {
            assert_eq!(
                h.button_rect(action).y,
                1,
                "{action:?} sits on the toolbar row"
            );
        }

        // Level filter and pause from the toolbar.
        let all_rows = build_log_rows(&h.state, 100).entries;
        let level = h.button_rect(UiButtonAction::LogsCycleLevel);
        h.click(level.x + 1, level.y);
        assert_eq!(h.state.logs_min_level, logging::Level::Debug);
        assert!(build_log_rows(&h.state, 100).entries > all_rows);
        h.state.logs_min_level = logging::Level::Error;
        let errors = build_log_rows(&h.state, 100).entries;
        assert!(errors > 0 && errors < all_rows);
        h.state.logs_min_level = logging::Level::Info;
        h.key(KeyCode::Char(' '));
        assert!(h.state.logs_paused && !h.state.logs_follow);
        assert!(h.render(80, 24).contains("Paused (Space)"));
        h.key(KeyCode::Char(' '));
        assert!(!h.state.logs_paused && h.state.logs_follow);

        // Live search: typing narrows the view immediately and highlights matches.
        h.key(KeyCode::Char('/'));
        assert!(h.state.logs_search_active);
        h.type_text("BLOCK 1");
        let filtered = build_log_rows(&h.state, 100);
        assert!(filtered.entries > 0 && filtered.entries < all_rows);
        assert!(filtered.hits >= filtered.entries);
        let hit_style = style_search_hit();
        let highlighted: Vec<String> = filtered
            .rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .filter(|span| span.style == hit_style)
            .map(|span| span.content.to_string())
            .collect();
        assert!(!highlighted.is_empty());
        assert!(highlighted
            .iter()
            .all(|span| span.eq_ignore_ascii_case("block 1")));
        let text = h.render(120, 32);
        assert!(text.contains("Search / "));
        assert!(text.contains("hits"));
        h.type_text("zzz-no-such-line");
        assert_eq!(build_log_rows(&h.state, 100).entries, 0);
        assert!(h
            .render(120, 32)
            .contains("No log lines match the current search"));
        h.key(KeyCode::Esc);
        assert_eq!(h.state.logs_search, "");
        assert_eq!(build_log_rows(&h.state, 100).entries, all_rows);

        // Clear empties the in-process view.
        h.key(KeyCode::Char('c'));
        assert!(h.state.logs.is_empty());
        assert_eq!(build_log_rows(&h.state, 100).entries, 0);
        assert!(h.state.logs_follow && !h.state.logs_paused);

        // Attach mode: the same clear hides what the daemon keeps serving, and only newer
        // lines come back.
        let mut remote = Harness::new("logs-remote");
        remote.state.is_remote = true;
        populate(&mut remote.state, 0);
        remote.state.set_screen(Screen::Logs);
        let served = remote.state.remote_logs.clone();
        let newest = served.iter().map(|entry| entry.ts_ms).max().unwrap();
        assert!(build_log_rows(&remote.state, 100).entries > 0);
        let clear = {
            remote.render(120, 32);
            remote.button_rect(UiButtonAction::LogsClear)
        };
        remote.click(clear.x + 1, clear.y);
        assert!(remote.state.remote_logs.is_empty());
        assert_eq!(remote.state.remote_logs_cleared_ms, Some(newest));
        remote.state.set_remote_logs(served.clone());
        assert!(
            remote.state.remote_logs.is_empty(),
            "a re-poll of the same ring stays cleared"
        );
        let mut next_poll = served;
        next_poll.push(RemoteLogEntry {
            ts_ms: newest + 1_000,
            level: "INFO".to_string(),
            target: "fluxd::sync".to_string(),
            file: "sync.rs".to_string(),
            line: 1,
            msg: "fresh line after clear".to_string(),
        });
        remote.state.set_remote_logs(next_poll);
        assert_eq!(remote.state.remote_logs.len(), 1);
        assert!(remote.render(120, 32).contains("fresh line after clear"));
    }

    // --- theme, text metrics, toasts -------------------------------------------------------------

    #[test]
    fn color_mode_detection_degrades_gracefully_and_respects_no_color() {
        assert_eq!(
            detect_color_mode(None, Some("truecolor")),
            ColorMode::TrueColor
        );
        assert_eq!(detect_color_mode(None, Some("24bit")), ColorMode::TrueColor);
        assert_eq!(
            detect_color_mode(None, Some(" TrueColor ")),
            ColorMode::TrueColor
        );
        assert_eq!(detect_color_mode(None, None), ColorMode::Ansi256);
        assert_eq!(detect_color_mode(None, Some("")), ColorMode::Ansi256);
        assert_eq!(
            detect_color_mode(None, Some("256color")),
            ColorMode::Ansi256
        );
        assert_eq!(
            detect_color_mode(Some(""), Some("truecolor")),
            ColorMode::TrueColor
        );
        assert_eq!(
            detect_color_mode(Some("1"), Some("truecolor")),
            ColorMode::Mono
        );
        assert_eq!(detect_color_mode(Some("true"), None), ColorMode::Mono);

        set_color_mode(ColorMode::TrueColor);
        assert!(matches!(th().accent, Color::Rgb(82, 246, 198)));
        assert!(matches!(th().brand, Color::Rgb(46, 234, 166)));
        assert!(matches!(rgb(1, 2, 3), Color::Rgb(1, 2, 3)));
        set_color_mode(ColorMode::Ansi256);
        assert!(matches!(th().accent, Color::Indexed(_)));
        assert!(matches!(th().bg, Color::Indexed(_)));
        assert!(matches!(rgb(255, 255, 255), Color::Indexed(231)));
        assert!(matches!(rgb(0, 0, 0), Color::Indexed(16)));
        assert!(matches!(rgb(128, 128, 128), Color::Indexed(244)));
        set_color_mode(ColorMode::Mono);
        assert_eq!(th().accent, Color::Reset);
        assert_eq!(th().bg, Color::Reset);
        assert!(is_mono());

        // Without color the frame carries no color at all, only attributes.
        let mut h = Harness::new("mono");
        set_color_mode(ColorMode::Mono);
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state.help_open = true;
        let registry = PeerRegistry::default();
        let totals = NetTotals::default();
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut h.state, &registry, &totals))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        for y in 0..32 {
            for x in 0..120 {
                let cell = &buffer[(x, y)];
                assert_eq!(cell.fg, Color::Reset, "fg at {x},{y}");
                assert_eq!(cell.bg, Color::Reset, "bg at {x},{y}");
            }
        }
        set_color_mode(ColorMode::TrueColor);
    }

    #[test]
    fn text_metrics_and_pill_hit_boxes_use_display_width() {
        assert_eq!(text_width("abc"), 3);
        assert_eq!(text_width("日本"), 4);
        assert_eq!(text_width("◆ FLUX"), 6);
        assert_eq!(shorten("abcdef", 4), "abc…");
        assert_eq!(shorten("abc", 4), "abc");
        assert_eq!(shorten("日本語テキスト", 5), "日本…");
        assert!(text_width(&shorten("日本語テキスト", 6)) <= 6);
        assert_eq!(shorten_suffix("abcdef", 4), "…def");
        assert_eq!(shorten_middle("abcdefghij", 7), "abc…hij");
        assert_eq!(shorten_middle("abc", 7), "abc");
        assert_eq!(pad_right("日本", 6), "日本  ");
        assert_eq!(text_width(&pad_right("日本", 6)), 6);
        for max in 0..12 {
            assert!(text_width(&shorten("◆ ✓ 日本語 abc", max)) <= max);
            assert!(text_width(&shorten_suffix("◆ ✓ 日本語 abc", max)) <= max);
            assert!(text_width(&shorten_middle("◆ ✓ 日本語 abc", max)) <= max.max(1));
        }

        // A pill's hit-box is exactly as wide as what is painted, including wide glyphs.
        set_color_mode(ColorMode::TrueColor);
        let mut state = TuiState::new();
        let mut row = PillRow::new(Rect::new(4, 2, 40, 1));
        assert!(row.pill(
            &mut state,
            "日本 ✓",
            UiButtonAction::ToggleHelp,
            PillTone::Normal
        ));
        assert!(row.pill(
            &mut state,
            "Next",
            UiButtonAction::ToggleSetup,
            PillTone::Active
        ));
        let first = state.hit.buttons[0].rect;
        let second = state.hit.buttons[1].rect;
        assert_eq!(first, Rect::new(4, 2, 8, 1), "\" 日本 ✓ \" is eight cells");
        assert_eq!(second.x, first.right() + 1, "one-cell gap between pills");
        assert_eq!(second.width, 6);
        let line = row.line();
        assert_eq!(line.width(), usize::from(second.right() - 4) + 1);
        // A pill that does not fit is neither drawn nor clickable.
        let mut narrow = PillRow::new(Rect::new(0, 0, 5, 1));
        assert!(!narrow.pill(
            &mut state,
            "Too long",
            UiButtonAction::PromptQuit,
            PillTone::Normal
        ));
        assert_eq!(state.hit.buttons.len(), 2);
        assert_eq!(narrow.line().width(), 0);
        assert_eq!(pills_width(["ab", "日本"]), 5 + 7);
    }

    #[test]
    fn toasts_expire_after_four_seconds_and_mirror_status_messages() {
        assert_eq!(TOAST_TTL, Duration::from_secs(4));
        let mut h = Harness::new("toasts");
        h.state.toast(ToastTone::Info, "Hello there");
        h.state.toast(ToastTone::Info, "Hello there");
        assert_eq!(h.state.toasts.len(), 1, "identical toasts coalesce");
        assert!(!h.state.expire_toasts());
        let deadline = h.state.next_toast_deadline().expect("deadline");
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(remaining > Duration::from_secs(3) && remaining <= TOAST_TTL);
        let text = h.render(120, 32);
        assert!(text.contains("Hello there"));
        let clicks_before = h.state.hit.buttons.len();
        h.state.toasts.clear();
        h.render(120, 32);
        assert_eq!(
            h.state.hit.buttons.len(),
            clicks_before,
            "toasts never register hit-boxes"
        );

        // An expired toast is dropped on the next housekeeping tick.
        h.state.toast(ToastTone::Warning, "Soon gone");
        if let Some(toast) = h.state.toasts.back_mut() {
            toast.expires_at = Instant::now() - Duration::from_millis(1);
        }
        assert!(tick_housekeeping(&mut h.state));
        assert!(h.state.toasts.is_empty());
        assert!(!h.render(120, 32).contains("Soon gone"));

        // Wallet and setup status lines surface as toasts exactly once.
        h.state.wallet_status = Some("Invalid destination address".to_string());
        h.state.sync_status_toasts();
        h.state.sync_status_toasts();
        assert_eq!(h.state.toasts.len(), 1);
        assert_eq!(h.state.toasts[0].tone, ToastTone::Error);
        assert_eq!(classify_status_tone("✓ Swept 1 FLUX"), ToastTone::Success);
        assert_eq!(
            classify_status_tone("Syncing with relay..."),
            ToastTone::Info
        );
        while h.state.toasts.len() < TOAST_MAX_VISIBLE * 4 {
            let index = h.state.toasts.len();
            h.state.toast(ToastTone::Info, format!("toast {index}"));
            if h.state.toasts.len() == TOAST_MAX_VISIBLE * 2 {
                break;
            }
        }
        h.state.toast(ToastTone::Info, "one more");
        assert!(
            h.state.toasts.len() <= TOAST_MAX_VISIBLE * 2,
            "the queue is bounded"
        );
    }

    #[test]
    fn help_overlay_is_a_scrollable_two_column_reference() {
        let mut h = Harness::new("help");
        populate(&mut h.state, 0);
        h.key(KeyCode::Char('?'));
        assert_eq!(h.state.layer(), Layer::Help);

        // Two columns at 80x24: sections from both halves share the first screen.
        let text = h.render(80, 24);
        assert!(text.contains("Help · Keys & Mouse"));
        assert!(text.contains("Global"));
        let (left, right) = help_columns();
        let heading = |cells: &[HelpCell]| match cells.first() {
            Some(HelpCell::Heading(title)) => *title,
            _ => panic!("each column starts with a heading"),
        };
        assert!(
            left.len().abs_diff(right.len()) <= 14,
            "columns are balanced"
        );
        let top_row = text
            .lines()
            .find(|line| line.contains(heading(&left)))
            .expect("left heading row");
        assert!(
            top_row.contains(heading(&right)),
            "both columns start on the same row"
        );

        // It scrolls to the very end and clamps there.
        assert_eq!(h.state.help_scroll, 0);
        h.key(KeyCode::End);
        let text = h.render(80, 24);
        let max = h.state.help_scroll;
        assert!(max > 0, "the reference is taller than an 80x24 modal");
        assert!(text.contains("Wheel"), "the last section is reachable");
        h.key(KeyCode::PageDown);
        h.render(80, 24);
        assert_eq!(h.state.help_scroll, max, "scroll clamps at the end");
        h.key(KeyCode::Home);
        h.render(80, 24);
        assert_eq!(h.state.help_scroll, 0);
        let modal = h.state.hit.modal.expect("modal");
        h.mouse(MouseEventKind::ScrollDown, modal.x + 5, modal.y + 4);
        assert_eq!(h.state.help_scroll, MOUSE_WHEEL_STEP.min(max));

        // Every documented section is present in the content, and it closes with `?` or Esc.
        let all: String = HELP_SECTIONS
            .iter()
            .map(|(title, _)| *title)
            .collect::<Vec<_>>()
            .join("|");
        for section in [
            "Global",
            "Modals & Input",
            "Logs",
            "Wallet",
            "Setup Wizard",
            "Mouse",
        ] {
            assert!(all.contains(section));
        }
        h.key(KeyCode::Char('?'));
        assert_eq!(h.state.layer(), Layer::Base);
        h.key(KeyCode::F(1));
        assert_eq!(h.state.layer(), Layer::Help);
        h.key(KeyCode::Esc);
        assert_eq!(h.state.layer(), Layer::Base);
        assert!(!h.shutdown_requested() && !h.state.quit_confirm_active());
    }

    #[test]
    fn wallet_tables_page_scroll_and_register_precise_row_hit_boxes() {
        let mut h = Harness::new("wallet-tables");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        let total = h.state.wallet_visible_indices().len();
        assert_eq!(total, 24);

        for (width, height) in [(80u16, 24u16), (160, 48)] {
            h.state.wallet_pane = WalletPane::Addresses;
            h.state.wallet_selected_address = 0;
            h.render(width, height);
            let view = h.state.wallet_view_rows;
            assert!(view >= 1 && view < total, "the address list scrolls");

            // PgDn / PgUp / End / Home move the selection and keep it on screen.
            h.key(KeyCode::PageDown);
            assert_eq!(
                h.state.wallet_selected_address,
                (view.max(2) - 1).min(total - 1)
            );
            h.key(KeyCode::End);
            assert_eq!(h.state.wallet_selected_address, total - 1);
            let text = h.render(width, height);
            assert!(
                text.contains(&sample_address(total - 1)[..10]),
                "the last address is scrolled into view"
            );
            h.key(KeyCode::PageUp);
            assert!(h.state.wallet_selected_address < total - 1);
            h.key(KeyCode::Home);
            assert_eq!(h.state.wallet_selected_address, 0);

            // Each visible row has a one-row hit-box spanning the list, at the row it is drawn.
            let text = h.render(width, height);
            let lines: Vec<&str> = text.lines().collect();
            let mut rows = 0;
            for button in &h.state.hit.buttons {
                if let UiButtonAction::WalletSelectAddress(index) = button.action {
                    rows += 1;
                    assert_eq!(button.rect.height, 1);
                    let painted = lines[usize::from(button.rect.y)];
                    assert!(
                        painted.contains(&sample_address(index)[..8]),
                        "hit-box for address {index} sits on its own row"
                    );
                }
            }
            assert_eq!(rows, view.min(total));

            // The wheel moves the selection of the list under the pointer.
            let (zone, _) = *h
                .state
                .hit
                .scroll_zones
                .iter()
                .find(|(_, target)| *target == ScrollTarget::WalletAddresses)
                .expect("address wheel zone");
            h.mouse(MouseEventKind::ScrollDown, zone.x + 2, zone.y + 1);
            assert_eq!(h.state.wallet_selected_address, 1);

            // `T` moves focus to the transaction table, which pages the same way.
            h.key(KeyCode::Char('T'));
            assert_eq!(h.state.wallet_pane, WalletPane::Transactions);
            h.render(width, height);
            h.key(KeyCode::End);
            assert_eq!(h.state.wallet_tx_selected, 11);
            h.key(KeyCode::Home);
            assert_eq!(h.state.wallet_tx_selected, 0);
            h.key(KeyCode::Down);
            assert_eq!(h.state.wallet_tx_selected, 1);
            assert_eq!(
                h.state.wallet_selected_address, 1,
                "address selection is untouched"
            );
            h.key(KeyCode::Char('T'));
            assert_eq!(h.state.wallet_pane, WalletPane::Addresses);
        }

        // Vault and 2-of-2 lists scroll with the same keys.
        h.state.ssp_vault = Some({
            let mut vault = paired_ssp_vault();
            vault.next_receive_index = 30;
            vault
        });
        h.state.wallet_mode = WalletMode::SspMultisig;
        h.render(80, 24);
        h.key(KeyCode::End);
        assert_eq!(h.state.ssp_selected_addr, 29);
        h.key(KeyCode::PageUp);
        assert!(h.state.ssp_selected_addr < 29);
        h.key(KeyCode::Home);
        assert_eq!(h.state.ssp_selected_addr, 0);
        assert!(h
            .state
            .hit
            .scroll_zones
            .iter()
            .any(|(_, target)| *target == ScrollTarget::SspAddresses));
    }

    #[test]
    fn narrow_terminals_keep_peers_fluxnode_and_tor_guidance_readable() {
        // Onion addresses keep their `.onion:port` suffix when shortened.
        let onion = format!("{}.onion:16125", "a".repeat(56));
        for max in [21usize, 28, 40] {
            let short = shorten_onion(&onion, max);
            assert!(text_width(&short) <= max, "{short} exceeds {max} cells");
            assert!(short.ends_with(".onion:16125"), "{short}");
            assert!(short.contains('…'));
        }
        assert_eq!(shorten_onion(&onion, 80), onion);
        assert!(text_width(&shorten_onion(&onion, 10)) <= 10);

        let mut h = Harness::new("narrow-layouts").with_setup();
        populate(&mut h.state, 0);

        // Peers at 80 columns: the client string and the onion suffix are both unclipped.
        h.state.set_screen(Screen::Peers);
        h.state.is_remote = true;
        let text = h.render(80, 24);
        assert!(
            text.contains("/FluxdRust:0.1.0/"),
            "client column is clipped"
        );
        assert!(text.contains(".onion:16125"), "onion suffix is clipped");
        h.state.is_remote = false;

        // FluxNode at 80x24 and 120x32: every activation directive stays on screen.
        h.state.set_screen(Screen::Fluxnode);
        for (width, height) in [(80u16, 24u16), (120, 32), (160, 48)] {
            let text = h.render(width, height);
            for directive in [
                "fluxnode=1",
                "fluxnodeprivkey=<WIF>",
                "fluxnodeoutpoint=<TXID>",
                "fluxnodeindex=<N>",
                "ponminter=1",
            ] {
                assert!(
                    text.contains(directive),
                    "{directive} missing from the activation guide at {width}x{height}"
                );
            }
        }

        // Setup at 80x24: Tor readiness and an install command are shown in full.
        h.state.setup_open = true;
        if let Some(setup) = h.state.setup.as_mut() {
            setup.tor_probe = TorProbe::Unreachable;
        }
        let text = h.render(80, 24);
        assert!(text.contains("No Tor SOCKS5 on 127.0.0.1:9050 / 9150"));
        assert!(text.contains("Install & start Tor:"));
        assert!(
            ["pacman -S tor", "apt install tor", "brew install tor"]
                .iter()
                .any(|command| text.contains(command)),
            "an install command should be visible"
        );
        // The wizard controls below the hint are still reachable.
        for action in [UiButtonAction::SetupRegenAuth, UiButtonAction::SetupWrite] {
            let rect = h.button_rect(action);
            assert!(
                rect.width > 0 && rect.right() <= 80 && rect.bottom() <= 24,
                "{action:?} pill is off screen"
            );
        }
    }

    #[test]
    fn phase3_review_security_and_isolation_invariants() {
        // 1. Setup delete_guard refuses descendants of the active data dir and symlinks, and
        //    non-UTF-8 flux.conf refuses overwrite without wiping operator settings.
        let mut h = Harness::new("p3-sec").with_setup();
        let nested_db = h.data_dir.join("db");
        fs::create_dir_all(&nested_db).unwrap();
        let setup = h.state.setup.as_mut().unwrap();
        assert!(
            setup.delete_guard(&nested_db).is_err(),
            "descendant inside active data dir must be refused"
        );
        #[cfg(unix)]
        {
            let link_path = h.root.join("data-symlink");
            std::os::unix::fs::symlink(&nested_db, &link_path).unwrap();
            assert!(
                setup.delete_guard(&link_path).is_err(),
                "symlink directory must be refused"
            );
            setup.refresh_data_sets();
            assert!(
                !setup
                    .data_sets
                    .iter()
                    .any(|p| p == &link_path || p.file_name() == link_path.file_name()),
                "discovery must ignore symlink candidates"
            );
        }
        // Explicit --conf path is preserved across refresh_data_sets, and non-UTF-8 fails closed.
        let custom_conf = h.root.join("custom-flux.conf");
        fs::write(&custom_conf, [0xffu8, 0xfe, 0xfd]).unwrap();
        let mut custom_setup =
            SetupWizard::new(h.data_dir.clone(), custom_conf.clone(), Network::Mainnet, 0);
        assert_eq!(custom_setup.conf_path, custom_conf);
        assert!(
            custom_setup.write_config().is_err(),
            "non-UTF-8 flux.conf must abort write rather than silently wiping settings"
        );
        assert_eq!(fs::read(&custom_conf).unwrap(), vec![0xffu8, 0xfe, 0xfd]);

        // 2. Typed delete confirmation isolates pointer/wheel events on the dataset list.
        let sibling = h.root.join("data-sibling");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("flux.conf"), "mainnet=1\n").unwrap();
        let canonical_sibling = fs::canonicalize(&sibling).unwrap();
        h.state.setup_open = true;
        {
            let setup = h.state.setup.as_mut().unwrap();
            setup.refresh_data_sets();
            let sib_idx = setup
                .data_sets
                .iter()
                .position(|p| p == &canonical_sibling)
                .expect("sibling listed");
            setup.data_set_index = sib_idx;
            setup.request_delete_selected();
            assert!(setup.delete_confirm.is_some());
        }
        h.render(120, 32);
        assert!(
            h.state.hit.scroll_zones.is_empty(),
            "delete confirmation must disable SetupDataSets wheel zone"
        );
        assert!(
            !h.state
                .hit
                .buttons
                .iter()
                .any(|b| matches!(b.action, UiButtonAction::SetupSelectDataSet(_))),
            "delete confirmation must disable dataset row clicks"
        );
        h.state.setup_open = false;

        // 3. Sealed PQ seed modal never displays `enc:v1:...` ciphertext as raw hex.
        let mut sealed_store = crate::pq_vault::PqVaultStore::generate_new().unwrap();
        sealed_store.master_seed_hex = "enc:v1:deadbeefciphertext".to_string();
        h.state.pq_vault = Some(sealed_store);
        h.state.wallet_modal = Some(WalletModal::PqSeed);
        h.state.pq_seed_revealed = true;
        let rendered_seed = h.render(120, 32);
        assert!(
            !rendered_seed.contains("enc:v1:deadbeefciphertext"),
            "sealed PQ ciphertext must never be displayed as backup hex"
        );
        assert!(rendered_seed.contains("Wallet is locked"));
        h.state.wallet_modal = None;
        h.state.pq_seed_revealed = false;

        // 4. Tiny terminal clears pq_sweep_review_visible so `y` refuses blind broadcast.
        h.state.wallet_modal = Some(WalletModal::PqSweep);
        h.state.pq_sweep_form.stage = PqSweepStage::Review;
        h.render(120, 32);
        assert!(h.state.pq_sweep_review_visible);
        h.render(30, 8);
        assert!(
            !h.state.pq_sweep_review_visible,
            "tiny terminal must clear review visibility flag"
        );
        pq_sweep_confirm(&mut h.state, None);
        assert!(h
            .state
            .wallet_status
            .as_deref()
            .unwrap_or("")
            .contains("Review screen is not visible"));
        h.state.wallet_modal = None;

        // 5. Same-millisecond remote log clear preserves a genuinely new log in the same ms.
        h.state.is_remote = true;
        let same_ms = 1_700_000_000_123u64;
        let first = RemoteLogEntry {
            ts_ms: same_ms,
            level: "INFO".to_string(),
            target: "fluxd::sync".to_string(),
            file: "main.rs".to_string(),
            line: 1,
            msg: "old line".to_string(),
        };
        let second = RemoteLogEntry {
            ts_ms: same_ms,
            level: "INFO".to_string(),
            target: "fluxd::sync".to_string(),
            file: "main.rs".to_string(),
            line: 2,
            msg: "new line same ms".to_string(),
        };
        h.state.set_remote_logs(vec![first.clone()]);
        h.state.clear_logs();
        h.state.set_remote_logs(vec![first, second]);
        assert_eq!(h.state.remote_logs.len(), 1);
        assert_eq!(h.state.remote_logs[0].msg, "new line same ms");

        // 6. Exact relay attribution never misclassifies lookalike custom URLs as public.
        assert!(is_public_ssp_relay("https://relay.sspwallet.io"));
        assert!(is_public_ssp_relay("https://relay.sspwallet.io/"));
        assert!(!is_public_ssp_relay(
            "https://evil.example/relay.sspwallet.io"
        ));
        assert_eq!(
            ssp_relay_kind_label("https://evil.example/relay.sspwallet.io"),
            "custom relay"
        );

        // 7. Proxy reported in StatsSnapshot blocks clearnet SSP relay poll even without P2P_PROXY.
        h.state.is_remote = false;
        h.state.ssp_vault = Some(paired_ssp_vault());
        h.state.last_snapshot = Some(StatsSnapshot {
            proxy: Some("127.0.0.1:9050".to_string()),
            ..Default::default()
        });
        spawn_ssp_sync_poll(&mut h.state, false);
        assert!(
            !h.state.ssp_poll_inflight,
            "public relay poll must be blocked when StatsSnapshot reports an active proxy"
        );
        assert!(h
            .state
            .wallet_status
            .as_deref()
            .unwrap_or("")
            .contains("disabled"));

        // 8. Tor/proxy mode disables clearnet browser launching in explorer_feedback, and
        //    sanitize_log_message strips ANSI/OSC/C1/BiDi escape sequences.
        h.state.toasts.clear();
        explorer_feedback(&mut h.state, "https://explorer.runonflux.io/tx/deadbeef");
        let last_toast = h.state.toasts.back().expect("toast expected");
        assert_eq!(last_toast.tone, ToastTone::Warning);
        assert!(last_toast.text.contains("Tor/proxy mode"));

        let cleaned = sanitize_log_message("peer \x1b[31mred\u{202E}bidi\u{009B}2J\nline2");
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains('\u{202E}'));
        assert!(!cleaned.contains('\u{009B}'));
        assert!(cleaned.contains("\\nline2"));
    }

    #[test]
    fn peers_view_displays_bip324_v2_indicator_and_session_id() {
        let mut h = Harness::new("bip324-peers-view");
        h.state.set_screen(Screen::Peers);
        h.state.is_remote = false;

        let registry =
            PeerRegistry::new_with_services(crate::p2p::NODE_NETWORK | crate::p2p::NODE_P2P_V2);
        let totals = NetTotals::default();
        let v2_addr: std::net::SocketAddr = "203.0.113.99:16125".parse().expect("v2 addr");
        let v2_id = registry.register(v2_addr, PeerKind::Relay);
        registry.update_version(
            v2_id,
            170_021,
            crate::p2p::NODE_NETWORK | crate::p2p::NODE_P2P_V2,
            "/FluxdRust:0.1.0/".to_string(),
            2_200_000,
        );
        registry.update_transport(
            v2_id,
            TransportVersion::V2,
            Some("a1b2c3d4e5f60718".to_string()),
        );
        let v1_addr: std::net::SocketAddr = "198.51.100.12:16125".parse().expect("v1 addr");
        let v1_id = registry.register(v1_addr, PeerKind::Header);
        registry.update_version(
            v1_id,
            170_021,
            crate::p2p::NODE_NETWORK,
            "/MagicBean:9.1.0/".to_string(),
            2_199_990,
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, &mut h.state, &registry, &totals))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..30 {
            for x in 0..120 {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(
            text.contains("1 v2"),
            "summary bar missing v2 count:\n{text}"
        );
        assert!(
            text.contains("out v2"),
            "peer row missing v2 badge:\n{text}"
        );
        assert!(
            text.contains("v2 (a1b2c3d4e5f60718)"),
            "detail footer missing v2 session_id:\n{text}"
        );
    }

    #[test]
    fn wallet_coin_control_renders_badges_and_handles_lock_select_and_confirm_modal() {
        use crate::coin_control::{
            CollateralTier, CUMULUS_COLLATERAL_ZAT, NIMBUS_COLLATERAL_ZAT, STRATUS_COLLATERAL_ZAT,
        };
        use fluxd_fluxnode::storage::FluxnodeStatus;

        let mut h = Harness::new("wallet-coin-control");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state.wallet_mode = WalletMode::Standard;
        h.state.wallet_auto_lock_collaterals = true;
        h.state.wallet_utxos = vec![
            WalletUtxoDisplayRow {
                outpoint: OutPoint {
                    hash: [0x11; 32],
                    index: 0,
                },
                address: sample_address(1),
                value_zat: CUMULUS_COLLATERAL_ZAT,
                confirmations: 240,
                is_coinbase: false,
                spendable_keys: true,
                collateral_kind: Some(CollateralKind::ActiveFluxNodeCollateral {
                    tier: Some(CollateralTier::Cumulus),
                    status: FluxnodeStatus::Confirmed,
                }),
                lock_reason: Some(LockReason::ActiveFluxNodeCollateral {
                    tier: Some(CollateralTier::Cumulus),
                    status: FluxnodeStatus::Confirmed,
                }),
            },
            WalletUtxoDisplayRow {
                outpoint: OutPoint {
                    hash: [0x22; 32],
                    index: 0,
                },
                address: sample_address(2),
                value_zat: NIMBUS_COLLATERAL_ZAT,
                confirmations: 80,
                is_coinbase: false,
                spendable_keys: true,
                collateral_kind: Some(CollateralKind::ExactTierAmountCollateral {
                    tier: CollateralTier::Nimbus,
                }),
                lock_reason: Some(LockReason::ExactTierAmountCollateral {
                    tier: CollateralTier::Nimbus,
                }),
            },
            WalletUtxoDisplayRow {
                outpoint: OutPoint {
                    hash: [0x33; 32],
                    index: 0,
                },
                address: sample_address(3),
                value_zat: STRATUS_COLLATERAL_ZAT,
                confirmations: 12,
                is_coinbase: false,
                spendable_keys: true,
                collateral_kind: Some(CollateralKind::ExactTierAmountCollateral {
                    tier: CollateralTier::Stratus,
                }),
                lock_reason: Some(LockReason::ExactTierAmountCollateral {
                    tier: CollateralTier::Stratus,
                }),
            },
            WalletUtxoDisplayRow {
                outpoint: OutPoint {
                    hash: [0x44; 32],
                    index: 1,
                },
                address: sample_address(4),
                value_zat: 500, // dust
                confirmations: 5,
                is_coinbase: false,
                spendable_keys: true,
                collateral_kind: None,
                lock_reason: None,
            },
            WalletUtxoDisplayRow {
                outpoint: OutPoint {
                    hash: [0x55; 32],
                    index: 0,
                },
                address: sample_address(5),
                value_zat: 25 * fluxd_consensus::money::COIN,
                confirmations: 10,
                is_coinbase: false,
                spendable_keys: true,
                collateral_kind: None,
                lock_reason: None,
            },
        ];
        h.state.recompute_wallet_utxo_health();

        // Press `u` to open the UTXOs / Coin Control view.
        h.key(KeyCode::Char('u'));
        assert!(h.state.wallet_coin_control_open);

        // Render across narrow, standard, and wide breakpoints and verify header meter + badges.
        for (width, height) in [(80u16, 24u16), (120, 32), (160, 48)] {
            let text = h.render(width, height);
            assert!(
                text.contains("Spendable") && text.contains("Locked/Collateral"),
                "header meter missing at {width}x{height}:\n{text}"
            );
            assert!(
                text.contains("Dust UTXOs"),
                "dust meter missing at {width}x{height}:\n{text}"
            );
            assert!(
                text.contains("Auto-Lock Collaterals: ON"),
                "auto-lock indicator missing at {width}x{height}:\n{text}"
            );
            for badge in ["[CUMULUS]", "[NIMBUS]", "[STRATUS]", "[LOCKED]"] {
                assert!(
                    text.contains(badge),
                    "badge {badge} missing at {width}x{height}:\n{text}"
                );
            }
        }

        // Trying to select a locked FluxNode collateral with `x` is refused.
        assert_eq!(h.state.wallet_utxo_selected, 0);
        h.key(KeyCode::Char('x'));
        assert!(h.state.wallet_selected_inputs.is_empty());

        // Pressing Space on a FluxNode collateral opens the confirmation modal rather than unlocking immediately.
        h.key(KeyCode::Char(' '));
        assert_eq!(
            h.state.wallet_modal,
            Some(WalletModal::ConfirmCollateralUnlock)
        );
        assert!(h.state.wallet_utxos[0].lock_reason.is_some());
        let modal_text = h.render(100, 28);
        assert!(modal_text.contains("Unlock FluxNode Collateral?"));
        assert!(modal_text.contains("[CUMULUS]"));

        // Pressing `n` or `Esc` cancels and preserves the lock (modal isolation).
        h.key(KeyCode::Char('n'));
        assert_eq!(h.state.wallet_modal, None);
        assert!(h.state.wallet_utxos[0].lock_reason.is_some());

        // Pressing Space again and confirming with `y` unlocks the collateral.
        h.key(KeyCode::Char(' '));
        assert_eq!(
            h.state.wallet_modal,
            Some(WalletModal::ConfirmCollateralUnlock)
        );
        h.key(KeyCode::Char('y'));
        assert_eq!(h.state.wallet_modal, None);
        assert!(h.state.wallet_utxos[0].lock_reason.is_none());

        // Move down to the regular spendable 25 FLUX UTXO (index 4), select with `x`, then lock with `Space`.
        h.key(KeyCode::End);
        assert_eq!(h.state.wallet_utxo_selected, 4);
        h.key(KeyCode::Char('x'));
        assert_eq!(h.state.wallet_selected_inputs.len(), 1);
        let selected_render = h.render(100, 28);
        assert!(selected_render.contains("[SELECTED]"));

        // Opening Send modal (`S`) displays manual coin control selection summary.
        h.key(KeyCode::Char('S'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::Send));
        let send_modal_text = h.render(100, 28);
        assert!(send_modal_text.contains("Manual Coin Control"));
        h.key(KeyCode::Esc);
        assert_eq!(h.state.wallet_modal, None);

        // Locking the selected regular UTXO with `Space` locks it immediately and clears its selection.
        h.key(KeyCode::Char(' '));
        assert!(h.state.wallet_utxos[4].lock_reason.is_some());
        assert!(h.state.wallet_selected_inputs.is_empty());

        // Unlocking a regular (non-collateral) UTXO with `Space` unlocks immediately without collateral modal.
        h.key(KeyCode::Char(' '));
        assert_eq!(h.state.wallet_modal, None);
        assert!(h.state.wallet_utxos[4].lock_reason.is_none());

        // `A` toggles Auto-Lock Collaterals OFF and reflects immediately in the header.
        h.key(KeyCode::Char('A'));
        assert!(!h.state.wallet_auto_lock_collaterals);
        let off_render = h.render(100, 28);
        assert!(off_render.contains("Auto-Lock Collaterals: OFF"));

        // Pressing `u` closes Coin Control view and returns to normal Addresses/Transactions view.
        h.key(KeyCode::Char('u'));
        assert!(!h.state.wallet_coin_control_open);
    }

    #[test]
    fn monitor_kpi_tiles_hover_and_direct_sort_pills_drive_mouse_first_navigation() {
        let mut h = Harness::new("mouse-first-emerald");
        populate(&mut h.state, 0);
        set_color_mode(ColorMode::TrueColor);

        // Monitor renders all four clickable emerald KPI tiles when height >= 26.
        let text = h.render(160, 44);
        for title in ["PoN Pulse", "Network Mesh", "Mempool", "Footprint"] {
            assert!(
                text.contains(title),
                "Monitor should render KPI tile {title}"
            );
        }

        // Hovering and clicking the Network Mesh KPI tile switches directly to Peers.
        let peers_tile = h
            .state
            .hit
            .buttons
            .iter()
            .find(|b| {
                b.action == UiButtonAction::Screen(Screen::Peers)
                    && b.rect.y > 0
                    && b.rect.height >= 4
            })
            .expect("Network Mesh KPI tile hit-box")
            .rect;
        assert!(h.state.update_hover(peers_tile.x + 2, peers_tile.y + 1));
        assert_eq!(
            h.state.hovered_button,
            Some(UiButtonAction::Screen(Screen::Peers))
        );
        assert!(h
            .state
            .is_hovered(peers_tile, UiButtonAction::Screen(Screen::Peers)));
        let header_peers_tab = h
            .state
            .hit
            .buttons
            .iter()
            .find(|b| b.action == UiButtonAction::Screen(Screen::Peers) && b.rect.y == 0)
            .expect("header Peers tab")
            .rect;
        assert!(
            !h.state
                .is_hovered(header_peers_tab, UiButtonAction::Screen(Screen::Peers)),
            "hovering a KPI tile must not falsely highlight a header tab sharing the same action"
        );
        h.click(peers_tile.x + 2, peers_tile.y + 1);
        assert_eq!(h.state.screen, Screen::Peers);

        // Direct sort pills on Peers select and toggle sort order on single click.
        h.render(160, 44);
        let client_pill = h.button_rect(UiButtonAction::PeersSetSort(PeerSort::Client));
        h.click(client_pill.x + 1, client_pill.y);
        assert_eq!(h.state.peers_sort, PeerSort::Client);
        let dir_before = h.state.peers_sort_desc;
        h.render(160, 44);
        let client_pill = h.button_rect(UiButtonAction::PeersSetSort(PeerSort::Client));
        h.click(client_pill.x + 1, client_pill.y);
        assert_eq!(h.state.peers_sort_desc, !dir_before);

        // Direct sort pills on Mempool select and reverse cleanly.
        h.state.set_screen(Screen::Mempool);
        h.render(160, 44);
        let size_pill = h.button_rect(UiButtonAction::PoolSetSort(PoolSort::Size));
        h.click(size_pill.x + 1, size_pill.y);
        assert_eq!(h.state.pool_sort, PoolSort::Size);
        let pool_desc = h.state.pool_sort_desc;
        h.render(160, 44);
        let size_pill = h.button_rect(UiButtonAction::PoolSetSort(PoolSort::Size));
        h.click(size_pill.x + 1, size_pill.y);
        assert_eq!(h.state.pool_sort_desc, !pool_desc);
    }

    #[test]
    fn setup_wizard_persists_tor_listen_and_block_filter_index_toggles() {
        let mut h = Harness::new("setup-torlisten-filters");
        let conf = h.state.data_dir.join("flux.conf");
        fs::write(&conf, "# custom comment\nmaxconnections=64\n").expect("seed flux.conf");

        h.state.setup = Some(SetupWizard::new(
            h.state.data_dir.clone(),
            conf.clone(),
            Network::Mainnet,
            4096,
        ));
        h.state.toggle_setup();
        assert!(h.state.setup_open);
        let setup = h.state.setup.as_ref().expect("setup loaded");
        assert!(!setup.tor_listen_enabled);
        assert!(!setup.block_filter_index_enabled);

        // Toggle Tor Hidden Service (`o`) and BIP 157/158 Block Filters (`f`) and write flux.conf (`w`).
        h.key(KeyCode::Char('o'));
        h.key(KeyCode::Char('f'));
        {
            let setup = h.state.setup.as_ref().expect("setup toggled");
            assert!(setup.tor_listen_enabled);
            assert!(setup.block_filter_index_enabled);
        }
        let wizard_frame = h.render(120, 36);
        assert!(wizard_frame.contains("Tor Onion"));
        assert!(wizard_frame.contains("Filters"));

        h.key(KeyCode::Char('w'));
        let written = fs::read_to_string(&conf).expect("read flux.conf");
        assert!(
            written.contains("torlisten=1"),
            "expected torlisten=1:\n{written}"
        );
        assert!(
            written.contains("blockfilterindex=1"),
            "expected blockfilterindex=1:\n{written}"
        );
        assert!(written.contains("# custom comment"));
        assert!(written.contains("maxconnections=64"));

        // Reopen Setup Wizard from disk and confirm both toggles reload as enabled.
        h.state.setup = Some(SetupWizard::new(
            h.state.data_dir.clone(),
            conf.clone(),
            Network::Mainnet,
            4096,
        ));
        let reloaded = h.state.setup.as_ref().expect("reloaded setup");
        assert!(reloaded.tor_listen_enabled);
        assert!(reloaded.block_filter_index_enabled);

        // Toggle both back off and verify lines are removed cleanly.
        h.key(KeyCode::Char('o'));
        h.key(KeyCode::Char('f'));
        h.key(KeyCode::Char('w'));
        let written_off = fs::read_to_string(&conf).expect("read flux.conf after off");
        assert!(!written_off.contains("torlisten="));
        assert!(!written_off.contains("blockfilterindex="));
        assert!(written_off.contains("maxconnections=64"));
    }

    #[test]
    fn tui_renders_redacted_onion_toggle_assumeutxo_and_local_services() {
        let mut h = Harness::new("nextgen-rail-db-stats");
        populate(&mut h.state, 0);
        let onion = "abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx.onion:16125";
        if let Some(snap) = h.state.last_snapshot.as_mut() {
            snap.proxy = Some("127.0.0.1:9050".to_string());
            snap.local_onion = Some(onion.to_string());
            snap.assumeutxo_verified = Some(false);
            snap.assumeutxo_progress = Some(0.42);
            snap.assumeutxo_mismatch = false;
            snap.block_filter_index_enabled = true;
            snap.block_filter_index_height = Some(2_100_000);
            snap.electrum_enabled = true;
            snap.electrum_addr = Some("127.0.0.1:50001".to_string());
            snap.esplora_enabled = true;
            snap.esplora_addr = Some("127.0.0.1:3000".to_string());
            snap.dashboard_addr = Some("127.0.0.1:18080".to_string());
        }
        h.state.advanced = true;

        // Monitor + Rail shows redacted onion by default, AssumeUTXO progress, Services, and Explorer pill.
        let frame_hidden = h.render(160, 44);
        assert!(frame_hidden.contains("abcdef…uvwx.onion"));
        assert!(!frame_hidden.contains("ghijklmn"));
        assert!(frame_hidden.contains("42.0%"));
        assert!(frame_hidden.contains("Explorer"));
        assert!(frame_hidden.contains("Electrum"));

        // Clicking Show reveals full onion; clicking Hide redacts again.
        let toggle_rect = h.button_rect(UiButtonAction::ToggleOnionReveal);
        h.click(toggle_rect.x + 1, toggle_rect.y);
        assert!(h.state.onion_revealed);
        let frame_shown = h.render(160, 44);
        assert!(frame_shown.contains("Hide"));
        let toggle_rect = h.button_rect(UiButtonAction::ToggleOnionReveal);
        h.click(toggle_rect.x + 1, toggle_rect.y);
        assert!(!h.state.onion_revealed);

        // Fail-closed AssumeUTXO mismatch renders prominent crimson alert on Monitor & DB.
        if let Some(snap) = h.state.last_snapshot.as_mut() {
            snap.assumeutxo_mismatch = true;
        }
        let mismatch_frame = h.render(160, 44);
        assert!(mismatch_frame.contains("ASSUMEUTXO MISMATCH"));

        h.state.set_screen(Screen::Db);
        let db_frame = h.render(160, 44);
        assert!(db_frame.contains("BIP 157/158"));
        assert!(db_frame.contains("MISMATCH"));

        // Stats screen shows Electrum/Esplora/BIP157 status and clickable loopback Explorer pill.
        h.state.set_screen(Screen::Stats);
        let stats_frame = h.render(160, 44);
        assert!(stats_frame.contains("127.0.0.1:50001"));
        assert!(stats_frame.contains("127.0.0.1:3000"));
        assert!(stats_frame.contains("BIP157 #2,100,000"));
        assert!(stats_frame.contains("↗ Open http://127.0.0.1:18080/"));

        // Non-loopback dashboard bind must NOT register an Explorer quick-launch URL.
        if let Some(snap) = h.state.last_snapshot.as_mut() {
            snap.dashboard_addr = Some("0.0.0.0:18080".to_string());
        }
        assert_eq!(h.state.local_explorer_url(), None);
        let stats_non_loopback = h.render(160, 44);
        assert!(!stats_non_loopback.contains("↗ Open http://0.0.0.0:18080/"));
    }

    #[test]
    fn tui_pq_timelock_view_shows_countdown_expired_warning_and_alarms() {
        let mut h = Harness::new("pq-timelock-view");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::PqVault);
        h.state.pq_timelock_open = true;
        let sample_alert = crate::pq_timelock::PqVaultSpendAlert {
            vault_address: "t3ClawbackVaultExample2222222222222".to_string(),
            label: Some("hot-guarded".to_string()),
            vault_kind: crate::pq_timelock::PqTimelockVaultKind::Clawback,
            branch: crate::pq_timelock::TimelockSpendBranch::HotDelayed,
            severity: "critical".to_string(),
            txid: "deadbeef".repeat(8),
            input_index: 0,
            spent_outpoint: format!("{}:0", "11".repeat(32)),
            value_zat: Some(500_000_000),
            tx_lock_time: 2_000_000,
            vault_locktime: 2_000_000,
            fee_zat: 10_000,
            confirmed: false,
            block_height: None,
            message: "Hot key spend detected in mempool".to_string(),
        };
        h.state.pq_timelock_snapshot = crate::tui_features::TimelockSnapshot {
            rows: vec![
                crate::tui_features::TimelockVaultRow {
                    kind: crate::pq_timelock::PqTimelockVaultKind::Inheritance,
                    address: "t3InheritVaultExample11111111111111".to_string(),
                    label: Some("family-cold".to_string()),
                    locktime: 2_200_000,
                    locktime_kind: crate::pq_timelock::LocktimeKind::BlockHeight,
                    countdown_label: "100000 blk (~34d)".to_string(),
                    expired: false,
                    expired_warning: None,
                    archived: false,
                    spent_txid: None,
                    spent_branch: None,
                    active_alert: None,
                    redeem_script_len: 142,
                },
                crate::tui_features::TimelockVaultRow {
                    kind: crate::pq_timelock::PqTimelockVaultKind::Clawback,
                    address: "t3ClawbackVaultExample2222222222222".to_string(),
                    label: Some("hot-guarded".to_string()),
                    locktime: 2_000_000,
                    locktime_kind: crate::pq_timelock::LocktimeKind::BlockHeight,
                    countdown_label: "unlocked (#2000000)".to_string(),
                    expired: true,
                    expired_warning: Some(
                        "Timelock has expired; do NOT deposit new funds to this address."
                            .to_string(),
                    ),
                    archived: false,
                    spent_txid: None,
                    spent_branch: None,
                    active_alert: Some(sample_alert.clone()),
                    redeem_script_len: 148,
                },
            ],
            alerts: vec![sample_alert],
            expired_count: 1,
            error: None,
        };

        let frame_first = h.render(140, 34);
        assert!(frame_first.contains("ACTIVE ALARM"));
        assert!(frame_first.contains("INHERIT"));
        assert!(frame_first.contains("CLAWBACK"));
        assert!(frame_first.contains("ALARM!"));
        assert!(frame_first.contains("--privkey-file"));
        assert!(!frame_first.contains("--privkey-wif"));
        assert_eq!(
            h.state.active_wallet_qr_payload().map(|(_, a)| a),
            Some("t3InheritVaultExample11111111111111".to_string())
        );

        // Down arrow moves selection to the second (expired + alarmed) timelock vault.
        h.key(KeyCode::Down);
        assert_eq!(h.state.pq_timelock_selected, 1);
        let (qr_label, qr_addr) = h
            .state
            .active_wallet_qr_payload()
            .expect("selected timelock qr payload");
        assert!(qr_label.contains("EXPIRED"));
        assert_eq!(qr_addr, "t3ClawbackVaultExample2222222222222");
        let frame_second = h.render(140, 34);
        assert!(frame_second.contains("! ALARM:"));
    }

    #[test]
    fn tui_tx_simulate_modal_accepts_hex_paste_and_reports_results() {
        let mut h = Harness::new("tx-sim-modal");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);

        // Press `m` to open the Consensus VM Dry-Run modal.
        h.key(KeyCode::Char('m'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::TxSimulate));

        // Paste hex (with non-hex characters filtered by InputKind::Hex) and verify modal renders.
        h.paste("04000080deadbeef\n");
        assert_eq!(h.state.tx_sim_hex_input, "04000080deadbeef");
        let frame = h.render(120, 34);
        assert!(frame.contains("Consensus VM Dry-Run Simulator"));
        assert!(frame.contains("04000080deadbeef"));

        // Submitting without in-process wallet_ops returns a clear read-only message without crashing.
        h.key(KeyCode::Enter);
        assert!(h
            .state
            .tx_sim_error
            .as_deref()
            .is_some_and(|e| e.contains("Remote attach mode")));

        // Ctrl+U clears the field and Esc closes the modal cleanly.
        h.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(h.state.tx_sim_hex_input.is_empty());
        h.key(KeyCode::Esc);
        assert_eq!(h.state.wallet_modal, None);
    }

    #[test]
    fn tui_ssp_pairing_qr_dimmed_by_default_toggles_and_auto_hides() {
        let mut h = Harness::new("ssp-dimmed-qr");
        populate(&mut h.state, 0);
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::SspMultisig);
        let mut vault = crate::ssp::SspVaultState::from_seed(&[0x33; 32], None).unwrap();
        let phone = crate::ssp::SspVaultState::from_seed(&[0x44; 32], None).unwrap();
        let wk_id = vault.pair_btc_key_xpub(&phone.wallet_btc_xpub).unwrap();
        vault.wk_identity_confirmed = false;
        // Paired identity awaiting TOFU confirmation, Flux not yet paired -> still pairing.
        assert!(vault.is_paired_identity() && !vault.wk_identity_confirmed);
        assert!(!vault.is_paired_flux());
        let wallet_id = vault.wallet_identity.clone();
        h.state.ssp_vault = Some(vault);
        h.state.ssp_qr_step = 0;

        // Default: hidden, dimmed placeholder + Show Pairing QR button, Wallet ID & TOFU key redacted.
        assert!(!h.state.ssp_pairing_qr_revealed);
        let hidden_frame = h.render(160, 44);
        assert!(hidden_frame.contains("[ Show Pairing QR (v) ]"));
        assert!(hidden_frame.contains("hidden (press v to show)"));
        assert!(hidden_frame.contains("VERIFY: hidden (press v to verify)"));
        assert!(!hidden_frame.contains(&wallet_id[..12]));
        assert!(!hidden_frame.contains(&wk_id[..12]));

        // Step 2 pairing QR is also dimmed with the identical synthetic mosaic (zero real payload leakage).
        let other_vault = crate::ssp::SspVaultState::from_seed(&[0x99; 32], None).unwrap();
        let mut h_other = Harness::new("ssp-dimmed-qr-other");
        populate(&mut h_other.state, 0);
        h_other.state.set_screen(Screen::Wallet);
        h_other.state.set_wallet_mode(WalletMode::SspMultisig);
        h_other.state.ssp_vault = Some(other_vault);
        h_other.state.ssp_qr_step = 1;
        let step2_hidden = h_other.render(160, 44);
        assert!(step2_hidden.contains("[ Show Pairing QR (v) ]"));
        assert!(step2_hidden.contains("hidden (press v to show)"));
        // Extract only the right-hand QR box area: synthetic mosaic rows match across distinct seeds.
        let hidden_mosaic_lines: Vec<&str> = hidden_frame
            .lines()
            .filter(|line| line.contains("[ Show Pairing QR (v) ]") || line.contains("▀▀▀▀"))
            .collect();
        let step2_mosaic_lines: Vec<&str> = step2_hidden
            .lines()
            .filter(|line| line.contains("[ Show Pairing QR (v) ]") || line.contains("▀▀▀▀"))
            .collect();
        assert!(!hidden_mosaic_lines.is_empty());
        assert_eq!(hidden_mosaic_lines.len(), step2_mosaic_lines.len());

        // Pressing Enter / WalletExpandQr while hidden MUST NOT open the QR popup.
        h.key(KeyCode::Enter);
        assert!(!h.state.wallet_qr_expanded);
        assert!(h
            .state
            .wallet_status
            .as_deref()
            .is_some_and(|s| s.contains("Pairing QR is hidden")));
        h.action(UiButtonAction::WalletExpandQr);
        assert!(!h.state.wallet_qr_expanded);

        // Clicking the centered [ Show Pairing QR (v) ] button reveals the real QR, [ Hide (v) ],
        // Wallet ID, and TOFU VERIFY: prompt.
        let show_rect = h.button_rect(UiButtonAction::SspTogglePairingQrReveal);
        h.click(show_rect.x + 1, show_rect.y);
        assert!(h.state.ssp_pairing_qr_revealed);
        let revealed_frame = h.render(160, 44);
        assert!(revealed_frame.contains("[ Hide (v) ]"));
        assert!(!revealed_frame.contains("[ Show Pairing QR (v) ]"));
        assert!(revealed_frame.contains(&format!("VERIFY: {}", &wk_id[..16])));
        assert!(revealed_frame.contains(&wallet_id[..8]));

        // Once revealed, Enter opens the full-size QR popup.
        h.key(KeyCode::Enter);
        assert!(h.state.wallet_qr_expanded);
        h.key(KeyCode::Esc);
        assert!(!h.state.wallet_qr_expanded);

        // Pressing `v` on the SSP subtab hides it again (does NOT jump to FluxNode tab).
        h.key(KeyCode::Char('v'));
        assert_eq!(h.state.screen, Screen::Wallet);
        assert!(!h.state.ssp_pairing_qr_revealed);

        // Auto-hide when switching tabs.
        h.key(KeyCode::Char('v'));
        assert!(h.state.ssp_pairing_qr_revealed);
        h.state.set_screen(Screen::Monitor);
        assert!(!h.state.ssp_pairing_qr_revealed);

        // Auto-hide when switching wallet modes.
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::SspMultisig);
        h.key(KeyCode::Char('v'));
        assert!(h.state.ssp_pairing_qr_revealed);
        h.state.set_wallet_mode(WalletMode::Standard);
        assert!(!h.state.ssp_pairing_qr_revealed);

        // Auto-hide when toggling Privacy Mode ON.
        h.state.set_wallet_mode(WalletMode::SspMultisig);
        h.key(KeyCode::Char('v'));
        assert!(h.state.ssp_pairing_qr_revealed);
        h.key(KeyCode::Char('P'));
        assert!(h.state.privacy_mode);
        assert!(!h.state.ssp_pairing_qr_revealed);
    }

    #[test]
    fn tui_privacy_mode_masks_wallet_ssp_pq_watchtower_setup_and_logs() {
        use crate::coin_control::{CollateralTier, CUMULUS_COLLATERAL_ZAT};
        use crate::watchtower::{
            FleetSummary, WatchAlertKind, WatchTier, WatchedNodeSnapshot, WatchtowerAlert,
            WebhookStatusSnapshot,
        };
        use fluxd_fluxnode::storage::FluxnodeStatus;

        let mut h = Harness::new("privacy-mode").with_setup();
        populate(&mut h.state, 0);

        // Pre-open sensitive reveal flags to verify Privacy Mode immediately resets all of them.
        h.state.onion_revealed = true;
        h.state.ssp_pairing_qr_revealed = true;
        h.state.pq_seed_revealed = true;
        if let Some(setup) = h.state.setup.as_mut() {
            setup.show_pass = true;
            setup.rpc_user = "secret_rpc_operator".to_string();
        }

        // Footer shows Privacy:off before toggling.
        let off_frame = h.render(160, 44);
        assert!(off_frame.contains("Privacy:off"));

        // Click footer Privacy pill -> Privacy Mode ON, resets every reveal flag.
        let priv_rect = h.button_rect(UiButtonAction::TogglePrivacyMode);
        h.click(priv_rect.x + 1, priv_rect.y);
        assert!(h.state.privacy_mode);
        assert!(!h.state.onion_revealed);
        assert!(!h.state.ssp_pairing_qr_revealed);
        assert!(!h.state.pq_seed_revealed);
        assert!(!h.state.setup.as_ref().unwrap().show_pass);

        // Also verify Shift+P while a QR popup is open closes it immediately.
        h.state.set_privacy_mode(false);
        h.state.wallet_qr_expanded = true;
        h.key(KeyCode::Char('P'));
        assert!(h.state.privacy_mode);
        assert!(!h.state.wallet_qr_expanded);

        // 1. Standard Wallet: balances, addresses, txids, Coin Control UTXOs, and Receive QR masked.
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::Standard);
        h.state.wallet_transparent = Some(WalletBalanceBucket {
            confirmed: 123_456_789_000,
            unconfirmed: 5_000_000_000,
            immature: 7_500_000_000,
        });
        h.state.wallet_transparent_watchonly = Some(WalletBalanceBucket {
            confirmed: 9_876_543_210,
            unconfirmed: 0,
            immature: 0,
        });
        h.state.wallet_sapling_spendable = Some(42_000_000_000);
        h.state.wallet_sapling_watchonly = Some(3_333_000_000);
        h.state.wallet_addresses = vec![
            WalletAddressRow {
                address: "t1SecretTransparentAddr111111111111".to_string(),
                kind: WalletAddressKind::TransparentReceive,
                label: Some("personal-cold".to_string()),
                transparent_balance: Some(WalletBalanceBucket {
                    confirmed: 123_456_789_000,
                    unconfirmed: 0,
                    immature: 0,
                }),
            },
            WalletAddressRow {
                address: "zs1secretsaplingaddr2222222222222222".to_string(),
                kind: WalletAddressKind::Sapling,
                label: Some("shielded-savings".to_string()),
                transparent_balance: None,
            },
        ];
        h.state.wallet_recent_txs = vec![WalletTxRow {
            txid: [0xab; 32],
            received_at: unix_seconds().saturating_sub(60),
        }];
        let std_frame = h.render(160, 44);
        assert!(std_frame.contains("Privacy:on"));
        assert!(std_frame.contains("•••• FLUX"));
        assert!(std_frame.contains("t1••••…••••"));
        assert!(std_frame.contains("zs1••••…••••"));
        assert!(std_frame.contains("••••…••••"));
        assert!(std_frame.contains("[ Privacy Mode (P) ]"));
        assert!(!std_frame.contains("1234.56789"));
        assert!(!std_frame.contains("420.00000"));
        assert!(!std_frame.contains("SecretTransparentAddr"));
        assert!(!std_frame.contains("secretsaplingaddr"));
        assert!(!std_frame.contains("abababab"));
        h.key(KeyCode::Enter);
        assert!(
            !h.state.wallet_qr_expanded,
            "QR popup must be blocked while Privacy Mode is ON"
        );

        // Coin Control subview under Privacy Mode.
        h.state.wallet_coin_control_open = true;
        h.state.wallet_utxo_health = UtxoHealthReport {
            spendable_balance_zat: 55_500_000_000,
            locked_balance_zat: CUMULUS_COLLATERAL_ZAT,
            locked_count: 1,
            dust_count: 0,
            ..UtxoHealthReport::default()
        };
        h.state.wallet_utxos = vec![WalletUtxoDisplayRow {
            outpoint: OutPoint {
                hash: [0x11; 32],
                index: 0,
            },
            address: "t1SecretCollateralAddr999999999999".to_string(),
            value_zat: CUMULUS_COLLATERAL_ZAT,
            confirmations: 100,
            is_coinbase: false,
            spendable_keys: true,
            collateral_kind: Some(CollateralKind::ActiveFluxNodeCollateral {
                tier: Some(CollateralTier::Cumulus),
                status: FluxnodeStatus::Confirmed,
            }),
            lock_reason: Some(LockReason::ActiveFluxNodeCollateral {
                tier: Some(CollateralTier::Cumulus),
                status: FluxnodeStatus::Confirmed,
            }),
        }];
        let cc_frame = h.render(160, 44);
        assert!(cc_frame.contains("•••• FLUX"));
        assert!(cc_frame.contains("t1••••…••••"));
        assert!(!cc_frame.contains("555.00"));
        assert!(!cc_frame.contains("1000.00"));
        assert!(!cc_frame.contains("SecretCollateralAddr"));
        h.state.wallet_coin_control_open = false;

        // 2. SSP 2-of-2 under Privacy Mode.
        let ssp_vault = paired_ssp_vault();
        let ssp_wid = ssp_vault.wallet_identity.clone();
        let ssp_wk = ssp_vault.wk_identity.clone().unwrap();
        let ssp_addr = ssp_vault
            .derive_flux_receive_addresses(Network::Mainnet)
            .unwrap()[0]
            .address
            .clone();
        h.state.set_wallet_mode(WalletMode::SspMultisig);
        h.state.ssp_vault = Some(ssp_vault);
        h.state.ssp_balance_zat = Some(77_700_000_000);
        h.state.ssp_qr_step = 2;
        let ssp_frame = h.render(160, 44);
        assert!(ssp_frame.contains("•••• FLUX"));
        assert!(ssp_frame.contains("[ Privacy Mode (P) ]"));
        assert!(!ssp_frame.contains("777."));
        assert!(!ssp_frame.contains(&ssp_wid[..10]));
        assert!(!ssp_frame.contains(&ssp_wk[..10]));
        assert!(!ssp_frame.contains(&ssp_addr[4..14]));

        // 3. PQ Vaults & Timelocks under Privacy Mode.
        h.state.set_wallet_mode(WalletMode::PqVault);
        funded_pq_vaults(&mut h);
        let pq_addr = h.state.pq_vault.as_ref().unwrap().vaults[0].address.clone();
        let pq_commit = h.state.pq_vault.as_ref().unwrap().vaults[0].commits_hex[0].clone();
        let pq_frame = h.render(160, 44);
        assert!(pq_frame.contains("•••• FLUX"));
        assert!(pq_frame.contains("t3••••…••••"));
        assert!(pq_frame.contains("[ Privacy Mode (P) ]"));
        assert!(!pq_frame.contains(&pq_addr[4..14]));
        assert!(!pq_frame.contains(&pq_commit[..10]));

        // Timelock subview under Privacy Mode.
        h.state.pq_timelock_open = true;
        h.state.pq_timelock_snapshot = crate::tui_features::TimelockSnapshot {
            rows: vec![crate::tui_features::TimelockVaultRow {
                kind: crate::pq_timelock::PqTimelockVaultKind::Inheritance,
                address: "t3SecretTimelockVault12345678901234".to_string(),
                label: Some("estate-vault".to_string()),
                locktime: 2_500_000,
                locktime_kind: crate::pq_timelock::LocktimeKind::BlockHeight,
                countdown_label: "400000 blk".to_string(),
                expired: false,
                expired_warning: None,
                archived: false,
                spent_txid: None,
                spent_branch: None,
                active_alert: None,
                redeem_script_len: 142,
            }],
            alerts: Vec::new(),
            expired_count: 0,
            error: None,
        };
        let tl_frame = h.render(160, 44);
        assert!(tl_frame.contains("t3••••…••••"));
        assert!(!tl_frame.contains("SecretTimelockVault"));
        assert!(!tl_frame.contains("estate-vault"));
        h.state.pq_timelock_open = false;

        // 4. FluxNode Watchtower under Privacy Mode.
        h.state.set_screen(Screen::Fluxnode);
        h.state.watchtower_snapshot = Some(WatchtowerSnapshot {
            tip_height: 2_100_000,
            tip_time: 1_760_000_000,
            pon_active: true,
            block_spacing_seconds: 30,
            confirm_warn_blocks: 60,
            watched_targets: 1,
            summary: FleetSummary {
                total_nodes: 1,
                confirmed: 1,
                started: 0,
                dos: 0,
                missing: 0,
            },
            nodes: vec![WatchedNodeSnapshot {
                state_key: "198.51.100.77:16125".to_string(),
                target: "198.51.100.77:16125".to_string(),
                label: Some("my-home-stratus".to_string()),
                collateral: Some(format!("{}:0", "cc".repeat(32))),
                ip: Some("198.51.100.77:16125".to_string()),
                payment_address: None,
                tier: WatchTier::Stratus,
                status: WatchNodeStatus::Confirmed,
                rank: Some(12),
                tier_total: Some(1_000),
                est_blocks_to_payout: Some(12),
                est_seconds_to_payout: Some(360),
                est_payout_zatoshi: Some(900_000_000),
                blocks_until_confirm_expiry: Some(500),
                dos_eligible_in: None,
                start_height: Some(2_090_000),
                confirmed_height: Some(2_090_010),
                last_confirmed_height: Some(2_099_900),
                last_paid_height: Some(2_098_000),
                observed_payouts: 1,
                observed_pon_mints: 0,
                last_pon_mint_height: None,
            }],
            alerts: vec![WatchtowerAlert {
                id: 1,
                timestamp: 1_760_000_000,
                height: 2_100_000,
                node_key: "198.51.100.77:16125".to_string(),
                label: Some("my-home-stratus".to_string()),
                tier: WatchTier::Stratus,
                kind: WatchAlertKind::ConfirmExpiringSoon,
                severity: AlertSeverity::Warning,
                message: "Confirmation expiring soon".to_string(),
                webhook_dispatched: false,
            }],
            webhook: WebhookStatusSnapshot::default(),
        });
        let fn_frame = h.render(160, 44);
        assert!(fn_frame.contains("node #1 (hidden)"));
        assert!(!fn_frame.contains("my-home-stratus"));
        assert!(!fn_frame.contains("198.51.100.77"));

        // 5. Setup Modal: RPC user masked as •••• and $HOME abbreviated to ~.
        let home_prefix = crate::tui_features::current_home_dir();
        if let (Some(home), Some(setup)) = (home_prefix.as_deref(), h.state.setup.as_mut()) {
            setup.data_dir = PathBuf::from(format!("{home}/.fluxd-rust-privtest"));
            setup.conf_path = PathBuf::from(format!("{home}/.fluxd-rust-privtest/flux.conf"));
        }
        h.state.setup_open = true;
        let setup_frame = h.render(120, 32);
        assert!(setup_frame.contains("••••"));
        assert!(!setup_frame.contains("secret_rpc_operator"));
        if let Some(home) = home_prefix.as_deref() {
            assert!(setup_frame.contains("~/.fluxd-rust-privtest"));
            assert!(!setup_frame.contains(home));
        }
        h.state.setup_open = false;

        // 6. Live Activity (Monitor) & 7:Logs replace $HOME with ~ while Privacy Mode is ON.
        if let Some(home) = home_prefix.as_deref() {
            h.state.logs.push(logging::CapturedLog {
                ts_ms: 1_700_000_099_000,
                level: logging::Level::Info,
                target: "fluxd::init",
                file: "crates/node/src/main.rs",
                line: 1,
                msg: format!("Loaded wallet from {home}/.fluxd-rust/wallet.dat"),
            });
            h.state.set_screen(Screen::Monitor);
            let mon_frame = h.render(160, 44);
            assert!(mon_frame.contains("~/.fluxd-rust/wallet.dat"));
            assert!(!mon_frame.contains(home));

            h.state.set_screen(Screen::Logs);
            let logs_frame = h.render(160, 44);
            assert!(logs_frame.contains("~/.fluxd-rust/wallet.dat"));
            assert!(!logs_frame.contains(home));
        }

        // Shift+P toggles Privacy Mode back OFF.
        h.key(KeyCode::Char('P'));
        assert!(!h.state.privacy_mode);
    }

    #[test]
    fn tui_setup_wizard_requires_flux_data_dir_marker_d_l13() {
        let mut h = Harness::new("setup-marker-d-l13").with_setup();

        // Arbitrary `data*` directory without db/, flux.conf, or .lock must NEVER be listed or deletable.
        let arbitrary = h.root.join("data-unrelated");
        fs::create_dir_all(&arbitrary).unwrap();
        fs::write(arbitrary.join("important.txt"), "do not touch").unwrap();

        // Real Flux data dirs containing db/, flux.conf, or .lock ARE recognized.
        let with_db = h.root.join("data-with-db");
        fs::create_dir_all(with_db.join("db")).unwrap();
        let with_conf = h.root.join("data-with-conf");
        fs::create_dir_all(&with_conf).unwrap();
        fs::write(with_conf.join("flux.conf"), "mainnet=1\n").unwrap();
        let with_lock = h.root.join("data-with-lock");
        fs::create_dir_all(&with_lock).unwrap();
        fs::write(
            with_lock.join(crate::DATA_DIR_LOCK_FILE_NAME),
            "pid=999999\n",
        )
        .unwrap();

        #[cfg(unix)]
        let symlink_marker = {
            let dir = h.root.join("data-symlink-marker");
            fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(with_conf.join("flux.conf"), dir.join("flux.conf")).unwrap();
            dir
        };

        let setup = h.state.setup.as_mut().unwrap();
        setup.refresh_data_sets();

        let canon = |p: &Path| fs::canonicalize(p).unwrap();
        assert!(!setup.data_sets.contains(&canon(&arbitrary)));
        assert!(setup.data_sets.contains(&canon(&with_db)));
        assert!(setup.data_sets.contains(&canon(&with_conf)));
        assert!(setup.data_sets.contains(&canon(&with_lock)));
        #[cfg(unix)]
        assert!(!setup.data_sets.contains(&canon(&symlink_marker)));

        let err = setup
            .delete_guard(&arbitrary)
            .expect_err("arbitrary data* folder must be refused");
        assert!(err.contains("missing Flux data-dir marker"));
        #[cfg(unix)]
        assert!(
            setup.delete_guard(&symlink_marker).is_err(),
            "symlinked marker must not authorize deletion"
        );
        assert!(setup.delete_guard(&with_db).is_ok());
        assert!(setup.delete_guard(&with_conf).is_ok());
        assert!(setup.delete_guard(&with_lock).is_ok());
    }

    #[test]
    fn tui_pq_secret_retention_drops_on_tab_leave_lock_and_zeroizes_seed_input_d_l14() {
        let mut h = Harness::new("pq-secret-retention-d-l14");
        h.state.set_screen(Screen::Wallet);
        h.state.set_wallet_mode(WalletMode::PqVault);

        // 1. Leaving Wallet tab drops the cached unsealed PQ vault store and resets reveal flags.
        h.state.pq_vault = Some(crate::pq_vault::PqVaultStore::generate_new().unwrap());
        h.state.pq_seed_revealed = true;
        h.state.set_screen(Screen::Monitor);
        assert!(
            h.state.pq_vault.is_none(),
            "leaving Wallet tab must drop cached unsealed pq_vault"
        );
        assert!(!h.state.pq_seed_revealed);

        // 2. Wallet lock state transition drops unsealed PQ vault and hides revealed seed.
        h.state.set_screen(Screen::Wallet);
        h.state.pq_vault = Some(crate::pq_vault::PqVaultStore::generate_new().unwrap());
        h.state.pq_seed_revealed = true;
        h.state.update_wallet(
            Some(true),
            Some(0),
            Some(1),
            Some(1),
            Some(0),
            Some(1000),
            Some(false),
        );
        assert!(
            h.state.pq_vault.as_ref().is_none_or(|s| s.is_sealed()),
            "locking wallet must drop unsealed pq_vault"
        );
        assert!(!h.state.pq_seed_revealed);

        // 3. When a sealed pq_vault.json exists on disk, locking replaces unsealed memory copy
        //    with the sealed on-disk store only.
        let mut sealed_disk = crate::pq_vault::PqVaultStore::generate_new().unwrap();
        sealed_disk.master_seed_hex = "enc:v1:sealedciphertext".to_string();
        sealed_disk.save(&h.data_dir).unwrap();
        h.state.pq_vault = Some(crate::pq_vault::PqVaultStore::generate_new().unwrap());
        h.state.pq_seed_revealed = true;
        h.state.update_wallet(
            Some(true),
            Some(0),
            Some(1),
            Some(1),
            Some(0),
            Some(1000),
            Some(false),
        );
        assert!(
            h.state.pq_vault.as_ref().is_some_and(|s| s.is_sealed()),
            "locked wallet on Wallet tab must retain only sealed pq_vault"
        );
        assert!(!h.state.pq_seed_revealed);

        // 4. PQ recovery seed input buffer is Zeroizing<String> and clears on submit/close.
        tui_pq_open_recover_modal(&mut h.state);
        h.paste("abandon abandon abandon about");
        assert_eq!(
            h.state.pq_recover_seed_input.as_str(),
            "abandon abandon abandon about"
        );
        // Submitting wipes/zeroizes the typed recovery seed buffer immediately.
        h.key(KeyCode::Enter);
        assert!(
            h.state.pq_recover_seed_input.is_empty(),
            "submitting PQ recovery must wipe seed input buffer"
        );
    }
}
