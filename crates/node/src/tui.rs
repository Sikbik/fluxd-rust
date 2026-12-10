use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};

use bech32::{Bech32, Hrp};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use qrcode::render::unicode;
use qrcode::QrCode;
use rand::distributions::Alphanumeric;
use rand::Rng;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Padding, Paragraph, Row, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Sparkline, SparklineBar, Table, Wrap,
};
use ratatui::Terminal;
use serde::de::DeserializeOwned;
use tokio::sync::{broadcast, watch};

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

use crate::fee_estimator::FeeEstimator;
use crate::mempool::Mempool;
use crate::mempool::MempoolPolicy;
use crate::p2p::{NetTotals, PeerKind, PeerRegistry};
use crate::stats::{self, HeaderMetrics, MempoolMetrics, StatsSnapshot, SyncMetrics};
use crate::wallet::{SaplingAddressInfo, TransparentAddressInfo, Wallet};
use crate::RunProfile;
use crate::{Backend, Store};

const HISTORY_SAMPLES: usize = 900;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const UI_TICK: Duration = Duration::from_millis(250);
const SPLASH_DURATION: Duration = Duration::from_millis(1650);
const SPLASH_FRAME_INTERVAL: Duration = Duration::from_millis(55);
const QUIT_CONFIRM_TTL: Duration = Duration::from_secs(5);
const LOG_SNAPSHOT_LIMIT: usize = 4096;
const WALLET_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const WALLET_RECENT_TXS: usize = 12;
const WALLET_PENDING_OPS: usize = 12;
const PEER_SCROLL_STEP: u16 = 1;
const PEER_PAGE_STEP: u16 = 10;
const MOUSE_WHEEL_STEP: u16 = 3;
const QR_MAX_DIM: usize = 48;
const CTRL_C_GRACE: Duration = Duration::from_secs(2);
const HEADER_LEAD_STEP: i32 = 5000;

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
    Setup,
    Help,
}

#[derive(Clone, Copy, Debug)]
struct Theme {
    bg: Color,
    panel: Color,
    surface: Color,
    border: Color,
    flux_blue: Color,
    flux_blue_dim: Color,
    text: Color,
    muted: Color,
    accent: Color,
    accent_alt: Color,
    warning: Color,
    danger: Color,
    success: Color,
}

const HEADER_TABS: &[(Screen, &str)] = &[
    (Screen::Monitor, "1:Monitor"),
    (Screen::Fluxnode, "2:FluxNode"),
    (Screen::Peers, "3:Peers"),
    (Screen::Db, "4:DB"),
    (Screen::Mempool, "5:Pool"),
    (Screen::Wallet, "6:Wallet"),
    (Screen::Logs, "7:Logs"),
    (Screen::Stats, "8:Stats"),
];

const WALLET_MODE_BAR_HEIGHT: u16 = 3;
const WALLET_SUMMARY_HEIGHT: u16 = 7;
const WALLET_ALT_SUMMARY_HEIGHT: u16 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WalletMode {
    Standard,
    SspMultisig,
    PqVault,
}

impl WalletMode {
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

    fn label(self) -> &'static str {
        match self {
            WalletMode::Standard => "● Standard (t/z)",
            WalletMode::SspMultisig => "⬡ SSP 2-of-2",
            WalletMode::PqVault => "◈ PQ Vaults",
        }
    }
}

/// Official Flux mark vector geometry (`viewBox="0 0 30.71 30.71"`, brand badge `#2b61d1`).
const FLUX_SVG_VIEWBOX: f64 = 30.71;
const FLUX_SVG_CENTER: f64 = 15.355;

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

/// Large right-center hexagon (`Path_75`).
const FLUX_POLY_BIG_HEX: &[(f64, f64)] = &[
    (24.05, 14.91),
    (24.05, 20.38),
    (19.32, 23.11),
    (14.59, 20.38),
    (14.59, 14.91),
    (19.33, 12.18),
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

/// Bottom-center diagonal facet (`Path_73`).
const FLUX_POLY_BOTTOM: &[(f64, f64)] = &[
    (17.29, 24.27),
    (15.53, 25.27),
    (11.75, 23.09),
    (13.47, 22.09),
    (13.54, 22.09),
];

fn point_in_polygon(x: f64, y: f64, poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n.saturating_sub(1);
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn blend_rgb(bg: (f64, f64, f64), fg: (f64, f64, f64), alpha: f64) -> (f64, f64, f64) {
    let a = alpha.clamp(0.0, 1.0);
    (
        bg.0 + (fg.0 - bg.0) * a,
        bg.1 + (fg.1 - bg.1) * a,
        bg.2 + (fg.2 - bg.2) * a,
    )
}

/// Evaluates one MSAA-antialiased pixel of the official Flux logo at normalized `(nx, ny)` in `[0, 1]`.
fn sample_official_flux_pixel(px: usize, py: usize, size: usize, progress: f64) -> Color {
    const BG: (f64, f64, f64) = (9.0, 13.0, 20.0);
    const MSAA: usize = 4;

    let circle_t = smoothstep(0.00, 0.30, progress);
    let active_radius = FLUX_SVG_CENTER * (0.20 + 0.80 * circle_t);
    let active_radius_sq = active_radius * active_radius;

    let roof_a = smoothstep(0.18, 0.44, progress);
    let small_hex_a = smoothstep(0.32, 0.56, progress);
    let big_hex_a = smoothstep(0.42, 0.68, progress);
    let bottom_a = smoothstep(0.52, 0.76, progress);
    let shimmer_pos = if progress > 0.58 {
        ((progress - 0.58) / 0.42) * 1.6 - 0.3
    } else {
        -10.0
    };

    let mut acc = (0.0f64, 0.0f64, 0.0f64);
    let inv_size = FLUX_SVG_VIEWBOX / size as f64;
    let sub_step = 1.0 / MSAA as f64;

    for sy in 0..MSAA {
        let vy = (py as f64 + (sy as f64 + 0.5) * sub_step) * inv_size;
        let dy = vy - FLUX_SVG_CENTER;
        for sx in 0..MSAA {
            let vx = (px as f64 + (sx as f64 + 0.5) * sub_step) * inv_size;
            let dx = vx - FLUX_SVG_CENTER;

            let mut c = BG;
            if dx * dx + dy * dy <= active_radius_sq {
                // Official Flux Blue `#2b61d1` (43, 97, 209) with subtle top-left directional depth.
                let nx = vx / FLUX_SVG_VIEWBOX;
                let ny = vy / FLUX_SVG_VIEWBOX;
                let shade = ((nx * 0.45 + ny * 0.55) - 0.5).clamp(-0.5, 0.5);
                let blue = (
                    (43.0 - shade * 20.0).clamp(24.0, 68.0),
                    (97.0 - shade * 30.0).clamp(64.0, 128.0),
                    (209.0 - shade * 36.0).clamp(164.0, 238.0),
                );
                c = blend_rgb(c, blue, circle_t);

                // Official 4 white Flux geometric pieces with staged assembly reveal.
                let piece_alpha = if roof_a > 0.0 && point_in_polygon(vx, vy, FLUX_POLY_ROOF) {
                    roof_a
                } else if big_hex_a > 0.0 && point_in_polygon(vx, vy, FLUX_POLY_BIG_HEX) {
                    big_hex_a
                } else if small_hex_a > 0.0 && point_in_polygon(vx, vy, FLUX_POLY_SMALL_HEX) {
                    small_hex_a
                } else if bottom_a > 0.0 && point_in_polygon(vx, vy, FLUX_POLY_BOTTOM) {
                    bottom_a
                } else {
                    0.0
                };

                if piece_alpha > 0.0 {
                    c = blend_rgb(c, (248.0, 251.0, 255.0), piece_alpha);
                }

                // Subtle diagonal specular sheen sweeping once the mark assembles.
                let diag = nx * 0.55 + ny * 0.45;
                let dist = (diag - shimmer_pos).abs();
                if dist < 0.14 {
                    let sheen = (1.0 - dist / 0.14) * (if piece_alpha > 0.0 { 0.35 } else { 0.24 });
                    c = blend_rgb(c, (215.0, 240.0, 255.0), sheen);
                }
            }
            acc.0 += c.0;
            acc.1 += c.1;
            acc.2 += c.2;
        }
    }

    let inv_samples = 1.0 / (MSAA * MSAA) as f64;
    Color::Rgb(
        (acc.0 * inv_samples).round().clamp(0.0, 255.0) as u8,
        (acc.1 * inv_samples).round().clamp(0.0, 255.0) as u8,
        (acc.2 * inv_samples).round().clamp(0.0, 255.0) as u8,
    )
}

const THEME: Theme = Theme {
    bg: Color::Rgb(9, 13, 20),
    panel: Color::Rgb(15, 21, 34),
    surface: Color::Rgb(22, 31, 49),
    border: Color::Rgb(33, 46, 68),
    flux_blue: Color::Rgb(43, 97, 209),
    flux_blue_dim: Color::Rgb(24, 52, 108),
    text: Color::Rgb(234, 240, 250),
    muted: Color::Rgb(126, 143, 170),
    accent: Color::Rgb(56, 189, 248),
    accent_alt: Color::Rgb(52, 211, 153),
    warning: Color::Rgb(251, 191, 36),
    danger: Color::Rgb(248, 113, 113),
    success: Color::Rgb(74, 222, 128),
};

fn style_base() -> Style {
    Style::default().fg(THEME.text).bg(THEME.bg)
}

fn style_panel() -> Style {
    Style::default().fg(THEME.text).bg(THEME.panel)
}

fn style_muted() -> Style {
    Style::default().fg(THEME.muted).bg(THEME.panel)
}

fn style_key() -> Style {
    Style::default()
        .fg(THEME.accent)
        .bg(THEME.panel)
        .add_modifier(Modifier::BOLD)
}

fn style_command() -> Style {
    Style::default()
        .fg(THEME.accent)
        .add_modifier(Modifier::BOLD)
}

fn style_border() -> Style {
    Style::default().fg(THEME.border).bg(THEME.panel)
}

fn style_title() -> Style {
    Style::default()
        .fg(THEME.text)
        .bg(THEME.panel)
        .add_modifier(Modifier::BOLD)
}

fn style_error() -> Style {
    Style::default()
        .fg(THEME.danger)
        .bg(THEME.panel)
        .add_modifier(Modifier::BOLD)
}

fn style_warn() -> Style {
    Style::default()
        .fg(THEME.warning)
        .bg(THEME.panel)
        .add_modifier(Modifier::BOLD)
}

fn panel_block(title: impl Into<String>) -> Block<'static> {
    panel_block_accent(title, THEME.flux_blue)
}

fn panel_block_accent(title: impl Into<String>, accent: Color) -> Block<'static> {
    let title_str = title.into();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style_border())
        .padding(Padding::horizontal(1))
        .style(Style::default().bg(THEME.panel));
    if title_str.is_empty() {
        block
    } else {
        block.title(Line::from(vec![
            Span::styled(" ▍", Style::default().fg(accent).bg(THEME.panel)),
            Span::styled(
                format!("{title_str} "),
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
        ]))
    }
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

/// Renders a sleek hairline progress meter (`━━━━╸────`) using smooth Unicode bars.
fn render_meter_spans(ratio: f64, width: usize, fill_color: Color) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let clamped = ratio.clamp(0.0, 1.0);
    let exact = clamped * width as f64;
    let full = (exact.floor() as usize).min(width);
    let has_tip = full < width && (exact - full as f64) >= 0.35;
    let empty = width.saturating_sub(full + usize::from(has_tip));
    let mut spans = Vec::with_capacity(3);
    if full > 0 {
        spans.push(Span::styled(
            "━".repeat(full),
            Style::default().fg(fill_color).bg(THEME.panel),
        ));
    }
    if has_tip {
        spans.push(Span::styled(
            "╸",
            Style::default().fg(fill_color).bg(THEME.panel),
        ));
    }
    if empty > 0 {
        spans.push(Span::styled(
            "─".repeat(empty),
            Style::default().fg(THEME.border).bg(THEME.panel),
        ));
    }
    spans
}

#[derive(Clone, Copy, Debug)]
enum CommandAction {
    Navigate(Screen),
    ToggleHelp,
    ToggleSetup,
    ToggleAdvanced,
    ToggleMouseCapture,
    Quit,
    LogLevel(Option<logging::Level>),
    WalletSend,
    WalletWatch,
    WalletNewTransparent,
    WalletNewSapling,
    WalletToggleQr,
    LogsClear,
    LogsPause,
    LogsFollow,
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
];

fn command_query(input: &str) -> &str {
    input.split_whitespace().next().unwrap_or("")
}

fn normalize_command(value: &str) -> String {
    value.trim().trim_start_matches('/').to_lowercase()
}

fn command_match_score(spec: &CommandSpec, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let command = normalize_command(spec.command);
    if command.starts_with(query) {
        return Some(0);
    }
    if spec
        .aliases
        .iter()
        .any(|alias| normalize_command(alias).starts_with(query))
    {
        return Some(1);
    }
    if command.contains(query) {
        return Some(2);
    }
    if spec
        .aliases
        .iter()
        .any(|alias| normalize_command(alias).contains(query))
    {
        return Some(3);
    }
    if spec.description.to_lowercase().contains(query) {
        return Some(4);
    }
    if spec.category.to_lowercase().contains(query) {
        return Some(5);
    }
    None
}

fn command_suggestions(input: &str) -> Vec<&'static CommandSpec> {
    let raw_query = command_query(input);
    let blank = raw_query.is_empty() || raw_query == "/";
    let query = normalize_command(raw_query);
    if blank {
        return COMMANDS.iter().filter(|spec| spec.quick).collect();
    }

    let mut results: Vec<(u8, &CommandSpec)> = COMMANDS
        .iter()
        .filter_map(|spec| command_match_score(spec, &query).map(|score| (score, spec)))
        .collect();
    results.sort_by(|(score_a, spec_a), (score_b, spec_b)| {
        score_a
            .cmp(score_b)
            .then_with(|| spec_a.command.cmp(spec_b.command))
    });
    results.into_iter().map(|(_, spec)| spec).collect()
}

fn find_command_spec(command: &str) -> Option<&'static CommandSpec> {
    let needle = normalize_command(command);
    if needle.is_empty() {
        return None;
    }
    COMMANDS.iter().find(|spec| {
        let command = normalize_command(spec.command);
        if command == needle {
            return true;
        }
        spec.aliases
            .iter()
            .any(|alias| normalize_command(alias) == needle)
    })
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

fn ctrl_c_exit(state: &mut TuiState, shutdown_tx: &watch::Sender<bool>) -> Result<bool, String> {
    let now = Instant::now();
    if let Some(last) = state.last_ctrl_c {
        if now.duration_since(last) <= CTRL_C_GRACE {
            let _ = shutdown_tx.send(true);
            return Ok(true);
        }
    }
    state.last_ctrl_c = Some(now);
    state.command_status = Some("Press Ctrl+C again to quit".to_string());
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UiButtonAction {
    Screen(Screen),
    OpenCommands,
    ToggleSetup,
    ToggleHelp,
    ToggleAdvanced,
    ToggleMouse,
    PromptQuit,
    ConfirmQuit,
    CancelQuit,
    LogsCycleLevel,
    LogsTogglePause,
    LogsClear,
    WalletSetMode(WalletMode),
    WalletNewTransparent,
    WalletNewSapling,
    WalletOpenSend,
    WalletOpenWatch,
    WalletExpandQr,
    SspInitOrNewAddr,
    SspPollRelay,
    SspOpenSend,
    SspToggleRelay,
    SspCycleQr,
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
}

#[derive(Clone, Copy, Debug)]
struct UiButton {
    rect: Rect,
    action: UiButtonAction,
}

#[derive(Clone, Copy, Debug)]
enum PillTone {
    Normal,
    Active,
    Accent,
    Warning,
    Danger,
}

fn push_pill_button(
    spans: &mut Vec<Span<'static>>,
    state: &mut TuiState,
    cursor_x: &mut u16,
    row_y: u16,
    max_x: u16,
    label: &str,
    action: UiButtonAction,
    tone: PillTone,
) {
    let text = format!(" {label} ");
    let width = text.chars().count() as u16;
    if cursor_x.saturating_add(width) > max_x {
        return;
    }
    let hovered = state.hovered_button == Some(action);
    let style = if hovered {
        Style::default()
            .fg(THEME.bg)
            .bg(THEME.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        match tone {
            PillTone::Active => Style::default()
                .fg(Color::Rgb(165, 216, 255))
                .bg(THEME.flux_blue_dim)
                .add_modifier(Modifier::BOLD),
            PillTone::Accent => Style::default()
                .fg(Color::Rgb(248, 251, 255))
                .bg(THEME.flux_blue)
                .add_modifier(Modifier::BOLD),
            PillTone::Warning => Style::default()
                .fg(THEME.warning)
                .bg(Color::Rgb(46, 37, 18))
                .add_modifier(Modifier::BOLD),
            PillTone::Danger => Style::default()
                .fg(Color::Rgb(255, 240, 240))
                .bg(Color::Rgb(153, 27, 27))
                .add_modifier(Modifier::BOLD),
            PillTone::Normal => Style::default().fg(THEME.muted).bg(THEME.surface),
        }
    };
    state.register_button(Rect::new(*cursor_x, row_y, width, 1), action);
    spans.push(Span::styled(text, style));
    *cursor_x = cursor_x.saturating_add(width);
    if *cursor_x < max_x {
        spans.push(Span::styled(" ", Style::default().bg(THEME.panel)));
        *cursor_x = cursor_x.saturating_add(1);
    }
}

fn execute_ui_button(
    action: UiButtonAction,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    match action {
        UiButtonAction::Screen(screen) => {
            state.confirm_quit_until = None;
            state.screen = screen;
            Ok(false)
        }
        UiButtonAction::OpenCommands => {
            state.confirm_quit_until = None;
            state.command_mode = true;
            state.command_input.clear();
            state.command_input.push('/');
            state.command_selected = 0;
            state.command_status = None;
            Ok(false)
        }
        UiButtonAction::ToggleSetup => {
            state.confirm_quit_until = None;
            state.toggle_setup();
            Ok(false)
        }
        UiButtonAction::ToggleHelp => {
            state.confirm_quit_until = None;
            state.toggle_help();
            Ok(false)
        }
        UiButtonAction::ToggleAdvanced => {
            state.toggle_advanced();
            Ok(false)
        }
        UiButtonAction::ToggleMouse => {
            state.mouse_capture = !state.mouse_capture;
            set_mouse_capture(state.mouse_capture)?;
            state.command_status = Some(if state.mouse_capture {
                "Mouse clicks enabled".to_string()
            } else {
                "Mouse capture OFF (terminal text select enabled; press /mouse to re-enable)"
                    .to_string()
            });
            Ok(false)
        }
        UiButtonAction::PromptQuit => {
            if state.is_remote {
                let _ = shutdown_tx.send(true);
                return Ok(true);
            }
            state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
            Ok(false)
        }
        UiButtonAction::ConfirmQuit => {
            state.confirm_quit_until = None;
            let _ = shutdown_tx.send(true);
            Ok(true)
        }
        UiButtonAction::CancelQuit => {
            state.confirm_quit_until = None;
            state.command_status = Some("Quit cancelled".to_string());
            Ok(false)
        }
        UiButtonAction::LogsCycleLevel => {
            state.cycle_logs_min_level();
            Ok(false)
        }
        UiButtonAction::LogsTogglePause => {
            state.toggle_logs_pause();
            Ok(false)
        }
        UiButtonAction::LogsClear => {
            logging::clear_captured_logs();
            state.logs.clear();
            state.remote_logs.clear();
            state.logs_scroll = 0;
            state.logs_follow = true;
            state.logs_paused = false;
            Ok(false)
        }
        UiButtonAction::WalletSetMode(mode) => {
            state.wallet_mode = mode;
            state.wallet_qr_expanded = false;
            state.reload_ssp_vault();
            Ok(false)
        }
        UiButtonAction::WalletNewTransparent => {
            tui_wallet_new_transparent(state, wallet_ops)?;
            Ok(false)
        }
        UiButtonAction::WalletNewSapling => {
            tui_wallet_new_sapling(state, wallet_ops)?;
            Ok(false)
        }
        UiButtonAction::WalletOpenSend => {
            if state.is_remote {
                state.wallet_status =
                    Some("Remote attach mode: wallet send unavailable.".to_string());
            } else {
                state.wallet_modal = Some(WalletModal::Send);
                state.wallet_send_form = WalletSendForm::default();
            }
            Ok(false)
        }
        UiButtonAction::WalletOpenWatch => {
            if state.is_remote {
                state.wallet_status = Some("Remote attach mode: wallet unavailable.".to_string());
            } else {
                state.wallet_modal = Some(WalletModal::ImportWatch);
                state.wallet_import_watch_form = WalletImportWatchForm::default();
            }
            Ok(false)
        }
        UiButtonAction::WalletExpandQr => {
            if !state.wallet_show_qr {
                state.wallet_show_qr = true;
                state.wallet_qr_expanded = true;
            } else {
                state.wallet_qr_expanded = !state.wallet_qr_expanded;
            }
            Ok(false)
        }
        UiButtonAction::SspInitOrNewAddr => {
            tui_ssp_init_or_new_addr(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::SspPollRelay => {
            tui_ssp_poll_relay(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::SspOpenSend => {
            tui_ssp_open_send_modal(state);
            Ok(false)
        }
        UiButtonAction::SspToggleRelay => {
            tui_ssp_toggle_relay(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::SspCycleQr => {
            tui_ssp_cycle_qr(state);
            Ok(false)
        }
        UiButtonAction::PqNewSingle => {
            tui_pq_create_single(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::PqNewMultisig => {
            tui_pq_create_multisig(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::PqOpenSweep => {
            tui_pq_open_sweep_modal(state);
            Ok(false)
        }
        UiButtonAction::PqOpenSeed => {
            tui_pq_open_seed_modal(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::PqSeedReveal => {
            state.pq_seed_revealed = true;
            state.pq_seed_confirm_rotate = false;
            Ok(false)
        }
        UiButtonAction::PqSeedHide => {
            state.pq_seed_revealed = false;
            state.pq_seed_confirm_rotate = false;
            Ok(false)
        }
        UiButtonAction::PqSeedPromptRotate => {
            state.pq_seed_confirm_rotate = true;
            Ok(false)
        }
        UiButtonAction::PqSeedConfirmRotate => {
            tui_pq_rotate_seed(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::PqSeedCancelRotate => {
            state.pq_seed_confirm_rotate = false;
            Ok(false)
        }
        UiButtonAction::PqSeedClose => {
            state.pq_seed_revealed = false;
            state.pq_seed_confirm_rotate = false;
            state.wallet_modal = None;
            Ok(false)
        }
        UiButtonAction::PqOpenRecover => {
            tui_pq_open_recover_modal(state);
            Ok(false)
        }
        UiButtonAction::PqToggleArchive => {
            tui_pq_toggle_archive(state, wallet_ops);
            Ok(false)
        }
        UiButtonAction::PqToggleShowArchived => {
            state.pq_show_archived = !state.pq_show_archived;
            state.clamp_pq_selection();
            state.wallet_status = Some(if state.pq_show_archived {
                "Showing archived / spent PQ vaults (read-only; never reuse spent addresses)."
                    .to_string()
            } else {
                "Hiding archived / spent PQ vaults.".to_string()
            });
            Ok(false)
        }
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

fn tui_ensure_ssp_vault(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<(), String> {
    if let Some(existing) = state.ssp_vault.as_ref() {
        if !existing.is_sealed() {
            return Ok(());
        }
    }
    let _ssp_lock = crate::ssp::ssp_vault_lock()
        .lock()
        .map_err(|_| "ssp vault lock poisoned".to_string())?;
    let relay = crate::configured_ssp_relay_url();
    let loaded = if let Some(ops) = wallet_ops {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        crate::ssp::SspVaultState::load_or_create_with_wallet(
            &state.data_dir,
            Some(&relay),
            &guard,
        )?
    } else {
        match crate::ssp::SspVaultState::load(&state.data_dir)? {
            Some(existing) => existing,
            None => {
                let fresh = crate::ssp::SspVaultState::generate_new(Some(&relay))?;
                fresh.save(&state.data_dir)?;
                fresh
            }
        }
    };
    state.ssp_vault = Some(loaded);
    Ok(())
}

fn tui_ssp_init_or_new_addr(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status = Some("Remote attach mode: SSP vault requires local TUI.".to_string());
        return;
    }
    if state.ssp_vault.is_none() || state.ssp_vault.as_ref().is_some_and(|v| v.is_sealed()) {
        match tui_ensure_ssp_vault(state, wallet_ops) {
            Ok(()) => {
                state.ssp_qr_step = 0;
                state.wallet_status = Some(
                    "SSP 2-of-2 vault initialized! Scan Step 1 BTC QR in SSP Key mobile app."
                        .to_string(),
                );
            }
            Err(err) => {
                state.wallet_status = Some(format!("SSP init failed: {err}"));
            }
        }
        return;
    }
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("SSP vault lock poisoned.".to_string());
            return;
        }
    };
    let Some(mut vault) = state.ssp_vault.clone() else {
        return;
    };
    if !vault.is_paired_flux() {
        state.ssp_qr_step = if vault.is_paired_identity() { 1 } else { 0 };
        state.wallet_status =
            Some("Scan pairing QR in SSP Key mobile app, then click Poll Relay (N).".to_string());
        return;
    }
    vault.next_receive_index = vault.next_receive_index.saturating_add(1);
    let idx = vault.next_receive_index.saturating_sub(1);
    let save_res = if let Some(ops) = wallet_ops {
        match ops.wallet.lock() {
            Ok(mut guard) => {
                if let Err(err) = guard.require_unlocked_mut() {
                    Err(err.to_string())
                } else {
                    let res = vault.save_with_wallet(&state.data_dir, &guard);
                    if res.is_ok() {
                        if let Ok(addrs) = vault.derive_flux_receive_addresses(state.network) {
                            if let Some(latest) = addrs.last() {
                                let _ = guard.import_redeem_script(latest.redeem_script.clone());
                            }
                        }
                    }
                    res
                }
            }
            Err(_) => Err("wallet lock poisoned".to_string()),
        }
    } else {
        vault.save(&state.data_dir)
    };
    if let Err(err) = save_res {
        state.wallet_status = Some(format!("Failed to save SSP vault: {err}"));
        return;
    }
    if let Ok(addrs) = vault.derive_flux_receive_addresses(state.network) {
        if let Some(latest) = addrs.last() {
            state.ssp_selected_addr = addrs.len().saturating_sub(1);
            state.ssp_qr_step = 2;
            state.wallet_status = Some(format!(
                "Derived SSP 2-of-2 addr #{idx}: {}",
                latest.address
            ));
            state.wallet_force_refresh = true;
        }
    }
    state.ssp_vault = Some(vault);
}

fn tui_ssp_open_send_modal(state: &mut TuiState) {
    if state.is_remote {
        state.wallet_status = Some("Remote attach mode: SSP send requires local TUI.".to_string());
        return;
    }
    let Some(vault) = state.ssp_vault.as_ref() else {
        state.wallet_status = Some("Initialize and pair SSP 2-of-2 first (press n).".to_string());
        return;
    };
    if !vault.is_paired_flux() {
        state.wallet_status =
            Some("Scan QR in SSP Key phone app to finish pairing before sending.".to_string());
        return;
    }
    if state.ssp_pending_tx.is_some() {
        state.wallet_status =
            Some("An SSP transaction is already waiting for your phone approval.".to_string());
        return;
    }
    state.wallet_modal = Some(WalletModal::SspSend);
    state.wallet_send_form = WalletSendForm::default();
}

fn spawn_ssp_sync_poll(state: &mut TuiState, silent: bool) {
    if !state.can_use_ssp() || state.ssp_poll_inflight {
        return;
    }
    let Some(mut vault) = state.ssp_vault.clone() else {
        return;
    };
    let network = state.network;
    let tx = state.ssp_tx.clone();
    state.ssp_poll_inflight = true;
    state.ssp_last_auto_poll = Some(Instant::now());
    std::thread::spawn(move || {
        let evt = match crate::ssp_relay::poll_and_apply_ssp_sync(&mut vault, network, true) {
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
    let tx = state.ssp_tx.clone();
    state.ssp_poll_inflight = true;
    state.wallet_status = Some("Posting 2-of-2 tx to SSP relay (notifying phone)...".to_string());
    std::thread::spawn(move || {
        let client = crate::ssp_relay::SspRelayClient::new(&vault.relay_url);
        let evt = match client.post_action(&vault, &prepared.action) {
            Ok(()) => SspAsyncEvent::ActionPosted {
                to_address: prepared.to_address,
                amount_zat: prepared.amount_zat,
                fee_zat: prepared.fee_zat,
                offline_qr: prepared.offline_sign_qr,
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
                    let save_res = if let Some(rt) = runtime {
                        let _ssp_lock = crate::ssp::ssp_vault_lock().lock();
                        if let Ok(mut guard) = rt.wallet.lock() {
                            let res = updated_vault.save_with_wallet(&state.data_dir, &guard);
                            if res.is_ok() {
                                if let Ok(addrs) =
                                    updated_vault.derive_flux_receive_addresses(state.network)
                                {
                                    for a in &addrs {
                                        let _ = guard.import_redeem_script(a.redeem_script.clone());
                                    }
                                }
                            }
                            res
                        } else {
                            Err("wallet lock poisoned".to_string())
                        }
                    } else {
                        let _ssp_lock = crate::ssp::ssp_vault_lock().lock();
                        updated_vault.save(&state.data_dir)
                    };
                    if let Err(err) = save_res {
                        state.wallet_status =
                            Some(format!("Failed to save synced SSP vault: {err}"));
                    }
                    state.ssp_qr_step = if updated_vault.is_paired_flux() {
                        2
                    } else if updated_vault.is_paired_identity() {
                        1
                    } else {
                        0
                    };
                    let msg = if outcome.paired_flux_now {
                        "✓ Paired! SSP 2-of-2 Flux addresses are ready."
                    } else if outcome.requested_flux_one_tap {
                        "✓ BTC paired! Sent one-tap Flux sync push to your SSP Key phone."
                    } else if outcome.paired_btc_now {
                        "✓ BTC identity paired! Scan Step 2 Flux QR in SSP Key."
                    } else {
                        "SSP 2-of-2 keys synced from relay."
                    };
                    state.ssp_vault = Some(updated_vault);
                    state.wallet_status = Some(msg.to_string());
                    state.wallet_force_refresh = true;
                } else if !silent {
                    state.wallet_status = Some(if outcome.fetched_records == 0 {
                        "No sync records yet — scan Step 1 BTC QR in SSP Key mobile app."
                            .to_string()
                    } else {
                        "SSP keys already up to date.".to_string()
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
            } => {
                state.ssp_pending_tx = Some(SspPendingApproval {
                    to_address: to_address.clone(),
                    amount_zat,
                    fee_zat,
                    started_at: Instant::now(),
                    offline_qr,
                });
                state.ssp_last_auto_poll = Some(Instant::now());
                state.wallet_status = Some(format!(
                    "◐ Phone notified! Tap Approve in SSP Key to send {} FLUX → {}",
                    crate::format_amount(amount_zat as i128),
                    shorten(&to_address, 18)
                ));
            }
            SspAsyncEvent::ActionPostFailed(err) => {
                state.wallet_status = Some(format!("Failed to notify SSP relay: {err}"));
            }
            SspAsyncEvent::ActionPolled(outcome) => match outcome {
                crate::ssp_relay::SspTxActionOutcome::Pending => {
                    if let Some(pending) = state.ssp_pending_tx.as_ref() {
                        if pending.started_at.elapsed() >= Duration::from_secs(120) {
                            state.ssp_pending_tx = None;
                            state.wallet_status = Some(
                                "Timed out waiting for SSP Key phone approval (120s).".to_string(),
                            );
                        }
                    }
                }
                crate::ssp_relay::SspTxActionOutcome::ApprovedTxid(txid) => {
                    state.ssp_pending_tx = None;
                    state.wallet_status =
                        Some(format!("✓ Approved & broadcast by SSP Key! txid: {txid}"));
                    state.wallet_force_refresh = true;
                }
                crate::ssp_relay::SspTxActionOutcome::ApprovedRawTx(raw_tx) => {
                    state.ssp_pending_tx = None;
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
                    state.wallet_status = Some(format!("✗ {reason}"));
                }
            },
            SspAsyncEvent::ActionPollError(err) => {
                state.wallet_status = Some(format!("SSP approval poll error: {err}"));
            }
        }
    }
    changed
}

fn tui_ssp_poll_relay(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status =
            Some("Remote attach mode: SSP relay poll requires local TUI.".to_string());
        return;
    }
    if let Err(err) = tui_ensure_ssp_vault(state, wallet_ops) {
        state.wallet_status = Some(format!("SSP init failed: {err}"));
        return;
    }
    state.wallet_status = Some("Polling SSP relay...".to_string());
    spawn_ssp_sync_poll(state, false);
}

fn tui_ssp_toggle_relay(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if !state.can_use_ssp() {
        state.wallet_status =
            Some("Remote attach mode: relay toggle requires local TUI.".to_string());
        return;
    }
    if let Err(err) = tui_ensure_ssp_vault(state, wallet_ops) {
        state.wallet_status = Some(format!("SSP init failed: {err}"));
        return;
    }
    let local_url = crate::built_in_ssp_relay_client_url()
        .unwrap_or_else(|| "http://127.0.0.1:3080".to_string());
    let _ssp_lock = match crate::ssp::ssp_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("SSP vault lock poisoned.".to_string());
            return;
        }
    };
    if let Some(vault) = state.ssp_vault.as_mut() {
        let is_public = vault.relay_url.contains("relay.sspwallet.io");
        vault.relay_url = if is_public {
            local_url
        } else {
            crate::ssp::DEFAULT_SSP_RELAY_URL.to_string()
        };
        let next = vault.relay_url.clone();
        let save_res = if let Some(ops) = wallet_ops {
            match ops.wallet.lock() {
                Ok(mut guard) => {
                    if let Err(err) = guard.require_unlocked_mut() {
                        Err(err.to_string())
                    } else {
                        vault.save_with_wallet(&state.data_dir, &guard)
                    }
                }
                Err(_) => Err("wallet lock poisoned".to_string()),
            }
        } else {
            vault.save(&state.data_dir)
        };
        match save_res {
            Ok(()) => {
                state.wallet_status = Some(format!("SSP relay switched to {next}"));
            }
            Err(err) => {
                state.wallet_status = Some(format!("Failed to save relay URL: {err}"));
            }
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
    if let Some(existing) = state.pq_vault.as_ref() {
        if !existing.is_sealed() {
            return Ok(());
        }
    }
    let _pq_lock = crate::pq_vault::pq_vault_lock()
        .lock()
        .map_err(|_| "pq vault lock poisoned".to_string())?;
    let store = if let Some(ops) = wallet_ops {
        let mut guard = ops
            .wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        guard.require_unlocked_mut().map_err(|e| e.to_string())?;
        crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?
    } else {
        crate::pq_vault::PqVaultStore::load_or_create(&state.data_dir)?
    };
    state.pq_vault = Some(store);
    // If legacy PQ vaults were migrated out of ssp_vault.json, keep ssp_vault synced.
    if let Ok(loaded_ssp) = crate::ssp::SspVaultState::load(&state.data_dir) {
        state.ssp_vault = loaded_ssp;
    }
    Ok(())
}

fn tui_pq_create_single(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: PQ vault creation requires local TUI.".to_string());
        return;
    }
    let _pq_lock = match crate::pq_vault::pq_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("PQ vault lock poisoned.".to_string());
            return;
        }
    };
    let result = if let Some(ops) = wallet_ops {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String, u32), String> {
            let mut guard = ops
                .wallet
                .lock()
                .map_err(|_| "wallet lock poisoned".to_string())?;
            guard.require_unlocked_mut().map_err(|e| e.to_string())?;
            let mut store =
                crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
            let (vault, rec) =
                store.allocate_deterministic_single(state.network, unix_seconds())?;
            store.save_with_wallet(&state.data_dir, &guard)?;
            let _ = guard.import_redeem_script(vault.redeem_script.clone());
            Ok((
                store,
                vault.address.clone(),
                rec.derivation_index.unwrap_or(0),
            ))
        })()
    } else {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String, u32), String> {
            let mut store = crate::pq_vault::PqVaultStore::load_or_create(&state.data_dir)?;
            let (vault, rec) =
                store.allocate_deterministic_single(state.network, unix_seconds())?;
            store.save(&state.data_dir)?;
            Ok((
                store,
                vault.address.clone(),
                rec.derivation_index.unwrap_or(0),
            ))
        })()
    };
    match result {
        Ok((store, address, idx)) => {
            state.pq_vault = Some(store);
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
        state.wallet_status =
            Some("Remote attach mode: PQ vault creation requires local TUI.".to_string());
        return;
    }
    let _pq_lock = match crate::pq_vault::pq_vault_lock().lock() {
        Ok(lock) => lock,
        Err(_) => {
            state.wallet_status = Some("PQ vault lock poisoned.".to_string());
            return;
        }
    };
    let result = if let Some(ops) = wallet_ops {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String, u32), String> {
            let mut guard = ops
                .wallet
                .lock()
                .map_err(|_| "wallet lock poisoned".to_string())?;
            guard.require_unlocked_mut().map_err(|e| e.to_string())?;
            let mut store =
                crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&state.data_dir, &guard)?;
            let (vault, rec) =
                store.allocate_deterministic_multisig(state.network, unix_seconds())?;
            store.save_with_wallet(&state.data_dir, &guard)?;
            let _ = guard.import_redeem_script(vault.redeem_script.clone());
            Ok((
                store,
                vault.address.clone(),
                rec.derivation_index.unwrap_or(0),
            ))
        })()
    } else {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String, u32), String> {
            let mut store = crate::pq_vault::PqVaultStore::load_or_create(&state.data_dir)?;
            let (vault, rec) =
                store.allocate_deterministic_multisig(state.network, unix_seconds())?;
            store.save(&state.data_dir)?;
            Ok((
                store,
                vault.address.clone(),
                rec.derivation_index.unwrap_or(0),
            ))
        })()
    };
    match result {
        Ok((store, address, idx)) => {
            state.pq_vault = Some(store);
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
    state.pq_seed_revealed = false;
    state.pq_seed_confirm_rotate = false;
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
    state.pq_recover_seed_input.clear();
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
    let bal = state.pq_balance_for(&rec.address);
    let total = bal.total_zat();
    if total <= 10_000 {
        state.wallet_status = Some(
            "Selected PQ vault has no spendable balance yet (deposit FLUX to its t3… address first)."
                .to_string(),
        );
        return;
    }
    let max_sweep = total.saturating_sub(10_000);
    state.wallet_modal = Some(WalletModal::PqSweep);
    state.wallet_send_form = WalletSendForm {
        focus: WalletSendField::To,
        to: String::new(),
        amount: crate::format_amount(max_sweep as i128),
        subtract_fee: false,
    };
}

fn tui_pq_toggle_archive(state: &mut TuiState, wallet_ops: Option<&InProcessWalletOps<'_>>) {
    if state.is_remote {
        state.wallet_status =
            Some("Remote attach mode: archiving PQ vaults requires local TUI.".to_string());
        return;
    }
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
    let res = if let Some(ops) = wallet_ops {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String), String> {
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
            Ok((store, msg))
        })()
    } else {
        (|| -> Result<(crate::pq_vault::PqVaultStore, String), String> {
            let mut store = crate::pq_vault::PqVaultStore::load_or_create(&state.data_dir)?;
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
            store.save(&state.data_dir)?;
            Ok((store, msg))
        })()
    };
    match res {
        Ok((store, msg)) => {
            state.pq_vault = Some(store);
            state.clamp_pq_selection();
            state.wallet_status = Some(msg);
        }
        Err(err) => {
            state.wallet_status = Some(format!("Failed to save PQ vault archive state: {err}"));
        }
    }
}

fn header_tab_at(state: &TuiState, area: Rect, column: u16, row: u16) -> Option<Screen> {
    if row != area.y || column < area.x || column >= area.x.saturating_add(area.width) {
        return None;
    }
    match state.button_at(column, row) {
        Some(UiButtonAction::Screen(screen)) => Some(screen),
        _ => None,
    }
}

fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

fn render_vertical_scrollbar(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    content_length: usize,
    position: usize,
    viewport_length: usize,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .style(Style::default().fg(THEME.muted).bg(THEME.panel));

    let mut scrollbar_state = ScrollbarState::new(content_length)
        .position(position)
        .viewport_content_length(viewport_length);

    frame.render_stateful_widget(scrollbar, area, &mut scrollbar_state);
}

fn layout_areas(state: &TuiState, area: Rect) -> (Rect, Rect, Rect, Rect) {
    let command_height = if state.command_mode { 10 } else { 1 };
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(command_height),
        ])
        .split(area);

    let sidebar_width = if area.width >= 110 { 38 } else { 32 };
    let middle = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(sidebar_width),
        ])
        .split(vertical[1]);

    (vertical[0], middle[0], middle[2], vertical[2])
}

fn command_palette_areas(area: Rect) -> Option<(Rect, Rect)> {
    if area.width < 3 || area.height < 3 {
        return None;
    }
    let inner = Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    if inner.height < 2 {
        return None;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    Some((chunks[0], chunks[1]))
}

fn wallet_qr_modal_area(area: Rect) -> Rect {
    centered_rect(60, 75, area)
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct RemoteNetTotals {
    bytes_recv: u64,
    bytes_sent: u64,
    connections: usize,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct RemotePeerInfo {
    addr: String,
    kind: String,
    inbound: bool,
    version: i32,
    start_height: i32,
    user_agent: String,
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
            Self::TransparentChange => "t (change)",
            Self::TransparentWatch => "t (watch-only)",
            Self::Sapling => "z",
            Self::SaplingWatch => "z (watch)",
        }
    }

    fn hidden_in_basic(self) -> bool {
        matches!(
            self,
            Self::TransparentChange | Self::TransparentWatch | Self::SaplingWatch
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
}

#[derive(Clone, Debug)]
struct SspPendingApproval {
    to_address: String,
    amount_zat: i64,
    fee_zat: i64,
    started_at: Instant,
    offline_qr: String,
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

#[derive(Clone, Debug, Default)]
struct WalletSendForm {
    to: String,
    amount: String,
    subtract_fee: bool,
    focus: WalletSendField,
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

#[derive(Clone, Debug)]
struct SetupWizard {
    data_dir: PathBuf,
    active_data_dir: PathBuf,
    conf_path: PathBuf,
    data_sets: Vec<PathBuf>,
    data_set_index: usize,
    delete_confirm: Option<(PathBuf, Instant)>,
    network: Network,
    profile: RunProfile,
    header_lead: i32,
    rpc_user: String,
    rpc_pass: String,
    show_pass: bool,
    status: Option<String>,
}

impl SetupWizard {
    fn new(data_dir: PathBuf, conf_path: PathBuf, network: Network, header_lead: i32) -> Self {
        let mut wizard = Self {
            data_dir: data_dir.clone(),
            active_data_dir: data_dir,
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
                    if !path.is_dir() {
                        continue;
                    }
                    let name = path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("");
                    if !name.starts_with("data") {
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
        self.conf_path = self.data_dir.join("flux.conf");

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

        if let Some((user, pass)) = self.read_rpc_from_conf() {
            self.rpc_user = user;
            self.rpc_pass = pass;
        }
        self.delete_confirm = None;
    }

    fn read_rpc_from_conf(&self) -> Option<(String, String)> {
        let Ok(Some(conf)) = crate::load_flux_conf(&self.conf_path) else {
            return None;
        };
        let user = conf
            .get("rpcuser")
            .and_then(|values| values.last())
            .cloned();
        let pass = conf
            .get("rpcpassword")
            .and_then(|values| values.last())
            .cloned();
        match (user, pass) {
            (Some(user), Some(pass)) => Some((user, pass)),
            _ => None,
        }
    }

    fn datadir_pointer_path(&self) -> PathBuf {
        self.active_data_dir
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(crate::DATADIR_POINTER_FILE_NAME)
    }

    fn write_datadir_pointer(&self) -> Result<(), String> {
        let pointer_path = self.datadir_pointer_path();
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
        self.conf_path = self.data_dir.join("flux.conf");
        if let Some((user, pass)) = self.read_rpc_from_conf() {
            self.rpc_user = user;
            self.rpc_pass = pass;
        }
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

    fn move_data_set(&mut self, delta: i32) {
        if self.data_sets.is_empty() {
            return;
        }
        let len = self.data_sets.len();
        let current = self.data_set_index as i32;
        let next = (current + delta).clamp(0, (len - 1) as i32) as usize;
        if next != self.data_set_index {
            self.data_set_index = next;
            if let Some(path) = self.data_sets.get(next) {
                self.status = Some(format!("Highlight {} (Enter to select)", path.display()));
            }
        }
        self.delete_confirm = None;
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
            .unwrap_or_else(|| std::path::Path::new("."));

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

    fn request_delete_selected(&mut self) -> Result<(), String> {
        let Some(target) = self.data_sets.get(self.data_set_index).cloned() else {
            return Ok(());
        };
        if target == self.active_data_dir {
            self.status = Some("Cannot delete active data dir".to_string());
            return Ok(());
        }
        let now = Instant::now();
        if let Some((pending, since)) = self.delete_confirm.as_ref() {
            if pending == &target && now.duration_since(*since) <= Duration::from_secs(5) {
                fs::remove_dir_all(&target).map_err(|err| format!("delete failed: {err}"))?;
                if target == self.data_dir {
                    self.data_dir = self.active_data_dir.clone();
                    self.conf_path = self.data_dir.join("flux.conf");
                    if let Some((user, pass)) = self.read_rpc_from_conf() {
                        self.rpc_user = user;
                        self.rpc_pass = pass;
                    }
                    let _ = self.write_datadir_pointer();
                }
                self.status = Some(format!("Deleted {}", target.display()));
                self.delete_confirm = None;
                self.refresh_data_sets();
                return Ok(());
            }
        }
        self.delete_confirm = Some((target.clone(), now));
        self.status = Some(format!("Press d again to delete {}", target.display()));
        Ok(())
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

        // Preserve existing non-wizard directives (tor, proxy, addnode, externalip, lite,
        // fluxnode*, zmqpub*, ssprelay*, custom settings/comments) so saving the wizard
        // never silently strips Tor privacy or operator settings.
        let wizard_keys: &[&str] = &[
            "profile",
            "testnet",
            "regtest",
            "headerlead",
            "rpcuser",
            "rpcpassword",
            "rpcbind",
            "rpcport",
            "rpcallowip",
        ];
        let mut preserved_lines: Vec<String> = Vec::new();
        if let Ok(existing) = fs::read_to_string(&self.conf_path) {
            for raw_line in existing.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty()
                    || trimmed == "# fluxd-rust configuration file"
                    || trimmed == "# Generated by the in-process TUI setup wizard."
                    || trimmed == "# Preserved operator settings:"
                {
                    continue;
                }
                if let Some((k, _)) = trimmed.split_once('=') {
                    let key_lower = k.trim().to_ascii_lowercase();
                    if wizard_keys.contains(&key_lower.as_str()) {
                        continue;
                    }
                }
                preserved_lines.push(raw_line.to_string());
            }
        }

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
        writeln!(&mut contents).ok();
        writeln!(&mut contents, "rpcuser={}", self.rpc_user).ok();
        writeln!(&mut contents, "rpcpassword={}", self.rpc_pass).ok();
        writeln!(&mut contents, "rpcbind=127.0.0.1").ok();
        writeln!(
            &mut contents,
            "rpcport={}",
            crate::default_rpc_addr(self.network).port()
        )
        .ok();
        writeln!(&mut contents, "rpcallowip=127.0.0.1").ok();
        if !preserved_lines.is_empty() {
            writeln!(&mut contents).ok();
            writeln!(&mut contents, "# Preserved operator settings:").ok();
            for line in &preserved_lines {
                writeln!(&mut contents, "{line}").ok();
            }
        }

        let mut backup: Option<PathBuf> = None;
        if self.conf_path.exists() {
            let suffix = unix_seconds();
            let backup_name = format!("flux.conf.bak.{suffix}");
            let backup_dir = self
                .conf_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(self.data_dir.as_path());
            let backup_path = backup_dir.join(backup_name);
            if let Err(_err) = fs::rename(&self.conf_path, &backup_path) {
                fs::copy(&self.conf_path, &backup_path)
                    .map_err(|err| format!("failed to backup existing flux.conf: {err}"))?;
                fs::remove_file(&self.conf_path)
                    .map_err(|err| format!("failed to remove old flux.conf: {err}"))?;
            }
            backup = Some(backup_path);
        }

        fs::write(&self.conf_path, contents)
            .map_err(|err| format!("failed to write flux.conf: {err}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.conf_path, fs::Permissions::from_mode(0o600));
        }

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
    help_return: Screen,
    setup_return: Screen,
    advanced: bool,
    is_remote: bool,
    local_ssp_enabled: bool,
    last_snapshot: Option<StatsSnapshot>,
    last_rate_snapshot: Option<StatsSnapshot>,
    last_error: Option<String>,
    startup_status: Option<String>,
    blocks_per_sec: Option<f64>,
    headers_per_sec: Option<f64>,
    orphan_count: Option<usize>,
    orphan_bytes: Option<usize>,
    mempool_detail: Option<RemoteMempoolSummary>,
    logs_min_level: logging::Level,
    logs_follow: bool,
    logs_paused: bool,
    logs_scroll: u16,
    logs: Vec<logging::CapturedLog>,
    remote_logs: Vec<RemoteLogEntry>,
    remote_logs_supported: bool,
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
    wallet_show_qr: bool,
    wallet_qr_expanded: bool,
    wallet_status: Option<String>,
    wallet_force_refresh: bool,
    wallet_select_after_refresh: Option<String>,
    wallet_modal: Option<WalletModal>,
    wallet_send_form: WalletSendForm,
    wallet_import_watch_form: WalletImportWatchForm,
    data_dir: PathBuf,
    network: Network,
    wallet_mode: WalletMode,
    ssp_vault: Option<crate::ssp::SspVaultState>,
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
    pq_recover_seed_input: String,
    pq_seed_revealed: bool,
    pq_seed_confirm_rotate: bool,
    setup: Option<SetupWizard>,
    bps_history: RateHistory,
    hps_history: RateHistory,
    peers_scroll: u16,
    remote_peers: Vec<RemotePeerInfo>,
    remote_net_totals: Option<RemoteNetTotals>,
    command_mode: bool,
    command_input: String,
    command_selected: usize,
    command_status: Option<String>,
    mouse_capture: bool,
    last_ctrl_c: Option<Instant>,
    confirm_quit_until: Option<Instant>,
    splash_started_at: Option<Instant>,
    ui_buttons: Vec<UiButton>,
    hovered_button: Option<UiButtonAction>,
}

impl TuiState {
    fn new() -> Self {
        let (ssp_tx, ssp_rx) = crossbeam_channel::unbounded();
        Self {
            screen: Screen::Monitor,
            help_return: Screen::Monitor,
            setup_return: Screen::Monitor,
            advanced: false,
            is_remote: false,
            local_ssp_enabled: false,
            last_snapshot: None,
            last_rate_snapshot: None,
            last_error: None,
            startup_status: None,
            blocks_per_sec: None,
            headers_per_sec: None,
            orphan_count: None,
            orphan_bytes: None,
            mempool_detail: None,
            logs_min_level: logging::Level::Info,
            logs_follow: true,
            logs_paused: false,
            logs_scroll: 0,
            logs: Vec::new(),
            remote_logs: Vec::new(),
            remote_logs_supported: false,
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
            wallet_show_qr: true,
            wallet_qr_expanded: false,
            wallet_status: None,
            wallet_force_refresh: false,
            wallet_select_after_refresh: None,
            wallet_modal: None,
            wallet_send_form: WalletSendForm::default(),
            wallet_import_watch_form: WalletImportWatchForm::default(),
            data_dir: PathBuf::from("."),
            network: Network::Mainnet,
            wallet_mode: WalletMode::Standard,
            ssp_vault: None,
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
            pq_recover_seed_input: String::new(),
            pq_seed_revealed: false,
            pq_seed_confirm_rotate: false,
            setup: None,
            bps_history: RateHistory::new(HISTORY_SAMPLES),
            hps_history: RateHistory::new(HISTORY_SAMPLES),
            peers_scroll: 0,
            remote_peers: Vec::new(),
            remote_net_totals: None,
            command_mode: false,
            command_input: String::new(),
            command_selected: 0,
            command_status: None,
            mouse_capture: true,
            last_ctrl_c: None,
            confirm_quit_until: None,
            splash_started_at: Some(Instant::now()),
            ui_buttons: Vec::with_capacity(24),
            hovered_button: None,
        }
    }

    fn clear_buttons(&mut self) {
        self.ui_buttons.clear();
    }

    fn can_use_ssp(&self) -> bool {
        !self.is_remote || self.local_ssp_enabled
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

    fn reload_ssp_vault(&mut self) {
        if !self.can_use_ssp() {
            return;
        }
        if let Ok(loaded_pq) = crate::pq_vault::PqVaultStore::load_or_migrate(&self.data_dir) {
            self.pq_vault = loaded_pq;
        }
        if let Ok(loaded) = crate::ssp::SspVaultState::load(&self.data_dir) {
            self.ssp_vault = loaded;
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
                            "Offline Sign QR (Scan in SSP Key)".to_string(),
                            pending.offline_qr.clone(),
                        ));
                    }
                }
                let vault = self.ssp_vault.as_ref()?;
                match self.ssp_qr_step {
                    0 => Some((
                        "Step 1 · Scan in SSP Key (BTC Identity)".to_string(),
                        vault.identity_pairing_qr(),
                    )),
                    1 => Some((
                        "Step 2 · Scan in SSP Key (Flux Chain)".to_string(),
                        vault.flux_pairing_qr(self.network),
                    )),
                    _ => {
                        let addrs = vault.derive_flux_receive_addresses(self.network).ok()?;
                        let idx = self.ssp_selected_addr.min(addrs.len().saturating_sub(1));
                        addrs.get(idx).map(|a| {
                            (
                                format!("SSP 2-of-2 Receive #{}", a.address_index),
                                a.address.clone(),
                            )
                        })
                    }
                }
            }
            WalletMode::PqVault => {
                let rec = self.selected_pq_vault()?;
                if rec.archived {
                    return None;
                }
                let title = if rec.kind == "pq_2of2_multisig" {
                    "2-of-2 Quantum Multisig Vault"
                } else {
                    "1-of-1 Post Quantum Hash Vault"
                };
                Some((title.to_string(), rec.address.clone()))
            }
        }
    }

    fn register_button(&mut self, rect: Rect, action: UiButtonAction) {
        self.ui_buttons.push(UiButton { rect, action });
    }

    fn button_at(&self, col: u16, row: u16) -> Option<UiButtonAction> {
        self.ui_buttons
            .iter()
            .rev()
            .find(|btn| rect_contains(btn.rect, col, row))
            .map(|btn| btn.action)
    }

    fn update_hover(&mut self, col: u16, row: u16) -> bool {
        let next = self.button_at(col, row);
        if next != self.hovered_button {
            self.hovered_button = next;
            true
        } else {
            false
        }
    }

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
            return true;
        }
        false
    }

    fn dismiss_splash(&mut self) -> bool {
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

    fn toggle_help(&mut self) {
        match self.screen {
            Screen::Help => {
                self.screen = self.help_return;
            }
            other => {
                self.help_return = other;
                self.screen = Screen::Help;
            }
        }
    }

    fn toggle_setup(&mut self) {
        match self.screen {
            Screen::Setup => {
                self.screen = self.setup_return;
            }
            other => {
                self.setup_return = other;
                self.screen = Screen::Setup;
                if let Some(setup) = self.setup.as_mut() {
                    setup.refresh_data_sets();
                }
            }
        };
    }

    fn cycle_screen(&mut self) {
        self.screen = match self.screen {
            Screen::Monitor => Screen::Fluxnode,
            Screen::Fluxnode => Screen::Peers,
            Screen::Peers => Screen::Db,
            Screen::Db => Screen::Mempool,
            Screen::Mempool => Screen::Wallet,
            Screen::Wallet => Screen::Logs,
            Screen::Logs => Screen::Stats,
            Screen::Stats => Screen::Monitor,
            Screen::Setup => self.setup_return,
            Screen::Help => self.help_return,
        };
    }

    fn cycle_screen_reverse(&mut self) {
        self.screen = match self.screen {
            Screen::Monitor => Screen::Stats,
            Screen::Fluxnode => Screen::Monitor,
            Screen::Peers => Screen::Fluxnode,
            Screen::Db => Screen::Peers,
            Screen::Mempool => Screen::Db,
            Screen::Wallet => Screen::Mempool,
            Screen::Logs => Screen::Wallet,
            Screen::Stats => Screen::Logs,
            Screen::Setup => self.setup_return,
            Screen::Help => self.help_return,
        };
    }

    fn toggle_advanced(&mut self) {
        self.advanced = !self.advanced;
        self.wallet_clamp_selection();
    }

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

        self.last_rate_snapshot = Some(snapshot.clone());
        self.last_snapshot = Some(snapshot);
        self.last_error = None;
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
    }

    fn wallet_visible_indices(&self) -> Vec<usize> {
        self.wallet_addresses
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                if self.advanced {
                    return Some(idx);
                }
                if !row.kind.hidden_in_basic() {
                    return Some(idx);
                }
                match row.kind {
                    WalletAddressKind::TransparentChange | WalletAddressKind::TransparentWatch => {
                        let total = row
                            .transparent_balance
                            .as_ref()
                            .map(|bucket| {
                                bucket
                                    .confirmed
                                    .saturating_add(bucket.unconfirmed)
                                    .saturating_add(bucket.immature)
                            })
                            .unwrap_or(0);
                        if total != 0 {
                            Some(idx)
                        } else {
                            None
                        }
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
        let next_pos = (current_pos + delta).clamp(0, max_pos) as usize;
        self.wallet_selected_address = visible[next_pos];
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

    fn update_logs(&mut self, logs: Vec<logging::CapturedLog>) {
        self.logs = logs;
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
            self.logs_follow = false;
        } else {
            self.logs_follow = true;
            self.logs_scroll = 0;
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

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|err| err.to_string())?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, Hide, EnableMouseCapture)
            .map_err(|err| err.to_string())?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, LeaveAlternateScreen, DisableMouseCapture);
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
}

pub fn run_tui(
    data_dir: PathBuf,
    conf_path: PathBuf,
    start_in_setup: bool,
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
    logging::set_stderr_enabled(false);
    let _guard = match TerminalGuard::enter() {
        Ok(guard) => guard,
        Err(err) => {
            logging::set_stderr_enabled(true);
            return Err(err);
        }
    };
    let stdout = io::stdout();

    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend).map_err(|err| err.to_string())?;
    terminal.clear().map_err(|err| err.to_string())?;

    let mut state = TuiState::new();
    state.data_dir = data_dir.clone();
    state.network = network;
    state.reload_ssp_vault();
    state.setup = Some(SetupWizard::new(data_dir, conf_path, network, header_lead));
    if start_in_setup {
        state.screen = Screen::Setup;
        state.setup_return = Screen::Monitor;
    }
    set_mouse_capture(state.mouse_capture)?;
    let mut next_sample = Instant::now();
    let mut next_wallet_refresh = Instant::now();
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

        if state.clear_expired_quit_confirm() || state.finish_splash_if_elapsed() {
            needs_redraw = true;
        }
        if drain_ssp_async_events(
            &mut state,
            runtime.as_ref(),
            mempool_flags.as_ref(),
            chain_params.as_ref(),
        ) {
            needs_redraw = true;
        }
        // Background SSP polling: never blocks the TUI event loop.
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
                        state.update_snapshot(snapshot);
                        let (orphan_count, orphan_bytes) = match runtime.mempool.lock() {
                            Ok(guard) => (Some(guard.orphan_count()), Some(guard.orphan_bytes())),
                            Err(_) => (None, None),
                        };
                        state.update_orphans(orphan_count, orphan_bytes);
                        if matches!(state.screen, Screen::Mempool) && state.advanced {
                            state.mempool_detail = compute_mempool_detail(runtime.mempool.as_ref());
                        } else {
                            state.mempool_detail = None;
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

            if matches!(state.screen, Screen::Logs | Screen::Monitor) && !state.logs_paused {
                let limit = if matches!(state.screen, Screen::Logs) {
                    LOG_SNAPSHOT_LIMIT
                } else {
                    64
                };
                state.update_logs(logging::capture_snapshot(limit));
            }
            if matches!(state.screen, Screen::Wallet)
                && (now >= next_wallet_refresh || state.wallet_force_refresh)
            {
                state.reload_ssp_vault();
                let tip_height = state
                    .last_snapshot
                    .as_ref()
                    .map(|snap| snap.best_block_height);
                if let Some(runtime) = runtime.as_ref() {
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
                            state.wallet_pending_ops = details.pending_ops;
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

        let next_wake = if state.splash_active() {
            next_splash_frame.min(next_sample)
        } else {
            next_sample
        };
        let poll_timeout =
            next_wake
                .saturating_duration_since(Instant::now())
                .min(if state.splash_active() {
                    SPLASH_FRAME_INTERVAL
                } else {
                    UI_TICK
                });
        if event::poll(poll_timeout).map_err(|err| err.to_string())? {
            match event::read().map_err(|err| err.to_string())? {
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Press {
                        if state.dismiss_splash() {
                            needs_redraw = true;
                            continue;
                        }
                        let wallet_ops = if state.is_remote {
                            None
                        } else {
                            runtime.as_ref().and_then(|runtime| {
                                mempool_flags.as_ref().map(|flags| InProcessWalletOps {
                                    chainstate: runtime.chainstate.as_ref(),
                                    mempool: runtime.mempool.as_ref(),
                                    mempool_policy: runtime.mempool_policy.as_ref(),
                                    mempool_metrics: runtime.mempool_metrics.as_ref(),
                                    fee_estimator: runtime.fee_estimator.as_ref(),
                                    tx_confirm_target: runtime.tx_confirm_target,
                                    mempool_flags: flags,
                                    wallet: runtime.wallet.as_ref(),
                                    chain_params: chain_params.as_ref(),
                                    tx_announce: &runtime.tx_announce,
                                })
                            })
                        };
                        needs_redraw = true;
                        if handle_key(key, &mut state, &shutdown_tx, wallet_ops.as_ref())? {
                            break;
                        }
                    }
                }
                Event::Mouse(event) => {
                    if state.splash_active() {
                        if matches!(
                            event.kind,
                            MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                        ) {
                            state.dismiss_splash();
                            needs_redraw = true;
                        }
                    } else if matches!(event.kind, MouseEventKind::Moved) {
                        if state.update_hover(event.column, event.row) {
                            needs_redraw = true;
                        }
                    } else {
                        let size = terminal.size().map_err(|err| err.to_string())?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        let wallet_ops = if state.is_remote {
                            None
                        } else {
                            runtime.as_ref().and_then(|runtime| {
                                mempool_flags.as_ref().map(|flags| InProcessWalletOps {
                                    chainstate: runtime.chainstate.as_ref(),
                                    mempool: runtime.mempool.as_ref(),
                                    mempool_policy: runtime.mempool_policy.as_ref(),
                                    mempool_metrics: runtime.mempool_metrics.as_ref(),
                                    fee_estimator: runtime.fee_estimator.as_ref(),
                                    tx_confirm_target: runtime.tx_confirm_target,
                                    mempool_flags: flags,
                                    wallet: runtime.wallet.as_ref(),
                                    chain_params: chain_params.as_ref(),
                                    tx_announce: &runtime.tx_announce,
                                })
                            })
                        };
                        needs_redraw = true;
                        if handle_mouse(event, &mut state, area, &shutdown_tx, wallet_ops.as_ref())?
                        {
                            break;
                        }
                    }
                }
                Event::Resize(_, _) => {
                    terminal.clear().map_err(|err| err.to_string())?;
                    needs_redraw = true;
                }
                _ => {}
            }
        }
    }

    terminal.show_cursor().map_err(|err| err.to_string())?;
    logging::set_stderr_enabled(true);
    Ok(())
}

pub fn run_remote_tui(endpoint: String, data_dir: PathBuf, network: Network) -> Result<(), String> {
    let endpoint = endpoint.trim().to_string();
    if endpoint.is_empty() {
        return Err("missing --tui-attach endpoint".to_string());
    }
    let is_local_attach = parse_remote_host_port(&endpoint)
        .map(|(host, _)| is_loopback_host(&host))
        .unwrap_or(false);

    logging::set_stderr_enabled(false);
    let _guard = TerminalGuard::enter()?;
    let stdout = io::stdout();
    let term_backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(term_backend).map_err(|err| err.to_string())?;
    terminal.clear().map_err(|err| err.to_string())?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let peer_registry = PeerRegistry::default();
    let net_totals = NetTotals::default();
    let chain_params = fluxd_consensus::params::chain_params(network);

    let mut state = TuiState::new();
    state.is_remote = true;
    state.data_dir = data_dir;
    state.network = network;
    if is_local_attach {
        state.local_ssp_enabled = true;
        state.reload_ssp_vault();
    }
    state.logs_min_level = logging::Level::Info;
    set_mouse_capture(state.mouse_capture)?;
    let mut next_sample = Instant::now();
    let mut next_peers_refresh = Instant::now();
    let mut next_splash_frame = Instant::now();
    let mut needs_redraw = true;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if state.clear_expired_quit_confirm() || state.finish_splash_if_elapsed() {
            needs_redraw = true;
        }
        if state.can_use_ssp() {
            if drain_ssp_async_events(&mut state, None, None, &chain_params) {
                needs_redraw = true;
            }
            if !state.ssp_poll_inflight
                && matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::SspMultisig)
                && state
                    .ssp_vault
                    .as_ref()
                    .is_some_and(|v| !v.is_paired_flux())
                && state
                    .ssp_last_auto_poll
                    .map(|t| t.elapsed() >= Duration::from_secs(3))
                    .unwrap_or(true)
            {
                spawn_ssp_sync_poll(&mut state, true);
            }
        }

        let now = Instant::now();
        if state.splash_active() && now >= next_splash_frame {
            next_splash_frame = now + SPLASH_FRAME_INTERVAL;
            needs_redraw = true;
        }
        if now >= next_sample {
            match fetch_remote_stats_snapshot(&endpoint) {
                Ok(snapshot) => {
                    state.update_snapshot(snapshot);
                }
                Err(err) => {
                    state.update_error(err);
                }
            }
            next_sample = now + SAMPLE_INTERVAL;
            needs_redraw = true;
        }

        if now >= next_peers_refresh {
            if let Ok(peers) = fetch_remote_peers(&endpoint) {
                state.remote_peers = peers;
            }
            if let Ok(totals) = fetch_remote_net_totals(&endpoint) {
                state.remote_net_totals = Some(totals);
            }
            if !state.logs_paused
                && (matches!(state.screen, Screen::Logs) || state.remote_logs.is_empty())
            {
                if let Ok(logs) = fetch_remote_logs(&endpoint) {
                    state.remote_logs_supported = true;
                    state.remote_logs = logs;
                }
            }
            if matches!(state.screen, Screen::Mempool) && state.advanced {
                if let Ok(detail) = fetch_remote_mempool(&endpoint) {
                    state.mempool_detail = Some(detail);
                }
            } else {
                state.mempool_detail = None;
            }
            next_peers_refresh = now + Duration::from_secs(2);
            needs_redraw = true;
        }

        if needs_redraw {
            terminal
                .draw(|frame| draw(frame, &mut state, &peer_registry, &net_totals))
                .map_err(|err| err.to_string())?;
            needs_redraw = false;
        }

        let next_wake = if state.splash_active() {
            next_splash_frame.min(next_sample)
        } else {
            next_sample.min(next_peers_refresh)
        };
        let poll_timeout =
            next_wake
                .saturating_duration_since(Instant::now())
                .min(if state.splash_active() {
                    SPLASH_FRAME_INTERVAL
                } else {
                    UI_TICK
                });
        if event::poll(poll_timeout).map_err(|err| err.to_string())? {
            match event::read().map_err(|err| err.to_string())? {
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Press {
                        if state.dismiss_splash() {
                            needs_redraw = true;
                            continue;
                        }
                        needs_redraw = true;
                        if handle_key(key, &mut state, &shutdown_tx, None)? {
                            break;
                        }
                    }
                }
                Event::Mouse(event) => {
                    if state.splash_active() {
                        if matches!(
                            event.kind,
                            MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                        ) {
                            state.dismiss_splash();
                            needs_redraw = true;
                        }
                    } else if matches!(event.kind, MouseEventKind::Moved) {
                        if state.update_hover(event.column, event.row) {
                            needs_redraw = true;
                        }
                    } else {
                        let size = terminal.size().map_err(|err| err.to_string())?;
                        let area = Rect::new(0, 0, size.width, size.height);
                        needs_redraw = true;
                        if handle_mouse(event, &mut state, area, &shutdown_tx, None)? {
                            break;
                        }
                    }
                }
                Event::Resize(_, _) => {
                    terminal.clear().map_err(|err| err.to_string())?;
                    needs_redraw = true;
                }
                _ => {}
            }
        }
    }

    terminal.show_cursor().map_err(|err| err.to_string())?;
    logging::set_stderr_enabled(true);
    Ok(())
}

fn fetch_remote_stats_snapshot(endpoint: &str) -> Result<StatsSnapshot, String> {
    fetch_remote_json(endpoint, "/stats")
}

fn fetch_remote_peers(endpoint: &str) -> Result<Vec<RemotePeerInfo>, String> {
    fetch_remote_json(endpoint, "/peers")
}

fn fetch_remote_net_totals(endpoint: &str) -> Result<RemoteNetTotals, String> {
    fetch_remote_json(endpoint, "/nettotals")
}

fn fetch_remote_mempool(endpoint: &str) -> Result<RemoteMempoolSummary, String> {
    fetch_remote_json(endpoint, "/mempool")
}

fn fetch_remote_logs(endpoint: &str) -> Result<Vec<RemoteLogEntry>, String> {
    fetch_remote_json(endpoint, "/logs")
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

fn parse_remote_host_port(endpoint: &str) -> Result<(String, u16), String> {
    let endpoint = endpoint.trim();
    let endpoint = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .unwrap_or(endpoint);
    let authority = endpoint.split('/').next().unwrap_or(endpoint).trim();
    let (host, port) = authority
        .rsplit_once(':')
        .and_then(|(host, port)| port.parse::<u16>().ok().map(|port| (host, port)))
        .unwrap_or((authority, 8080));
    if host.trim().is_empty() {
        return Err("invalid --tui-attach endpoint".to_string());
    }
    Ok((host.to_string(), port))
}

fn fetch_remote_json<T: DeserializeOwned>(endpoint: &str, path: &str) -> Result<T, String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err("invalid remote path".to_string());
    }
    let (host, port) = parse_remote_host_port(endpoint)?;
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr).map_err(|err| format!("connect {addr}: {err}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("write request: {err}"))?;
    let mut response_bytes = Vec::new();
    stream
        .read_to_end(&mut response_bytes)
        .map_err(|err| format!("read response: {err}"))?;

    let response = String::from_utf8(response_bytes)
        .map_err(|_| "remote response not valid utf-8".to_string())?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| "invalid http response".to_string())?;
    let status_line = head.lines().next().unwrap_or_default();
    if !status_line.contains("200") {
        return Err(format!("remote returned '{status_line}'"));
    }

    serde_json::from_str::<T>(body).map_err(|err| format!("invalid json: {err}"))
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

fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    if state.command_mode {
        let suggestions = command_suggestions(&state.command_input);
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                return ctrl_c_exit(state, shutdown_tx);
            }
            (KeyCode::Esc, _) => {
                state.command_mode = false;
                state.command_input.clear();
                state.command_selected = 0;
                return Ok(false);
            }
            (KeyCode::Enter, _) => {
                let selected_index = state
                    .command_selected
                    .min(suggestions.len().saturating_sub(1));
                let mut line = state.command_input.trim().to_string();
                if line.is_empty() || line == "/" {
                    if let Some(spec) = suggestions.get(selected_index) {
                        line = spec.command.to_string();
                    }
                }
                let mut parts = line.split_whitespace();
                let raw_cmd = parts.next().unwrap_or("");
                let arg = parts.next().map(|value| value.to_lowercase());
                state.command_mode = false;
                state.command_input.clear();
                state.command_selected = 0;
                state.command_status = None;

                let spec = if raw_cmd.is_empty() {
                    suggestions.get(selected_index).copied()
                } else {
                    find_command_spec(raw_cmd)
                };

                if let Some(spec) = spec {
                    match spec.action {
                        CommandAction::Navigate(screen) => state.screen = screen,
                        CommandAction::ToggleHelp => state.toggle_help(),
                        CommandAction::ToggleSetup => state.toggle_setup(),
                        CommandAction::ToggleAdvanced => state.toggle_advanced(),
                        CommandAction::ToggleMouseCapture => {
                            state.mouse_capture = !state.mouse_capture;
                            set_mouse_capture(state.mouse_capture)?;
                            state.command_status = Some(if state.mouse_capture {
                                "Mouse capture on".to_string()
                            } else {
                                "Mouse capture off (selection enabled)".to_string()
                            });
                        }
                        CommandAction::Quit => {
                            let _ = shutdown_tx.send(true);
                            return Ok(true);
                        }
                        CommandAction::LogLevel(level) => match level {
                            Some(level) => {
                                state.logs_min_level = level;
                                state.command_status =
                                    Some(format!("Log level: {}", log_level_label(level)));
                            }
                            None => match arg.as_deref() {
                                Some(value) => {
                                    if let Some(level) = parse_log_level(value) {
                                        state.logs_min_level = level;
                                        state.command_status =
                                            Some(format!("Log level: {}", log_level_label(level)));
                                    } else {
                                        state.command_status =
                                            Some(format!("Unknown log level: {value}"));
                                    }
                                }
                                None => {
                                    state.command_status = Some("Usage: /log <level>".to_string());
                                }
                            },
                        },
                        CommandAction::LogsClear => {
                            logging::clear_captured_logs();
                            state.logs.clear();
                            state.logs_scroll = 0;
                            state.logs_follow = true;
                            state.logs_paused = false;
                            state.command_status = Some("Logs cleared".to_string());
                        }
                        CommandAction::LogsPause => {
                            state.toggle_logs_pause();
                            state.command_status = Some(if state.logs_paused {
                                "Logs paused".to_string()
                            } else {
                                "Logs following".to_string()
                            });
                        }
                        CommandAction::LogsFollow => {
                            state.logs_follow = true;
                            state.logs_paused = false;
                            state.logs_scroll = 0;
                            state.command_status = Some("Logs following".to_string());
                        }
                        CommandAction::WalletSend => {
                            state.screen = Screen::Wallet;
                            if state.is_remote {
                                state.wallet_status = Some(
                                    "Remote attach mode: wallet send unavailable.".to_string(),
                                );
                            } else {
                                state.wallet_modal = Some(WalletModal::Send);
                                state.wallet_send_form = WalletSendForm::default();
                            }
                        }
                        CommandAction::WalletWatch => {
                            state.screen = Screen::Wallet;
                            if state.is_remote {
                                state.wallet_status =
                                    Some("Remote attach mode: wallet unavailable.".to_string());
                            } else {
                                state.wallet_modal = Some(WalletModal::ImportWatch);
                                state.wallet_import_watch_form = WalletImportWatchForm::default();
                            }
                        }
                        CommandAction::WalletNewTransparent => {
                            state.screen = Screen::Wallet;
                            if state.is_remote {
                                state.wallet_status =
                                    Some("Remote attach mode: wallet unavailable.".to_string());
                            } else if let Some(ops) = wallet_ops {
                                let address_res = {
                                    let guard = ops
                                        .wallet
                                        .lock()
                                        .map_err(|_| "wallet lock poisoned".to_string());
                                    match guard {
                                        Ok(mut g) => {
                                            g.generate_new_address(true).map_err(|e| e.to_string())
                                        }
                                        Err(e) => Err(e),
                                    }
                                };
                                match address_res {
                                    Ok(address) => {
                                        state.wallet_status = Some(format!("Generated {address}"));
                                        state.wallet_select_after_refresh = Some(address);
                                        state.wallet_force_refresh = true;
                                    }
                                    Err(e) => state.command_status = Some(format!("Error: {e}")),
                                }
                            } else {
                                state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
                            }
                        }
                        CommandAction::WalletNewSapling => {
                            state.screen = Screen::Wallet;
                            if state.is_remote {
                                state.wallet_status =
                                    Some("Remote attach mode: wallet unavailable.".to_string());
                            } else if let Some(ops) = wallet_ops {
                                let res = {
                                    let guard = ops
                                        .wallet
                                        .lock()
                                        .map_err(|_| "wallet lock poisoned".to_string());
                                    match guard {
                                        Ok(mut g) => {
                                            let had_keys = g.has_sapling_keys();
                                            match g.generate_new_sapling_address_bytes() {
                                                Ok(bytes) => {
                                                    if !had_keys {
                                                        if let Err(e) = g
                                                            .ensure_sapling_scan_initialized_to_tip(
                                                                ops.chainstate,
                                                            )
                                                        {
                                                            Err(e.to_string())
                                                        } else {
                                                            Ok(bytes)
                                                        }
                                                    } else {
                                                        Ok(bytes)
                                                    }
                                                }
                                                Err(e) => Err(e.to_string()),
                                            }
                                        }
                                        Err(e) => Err(e),
                                    }
                                };
                                match res {
                                    Ok(bytes) => {
                                        let hrp = match ops.chain_params.network {
                                            Network::Mainnet => "za",
                                            Network::Testnet => "ztestacadia",
                                            Network::Regtest => "zregtestsapling",
                                        };
                                        match Hrp::parse(hrp) {
                                            Ok(hrp) => match bech32::encode::<Bech32>(
                                                hrp,
                                                bytes.as_slice(),
                                            ) {
                                                Ok(address) => {
                                                    state.wallet_status =
                                                        Some(format!("Generated {address}"));
                                                    state.wallet_select_after_refresh =
                                                        Some(address);
                                                    state.wallet_force_refresh = true;
                                                }
                                                Err(_) => {
                                                    state.command_status = Some(
                                                        "failed to encode sapling address"
                                                            .to_string(),
                                                    )
                                                }
                                            },
                                            Err(_) => {
                                                state.command_status =
                                                    Some("invalid sapling address hrp".to_string())
                                            }
                                        }
                                    }
                                    Err(e) => state.command_status = Some(format!("Error: {e}")),
                                }
                            } else {
                                state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
                            }
                        }
                        CommandAction::WalletToggleQr => {
                            state.screen = Screen::Wallet;
                            if !state.wallet_show_qr {
                                state.wallet_show_qr = true;
                                state.wallet_qr_expanded = true;
                            } else {
                                state.wallet_qr_expanded = !state.wallet_qr_expanded;
                            }
                        }
                        CommandAction::Hint(message) => {
                            state.command_status = Some(message.to_string());
                        }
                    }
                } else if !raw_cmd.is_empty() {
                    state.command_status = Some(format!("Unknown command: {raw_cmd}"));
                }
                return Ok(false);
            }
            (KeyCode::Backspace, _) => {
                state.command_input.pop();
                state.command_selected = 0;
                return Ok(false);
            }
            (KeyCode::Up, _) => {
                if state.command_selected > 0 {
                    state.command_selected -= 1;
                }
                return Ok(false);
            }
            (KeyCode::Down, _) => {
                if state.command_selected + 1 < suggestions.len() {
                    state.command_selected += 1;
                }
                return Ok(false);
            }
            (KeyCode::Tab, _) => {
                if !suggestions.is_empty() {
                    state.command_selected = (state.command_selected + 1) % suggestions.len();
                }
                return Ok(false);
            }
            (KeyCode::BackTab, _) => {
                if !suggestions.is_empty() {
                    if state.command_selected == 0 {
                        state.command_selected = suggestions.len() - 1;
                    } else {
                        state.command_selected -= 1;
                    }
                }
                return Ok(false);
            }
            (KeyCode::Char(c), _) => {
                if !c.is_control() && state.command_input.len() < 128 {
                    state.command_input.push(c);
                    state.command_selected = 0;
                }
                return Ok(false);
            }
            _ => return Ok(false),
        }
    }

    if matches!(state.screen, Screen::Setup) {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                state.toggle_setup();
                return Ok(false);
            }
            (KeyCode::Char('s'), _) => {
                state.toggle_setup();
                return Ok(false);
            }
            (KeyCode::Up, _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.move_data_set(-1);
                }
                return Ok(false);
            }
            (KeyCode::Down, _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.move_data_set(1);
                }
                return Ok(false);
            }
            (KeyCode::Enter, _) => {
                if let Some(setup) = state.setup.as_mut() {
                    if let Err(err) = setup.apply_selected_data_set() {
                        setup.status = Some(format!("Error: {err}"));
                    }
                }
                return Ok(false);
            }
            (KeyCode::Char('r'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.refresh_data_sets();
                    setup.status = Some("Data sets refreshed".to_string());
                }
                return Ok(false);
            }
            (KeyCode::Char('d'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    if let Err(err) = setup.request_delete_selected() {
                        setup.status = Some(format!("Delete failed: {err}"));
                    }
                }
                return Ok(false);
            }
            (KeyCode::Char('b'), _) => {
                let is_remote = state.is_remote;
                if let Some(setup) = state.setup.as_mut() {
                    let target_dir = setup.data_dir.clone();
                    let backup_path = target_dir.join(format!(
                        "{}.bak.{}",
                        crate::wallet::WALLET_FILE_NAME,
                        unix_seconds()
                    ));
                    if target_dir == setup.active_data_dir {
                        let Some(ops) = wallet_ops else {
                            setup.status = Some(if is_remote {
                                "Remote attach mode: wallet unavailable.".to_string()
                            } else {
                                "Wallet is initializing (loading shielded params)...".to_string()
                            });
                            return Ok(false);
                        };

                        match ops.wallet.lock() {
                            Ok(mut guard) => match guard.backup_to(&backup_path) {
                                Ok(()) => {
                                    setup.status = Some(format!(
                                        "Wallet backup saved to {}",
                                        backup_path.display()
                                    ));
                                }
                                Err(err) => {
                                    setup.status = Some(format!("Backup failed: {err}"));
                                }
                            },
                            Err(_) => {
                                setup.status = Some("Wallet lock poisoned".to_string());
                            }
                        }
                    } else {
                        let source = target_dir.join(crate::wallet::WALLET_FILE_NAME);
                        if !source.exists() {
                            setup.status =
                                Some("wallet.dat not found in selected data dir".to_string());
                            return Ok(false);
                        }
                        match fs::copy(&source, &backup_path) {
                            Ok(_) => {
                                setup.status = Some(format!(
                                    "Wallet backup saved to {}",
                                    backup_path.display()
                                ));
                            }
                            Err(err) => {
                                setup.status = Some(format!("Backup failed: {err}"));
                            }
                        }
                    }
                }
                return Ok(false);
            }
            (KeyCode::Char('N'), _) => {
                if state.is_remote {
                    if let Some(setup) = state.setup.as_mut() {
                        setup.status =
                            Some("Remote attach mode: cannot create data dirs".to_string());
                    }
                    return Ok(false);
                }
                if let Some(setup) = state.setup.as_mut() {
                    if let Err(err) = setup.create_new_data_set() {
                        setup.status = Some(format!("Create failed: {err}"));
                    }
                }
                return Ok(false);
            }
            (KeyCode::Char('n'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.cycle_network();
                }
                return Ok(false);
            }
            (KeyCode::Char('p'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.cycle_profile();
                }
                return Ok(false);
            }
            (KeyCode::Char('l'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.toggle_header_lead_unlimited();
                }
                return Ok(false);
            }
            (KeyCode::Char('['), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.adjust_header_lead(-HEADER_LEAD_STEP);
                }
                return Ok(false);
            }
            (KeyCode::Char(']'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.adjust_header_lead(HEADER_LEAD_STEP);
                }
                return Ok(false);
            }
            (KeyCode::Char('g'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.regenerate_auth();
                }
                return Ok(false);
            }
            (KeyCode::Char('v'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    setup.toggle_pass_visible();
                }
                return Ok(false);
            }
            (KeyCode::Char('w'), _) => {
                if let Some(setup) = state.setup.as_mut() {
                    if let Err(err) = setup.write_config() {
                        setup.status = Some(format!("Error: {err}"));
                    }
                }
                return Ok(false);
            }
            _ => {}
        }
    }

    if let Some(modal) = state.wallet_modal {
        match modal {
            WalletModal::Send => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    state.wallet_modal = None;
                    return Ok(false);
                }
                (KeyCode::Char('q'), _) => {
                    let _ = shutdown_tx.send(true);
                    return Ok(true);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                    state.wallet_send_form.focus = match state.wallet_send_form.focus {
                        WalletSendField::To => WalletSendField::Amount,
                        WalletSendField::Amount => WalletSendField::To,
                    };
                    return Ok(false);
                }
                (KeyCode::Char('f'), _) => {
                    state.wallet_send_form.subtract_fee = !state.wallet_send_form.subtract_fee;
                    return Ok(false);
                }
                (KeyCode::Backspace, _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    field.pop();
                    return Ok(false);
                }
                (KeyCode::Enter, _) => {
                    let Some(ops) = wallet_ops else {
                        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
                        return Ok(false);
                    };
                    let to = state.wallet_send_form.to.trim().to_string();
                    let amount = state.wallet_send_form.amount.trim().to_string();
                    if to.is_empty() || amount.is_empty() {
                        state.wallet_status = Some("Missing address or amount.".to_string());
                        return Ok(false);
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

                    match crate::rpc::rpc_sendtoaddress(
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
                    ) {
                        Ok(value) => {
                            let txid = value
                                .as_str()
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| value.to_string());
                            state.wallet_status = Some(format!("Sent {txid}"));
                            state.wallet_modal = None;
                            state.wallet_send_form = WalletSendForm::default();
                            state.wallet_force_refresh = true;
                        }
                        Err(err) => {
                            state.wallet_status = Some(format!("Send failed: {err}"));
                        }
                    }
                    return Ok(false);
                }
                (KeyCode::Char(ch), _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    if field.len() >= 128 {
                        return Ok(false);
                    }
                    match state.wallet_send_form.focus {
                        WalletSendField::To => {
                            if ch.is_ascii_alphanumeric() {
                                field.push(ch);
                            }
                        }
                        WalletSendField::Amount => {
                            if ch.is_ascii_digit() || (ch == '.' && !field.contains('.')) {
                                field.push(ch);
                            }
                        }
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
            WalletModal::SspSend => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    state.wallet_modal = None;
                    return Ok(false);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Tab, _)
                | (KeyCode::BackTab, _)
                | (KeyCode::Up, _)
                | (KeyCode::Down, _) => {
                    state.wallet_send_form.focus = match state.wallet_send_form.focus {
                        WalletSendField::To => WalletSendField::Amount,
                        WalletSendField::Amount => WalletSendField::To,
                    };
                    return Ok(false);
                }
                (KeyCode::Backspace, _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    field.pop();
                    return Ok(false);
                }
                (KeyCode::Enter, _) => {
                    let Some(ops) = wallet_ops else {
                        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
                        return Ok(false);
                    };
                    let Some(vault) = state.ssp_vault.clone() else {
                        state.wallet_status = Some("SSP vault not initialized.".to_string());
                        return Ok(false);
                    };
                    let to = state.wallet_send_form.to.trim().to_string();
                    let amt_raw = state.wallet_send_form.amount.trim().to_string();
                    if to.is_empty() || amt_raw.is_empty() {
                        state.wallet_status =
                            Some("Missing destination address or amount.".to_string());
                        return Ok(false);
                    }
                    let amount_zat = match parse_flux_zatoshis(&amt_raw) {
                        Ok(v) => v,
                        Err(err) => {
                            state.wallet_status = Some(format!("Invalid amount: {err}"));
                            return Ok(false);
                        }
                    };
                    match crate::rpc::prepare_ssp_auto_send(
                        ops.chainstate,
                        ops.mempool,
                        &vault,
                        &to,
                        amount_zat,
                        10_000,
                        Some(state.ssp_selected_addr as u32),
                        ops.chain_params,
                    ) {
                        Ok(prepared) => {
                            state.wallet_modal = None;
                            state.wallet_send_form = WalletSendForm::default();
                            spawn_ssp_send_post(state, prepared);
                        }
                        Err(err) => {
                            state.wallet_status = Some(format!("SSP send failed: {err}"));
                        }
                    }
                    return Ok(false);
                }
                (KeyCode::Char(ch), _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    if field.len() >= 128 {
                        return Ok(false);
                    }
                    match state.wallet_send_form.focus {
                        WalletSendField::To => {
                            if ch.is_ascii_alphanumeric() {
                                field.push(ch);
                            }
                        }
                        WalletSendField::Amount => {
                            if ch.is_ascii_digit() || (ch == '.' && !field.contains('.')) {
                                field.push(ch);
                            }
                        }
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
            WalletModal::PqSweep => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    state.wallet_modal = None;
                    return Ok(false);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Tab, _)
                | (KeyCode::BackTab, _)
                | (KeyCode::Up, _)
                | (KeyCode::Down, _) => {
                    state.wallet_send_form.focus = match state.wallet_send_form.focus {
                        WalletSendField::To => WalletSendField::Amount,
                        WalletSendField::Amount => WalletSendField::To,
                    };
                    return Ok(false);
                }
                (KeyCode::Backspace, _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    field.pop();
                    return Ok(false);
                }
                (KeyCode::Enter, _) => {
                    let Some(ops) = wallet_ops else {
                        state.wallet_status = Some(wallet_send_unavailable(state.is_remote));
                        return Ok(false);
                    };
                    let Some(record) = state.selected_pq_vault().cloned() else {
                        state.wallet_status = Some("No PQ vault selected.".to_string());
                        return Ok(false);
                    };
                    let to = state.wallet_send_form.to.trim().to_string();
                    if to.is_empty() {
                        state.wallet_status = Some("Enter a destination Flux address.".to_string());
                        return Ok(false);
                    }
                    let amt_raw = state.wallet_send_form.amount.trim().to_string();
                    let amount_zat = if amt_raw.is_empty() {
                        None
                    } else {
                        match parse_flux_zatoshis(&amt_raw) {
                            Ok(v) => Some(v),
                            Err(err) => {
                                state.wallet_status = Some(format!("Invalid amount: {err}"));
                                return Ok(false);
                            }
                        }
                    };
                    match crate::rpc::sweep_pq_vault_record(
                        ops.chainstate,
                        ops.mempool,
                        ops.mempool_policy,
                        ops.mempool_metrics,
                        ops.fee_estimator,
                        ops.mempool_flags,
                        ops.wallet,
                        &record,
                        &to,
                        amount_zat,
                        10_000,
                        ops.chain_params,
                        ops.tx_announce,
                    ) {
                        Ok(outcome) => {
                            state.wallet_modal = None;
                            state.wallet_send_form = WalletSendForm::default();
                            state.reload_ssp_vault();
                            state.wallet_force_refresh = true;
                            state.wallet_status = Some(format!(
                                "✓ Swept {} FLUX ({} input) · tx {} · Vault auto-archived!",
                                crate::format_amount(outcome.sent_zat as i128),
                                outcome.inputs_swept,
                                shorten(&outcome.txid, 18),
                            ));
                        }
                        Err(err) => {
                            state.wallet_status = Some(format!("PQ sweep failed: {err}"));
                        }
                    }
                    return Ok(false);
                }
                (KeyCode::Char(ch), _) => {
                    let field = match state.wallet_send_form.focus {
                        WalletSendField::To => &mut state.wallet_send_form.to,
                        WalletSendField::Amount => &mut state.wallet_send_form.amount,
                    };
                    if field.len() >= 128 {
                        return Ok(false);
                    }
                    match state.wallet_send_form.focus {
                        WalletSendField::To => {
                            if ch.is_ascii_alphanumeric() {
                                field.push(ch);
                            }
                        }
                        WalletSendField::Amount => {
                            if ch.is_ascii_digit() || (ch == '.' && !field.contains('.')) {
                                field.push(ch);
                            }
                        }
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
            WalletModal::PqSeed => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    if state.pq_seed_confirm_rotate {
                        state.pq_seed_confirm_rotate = false;
                    } else {
                        state.pq_seed_revealed = false;
                        state.wallet_modal = None;
                    }
                    return Ok(false);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Enter, _) | (KeyCode::Char('y'), _) | (KeyCode::Char('Y'), _) => {
                    if !state.pq_seed_revealed {
                        state.pq_seed_revealed = true;
                        state.pq_seed_confirm_rotate = false;
                    } else if state.pq_seed_confirm_rotate {
                        tui_pq_rotate_seed(state, wallet_ops);
                    }
                    return Ok(false);
                }
                (KeyCode::Char('h'), _) | (KeyCode::Char('H'), _) => {
                    if state.pq_seed_revealed {
                        state.pq_seed_revealed = false;
                        state.pq_seed_confirm_rotate = false;
                    }
                    return Ok(false);
                }
                (KeyCode::Char('g'), _) | (KeyCode::Char('G'), _) => {
                    if state.pq_seed_revealed {
                        state.pq_seed_confirm_rotate = true;
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
            WalletModal::PqRecover => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    state.pq_recover_seed_input.clear();
                    state.wallet_modal = None;
                    return Ok(false);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Backspace, _) => {
                    state.pq_recover_seed_input.pop();
                    return Ok(false);
                }
                (KeyCode::Enter, _) => {
                    let Some(ops) = wallet_ops else {
                        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
                        return Ok(false);
                    };
                    let seed_trimmed = state.pq_recover_seed_input.trim().to_string();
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
                            state.pq_recover_seed_input.clear();
                            state.wallet_modal = None;
                            state.reload_ssp_vault();
                            state.clamp_pq_selection();
                            state.wallet_force_refresh = true;
                            let total_zat = summary
                                .total_confirmed_zat
                                .saturating_add(summary.total_unconfirmed_zat);
                            state.wallet_status = Some(format!(
                                "✓ Recovered {} PQ vault(s) ({} funded · {} FLUX) across {}/{} scanned indices.",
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
                    return Ok(false);
                }
                (KeyCode::Char(ch), _) => {
                    if (ch.is_ascii_alphanumeric() || ch == ' ')
                        && state.pq_recover_seed_input.len() < 320
                    {
                        state.pq_recover_seed_input.push(ch);
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
            WalletModal::ImportWatch => match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    state.wallet_modal = None;
                    return Ok(false);
                }
                (KeyCode::Char('q'), _) => {
                    let _ = shutdown_tx.send(true);
                    return Ok(true);
                }
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    return ctrl_c_exit(state, shutdown_tx);
                }
                (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                    state.wallet_import_watch_form.focus =
                        match state.wallet_import_watch_form.focus {
                            WalletImportWatchField::Address => WalletImportWatchField::Label,
                            WalletImportWatchField::Label => WalletImportWatchField::Address,
                        };
                    return Ok(false);
                }
                (KeyCode::Backspace, _) => {
                    let field = match state.wallet_import_watch_form.focus {
                        WalletImportWatchField::Address => {
                            &mut state.wallet_import_watch_form.address
                        }
                        WalletImportWatchField::Label => &mut state.wallet_import_watch_form.label,
                    };
                    field.pop();
                    return Ok(false);
                }
                (KeyCode::Enter, _) => {
                    let Some(ops) = wallet_ops else {
                        state.wallet_status = Some(wallet_ops_unavailable(state.is_remote));
                        return Ok(false);
                    };
                    let address = state.wallet_import_watch_form.address.trim().to_string();
                    let label = state.wallet_import_watch_form.label.trim().to_string();
                    if address.is_empty() {
                        state.wallet_status = Some("Missing address.".to_string());
                        return Ok(false);
                    }

                    let script_pubkey =
                        match address_to_script_pubkey(&address, ops.chain_params.network) {
                            Ok(script) => script,
                            Err(_) => {
                                state.wallet_status = Some("Invalid address.".to_string());
                                return Ok(false);
                            }
                        };

                    match ops.wallet.lock() {
                        Err(_) => {
                            state.wallet_status = Some("wallet lock poisoned".to_string());
                            return Ok(false);
                        }
                        Ok(mut guard) => {
                            if let Err(err) =
                                guard.import_watch_script_pubkey(script_pubkey.clone())
                            {
                                state.wallet_status = Some(format!("Import failed: {err}"));
                                return Ok(false);
                            }
                            if !label.is_empty() {
                                if let Err(err) =
                                    guard.set_label_for_script_pubkey(script_pubkey, label)
                                {
                                    state.wallet_status = Some(format!("Label failed: {err}"));
                                    return Ok(false);
                                }
                            }
                        }
                    }

                    state.wallet_status = Some(format!("Watching {address}"));
                    state.wallet_modal = None;
                    state.wallet_import_watch_form = WalletImportWatchForm::default();
                    state.wallet_select_after_refresh = Some(address.to_string());
                    state.wallet_force_refresh = true;
                    return Ok(false);
                }
                (KeyCode::Char(ch), _) => {
                    let field = match state.wallet_import_watch_form.focus {
                        WalletImportWatchField::Address => {
                            &mut state.wallet_import_watch_form.address
                        }
                        WalletImportWatchField::Label => &mut state.wallet_import_watch_form.label,
                    };
                    if field.len() >= 128 {
                        return Ok(false);
                    }

                    match state.wallet_import_watch_form.focus {
                        WalletImportWatchField::Address => {
                            if ch.is_ascii_alphanumeric() {
                                field.push(ch);
                            }
                        }
                        WalletImportWatchField::Label => {
                            if !ch.is_control() {
                                field.push(ch);
                            }
                        }
                    }
                    return Ok(false);
                }
                _ => return Ok(false),
            },
        }
    }

    if state.wallet_qr_expanded && matches!(key.code, KeyCode::Esc) {
        state.wallet_qr_expanded = false;
        return Ok(false);
    }

    if state.quit_confirm_active() {
        match (key.code, key.modifiers) {
            (KeyCode::Char('q'), _) | (KeyCode::Char('y'), _) | (KeyCode::Enter, _) => {
                state.confirm_quit_until = None;
                let _ = shutdown_tx.send(true);
                return Ok(true);
            }
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                return ctrl_c_exit(state, shutdown_tx);
            }
            _ => {
                state.confirm_quit_until = None;
                state.command_status = Some("Quit cancelled".to_string());
                return Ok(false);
            }
        }
    }

    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => {
            if state.screen != Screen::Monitor {
                state.screen = Screen::Monitor;
                return Ok(false);
            }
            if state.is_remote {
                let _ = shutdown_tx.send(true);
                return Ok(true);
            }
            state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
            Ok(false)
        }
        (KeyCode::Char('q'), _) => {
            if state.is_remote {
                let _ = shutdown_tx.send(true);
                return Ok(true);
            }
            state.confirm_quit_until = Some(Instant::now() + QUIT_CONFIRM_TTL);
            Ok(false)
        }
        (KeyCode::Char('/'), _) => {
            state.command_mode = true;
            state.command_input.clear();
            state.command_input.push('/');
            state.command_selected = 0;
            state.command_status = None;
            Ok(false)
        }
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => ctrl_c_exit(state, shutdown_tx),
        (KeyCode::Char('?'), _) => {
            state.toggle_help();
            Ok(false)
        }
        (KeyCode::Char('s'), _) => {
            state.toggle_setup();
            Ok(false)
        }
        (KeyCode::Tab, _) => {
            state.cycle_screen();
            Ok(false)
        }
        (KeyCode::BackTab, _) => {
            state.cycle_screen_reverse();
            Ok(false)
        }
        (KeyCode::Left, _) => {
            state.cycle_screen_reverse();
            Ok(false)
        }
        (KeyCode::Right, _) => {
            state.cycle_screen();
            Ok(false)
        }
        (KeyCode::Char('a'), _) => {
            state.toggle_advanced();
            Ok(false)
        }
        (KeyCode::Char('f'), _) => {
            if matches!(state.screen, Screen::Logs) {
                state.cycle_logs_min_level();
            }
            Ok(false)
        }
        (KeyCode::Char(' '), _) => {
            if matches!(state.screen, Screen::Logs) {
                state.toggle_logs_pause();
            }
            Ok(false)
        }
        (KeyCode::Char('c'), _) => {
            if matches!(state.screen, Screen::Logs) {
                logging::clear_captured_logs();
                state.logs.clear();
                state.logs_scroll = 0;
                state.logs_follow = true;
                state.logs_paused = false;
            } else if matches!(state.screen, Screen::Wallet) {
                if let Some((label, payload)) = state.active_wallet_qr_payload() {
                    let status = if clipboard_copy(&payload).is_ok() {
                        format!("Copied {label}")
                    } else {
                        format!("Clipboard unavailable ({label})")
                    };
                    state.wallet_status = Some(status.clone());
                    state.command_status = Some(status);
                }
            }
            Ok(false)
        }
        (KeyCode::Char('['), _) => {
            if matches!(state.screen, Screen::Wallet) {
                state.wallet_mode = state.wallet_mode.prev();
                state.wallet_qr_expanded = false;
                state.reload_ssp_vault();
            }
            Ok(false)
        }
        (KeyCode::Char(']'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                state.wallet_mode = state.wallet_mode.next();
                state.wallet_qr_expanded = false;
                state.reload_ssp_vault();
            }
            Ok(false)
        }
        (KeyCode::Char('r'), _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::SspMultisig)
            {
                tui_ssp_toggle_relay(state, wallet_ops);
            }
            Ok(false)
        }
        (KeyCode::Char('k'), _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::SspMultisig)
            {
                tui_ssp_cycle_qr(state);
            }
            Ok(false)
        }
        (KeyCode::Enter, _) => {
            if matches!(state.screen, Screen::Wallet) {
                if !state.wallet_show_qr {
                    state.wallet_show_qr = true;
                    state.wallet_qr_expanded = true;
                } else {
                    state.wallet_qr_expanded = !state.wallet_qr_expanded;
                }
            }
            Ok(false)
        }
        (KeyCode::Char('o'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                let target_addr = match state.wallet_mode {
                    WalletMode::Standard => state
                        .wallet_addresses
                        .get(state.wallet_selected_address)
                        .map(|r| r.address.clone()),
                    WalletMode::SspMultisig | WalletMode::PqVault => state
                        .active_wallet_qr_payload()
                        .map(|(_, payload)| payload)
                        .filter(|p| p.starts_with("t1") || p.starts_with("t3")),
                };
                if let Some(addr) = target_addr {
                    let target = explorer_address_url(&addr);
                    let status = open_or_copy_url(&target)
                        .map(str::to_string)
                        .unwrap_or_else(|| "Explorer open failed".to_string());
                    state.command_status = Some(status.clone());
                    state.wallet_status = Some(status);
                }
            }
            Ok(false)
        }
        (KeyCode::Char('x'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                if matches!(state.wallet_mode, WalletMode::SspMultisig) {
                    tui_ssp_open_send_modal(state);
                } else if matches!(state.wallet_mode, WalletMode::PqVault) {
                    tui_pq_open_sweep_modal(state);
                } else if state.is_remote {
                    state.wallet_status =
                        Some("Remote attach mode: wallet send unavailable.".to_string());
                } else {
                    state.wallet_modal = Some(WalletModal::Send);
                    state.wallet_send_form = WalletSendForm::default();
                }
            }
            Ok(false)
        }
        (KeyCode::Char('z'), _) | (KeyCode::Delete, _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::PqVault)
            {
                tui_pq_toggle_archive(state, wallet_ops);
            }
            Ok(false)
        }
        (KeyCode::Char('u'), _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::PqVault)
            {
                state.pq_show_archived = !state.pq_show_archived;
                state.clamp_pq_selection();
                state.wallet_status = Some(if state.pq_show_archived {
                    "Showing archived / spent PQ vaults (read-only; never reuse spent addresses)."
                        .to_string()
                } else {
                    "Hiding archived / spent PQ vaults.".to_string()
                });
            }
            Ok(false)
        }
        (KeyCode::Char('i'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                if matches!(state.wallet_mode, WalletMode::SspMultisig) {
                    tui_ssp_init_or_new_addr(state, wallet_ops);
                } else if state.is_remote {
                    state.wallet_status =
                        Some("Remote attach mode: wallet unavailable.".to_string());
                } else {
                    state.wallet_modal = Some(WalletModal::ImportWatch);
                    state.wallet_import_watch_form = WalletImportWatchForm::default();
                }
            }
            Ok(false)
        }
        (KeyCode::Char('n'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                match state.wallet_mode {
                    WalletMode::Standard => tui_wallet_new_transparent(state, wallet_ops)?,
                    WalletMode::SspMultisig => tui_ssp_init_or_new_addr(state, wallet_ops),
                    WalletMode::PqVault => tui_pq_create_single(state, wallet_ops),
                }
            }
            Ok(false)
        }
        (KeyCode::Char('N'), _) => {
            if matches!(state.screen, Screen::Wallet) {
                match state.wallet_mode {
                    WalletMode::Standard => tui_wallet_new_sapling(state, wallet_ops)?,
                    WalletMode::SspMultisig => tui_ssp_poll_relay(state, wallet_ops),
                    WalletMode::PqVault => tui_pq_create_multisig(state, wallet_ops),
                }
            }
            Ok(false)
        }
        (KeyCode::Char('R'), _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::PqVault)
            {
                tui_pq_open_recover_modal(state);
            }
            Ok(false)
        }
        (KeyCode::Char('S'), _) => {
            if matches!(state.screen, Screen::Wallet)
                && matches!(state.wallet_mode, WalletMode::PqVault)
            {
                tui_pq_open_seed_modal(state, wallet_ops);
            }
            Ok(false)
        }
        (KeyCode::Up, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_follow = false;
                state.logs_scroll = state.logs_scroll.saturating_sub(1);
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = state.peers_scroll.saturating_sub(PEER_SCROLL_STEP);
            } else if matches!(state.screen, Screen::Wallet) {
                match state.wallet_mode {
                    WalletMode::Standard => state.wallet_move_selection(-1),
                    WalletMode::SspMultisig => {
                        state.ssp_selected_addr = state.ssp_selected_addr.saturating_sub(1);
                    }
                    WalletMode::PqVault => {
                        state.pq_selected = state.pq_selected.saturating_sub(1);
                    }
                }
            }
            Ok(false)
        }
        (KeyCode::Down, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_follow = false;
                state.logs_scroll = state.logs_scroll.saturating_add(1);
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = state.peers_scroll.saturating_add(PEER_SCROLL_STEP);
            } else if matches!(state.screen, Screen::Wallet) {
                match state.wallet_mode {
                    WalletMode::Standard => state.wallet_move_selection(1),
                    WalletMode::SspMultisig => {
                        let max_idx = state
                            .ssp_vault
                            .as_ref()
                            .map(|v| v.next_receive_index.saturating_sub(1) as usize)
                            .unwrap_or(0);
                        state.ssp_selected_addr = (state.ssp_selected_addr + 1).min(max_idx);
                    }
                    WalletMode::PqVault => {
                        let max_idx = state.visible_pq_vault_indices().len().saturating_sub(1);
                        state.pq_selected = (state.pq_selected + 1).min(max_idx);
                    }
                }
            }
            Ok(false)
        }
        (KeyCode::PageUp, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_follow = false;
                state.logs_scroll = state.logs_scroll.saturating_sub(10);
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = state.peers_scroll.saturating_sub(PEER_PAGE_STEP);
            } else if matches!(state.screen, Screen::Wallet) {
                state.wallet_move_selection(-5);
            }
            Ok(false)
        }
        (KeyCode::PageDown, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_follow = false;
                state.logs_scroll = state.logs_scroll.saturating_add(10);
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = state.peers_scroll.saturating_add(PEER_PAGE_STEP);
            } else if matches!(state.screen, Screen::Wallet) {
                state.wallet_move_selection(5);
            }
            Ok(false)
        }
        (KeyCode::Home, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_follow = false;
                state.logs_paused = true;
                state.logs_scroll = 0;
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = 0;
            } else if matches!(state.screen, Screen::Wallet) {
                state.wallet_selected_address =
                    state.wallet_visible_indices().first().copied().unwrap_or(0);
            }
            Ok(false)
        }
        (KeyCode::End, _) => {
            if matches!(state.screen, Screen::Logs) {
                state.logs_paused = false;
                state.logs_follow = true;
                state.logs_scroll = 0;
            } else if matches!(state.screen, Screen::Peers) {
                state.peers_scroll = u16::MAX;
            } else if matches!(state.screen, Screen::Wallet) {
                state.wallet_selected_address =
                    state.wallet_visible_indices().last().copied().unwrap_or(0);
            }
            Ok(false)
        }
        (KeyCode::Char('m'), _) => {
            state.screen = Screen::Monitor;
            Ok(false)
        }
        (KeyCode::Char('v'), _) => {
            state.screen = Screen::Fluxnode;
            Ok(false)
        }
        (KeyCode::Char('p'), _) => {
            state.screen = Screen::Peers;
            Ok(false)
        }
        (KeyCode::Char('d'), _) => {
            state.screen = Screen::Db;
            Ok(false)
        }
        (KeyCode::Char('t'), _) => {
            state.screen = Screen::Mempool;
            Ok(false)
        }
        (KeyCode::Char('w'), _) => {
            state.screen = Screen::Wallet;
            Ok(false)
        }
        (KeyCode::Char('l'), _) => {
            state.screen = Screen::Logs;
            Ok(false)
        }
        (KeyCode::Char('1'), _) => {
            state.screen = Screen::Monitor;
            Ok(false)
        }
        (KeyCode::Char('2'), _) => {
            state.screen = Screen::Fluxnode;
            Ok(false)
        }
        (KeyCode::Char('3'), _) => {
            state.screen = Screen::Peers;
            Ok(false)
        }
        (KeyCode::Char('4'), _) => {
            state.screen = Screen::Db;
            Ok(false)
        }
        (KeyCode::Char('5'), _) => {
            state.screen = Screen::Mempool;
            Ok(false)
        }
        (KeyCode::Char('6'), _) => {
            state.screen = Screen::Wallet;
            Ok(false)
        }
        (KeyCode::Char('7'), _) => {
            state.screen = Screen::Logs;
            Ok(false)
        }
        (KeyCode::Char('8'), _) => {
            state.screen = Screen::Stats;
            Ok(false)
        }
        (KeyCode::Char('h'), _) => {
            state.toggle_help();
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn handle_mouse(
    event: MouseEvent,
    state: &mut TuiState,
    area: Rect,
    shutdown_tx: &watch::Sender<bool>,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
) -> Result<bool, String> {
    if !state.mouse_capture {
        return Ok(false);
    }

    let (header_area, main_area, sidebar_area, cmd_area) = layout_areas(state, area);

    match event.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let scroll_up = matches!(event.kind, MouseEventKind::ScrollUp);

            if state.command_mode && rect_contains(cmd_area, event.column, event.row) {
                if let Some((list_area, _)) = command_palette_areas(cmd_area) {
                    if rect_contains(list_area, event.column, event.row) {
                        let suggestions = command_suggestions(&state.command_input);
                        if suggestions.is_empty() {
                            return Ok(false);
                        }
                        let selected_index = state
                            .command_selected
                            .min(suggestions.len().saturating_sub(1));
                        let next = if scroll_up {
                            selected_index.saturating_sub(1)
                        } else {
                            (selected_index + 1).min(suggestions.len().saturating_sub(1))
                        };
                        state.command_selected = next;
                        return Ok(false);
                    }
                }
            }

            match state.screen {
                Screen::Logs => {
                    if rect_contains(main_area, event.column, event.row) {
                        state.logs_follow = false;
                        if scroll_up {
                            state.logs_scroll = state.logs_scroll.saturating_sub(MOUSE_WHEEL_STEP);
                        } else {
                            state.logs_scroll = state.logs_scroll.saturating_add(MOUSE_WHEEL_STEP);
                        }
                    }
                }
                Screen::Peers => {
                    if rect_contains(main_area, event.column, event.row) {
                        if scroll_up {
                            state.peers_scroll =
                                state.peers_scroll.saturating_sub(PEER_SCROLL_STEP);
                        } else {
                            state.peers_scroll =
                                state.peers_scroll.saturating_add(PEER_SCROLL_STEP);
                        }
                    }
                }
                Screen::Wallet => {
                    if rect_contains(main_area, event.column, event.row) {
                        match state.wallet_mode {
                            WalletMode::Standard => {
                                let outer = Layout::default()
                                    .direction(Direction::Vertical)
                                    .constraints([
                                        Constraint::Length(WALLET_MODE_BAR_HEIGHT),
                                        Constraint::Length(WALLET_SUMMARY_HEIGHT),
                                        Constraint::Min(10),
                                    ])
                                    .split(main_area);
                                let lower_chunks = Layout::default()
                                    .direction(Direction::Horizontal)
                                    .constraints([
                                        Constraint::Percentage(56),
                                        Constraint::Percentage(44),
                                    ])
                                    .split(outer[2]);
                                let right_chunks = Layout::default()
                                    .direction(Direction::Vertical)
                                    .constraints([
                                        Constraint::Percentage(42),
                                        Constraint::Percentage(58),
                                    ])
                                    .split(lower_chunks[1]);
                                if rect_contains(right_chunks[0], event.column, event.row) {
                                    state.wallet_move_selection(if scroll_up { -1 } else { 1 });
                                }
                            }
                            WalletMode::SspMultisig => {
                                if scroll_up {
                                    state.ssp_selected_addr =
                                        state.ssp_selected_addr.saturating_sub(1);
                                } else {
                                    let max_idx = state
                                        .ssp_vault
                                        .as_ref()
                                        .map(|v| v.next_receive_index.saturating_sub(1) as usize)
                                        .unwrap_or(0);
                                    state.ssp_selected_addr =
                                        (state.ssp_selected_addr + 1).min(max_idx);
                                }
                            }
                            WalletMode::PqVault => {
                                if scroll_up {
                                    state.pq_selected = state.pq_selected.saturating_sub(1);
                                } else {
                                    let max_idx =
                                        state.visible_pq_vault_indices().len().saturating_sub(1);
                                    state.pq_selected = (state.pq_selected + 1).min(max_idx);
                                }
                            }
                        }
                    }
                }
                Screen::Setup if rect_contains(main_area, event.column, event.row) => {
                    let sections = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(0), Constraint::Length(6)])
                        .split(main_area);
                    let columns = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
                        .split(sections[0]);

                    if rect_contains(columns[0], event.column, event.row) {
                        if let Some(setup) = state.setup.as_mut() {
                            setup.move_data_set(if scroll_up { -1 } else { 1 });
                        }
                    }
                }
                _ => {}
            }

            return Ok(false);
        }
        MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Down(MouseButton::Right) => {}
        _ => return Ok(false),
    }

    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let (allow_navigation, link_click) = match event.kind {
        MouseEventKind::Down(MouseButton::Left) => (true, ctrl),
        MouseEventKind::Down(MouseButton::Right) => (false, true),
        _ => return Ok(false),
    };

    if state.wallet_qr_expanded {
        let modal_area = wallet_qr_modal_area(area);
        if let Some((label, payload)) = state.active_wallet_qr_payload() {
            let target = if link_click && (payload.starts_with("t1") || payload.starts_with("t3")) {
                explorer_address_url(&payload)
            } else {
                payload.clone()
            };
            if rect_contains(modal_area, event.column, event.row) {
                let status =
                    if link_click && (payload.starts_with("t1") || payload.starts_with("t3")) {
                        open_or_copy_url(&target).map(str::to_string)
                    } else if clipboard_copy(&target).is_ok() {
                        Some(format!("{label} copied"))
                    } else {
                        None
                    };
                if let Some(status) = status {
                    state.command_status = Some(status);
                }
                return Ok(false);
            }
        }
        state.wallet_qr_expanded = false;
        return Ok(false);
    }

    if allow_navigation {
        if let Some(action) = state.button_at(event.column, event.row) {
            return execute_ui_button(action, state, shutdown_tx, wallet_ops);
        }
        if state.wallet_modal.is_some() {
            return Ok(false);
        }

        if let Some(screen) = header_tab_at(state, header_area, event.column, event.row) {
            state.screen = screen;
            return Ok(false);
        }

        if rect_contains(sidebar_area, event.column, event.row) {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(11),
                    Constraint::Length(7),
                    Constraint::Min(0),
                ])
                .split(sidebar_area);

            if rect_contains(chunks[0], event.column, event.row) {
                state.screen = Screen::Monitor;
                return Ok(false);
            }
            if rect_contains(chunks[1], event.column, event.row) {
                state.screen = Screen::Mempool;
                return Ok(false);
            }
            if rect_contains(chunks[2], event.column, event.row) {
                state.screen = Screen::Fluxnode;
                return Ok(false);
            }
        }
    }

    if matches!(state.screen, Screen::Wallet) && rect_contains(main_area, event.column, event.row) {
        if state.wallet_mode == WalletMode::SspMultisig {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(WALLET_MODE_BAR_HEIGHT),
                    Constraint::Length(WALLET_ALT_SUMMARY_HEIGHT),
                    Constraint::Min(10),
                ])
                .split(main_area);
            let lower = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
                .split(chunks[2]);
            let left = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
                .split(lower[0]);
            if rect_contains(left[1], event.column, event.row) {
                let inner = panel_block("").inner(left[1]);
                let row_idx = event.row.saturating_sub(inner.y) as usize;
                if let Some(vault) = state.ssp_vault.as_ref() {
                    if let Ok(addrs) = vault.derive_flux_receive_addresses(state.network) {
                        if row_idx < addrs.len() {
                            state.ssp_selected_addr = row_idx;
                            state.ssp_qr_step = 2;
                            if clipboard_copy(&addrs[row_idx].address).is_ok() {
                                state.wallet_status = Some("SSP 2-of-2 address copied".to_string());
                            }
                            return Ok(false);
                        }
                    }
                }
            }
            if rect_contains(lower[1], event.column, event.row) {
                state.wallet_qr_expanded = !state.wallet_qr_expanded;
                return Ok(false);
            }
            return Ok(false);
        }

        if state.wallet_mode == WalletMode::PqVault {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(WALLET_MODE_BAR_HEIGHT),
                    Constraint::Length(WALLET_ALT_SUMMARY_HEIGHT),
                    Constraint::Min(10),
                ])
                .split(main_area);
            let lower = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
                .split(chunks[2]);
            let left = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
                .split(lower[0]);
            if rect_contains(left[0], event.column, event.row) {
                let inner = panel_block("").inner(left[0]);
                let row_idx = event.row.saturating_sub(inner.y) as usize;
                let visible = state.visible_pq_vault_indices();
                if let Some(&real_idx) = visible.get(row_idx) {
                    state.pq_selected = row_idx;
                    if let Some(rec) = state.pq_vault.as_ref().and_then(|v| v.vaults.get(real_idx))
                    {
                        if rec.archived {
                            state.wallet_status = Some(
                                "Archived / spent PQ vault — do not reuse this address!"
                                    .to_string(),
                            );
                        } else if clipboard_copy(&rec.address).is_ok() {
                            state.wallet_status = Some("PQ vault address copied".to_string());
                        }
                    }
                    return Ok(false);
                }
            }
            if rect_contains(lower[1], event.column, event.row) {
                state.wallet_qr_expanded = !state.wallet_qr_expanded;
                return Ok(false);
            }
            return Ok(false);
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(WALLET_MODE_BAR_HEIGHT),
                Constraint::Length(WALLET_SUMMARY_HEIGHT),
                Constraint::Min(10),
            ])
            .split(main_area);

        let lower_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
            .split(chunks[2]);

        let left_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(lower_chunks[0]);

        let right_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(lower_chunks[1]);

        let tx_area = left_chunks[0];
        if rect_contains(tx_area, event.column, event.row) {
            let tx_inner = panel_block("").inner(tx_area);
            let header_rows = 2u16;
            if tx_inner.height > header_rows && event.row >= tx_inner.y + header_rows {
                let row_index = (event.row - tx_inner.y - header_rows) as usize;
                let max_rows = tx_inner.height.saturating_sub(header_rows) as usize;
                if row_index < max_rows && row_index < state.wallet_recent_txs.len() {
                    let entry = &state.wallet_recent_txs[row_index];
                    let txid = stats::hash256_to_hex(&entry.txid);
                    let target = if link_click {
                        explorer_tx_url(&txid)
                    } else {
                        txid.clone()
                    };
                    let status = if link_click {
                        open_or_copy_url(&target).map(str::to_string)
                    } else if clipboard_copy(&target).is_ok() {
                        Some("Txid copied".to_string())
                    } else {
                        None
                    };
                    if let Some(status) = status {
                        state.command_status = Some(status.clone());
                        state.wallet_status = Some(status);
                    }
                    return Ok(false);
                }
            }
        }

        let addr_area = right_chunks[0];
        if rect_contains(addr_area, event.column, event.row) {
            let addr_inner = panel_block("").inner(addr_area);
            let visible = state.wallet_visible_indices();
            if !visible.is_empty() && addr_inner.width > 0 && addr_inner.height > 0 {
                let layout = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Min(0), Constraint::Length(1)])
                    .split(addr_inner);
                let list_area = layout[0];

                if rect_contains(list_area, event.column, event.row) {
                    let selected_pos = visible
                        .iter()
                        .position(|idx| *idx == state.wallet_selected_address)
                        .unwrap_or(0);
                    let view_height = list_area.height.max(1) as usize;
                    let max_start = visible.len().saturating_sub(view_height);
                    let mut start = selected_pos.saturating_sub(view_height / 2);
                    start = start.min(max_start);
                    let end = (start + view_height).min(visible.len());

                    let line_index = event.row.saturating_sub(list_area.y) as usize;
                    let visible_count = end.saturating_sub(start);
                    if line_index < visible_count {
                        let idx = visible[start + line_index];
                        state.wallet_selected_address = idx;
                        let address = state.wallet_addresses[idx].address.clone();
                        let target = if link_click {
                            explorer_address_url(&address)
                        } else {
                            address.clone()
                        };
                        let status = if link_click {
                            open_or_copy_url(&target).map(str::to_string)
                        } else if clipboard_copy(&target).is_ok() {
                            Some("Address copied".to_string())
                        } else {
                            None
                        };
                        if let Some(status) = status {
                            state.command_status = Some(status.clone());
                            state.wallet_status = Some(status);
                        }
                        return Ok(false);
                    }
                }
            }
        }

        let qr_area = right_chunks[1];
        if rect_contains(qr_area, event.column, event.row) {
            if !state.wallet_show_qr {
                state.wallet_show_qr = true;
                state.wallet_qr_expanded = true;
            } else {
                state.wallet_qr_expanded = !state.wallet_qr_expanded;
            }
            return Ok(false);
        }
    }

    if !allow_navigation {
        return Ok(false);
    }

    if rect_contains(cmd_area, event.column, event.row) {
        if !state.command_mode {
            state.command_mode = true;
            state.command_input.clear();
            state.command_input.push('/');
            state.command_selected = 0;
            state.command_status = None;
            return Ok(false);
        }

        if let Some((list_area, input_area)) = command_palette_areas(cmd_area) {
            if rect_contains(list_area, event.column, event.row) {
                let list_layout = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Min(0), Constraint::Length(1)])
                    .split(list_area);
                let list_content_area = list_layout[0];

                if !rect_contains(list_content_area, event.column, event.row) {
                    return Ok(false);
                }

                let suggestions = command_suggestions(&state.command_input);
                if suggestions.is_empty() {
                    return Ok(false);
                }

                let max_rows = list_content_area.height.max(1) as usize;
                let selected_index = state
                    .command_selected
                    .min(suggestions.len().saturating_sub(1));

                let max_start = suggestions.len().saturating_sub(max_rows);
                let start = selected_index.saturating_sub(max_rows / 2).min(max_start);

                let row_offset = event.row.saturating_sub(list_content_area.y) as usize;
                let idx = start.saturating_add(row_offset);
                if idx < suggestions.len() && row_offset < max_rows {
                    state.command_selected = idx;
                }
                return Ok(false);
            }

            if rect_contains(input_area, event.column, event.row) {
                if state.command_input.is_empty() {
                    state.command_input.push('/');
                }
                return Ok(false);
            }
        }
    }

    Ok(false)
}

fn draw(
    frame: &mut ratatui::Frame<'_>,
    state: &mut TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
) {
    state.clear_buttons();
    frame.render_widget(Clear, frame.area());
    frame.render_widget(Block::default().style(style_base()), frame.area());

    if let Some(progress) = state.splash_progress() {
        draw_startup_splash(frame, state, progress);
        return;
    }

    let (header_area, main_area, sidebar_area, cmd_area) = layout_areas(state, frame.area());

    draw_header(frame, state, header_area);
    draw_sidebar(frame, state, sidebar_area);
    draw_command_bar(frame, state, cmd_area);

    match state.screen {
        Screen::Monitor => draw_monitor(frame, state, peer_registry, net_totals, main_area),
        Screen::Fluxnode => draw_fluxnode(frame, state, main_area),
        Screen::Stats => draw_stats(frame, state, main_area),
        Screen::Peers => draw_peers(frame, state, peer_registry, net_totals, main_area),
        Screen::Db => draw_db(frame, state, main_area),
        Screen::Mempool => draw_mempool(frame, state, main_area),
        Screen::Wallet => draw_wallet(frame, state, main_area),
        Screen::Logs => draw_logs(frame, state, main_area),
        Screen::Setup => draw_setup(frame, state, main_area),
        Screen::Help => draw_help(frame, state, main_area),
    }
}

fn draw_startup_splash(frame: &mut ratatui::Frame<'_>, state: &TuiState, progress: f64) {
    let area = frame.area();
    if area.width < 20 || area.height < 10 {
        let fallback = Paragraph::new(Line::styled(
            "⬡ fluxd-rust starting...",
            Style::default()
                .fg(THEME.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .alignment(ratatui::layout::Alignment::Center);
        frame.render_widget(fallback, area);
        return;
    }

    // Dynamic square half-block grid sized cleanly to the terminal (2 vertical pixels per row).
    let logo_px: usize = if area.height >= 28 && area.width >= 44 {
        36
    } else if area.height >= 22 && area.width >= 32 {
        28
    } else {
        18
    };
    let logo_rows = logo_px / 2;
    let logo_h = logo_rows as u16;
    let total_h = logo_h + 7;
    let top_pad = area.height.saturating_sub(total_h) / 2;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_pad),
            Constraint::Length(logo_h),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);

    // Rasterize the official Flux SVG mark using 4x4 MSAA truecolor half-blocks (`▀`).
    let mut logo_lines: Vec<Line<'static>> = Vec::with_capacity(logo_rows);
    for row in 0..logo_rows {
        let py_top = row * 2;
        let py_bot = py_top + 1;
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(logo_px);
        for px in 0..logo_px {
            let top = sample_official_flux_pixel(px, py_top, logo_px, progress);
            let bot = sample_official_flux_pixel(px, py_bot, logo_px, progress);
            if top == THEME.bg && bot == THEME.bg {
                spans.push(Span::styled(" ", Style::default().bg(THEME.bg)));
            } else {
                spans.push(Span::styled("▀", Style::default().fg(top).bg(bot)));
            }
        }
        logo_lines.push(Line::from(spans));
    }

    let logo = Paragraph::new(logo_lines)
        .alignment(ratatui::layout::Alignment::Center)
        .style(style_base());
    frame.render_widget(logo, chunks[1]);

    // Animated brand reveal.
    let full_title = "F L U X D - R U S T";
    let reveal_chars =
        ((progress * 1.9).clamp(0.0, 1.0) * full_title.len() as f64).round() as usize;
    let visible_title: String = full_title.chars().take(reveal_chars).collect();
    let title = Paragraph::new(Line::from(vec![Span::styled(
        visible_title,
        Style::default()
            .fg(THEME.text)
            .bg(THEME.bg)
            .add_modifier(Modifier::BOLD),
    )]))
    .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(title, chunks[3]);

    let subtitle = Paragraph::new(Line::styled(
        format!(
            "Next-Gen Pure-Rust Flux Node  ·  v{}  ·  Protocol 170021",
            env!("CARGO_PKG_VERSION")
        ),
        Style::default().fg(THEME.accent).bg(THEME.bg),
    ))
    .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(subtitle, chunks[4]);

    // Centered sleek animated progress bar.
    let bar_width = area.width.min(44).saturating_sub(4) as usize;
    let filled = ((progress * bar_width as f64).round() as usize).min(bar_width);
    let empty = bar_width.saturating_sub(filled);
    let bar = Paragraph::new(Line::from(vec![
        Span::styled(
            "━".repeat(filled),
            Style::default().fg(THEME.accent_alt).bg(THEME.bg),
        ),
        Span::styled(
            "─".repeat(empty),
            Style::default().fg(THEME.border).bg(THEME.bg),
        ),
    ]))
    .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(bar, chunks[6]);

    let status_text = state
        .startup_status
        .as_deref()
        .unwrap_or("Ready — launching dashboard...");
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(status_text, Style::default().fg(THEME.muted).bg(THEME.bg)),
        Span::styled(
            "   ·   Press any key or click to skip",
            Style::default().fg(THEME.border).bg(THEME.bg),
        ),
    ]))
    .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(footer, chunks[7]);
}

fn draw_header(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let max_x = area.x.saturating_add(area.width);
    let mut cursor = area.x;

    push_pill_button(
        &mut spans,
        state,
        &mut cursor,
        area.y,
        max_x,
        "◆ FLUX",
        UiButtonAction::Screen(Screen::Monitor),
        PillTone::Accent,
    );

    if state.is_remote && cursor.saturating_add(9) <= max_x {
        let (label, fg, bg) = if state.local_ssp_enabled {
            (" ATTACH ", THEME.accent, Color::Rgb(18, 38, 52))
        } else {
            (" REMOTE ", THEME.warning, Color::Rgb(46, 37, 18))
        };
        spans.push(Span::styled(
            label,
            Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
        ));
        cursor = cursor.saturating_add(label.chars().count() as u16);
        spans.push(Span::styled(" ", Style::default().bg(THEME.panel)));
        cursor = cursor.saturating_add(1);
    }

    let active = state.screen;
    for &(screen, label) in HEADER_TABS {
        let tone = if screen == active {
            PillTone::Active
        } else {
            PillTone::Normal
        };
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            label,
            UiButtonAction::Screen(screen),
            tone,
        );
    }

    if let Some(snap) = state.last_snapshot.as_ref() {
        let net_badge = format!(" ● {} ", snap.network.to_ascii_uppercase());
        let pct = if snap.best_header_height > 0 {
            ((snap.best_block_height.max(0) as f64 / snap.best_header_height as f64) * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };
        let (sync_label, sync_fg, sync_bg) = if snap.header_gap <= 1 && snap.best_header_height > 0
        {
            (
                " ● SYNCED ".to_string(),
                THEME.success,
                Color::Rgb(16, 42, 32),
            )
        } else {
            (
                format!(" ◐ {pct:.1}% "),
                THEME.warning,
                Color::Rgb(44, 34, 16),
            )
        };
        let ram_badge = snap
            .process_rss_bytes
            .map(|rss| format!(" {:.0} MiB ", rss as f64 / (1024.0 * 1024.0)))
            .unwrap_or_default();
        let badges_width = (net_badge.chars().count()
            + sync_label.chars().count()
            + ram_badge.chars().count()
            + if ram_badge.is_empty() { 1 } else { 2 }) as u16;
        if cursor.saturating_add(badges_width) <= max_x {
            let pad = max_x.saturating_sub(cursor.saturating_add(badges_width));
            if pad > 0 {
                spans.push(Span::styled(
                    " ".repeat(pad as usize),
                    Style::default().bg(THEME.panel),
                ));
            }
            spans.push(Span::styled(
                net_badge,
                Style::default()
                    .fg(THEME.accent)
                    .bg(THEME.surface)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(" ", Style::default().bg(THEME.panel)));
            spans.push(Span::styled(
                sync_label,
                Style::default()
                    .fg(sync_fg)
                    .bg(sync_bg)
                    .add_modifier(Modifier::BOLD),
            ));
            if !ram_badge.is_empty() {
                spans.push(Span::styled(" ", Style::default().bg(THEME.panel)));
                spans.push(Span::styled(
                    ram_badge,
                    Style::default().fg(THEME.text).bg(THEME.surface),
                ));
            }
        }
    }

    let widget = Paragraph::new(Line::from(spans)).style(style_panel());
    frame.render_widget(widget, area);
}

fn draw_command_bar(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    if state.command_mode {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(THEME.accent).bg(THEME.panel))
            .title(Line::from(vec![
                Span::styled(" ▍", Style::default().fg(THEME.accent).bg(THEME.panel)),
                Span::styled("Command Palette ", style_title()),
            ]))
            .style(Style::default().bg(THEME.panel));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 {
            return;
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(inner);
        let list_area = chunks[0];
        let input_area = chunks[1];

        let list_layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(list_area);
        let list_content_area = list_layout[0];
        let list_scrollbar_area = list_layout[1];

        let suggestions = command_suggestions(&state.command_input);
        let max_rows = list_content_area.height.max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();
        if suggestions.is_empty() {
            lines.push(Line::styled("No matches", style_muted()));
        } else {
            let selected_index = state
                .command_selected
                .min(suggestions.len().saturating_sub(1));

            let max_start = suggestions.len().saturating_sub(max_rows);
            let start = selected_index.saturating_sub(max_rows / 2).min(max_start);
            let end = (start + max_rows).min(suggestions.len());

            let cmd_width = 18usize;
            let desc_width = list_content_area
                .width
                .saturating_sub(cmd_width as u16)
                .saturating_sub(14)
                .max(16) as usize;

            for (row, spec) in suggestions[start..end].iter().enumerate() {
                let idx = start + row;
                let selected = idx == selected_index;
                let base_style = if selected {
                    Style::default().bg(THEME.flux_blue_dim).fg(THEME.text)
                } else {
                    Style::default().bg(THEME.panel)
                };

                let cmd_style = if selected {
                    Style::default()
                        .bg(THEME.flux_blue_dim)
                        .fg(Color::Rgb(165, 216, 255))
                        .add_modifier(Modifier::BOLD)
                } else {
                    style_command()
                };

                let meta_style = if selected {
                    Style::default().bg(THEME.flux_blue_dim).fg(THEME.text)
                } else {
                    style_muted()
                };

                let cmd_label = shorten(spec.command, cmd_width);
                let cmd_padded = format!("{:<cmd_width$}", cmd_label, cmd_width = cmd_width);
                let desc = shorten(spec.description, desc_width);

                let line = Line::from(vec![
                    Span::styled(cmd_padded, cmd_style),
                    Span::styled(spec.category, meta_style),
                    Span::styled(" · ", meta_style),
                    Span::styled(desc, meta_style),
                ])
                .style(base_style);

                lines.push(line);
            }

            render_vertical_scrollbar(
                frame,
                list_scrollbar_area,
                suggestions.len(),
                start,
                max_rows,
            );
        }
        let list = Paragraph::new(lines)
            .style(style_panel())
            .wrap(Wrap { trim: false });
        frame.render_widget(list, list_content_area);

        let input = if state.command_input.is_empty() {
            "/".to_string()
        } else {
            state.command_input.clone()
        };
        let mut input_spans = vec![Span::styled(input, Style::default().fg(THEME.text))];
        if state.command_input.len() <= 1 {
            input_spans.push(Span::styled(
                " Type to search · Tab/Shift+Tab select · Enter run · Esc close",
                style_muted(),
            ));
        }

        let input_widget = Paragraph::new(Line::from(input_spans)).style(style_panel());
        frame.render_widget(input_widget, input_area);

        let cursor_x = input_area
            .x
            .saturating_add(state.command_input.len().max(1) as u16);
        frame.set_cursor_position((
            cursor_x.min(input_area.x + input_area.width.saturating_sub(1)),
            input_area.y,
        ));
    } else if state.quit_confirm_active() {
        let mut spans = Vec::new();
        let max_x = area.x.saturating_add(area.width);
        let mut cursor = area.x;
        let prompt = " Stop Flux node?  ";
        spans.push(Span::styled(
            prompt,
            Style::default()
                .fg(THEME.warning)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        cursor = cursor.saturating_add(prompt.chars().count() as u16);
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "Yes, Stop (q)",
            UiButtonAction::ConfirmQuit,
            PillTone::Danger,
        );
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "Cancel (Esc)",
            UiButtonAction::CancelQuit,
            PillTone::Normal,
        );
        let widget = Paragraph::new(Line::from(spans)).style(style_panel());
        frame.render_widget(widget, area);
    } else {
        let mut spans = Vec::new();
        let max_x = area.x.saturating_add(area.width);
        let mut cursor = area.x;
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "/ Cmds",
            UiButtonAction::OpenCommands,
            PillTone::Normal,
        );
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "Setup",
            UiButtonAction::ToggleSetup,
            if state.screen == Screen::Setup {
                PillTone::Active
            } else {
                PillTone::Normal
            },
        );
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "? Help",
            UiButtonAction::ToggleHelp,
            if state.screen == Screen::Help {
                PillTone::Active
            } else {
                PillTone::Normal
            },
        );
        let adv_label = if state.advanced { "Adv:ON" } else { "Adv:OFF" };
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            adv_label,
            UiButtonAction::ToggleAdvanced,
            if state.advanced {
                PillTone::Active
            } else {
                PillTone::Normal
            },
        );
        let mouse_label = if state.mouse_capture {
            "Mouse:ON"
        } else {
            "Mouse:OFF"
        };
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            mouse_label,
            UiButtonAction::ToggleMouse,
            PillTone::Normal,
        );
        if state.screen == Screen::Logs {
            let lvl = format!("Lvl:{}", state.logs_min_level.as_str().to_ascii_uppercase());
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                area.y,
                max_x,
                &lvl,
                UiButtonAction::LogsCycleLevel,
                PillTone::Normal,
            );
            let pause_label = if state.logs_paused { "Resume" } else { "Pause" };
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                area.y,
                max_x,
                pause_label,
                UiButtonAction::LogsTogglePause,
                if state.logs_paused {
                    PillTone::Warning
                } else {
                    PillTone::Normal
                },
            );
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                area.y,
                max_x,
                "Clear",
                UiButtonAction::LogsClear,
                PillTone::Normal,
            );
        }
        push_pill_button(
            &mut spans,
            state,
            &mut cursor,
            area.y,
            max_x,
            "Quit",
            UiButtonAction::PromptQuit,
            PillTone::Normal,
        );

        let notice = if let Some(status) = state.command_status.clone() {
            Some((status, style_warn()))
        } else if let Some(err) = state.last_error.clone() {
            Some((format!("Error: {err}"), style_error()))
        } else if let Some(status) = state.startup_status.clone() {
            Some((status, style_warn()))
        } else {
            Some((
                "1-8 switch · Tab cycle · / commands".to_string(),
                style_muted(),
            ))
        };

        if let Some((text, style)) = notice {
            let avail = max_x.saturating_sub(cursor).saturating_sub(2) as usize;
            if avail >= 8 {
                let clipped = shorten(&text, avail);
                let clipped_len = clipped.chars().count() as u16;
                let pad =
                    max_x.saturating_sub(cursor.saturating_add(clipped_len).saturating_add(1));
                if pad > 0 {
                    spans.push(Span::styled(
                        " ".repeat(pad as usize),
                        Style::default().bg(THEME.panel),
                    ));
                }
                spans.push(Span::styled(clipped, style));
                spans.push(Span::styled(" ", Style::default().bg(THEME.panel)));
            }
        }
        let widget = Paragraph::new(Line::from(spans)).style(style_panel());
        frame.render_widget(widget, area);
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

fn draw_sidebar(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(11),
            Constraint::Length(7),
            Constraint::Min(0),
        ])
        .split(area);

    let mut summary = Vec::new();
    if let Some(snapshot) = state.last_snapshot.as_ref() {
        let hps = state
            .headers_per_sec
            .map(|value| format!("{value:.1}"))
            .unwrap_or_else(|| "0.0".to_string());
        let bps = state
            .blocks_per_sec
            .map(|value| format!("{value:.1}"))
            .unwrap_or_else(|| "0.0".to_string());
        let eta = estimate_sync_eta(snapshot.header_gap, state.blocks_per_sec);
        let rss_str = snapshot
            .process_rss_bytes
            .map(|b| format!("{:.0} MiB", b as f64 / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "—".to_string());
        let utxo_total = snapshot
            .utxo_cache_hits
            .saturating_add(snapshot.utxo_cache_misses);
        let cache_str = if utxo_total > 0 {
            format!(
                "{:.1}%",
                (snapshot.utxo_cache_hits as f64 / utxo_total as f64) * 100.0
            )
        } else {
            "—".to_string()
        };

        summary.push(Line::from(vec![
            Span::styled("Network  ", style_muted()),
            Span::styled(
                snapshot.network.to_ascii_uppercase(),
                Style::default()
                    .fg(THEME.accent)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", style_muted()),
            Span::styled(
                snapshot.backend.clone(),
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
        ]));
        summary.push(Line::from(vec![
            Span::styled("Uptime   ", style_muted()),
            Span::styled(
                format_hms(snapshot.uptime_secs),
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(" · v", style_muted()),
            Span::styled(env!("CARGO_PKG_VERSION"), style_muted()),
        ]));
        let (sync_dot, sync_color) = if snapshot.header_gap <= 1 && snapshot.best_header_height > 0
        {
            ("● ", THEME.success)
        } else {
            ("◐ ", THEME.warning)
        };
        summary.push(Line::from(vec![
            Span::styled("State    ", style_muted()),
            Span::styled(
                format!("{sync_dot}{}", snapshot.sync_state),
                Style::default()
                    .fg(sync_color)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", style_muted()),
            Span::raw(eta),
        ]));
        summary.push(Line::from(vec![
            Span::styled("Blocks   ", style_muted()),
            Span::styled(
                fmt_int(snapshot.best_block_height as i64),
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" / ", style_muted()),
            Span::styled(
                fmt_int(snapshot.best_header_height as i64),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
        ]));
        summary.push(Line::from(vec![
            Span::styled("Gap      ", style_muted()),
            Span::raw(format!("{} blk", fmt_int(snapshot.header_gap.max(0)))),
        ]));
        summary.push(Line::from(vec![
            Span::styled("Speed    ", style_muted()),
            Span::styled(
                format!("{bps} b/s"),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(" · ", style_muted()),
            Span::styled(
                format!("{hps} h/s"),
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
        ]));
        summary.push(Line::from(vec![
            Span::styled("Memory   ", style_muted()),
            Span::raw(rss_str),
            Span::styled(" · Cache ", style_muted()),
            Span::styled(
                cache_str,
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
        ]));
        let ov_status = if snapshot.ibd_overlay_active {
            format!(
                "ACTIVE ({:.1} MiB)",
                snapshot.ibd_overlay_dirty_bytes as f64 / (1024.0 * 1024.0)
            )
        } else if snapshot.ibd_overlay_flushes > 0 {
            format!("{} flushes", fmt_int(snapshot.ibd_overlay_flushes as i64))
        } else {
            "standby".to_string()
        };
        summary.push(Line::from(vec![
            Span::styled("IBD Buf  ", style_muted()),
            Span::styled(
                ov_status,
                Style::default()
                    .fg(if snapshot.ibd_overlay_active {
                        THEME.accent_alt
                    } else {
                        THEME.muted
                    })
                    .bg(THEME.panel),
            ),
        ]));
    } else {
        summary.push(Line::styled(
            state
                .startup_status
                .as_deref()
                .unwrap_or("Starting node..."),
            style_warn(),
        ));
    }

    let summary_widget = Paragraph::new(summary)
        .block(panel_block("Node Telemetry"))
        .style(style_panel());
    frame.render_widget(summary_widget, chunks[0]);

    // Card 2: Sleek hairline meters for Sync & Mempool.
    let meters_block = panel_block_accent("Meters", THEME.accent);
    let meters_inner = meters_block.inner(chunks[1]);
    frame.render_widget(meters_block, chunks[1]);
    if meters_inner.width > 6 && meters_inner.height >= 4 {
        let bar_w = meters_inner.width.saturating_sub(1) as usize;
        let mut mlines: Vec<Line<'static>> = Vec::with_capacity(5);
        if let Some(snapshot) = state.last_snapshot.as_ref() {
            let header_height = snapshot.best_header_height.max(0) as f64;
            let block_height = snapshot.best_block_height.max(0) as f64;
            let sync_ratio = if header_height > 0.0 {
                (block_height / header_height).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let sync_pct = format!("{:.1}%", sync_ratio * 100.0);
            let sync_label = "Sync Progress";
            let pad = bar_w.saturating_sub(sync_label.len() + sync_pct.len());
            mlines.push(Line::from(vec![
                Span::styled(sync_label, style_muted()),
                Span::styled(" ".repeat(pad), Style::default().bg(THEME.panel)),
                Span::styled(
                    sync_pct,
                    Style::default()
                        .fg(if sync_ratio >= 0.999 {
                            THEME.success
                        } else {
                            THEME.accent
                        })
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            mlines.push(Line::from(render_meter_spans(
                sync_ratio,
                bar_w,
                if sync_ratio >= 0.999 {
                    THEME.success
                } else {
                    THEME.flux_blue
                },
            )));

            let mempool_ratio = if snapshot.mempool_max_bytes > 0 {
                (snapshot.mempool_bytes as f64 / snapshot.mempool_max_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mempool_mb = snapshot.mempool_bytes as f64 / (1024.0 * 1024.0);
            let mempool_cap_mb = snapshot.mempool_max_bytes as f64 / (1024.0 * 1024.0);
            let mp_val = format!("{mempool_mb:.1}/{mempool_cap_mb:.0} MiB");
            let mp_label = format!("Pool ({} tx)", snapshot.mempool_size);
            let pad2 = bar_w.saturating_sub(mp_label.len() + mp_val.len());
            mlines.push(Line::from(vec![
                Span::styled(mp_label, style_muted()),
                Span::styled(" ".repeat(pad2), Style::default().bg(THEME.panel)),
                Span::styled(mp_val, Style::default().fg(THEME.text).bg(THEME.panel)),
            ]));
            mlines.push(Line::from(render_meter_spans(
                mempool_ratio,
                bar_w,
                THEME.accent_alt,
            )));
        } else {
            mlines.push(Line::styled("Waiting for node telemetry...", style_muted()));
        }
        frame.render_widget(Paragraph::new(mlines).style(style_panel()), meters_inner);
    }

    // Card 3: Live FluxNode / PON status + focused action controls.
    let fn_block = panel_block_accent("FluxNode & PON", THEME.accent_alt);
    let fn_inner = fn_block.inner(chunks[2]);
    frame.render_widget(fn_block, chunks[2]);
    if fn_inner.width > 4 && fn_inner.height > 0 {
        let mut lines: Vec<Line<'static>> = Vec::new();
        if let Some(active) = crate::active_fluxnode() {
            let rt = active.runtime_snapshot();
            let running = active.is_pon_minter_running();
            let minted = active.pon_blocks_minted();
            lines.push(Line::from(vec![
                Span::styled("Role     ", style_muted()),
                Span::styled(
                    "● ACTIVE FLUXNODE",
                    Style::default()
                        .fg(THEME.success)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Minter   ", style_muted()),
                Span::styled(
                    if running { "RUNNING" } else { "STANDBY" },
                    Style::default()
                        .fg(if running {
                            THEME.accent_alt
                        } else {
                            THEME.warning
                        })
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" · {minted} minted"), style_muted()),
            ]));
            let slot_str = if rt.last_slot_checked > 0 {
                format!("#{}", rt.last_slot_checked)
            } else {
                "—".to_string()
            };
            let rank_str = rt
                .last_rank
                .map(|r| format!("#{r}"))
                .unwrap_or_else(|| "—".to_string());
            lines.push(Line::from(vec![
                Span::styled("Slot     ", style_muted()),
                Span::raw(format!("{slot_str}  ")),
                Span::styled("Rank ", style_muted()),
                Span::styled(rank_str, Style::default().fg(THEME.accent).bg(THEME.panel)),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Role     ", style_muted()),
                Span::styled(
                    "● FULL NODE",
                    Style::default()
                        .fg(THEME.accent)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("PON      ", style_muted()),
                Span::styled("Validator (standby)", style_muted()),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Proto    ", style_muted()),
                Span::styled("170021 · BIP152 · v2", style_muted()),
            ]));
        }

        if fn_inner.height >= 6 {
            lines.push(Line::raw(""));
            let btn_row_y = fn_inner.y.saturating_add(lines.len() as u16);
            let max_x = fn_inner.x.saturating_add(fn_inner.width);
            let mut spans = Vec::new();
            let mut cursor = fn_inner.x;
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                btn_row_y,
                max_x,
                "FluxNode",
                UiButtonAction::Screen(Screen::Fluxnode),
                if state.screen == Screen::Fluxnode {
                    PillTone::Active
                } else {
                    PillTone::Normal
                },
            );
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                btn_row_y,
                max_x,
                "Wallet",
                UiButtonAction::Screen(Screen::Wallet),
                if state.screen == Screen::Wallet {
                    PillTone::Active
                } else {
                    PillTone::Normal
                },
            );
            push_pill_button(
                &mut spans,
                state,
                &mut cursor,
                btn_row_y,
                max_x,
                "Setup",
                UiButtonAction::ToggleSetup,
                if state.screen == Screen::Setup {
                    PillTone::Active
                } else {
                    PillTone::Normal
                },
            );
            lines.push(Line::from(spans));
        }

        frame.render_widget(Paragraph::new(lines).style(style_panel()), fn_inner);
    }
}

fn draw_help(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let lines = vec![
        Line::raw(""),
        Line::raw("Keys:"),
        Line::raw("  /           Command palette"),
        Line::raw("  q           Quit (asks confirmation before stopping node)"),
        Line::raw("  Esc         Return to Monitor (or prompt quit on Monitor)"),
        Line::raw("  Mouse       Click any tab, sidebar button, or toolbar pill; scroll lists"),
        Line::raw("  Tab         Cycle views"),
        Line::raw("  Shift+Tab   Cycle views backwards"),
        Line::raw("  \u{2190}/\u{2192}       Cycle views"),
        Line::raw("  1 / m       Monitor view"),
        Line::raw("  2 / v       FluxNode & PON Minter view"),
        Line::raw("  3 / p       Peers view"),
        Line::raw("  4 / d       DB view"),
        Line::raw("  5 / t       Mempool view"),
        Line::raw("  6 / w       Wallet view"),
        Line::raw("  7 / l       Logs view"),
        Line::raw("  8           Stats view"),
        Line::raw("  ? / h       Toggle help"),
        Line::raw("  s           Toggle setup wizard"),
        Line::raw("  a           Toggle advanced metrics"),
        Line::raw(""),
        Line::raw("Setup wizard:"),
        Line::raw("  Up/Down     Highlight data dir"),
        Line::raw("  Enter       Select data dir"),
        Line::raw("  r           Rescan data dirs"),
        Line::raw("  d           Delete data dir (confirm)"),
        Line::raw("  b           Backup wallet.dat"),
        Line::raw("  n/p/l/[ / ] Network/profile/lead"),
        Line::raw(""),
        Line::raw("Peers view:"),
        Line::raw("  Up/Down     Scroll"),
        Line::raw("  PageUp/Down Page scroll"),
        Line::raw("  Home/End    Top/Bottom"),
        Line::raw(""),
        Line::raw("Logs view:"),
        Line::raw("  f           Cycle level filter"),
        Line::raw("  Space       Pause/follow toggle"),
        Line::raw("  c           Clear captured logs"),
        Line::raw("  Up/Down     Scroll"),
        Line::raw("  Home/End    Top/Follow"),
        Line::raw(""),
        Line::raw("Wallet view (in-process only):"),
        Line::raw("  Up/Down     Select address"),
        Line::raw("  Enter       Toggle QR view"),
        Line::raw("  o           Open explorer for address"),
        Line::raw("  n           New receive address (t-addr)"),
        Line::raw("  N           New Sapling address (z-addr)"),
        Line::raw("  x           Send to address"),
        Line::raw("  i           Watch address (watch-only)"),
        Line::raw(""),
        Line::raw("Simple CLI commands:"),
        Line::raw("  fluxd-rust start        Start node with live TUI (add -d for background)"),
        Line::raw("  fluxd-rust lite         Start lightweight pruned low-RAM node"),
        Line::raw("  fluxd-rust status       Check sync progress, peers, and FluxNodes"),
        Line::raw("  fluxd-rust stop         Gracefully stop a running node"),
        Line::raw("  fluxd-rust doctor       Run RAM, disk, config, and params check"),
    ];
    let paragraph = Paragraph::new(lines)
        .block(panel_block("Help"))
        .style(style_panel());
    frame.render_widget(paragraph, area);

    if state.advanced {}
}

fn draw_setup(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let Some(setup) = state.setup.as_ref() else {
        let paragraph = Paragraph::new(vec![Line::raw(
            "Setup wizard unavailable (remote attach mode).",
        )])
        .block(panel_block("Setup Wizard"))
        .style(style_panel());
        frame.render_widget(paragraph, area);
        return;
    };

    let network = match setup.network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
        Network::Regtest => "regtest",
    };

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(6)])
        .split(area);
    let content_area = sections[0];
    let footer_area = sections[1];

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(content_area);

    {
        let block = panel_block("Data Sets");
        let inner = block.inner(columns[0]);
        frame.render_widget(block, columns[0]);

        if inner.width == 0 || inner.height == 0 {
        } else {
            let layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(0), Constraint::Length(1)])
                .split(inner);
            let list_area = layout[0];
            let scrollbar_area = layout[1];

            let total = setup.data_sets.len();
            let cursor = setup.data_set_index.min(total.saturating_sub(1));
            let visible_rows = list_area.height.max(1) as usize;

            let mut lines: Vec<Line> = Vec::new();
            if total == 0 {
                lines.push(Line::styled("No data dirs found", style_muted()));
            } else {
                let max_start = total.saturating_sub(visible_rows);
                let mut start = cursor.saturating_sub(visible_rows / 2);
                start = start.min(max_start);
                let end = (start + visible_rows).min(total);

                let name_width = list_area.width.saturating_sub(6).max(8) as usize;
                for idx in start..end {
                    let path = &setup.data_sets[idx];
                    let label = path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    let label = shorten(&label, name_width);

                    let is_cursor = idx == cursor;
                    let is_active = path == &setup.active_data_dir;
                    let is_selected = path == &setup.data_dir;

                    let prefix = if is_cursor { "▶" } else { " " };
                    let selected_marker = if is_selected { "✓" } else { " " };
                    let active_marker = if is_active { "*" } else { " " };

                    let style = if is_cursor {
                        Style::default()
                            .fg(THEME.accent)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        style_panel()
                    };

                    lines.push(Line::from(vec![
                        Span::styled(prefix, style),
                        Span::raw(" "),
                        Span::styled(selected_marker, style_muted()),
                        Span::styled(active_marker, style_muted()),
                        Span::raw(" "),
                        Span::styled(label, style),
                    ]));
                }

                render_vertical_scrollbar(frame, scrollbar_area, total, start, visible_rows);
            }

            let list = Paragraph::new(lines)
                .style(style_panel())
                .wrap(Wrap { trim: false });
            frame.render_widget(list, list_area);
        }
    }

    {
        let header_lead_label = if setup.header_lead == 0 {
            "unlimited".to_string()
        } else {
            setup.header_lead.to_string()
        };

        let block = panel_block("Config");
        let inner = block.inner(columns[1]);
        frame.render_widget(block, columns[1]);

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::raw(
            "Writes a starter `flux.conf` with RPC auth + basic settings.",
        ));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Selected:", style_muted()),
            Span::raw(format!(
                " {}",
                shorten(&setup.data_dir.display().to_string(), 64)
            )),
        ]));
        lines.push(Line::from(vec![
            Span::styled("flux.conf:", style_muted()),
            Span::raw(format!(
                " {}{}",
                shorten(&setup.conf_path.display().to_string(), 64),
                if setup.conf_path.exists() {
                    ""
                } else {
                    " (missing)"
                }
            )),
        ]));
        if let Some(cursor) = setup.data_sets.get(setup.data_set_index) {
            if cursor != &setup.data_dir {
                lines.push(Line::from(vec![
                    Span::styled("Highlighted:", style_muted()),
                    Span::raw(format!(" {}", shorten(&cursor.display().to_string(), 64))),
                ]));
            }
        }
        if setup.data_dir != setup.active_data_dir {
            lines.push(Line::from(vec![
                Span::styled("Active:", style_muted()),
                Span::raw(format!(
                    " {}",
                    shorten(&setup.active_data_dir.display().to_string(), 64)
                )),
            ]));
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Network:", style_muted()),
            Span::raw(format!(" {network}")),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Profile:", style_muted()),
            Span::raw(format!(" {}", setup.profile.as_str())),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Header lead:", style_muted()),
            Span::raw(format!(" {header_lead_label}")),
        ]));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("rpcuser:", style_muted()),
            Span::raw(format!(" {}", setup.rpc_user)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("rpcpassword:", style_muted()),
            Span::raw(format!(" {}", setup.masked_pass())),
        ]));

        let widget = Paragraph::new(lines)
            .style(style_panel())
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, inner);
    }

    {
        let block = panel_block("Controls");
        let inner = block.inner(footer_area);
        frame.render_widget(block, footer_area);

        let mut lines = vec![
            Line::from(vec![
                Span::styled("Legend:", style_muted()),
                Span::raw(" ✓ selected  * active  ▶ cursor"),
            ]),
            Line::from(vec![
                Span::styled("Keys:", style_muted()),
                Span::raw(" ↑/↓ highlight  Enter select  N new dataset  r rescan  d delete"),
            ]),
            Line::raw(" b backup wallet.dat  n network  p profile  l toggle lead  [/] adjust lead"),
            Line::raw(" g regen auth  v show/hide pass  w write flux.conf  Esc back"),
        ];
        if let Some(status) = setup.status.as_ref() {
            lines.push(Line::from(vec![
                Span::styled("Status:", style_warn()),
                Span::raw(" "),
                Span::raw(shorten(status, inner.width.max(1) as usize)),
            ]));
        }

        let widget = Paragraph::new(lines)
            .style(style_panel())
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, inner);
    }
}

fn draw_stats(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Min(0),
        ])
        .split(area);

    let snapshot = state.last_snapshot.as_ref();
    let format_supply = |value: Option<i64>| -> String {
        value
            .map(|amount| format!("{} FLUX", crate::format_amount(amount as i128)))
            .unwrap_or_else(|| "—".to_string())
    };

    let (total, transparent, shielded, sprout, sapling) = if let Some(snapshot) = snapshot {
        (
            format_supply(snapshot.supply_total_zat),
            format_supply(snapshot.supply_transparent_zat),
            format_supply(snapshot.supply_shielded_zat),
            format_supply(snapshot.supply_sprout_zat),
            format_supply(snapshot.supply_sapling_zat),
        )
    } else {
        (
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
        )
    };

    let supply_columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .split(layout[0]);

    let total_lines = vec![
        Line::styled("Circulating Supply", style_muted()),
        Line::styled(
            total,
            Style::default()
                .fg(THEME.text)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let transparent_lines = vec![
        Line::styled("Transparent Pool", style_muted()),
        Line::styled(
            transparent,
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let shielded_lines = vec![
        Line::styled("Shielded Pool", style_muted()),
        Line::styled(
            shielded,
            Style::default()
                .fg(THEME.accent_alt)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    frame.render_widget(
        Paragraph::new(total_lines)
            .block(panel_block_accent("Total Supply", THEME.flux_blue))
            .style(style_panel()),
        supply_columns[0],
    );
    frame.render_widget(
        Paragraph::new(transparent_lines)
            .block(panel_block_accent("Transparent", THEME.accent))
            .style(style_panel()),
        supply_columns[2],
    );
    frame.render_widget(
        Paragraph::new(shielded_lines)
            .block(panel_block_accent("Shielded", THEME.accent_alt))
            .style(style_panel()),
        supply_columns[4],
    );

    let pool_block = panel_block_accent("Pool Distribution", THEME.accent_alt);
    let pool_inner = pool_block.inner(layout[1]);
    frame.render_widget(pool_block, layout[1]);
    if pool_inner.width > 4 && pool_inner.height > 0 {
        let mut plines = Vec::new();
        let total_zat = snapshot
            .and_then(|s| s.supply_total_zat)
            .unwrap_or(0)
            .max(0) as f64;
        let t_zat = snapshot
            .and_then(|s| s.supply_transparent_zat)
            .unwrap_or(0)
            .max(0) as f64;
        let sp_zat = snapshot
            .and_then(|s| s.supply_sprout_zat)
            .unwrap_or(0)
            .max(0) as f64;
        let sa_zat = snapshot
            .and_then(|s| s.supply_sapling_zat)
            .unwrap_or(0)
            .max(0) as f64;
        let t_pct = if total_zat > 0.0 {
            (t_zat / total_zat) * 100.0
        } else {
            0.0
        };
        let sh_pct = if total_zat > 0.0 {
            ((sp_zat + sa_zat) / total_zat) * 100.0
        } else {
            0.0
        };

        let bar_w = pool_inner.width.saturating_sub(2) as usize;
        if total_zat > 0.0 && bar_w >= 10 {
            let t_w = ((t_zat / total_zat) * bar_w as f64).round() as usize;
            let sp_w = ((sp_zat / total_zat) * bar_w as f64).round() as usize;
            let sa_w = bar_w.saturating_sub(t_w.saturating_add(sp_w));
            let mut bar_spans = Vec::new();
            if t_w > 0 {
                bar_spans.push(Span::styled(
                    "━".repeat(t_w.min(bar_w)),
                    Style::default().fg(THEME.accent).bg(THEME.panel),
                ));
            }
            if sp_w > 0 {
                bar_spans.push(Span::styled(
                    "━".repeat(sp_w.min(bar_w.saturating_sub(t_w))),
                    Style::default().fg(THEME.warning).bg(THEME.panel),
                ));
            }
            if sa_w > 0 {
                bar_spans.push(Span::styled(
                    "━".repeat(sa_w),
                    Style::default().fg(THEME.accent_alt).bg(THEME.panel),
                ));
            }
            plines.push(Line::from(bar_spans));
        } else {
            plines.push(Line::from(render_meter_spans(0.0, bar_w, THEME.border)));
        }
        plines.push(Line::raw(""));
        plines.push(Line::from(vec![
            Span::styled(
                "● Transparent  ",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::raw(format!("{t_pct:.2}%   ")),
            Span::styled(
                "● Shielded  ",
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
            Span::raw(format!("{sh_pct:.2}%")),
        ]));
        plines.push(Line::from(vec![
            Span::styled("Sprout   ", style_muted()),
            Span::raw(format!("{sprout}   ")),
            Span::styled("Sapling   ", style_muted()),
            Span::raw(sapling),
        ]));
        frame.render_widget(Paragraph::new(plines).style(style_panel()), pool_inner);
    }

    let mut chain_lines = Vec::new();
    if let Some(snapshot) = snapshot {
        chain_lines.push(Line::from(vec![
            Span::styled("Chain Tip      ", style_muted()),
            Span::styled(
                fmt_int(snapshot.best_block_height as i64),
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" blocks / ", style_muted()),
            Span::styled(
                fmt_int(snapshot.best_header_height as i64),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(" headers", style_muted()),
        ]));
        chain_lines.push(Line::from(vec![
            Span::styled("Header Gap     ", style_muted()),
            Span::raw(format!("{} block(s)", fmt_int(snapshot.header_gap.max(0)))),
            Span::styled("   Sync: ", style_muted()),
            Span::styled(
                snapshot.sync_state.clone(),
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
        ]));
        chain_lines.push(Line::from(vec![
            Span::styled("Uptime         ", style_muted()),
            Span::raw(format_hms(snapshot.uptime_secs)),
            Span::styled("   Backend: ", style_muted()),
            Span::raw(snapshot.backend.clone()),
        ]));
        if let Some(hash) = snapshot.best_block_hash.as_deref() {
            chain_lines.push(Line::from(vec![
                Span::styled("Tip Hash       ", style_muted()),
                Span::styled(
                    shorten(hash, 48),
                    Style::default().fg(THEME.muted).bg(THEME.panel),
                ),
            ]));
        }
        chain_lines.push(Line::from(vec![
            Span::styled("Consensus      ", style_muted()),
            Span::raw("PON + Equihash · FluxNode Deterministic Tiers · Embedded Groth16 VKs"),
        ]));
    } else {
        chain_lines.push(Line::styled("Waiting for chain stats...", style_muted()));
    }

    let chain_panel = Paragraph::new(chain_lines)
        .block(panel_block("Chain & Consensus"))
        .style(style_panel());
    frame.render_widget(chain_panel, layout[2]);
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
    // If we have enough distinct points to populate most columns directly, keep exact bucket max.
    let populated = raw_max.iter().filter(|v| **v > 0.0).count();
    if populated * 2 >= width {
        return raw_max;
    }

    // Smooth linear interpolation across columns between observed samples so the chart
    // renders as a continuous, lush wave even during the first seconds of startup.
    let first_t = points.first().map(|(t, _)| *t).unwrap_or(window_start_t);
    let last_t = points.last().map(|(t, _)| *t).unwrap_or(window_start_t);
    let mut out = vec![0.0; width];
    let step = window_secs / width as f64;
    for (col, slot) in out.iter_mut().enumerate() {
        let t_col = window_start_t + (col as f64 + 0.5) * step;
        if t_col < first_t || t_col > last_t + step {
            continue;
        }
        // Preserve any direct spike that landed in this column.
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

fn gradient_bar_color(low: (u8, u8, u8), high: (u8, u8, u8), ratio: f64) -> Color {
    let t = ratio.clamp(0.0, 1.0);
    let r = (low.0 as f64 + (high.0 as f64 - low.0 as f64) * t).round() as u8;
    let g = (low.1 as f64 + (high.1 as f64 - low.1 as f64) * t).round() as u8;
    let b = (low.2 as f64 + (high.2 as f64 - low.2 as f64) * t).round() as u8;
    Color::Rgb(r, g, b)
}

fn draw_monitor(
    frame: &mut ratatui::Frame<'_>,
    state: &TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
    area: Rect,
) {
    let show_activity = area.height >= 24;
    let root_chunks = if show_activity {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),
                Constraint::Min(12),
                Constraint::Length(6),
            ])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(5), Constraint::Min(10)])
            .split(area)
    };

    // 1. Top 4-Card KPI Hero Strip.
    let kpi_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .split(root_chunks[0]);

    let (peer_count, peer_out, peer_in, rx_bytes, _tx_bytes) = if state.is_remote {
        let out = state.remote_peers.iter().filter(|p| !p.inbound).count();
        let inb = state.remote_peers.iter().filter(|p| p.inbound).count();
        let totals = state.remote_net_totals.as_ref();
        (
            state.remote_peers.len(),
            out,
            inb,
            totals.map(|t| t.bytes_recv).unwrap_or(0),
            totals.map(|t| t.bytes_sent).unwrap_or(0),
        )
    } else {
        let snap_peers = peer_registry.snapshot();
        let out = snap_peers.iter().filter(|p| !p.inbound).count();
        let inb = snap_peers.iter().filter(|p| p.inbound).count();
        let totals = net_totals.snapshot();
        (
            snap_peers.len(),
            out,
            inb,
            totals.bytes_recv,
            totals.bytes_sent,
        )
    };

    let (tip_main, tip_sub, speed_main, speed_sub, mem_main, mem_sub) =
        if let Some(snap) = state.last_snapshot.as_ref() {
            let pct = if snap.best_header_height > 0 {
                ((snap.best_block_height.max(0) as f64 / snap.best_header_height as f64) * 100.0)
                    .clamp(0.0, 100.0)
            } else {
                0.0
            };
            let tip_main = fmt_int(snap.best_block_height as i64);
            let tip_sub = if snap.header_gap <= 1 && snap.best_header_height > 0 {
                format!("Synced · {}", fmt_int(snap.best_header_height as i64))
            } else {
                format!("H {} · {pct:.0}%", fmt_int(snap.best_header_height as i64))
            };
            let bps = state.blocks_per_sec.unwrap_or(0.0);
            let hps = state.headers_per_sec.unwrap_or(0.0);
            let speed_main = if bps >= 100.0 {
                format!("{} b/s", fmt_int(bps.round() as i64))
            } else {
                format!("{bps:.1} b/s")
            };
            let hps_short = if hps >= 1000.0 {
                format!("{:.1}k", hps / 1000.0)
            } else {
                format!("{hps:.0}")
            };
            let eta = estimate_sync_eta(snap.header_gap, state.blocks_per_sec).replace("ETA ", "");
            let speed_sub = format!("H {hps_short}/s · {eta}");

            let rss = snap
                .process_rss_bytes
                .map(|b| format!("{:.0} MiB", b as f64 / (1024.0 * 1024.0)))
                .unwrap_or_else(|| "—".to_string());
            let utxo_tot = snap.utxo_cache_hits.saturating_add(snap.utxo_cache_misses);
            let cache_pct = if utxo_tot > 0 {
                format!(
                    "{:.0}%",
                    (snap.utxo_cache_hits as f64 / utxo_tot as f64) * 100.0
                )
            } else {
                "—".to_string()
            };
            let buf = snap
                .db_write_buffer_bytes
                .map(|b| format!("{:.0}M", b as f64 / (1024.0 * 1024.0)))
                .unwrap_or_else(|| "0M".to_string());
            let mem_sub = format!("Hit {cache_pct} · Buf {buf}");
            (tip_main, tip_sub, speed_main, speed_sub, rss, mem_sub)
        } else {
            (
                "—".to_string(),
                "Starting engine...".to_string(),
                "0.0 b/s".to_string(),
                "Waiting for peers".to_string(),
                "—".to_string(),
                "Initializing DB".to_string(),
            )
        };

    let render_kpi = |f: &mut ratatui::Frame<'_>,
                      card_area: Rect,
                      title: &str,
                      accent: Color,
                      primary: String,
                      sub: String| {
        let lines = vec![
            Line::styled(
                primary,
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                shorten(&sub, card_area.width.saturating_sub(4).max(8) as usize),
                style_muted(),
            ),
        ];
        f.render_widget(
            Paragraph::new(lines)
                .block(panel_block_accent(title, accent))
                .style(style_panel()),
            card_area,
        );
    };

    render_kpi(
        frame,
        kpi_cols[0],
        "Chain Tip",
        THEME.flux_blue,
        tip_main,
        tip_sub,
    );
    render_kpi(
        frame,
        kpi_cols[2],
        "Velocity",
        THEME.accent,
        speed_main,
        speed_sub,
    );
    render_kpi(
        frame,
        kpi_cols[4],
        "Network",
        THEME.accent_alt,
        format!("{peer_count} peers"),
        format!("{peer_out}o/{peer_in}i · ↓{}", fmt_bytes_short(rx_bytes)),
    );
    render_kpi(
        frame,
        kpi_cols[6],
        "Memory",
        Color::Rgb(167, 139, 250),
        mem_main,
        mem_sub,
    );

    // 2. Adaptive Dual Throughput Charts (no dead empty left void during startup!).
    let chart_sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root_chunks[1]);

    let format_rate = |value: f64| {
        if value >= 1000.0 {
            fmt_int(value.round() as i64)
        } else if value >= 100.0 {
            format!("{value:.0}")
        } else {
            format!("{value:.1}")
        }
    };

    let format_rel = |seconds: f64| {
        if !seconds.is_finite() {
            return "∞".to_string();
        }
        let seconds = seconds.max(0.0);
        if seconds >= 3600.0 {
            format!("{:.1}h", seconds / 3600.0)
        } else if seconds >= 60.0 {
            let secs = seconds.round().max(0.0) as u64;
            let mins = secs / 60;
            let rem = secs % 60;
            if rem == 0 {
                format!("{mins}m")
            } else {
                format!("{mins}m{rem}s")
            }
        } else if seconds >= 1.0 {
            format!("{:.0}s", seconds)
        } else {
            format!("{:.0}ms", seconds * 1000.0)
        }
    };

    let format_interval = |rate: f64| {
        if rate <= 0.0 {
            "∞".to_string()
        } else {
            format_rel(1.0 / rate)
        }
    };

    let draw_sparkline_panel = |f: &mut ratatui::Frame<'_>,
                                chart_box: Rect,
                                title: &str,
                                hist: &RateHistory,
                                current: Option<f64>,
                                accent: Color,
                                low_rgb: (u8, u8, u8),
                                high_rgb: (u8, u8, u8),
                                show_interval: bool| {
        let points = hist.as_vec();
        if points.is_empty() {
            let widget = Paragraph::new(vec![Line::styled(
                "Collecting live telemetry samples...",
                style_muted(),
            )])
            .block(panel_block_accent(title, accent))
            .style(style_panel());
            f.render_widget(widget, chart_box);
            return;
        }

        let values = points
            .iter()
            .map(|(_, value)| value.max(0.0))
            .collect::<Vec<_>>();

        let peak = values.iter().copied().fold(0.0_f64, f64::max);
        let avg = if values.is_empty() {
            0.0
        } else {
            values.iter().sum::<f64>() / values.len() as f64
        };
        let now = current.unwrap_or_else(|| values.last().copied().unwrap_or(0.0));

        let now_interval = show_interval.then(|| format_interval(now));

        let title_line = if chart_box.width >= 76 {
            if let Some(interval) = now_interval.as_ref() {
                format!(
                    "{title} · now {}/s ({interval}/b) · avg {}/s · peak {}/s",
                    format_rate(now),
                    format_rate(avg),
                    format_rate(peak),
                )
            } else {
                format!(
                    "{title} · now {}/s · avg {}/s · peak {}/s",
                    format_rate(now),
                    format_rate(avg),
                    format_rate(peak),
                )
            }
        } else {
            format!(
                "{title} · {}/s (peak {}/s)",
                format_rate(now),
                format_rate(peak)
            )
        };

        let block = panel_block_accent(title_line, accent);
        let inner = block.inner(chart_box);
        f.render_widget(block, chart_box);

        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let show_y_axis = inner.width >= 32 && inner.height >= 3;
        let show_x_axis = inner.width >= 32 && inner.height >= 4;
        let axis_width = if show_y_axis { 9u16 } else { 0u16 };

        let (chart_outer, x_axis_area) = if show_x_axis {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(0), Constraint::Length(1)])
                .split(inner);
            (chunks[0], Some(chunks[1]))
        } else {
            (inner, None)
        };

        let (y_axis_area, chart_area) = if axis_width > 0 && chart_outer.width > axis_width + 2 {
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(axis_width), Constraint::Min(0)])
                .split(chart_outer);
            (Some(chunks[0]), chunks[1])
        } else {
            (None, chart_outer)
        };

        if chart_area.width == 0 || chart_area.height == 0 {
            return;
        }

        let width = chart_area.width as usize;

        let first_t = points.first().map(|(t, _)| *t).unwrap_or(0.0);
        let now_t = points
            .last()
            .map(|(t, _)| *t)
            .unwrap_or_else(|| values.last().copied().unwrap_or(0.0));
        // Adaptive time window: fills the chart smoothly from second 1 up to 6 minutes!
        let observed = (now_t - first_t).max(0.0);
        let window_secs = observed.clamp(12.0, 360.0);
        let window_start_t = now_t - window_secs;

        let visible_values = resample_window_smooth(&points, window_start_t, window_secs, width);

        let mut sorted = visible_values.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p95_idx = sorted.len().saturating_sub(1) * 95 / 100;
        let p95 = sorted.get(p95_idx).copied().unwrap_or(0.0);
        let display_max = p95.max(avg).max(now).max(1.0);
        let display_max_u64 = display_max.ceil() as u64;

        let mut bars = Vec::with_capacity(width);
        for (i, value) in visible_values.iter().enumerate() {
            let mut bar_value = value.round().max(0.0) as u64;
            if *value > 0.0 && bar_value == 0 {
                bar_value = 1;
            }
            let ratio = (*value / display_max).clamp(0.0, 1.0);
            let bar_fg = if bar_value == 0 {
                THEME.border
            } else {
                gradient_bar_color(low_rgb, high_rgb, ratio)
            };
            let style = if i + 1 == width && bar_value > 0 {
                Style::default().fg(bar_fg).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(bar_fg)
            };

            bars.push(SparklineBar::from(bar_value).style(style));
        }

        let sparkline = Sparkline::default()
            .style(Style::default().fg(accent).bg(THEME.panel))
            .max(display_max_u64)
            .data(bars)
            .bar_set(symbols::bar::NINE_LEVELS);

        f.render_widget(sparkline, chart_area);

        let has_y_axis = y_axis_area.is_some();
        if let Some(y_axis_area) = y_axis_area {
            let height = chart_area.height.max(1) as usize;
            let label_width = axis_width.saturating_sub(2).max(1) as usize;

            let max_label = format_rate(display_max);
            let mid_label = format_rate(display_max / 2.0);
            let mut lines: Vec<Line> = Vec::with_capacity(height);

            for row in 0..height {
                let tick_top = row == 0;
                let tick_mid = row == height / 2;
                let tick_bottom = row + 1 == height;

                let (label, marker) = if tick_top {
                    (max_label.as_str(), symbols::line::VERTICAL_RIGHT)
                } else if tick_mid {
                    (mid_label.as_str(), symbols::line::VERTICAL_RIGHT)
                } else if tick_bottom {
                    ("0", symbols::line::VERTICAL_RIGHT)
                } else {
                    ("", symbols::line::VERTICAL)
                };

                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{:>label_width$}", label, label_width = label_width),
                        style_muted(),
                    ),
                    Span::raw(" "),
                    Span::styled(marker, Style::default().fg(THEME.border).bg(THEME.panel)),
                ]));
            }

            let widget = Paragraph::new(lines).style(style_panel());
            f.render_widget(widget, y_axis_area);
        }

        if let Some(x_axis_area) = x_axis_area {
            let total_width = x_axis_area.width.max(1) as usize;
            let axis_offset = if has_y_axis { axis_width as usize } else { 0 };
            let chart_width = total_width.saturating_sub(axis_offset);

            if chart_width >= 10 {
                let left = format!("-{}", format_rel(window_secs));
                let mid = format!("-{}", format_rel(window_secs / 2.0));
                let right = "now";

                let mut buf = vec![' '; total_width];
                let horiz = symbols::line::HORIZONTAL.chars().next().unwrap_or('─');
                let corner = symbols::line::BOTTOM_LEFT.chars().next().unwrap_or('└');

                if axis_offset > 0 {
                    if axis_offset <= total_width {
                        buf[axis_offset - 1] = corner;
                    }
                    for item in buf.iter_mut().take(total_width).skip(axis_offset) {
                        *item = horiz;
                    }
                } else {
                    for item in buf.iter_mut().take(total_width) {
                        *item = horiz;
                    }
                }

                let write = |buf: &mut [char], start: usize, text: &str| {
                    for (i, ch) in text.chars().enumerate() {
                        if start + i < buf.len() {
                            buf[start + i] = ch;
                        }
                    }
                };

                let left_pos = axis_offset.saturating_add(1);
                if left_pos < total_width {
                    write(&mut buf, left_pos, &left);
                }

                let right_pos = total_width.saturating_sub(right.chars().count());
                if right_pos >= axis_offset {
                    write(&mut buf, right_pos, right);
                }

                let mid_len = mid.chars().count();
                if mid_len < chart_width {
                    let mid_center = axis_offset.saturating_add(chart_width / 2);
                    let mid_pos = mid_center.saturating_sub(mid_len / 2);

                    let left_limit = left_pos
                        .saturating_add(left.chars().count())
                        .saturating_add(1);
                    let right_limit = right_pos.saturating_sub(1);
                    let mid_end = mid_pos.saturating_add(mid_len);

                    if mid_pos >= left_limit
                        && mid_end <= right_limit
                        && mid_pos >= axis_offset
                        && mid_pos < total_width
                    {
                        write(&mut buf, mid_pos, &mid);
                    }
                }

                let line = buf.into_iter().collect::<String>();
                let widget =
                    Paragraph::new(vec![Line::styled(line, style_muted())]).style(style_panel());
                f.render_widget(widget, x_axis_area);
            }
        }
    };

    draw_sparkline_panel(
        frame,
        chart_sections[0],
        "Block Throughput",
        &state.bps_history,
        state.blocks_per_sec,
        THEME.accent,
        (43, 97, 209),
        (125, 211, 252),
        true,
    );
    draw_sparkline_panel(
        frame,
        chart_sections[1],
        "Header Throughput",
        &state.hps_history,
        state.headers_per_sec,
        THEME.accent_alt,
        (16, 128, 110),
        (110, 231, 183),
        false,
    );

    // 3. Live Activity Feed (latest 4 daemon events).
    if show_activity {
        let feed_block = panel_block_accent("Live Activity", THEME.flux_blue);
        let feed_inner = feed_block.inner(root_chunks[2]);
        frame.render_widget(feed_block, root_chunks[2]);
        if feed_inner.width > 12 && feed_inner.height > 0 {
            let max_rows = feed_inner.height as usize;
            let msg_budget = feed_inner.width.saturating_sub(22).max(16) as usize;
            let mut feed_lines: Vec<Line<'static>> = Vec::with_capacity(max_rows);
            let recent: Vec<&logging::CapturedLog> = state
                .logs
                .iter()
                .rev()
                .filter(|entry| (entry.level as u8) <= (logging::Level::Info as u8))
                .take(max_rows)
                .collect();
            if recent.is_empty() {
                feed_lines.push(Line::styled(
                    "Listening for network & consensus events...",
                    style_muted(),
                ));
            } else {
                for entry in recent.into_iter().rev() {
                    let ts = format_log_ts(entry.ts_ms);
                    let short_ts = ts.get(0..8).unwrap_or(&ts).to_string();
                    let lvl = format!("{:<5}", entry.level.as_str().to_ascii_uppercase());
                    let msg = shorten(&sanitize_log_message(&entry.msg), msg_budget);
                    feed_lines.push(Line::from(vec![
                        Span::styled(short_ts, style_muted()),
                        Span::raw("  "),
                        Span::styled(lvl, log_level_style(entry.level)),
                        Span::raw("  "),
                        Span::styled(msg, Style::default().fg(THEME.text).bg(THEME.panel)),
                    ]));
                }
            }
            frame.render_widget(Paragraph::new(feed_lines).style(style_panel()), feed_inner);
        }
    }
}

fn draw_fluxnode(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(6),
            Constraint::Length(10),
            Constraint::Min(6),
        ])
        .split(area);

    let top_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .split(sections[0]);

    let active = crate::active_fluxnode();

    // Card 1: Node Role & Mode.
    let (role_badge, role_color, role_sub1, role_sub2) = if let Some(id) = active {
        (
            "● ACTIVE FLUXNODE",
            THEME.success,
            if id.arcane {
                "OS Mode: ArcaneOS (headless bench)"
            } else {
                "OS Mode: Standard (fluxbenchd)"
            },
            "Auto-confirm & FluxOS RPC ready",
        )
    } else {
        (
            "● FULL NODE (STANDBY)",
            THEME.accent,
            "Consensus validator",
            "Set fluxnode=1 to activate",
        )
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                role_badge,
                Style::default()
                    .fg(role_color)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(role_sub1, style_muted()),
            Line::styled(role_sub2, style_muted()),
        ])
        .block(panel_block_accent("Node Role", THEME.flux_blue))
        .style(style_panel()),
        top_cols[0],
    );

    // Card 2: PON Block Minter.
    let (minter_badge, minter_color, minter_sub1, minter_sub2) = if let Some(id) = active {
        let rt = id.runtime_snapshot();
        let running = id.is_pon_minter_running();
        let minted = id.pon_blocks_minted();
        let slot = if rt.last_slot_checked > 0 {
            format!("Slot #{}", fmt_int(rt.last_slot_checked as i64))
        } else {
            "Slot: awaiting PON tip".to_string()
        };
        let rank = rt
            .last_rank
            .map(|r| format!("Rank #{r} · {minted} minted"))
            .unwrap_or_else(|| format!("Minted: {minted} block(s)"));
        (
            if running {
                "● MINTER RUNNING"
            } else if id.pon_minter_enabled {
                "◐ MINTER WAITING"
            } else {
                "○ MINTER DISABLED"
            },
            if running {
                THEME.accent_alt
            } else {
                THEME.warning
            },
            slot,
            rank,
        )
    } else {
        (
            "○ MINTER STANDBY",
            THEME.muted,
            "30s PON slot engine".to_string(),
            "CPFP block assembly".to_string(),
        )
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                minter_badge,
                Style::default()
                    .fg(minter_color)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(minter_sub1, Style::default().fg(THEME.text).bg(THEME.panel)),
            Line::styled(minter_sub2, style_muted()),
        ])
        .block(panel_block_accent("PON Block Producer", THEME.accent_alt))
        .style(style_panel()),
        top_cols[2],
    );

    // Card 3: Operator Collateral & Verification.
    let (col_main, col_sub1, col_sub2) = if let Some(id) = active {
        let hash = stats::hash256_to_hex(&id.collateral.hash);
        (
            format!("{}:{}", shorten(&hash, 18), id.collateral.index),
            format!("Pubkey: {} bytes", id.public_key_bytes.len()),
            "Low-S DER ECDSA + P2SH delegate ready".to_string(),
        )
    } else {
        let pon_blocks = state
            .last_snapshot
            .as_ref()
            .map(|s| fmt_int(s.pon_sig_blocks as i64))
            .unwrap_or_else(|| "0".to_string());
        let fn_txs = state
            .last_snapshot
            .as_ref()
            .map(|s| fmt_int(s.fluxnode_tx_count as i64))
            .unwrap_or_else(|| "0".to_string());
        (
            format!("{pon_blocks} PON blocks"),
            format!("{fn_txs} FluxNode txs"),
            "Tiered list & payouts".to_string(),
        )
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                col_main,
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(col_sub1, style_muted()),
            Line::styled(col_sub2, style_muted()),
        ])
        .block(panel_block_accent(
            "Collateral & Verification",
            THEME.accent,
        ))
        .style(style_panel()),
        top_cols[4],
    );

    // Middle Card: Live Runtime / Activation Guide.
    let mut mid_lines: Vec<Line<'static>> = Vec::new();
    if let Some(id) = active {
        let rt = id.runtime_snapshot();
        let hash = stats::hash256_to_hex(&id.collateral.hash);
        let confirm_tx = rt
            .last_confirm_txid
            .as_ref()
            .map(stats::hash256_to_hex)
            .unwrap_or_else(|| "none yet".to_string());
        let tried_h = if rt.last_tried_confirm_height >= 0 {
            fmt_int(rt.last_tried_confirm_height as i64)
        } else {
            "—".to_string()
        };
        mid_lines.push(Line::from(vec![
            Span::styled("Collateral Outpoint   ", style_muted()),
            Span::styled(
                format!("{hash}:{}", id.collateral.index),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
        ]));
        mid_lines.push(Line::from(vec![
            Span::styled("Last Confirm Height   ", style_muted()),
            Span::raw(tried_h),
            Span::styled("   Last Confirm Tx: ", style_muted()),
            Span::raw(shorten(&confirm_tx, 32)),
        ]));
        mid_lines.push(Line::from(vec![
            Span::styled("PON Blocks Minted     ", style_muted()),
            Span::styled(
                fmt_int(id.pon_blocks_minted() as i64),
                Style::default()
                    .fg(THEME.accent_alt)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("   Last Slot: ", style_muted()),
            Span::raw(if rt.last_slot_checked > 0 {
                format!("#{}", fmt_int(rt.last_slot_checked as i64))
            } else {
                "—".to_string()
            }),
            Span::styled("   Rank: ", style_muted()),
            Span::raw(
                rt.last_rank
                    .map(|r| format!("#{r}"))
                    .unwrap_or_else(|| "—".to_string()),
            ),
        ]));
        if let Some(err) = rt.last_error.as_deref() {
            mid_lines.push(Line::raw(""));
            mid_lines.push(Line::from(vec![
                Span::styled("Last Notice           ", style_warn()),
                Span::raw(shorten(err, area.width.saturating_sub(26).max(24) as usize)),
            ]));
        } else {
            mid_lines.push(Line::raw(""));
            mid_lines.push(Line::from(vec![
                Span::styled("Health                ", style_muted()),
                Span::styled(
                    "● Healthy — automatic INITIAL_CONFIRM / UPDATE_CONFIRM & PON minting armed",
                    Style::default().fg(THEME.success).bg(THEME.panel),
                ),
            ]));
        }
    } else {
        mid_lines.push(Line::styled(
            "Drop-In C++ fluxd v9.1.0 FluxNode Activation (add to flux.conf and restart):",
            Style::default()
                .fg(THEME.text)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        mid_lines.push(Line::raw(""));
        mid_lines.push(Line::from(vec![
            Span::styled(
                "  fluxnode=1",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(
                "                     # Enable active FluxNode + fluxbenchd auto-confirm",
                style_muted(),
            ),
        ]));
        mid_lines.push(Line::from(vec![
            Span::styled(
                "  fluxnodeprivkey=<WIF>",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(
                "          # Operator private key (zeroized in RAM on drop)",
                style_muted(),
            ),
        ]));
        mid_lines.push(Line::from(vec![
            Span::styled(
                "  fluxnodeoutpoint=<TXID>",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(
                "        # Collateral funding txid + fluxnodeindex=<N>",
                style_muted(),
            ),
        ]));
        mid_lines.push(Line::from(vec![
            Span::styled(
                "  ponminter=1",
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
            Span::styled(
                "                    # Enable 30s Proof-of-Node block production",
                style_muted(),
            ),
        ]));
    }
    frame.render_widget(
        Paragraph::new(mid_lines)
            .block(panel_block("Active FluxNode Telemetry"))
            .style(style_panel()),
        sections[1],
    );

    // Bottom Card: Engine & Protocol Interoperability Matrix.
    let mut cap_lines = vec![
        Line::from(vec![
            Span::styled("● ", Style::default().fg(THEME.success).bg(THEME.panel)),
            Span::styled(
                "P2P Protocol 170021  ",
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(
                "BIP 152 Compact Blocks · sendheaders · addrv2 · multi-peer",
                style_muted(),
            ),
        ]),
        Line::from(vec![
            Span::styled("● ", Style::default().fg(THEME.success).bg(THEME.panel)),
            Span::styled(
                "Shielded Prover/VK   ",
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(
                "4.8 KB embedded Groth16 VKs (0 MB download, instant boot)",
                style_muted(),
            ),
        ]),
        Line::from(vec![
            Span::styled("● ", Style::default().fg(THEME.success).bg(THEME.panel)),
            Span::styled(
                "FluxOS Compatibility ",
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(
                "v9.1.0 RPC · getfluxnodestatus · delegates · ZMQ · C++ flags",
                style_muted(),
            ),
        ]),
        Line::from(vec![
            Span::styled("● ", Style::default().fg(THEME.success).bg(THEME.panel)),
            Span::styled(
                "Fast Sync & Storage  ",
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(
                "Fjall 3.1 LSM · streaming FLUXSNAP snapshots · --lite mode",
                style_muted(),
            ),
        ]),
    ];
    if let Some(snap) = state.last_snapshot.as_ref() {
        cap_lines.push(Line::from(vec![
            Span::styled("● ", Style::default().fg(THEME.accent).bg(THEME.panel)),
            Span::styled(
                "Live Consensus Stats  ",
                Style::default().fg(THEME.text).bg(THEME.panel),
            ),
            Span::styled(
                format!(
                    "PON sigs {} · FluxNode sigs {} · Payout blocks {}",
                    fmt_int(snap.pon_sig_blocks as i64),
                    fmt_int(snap.fluxnode_sig_checks as i64),
                    fmt_int(snap.payout_blocks as i64),
                ),
                style_muted(),
            ),
        ]));
    }
    frame.render_widget(
        Paragraph::new(cap_lines)
            .block(panel_block_accent(
                "Interoperability & Readiness",
                THEME.flux_blue,
            ))
            .style(style_panel()),
        sections[2],
    );
}

fn draw_peers(
    frame: &mut ratatui::Frame<'_>,
    state: &TuiState,
    peer_registry: &PeerRegistry,
    net_totals: &NetTotals,
    area: Rect,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(10)])
        .split(area);

    #[derive(Clone, Debug)]
    struct PeerRow {
        kind_sort: u8,
        kind: String,
        inbound: bool,
        addr: String,
        start_height: i32,
        version: i32,
        user_agent: String,
    }

    let kind_sort = |label: &str| match label {
        "block" => 0,
        "header" => 1,
        "relay" => 2,
        _ => 3,
    };

    let (bytes_recv, bytes_sent, _connections, mut peers) = if state.is_remote {
        let totals = state.remote_net_totals.as_ref();
        let peers = state
            .remote_peers
            .iter()
            .map(|peer| PeerRow {
                kind_sort: kind_sort(&peer.kind),
                kind: peer.kind.clone(),
                inbound: peer.inbound,
                addr: peer.addr.clone(),
                start_height: peer.start_height,
                version: peer.version,
                user_agent: peer.user_agent.clone(),
            })
            .collect::<Vec<_>>();
        (
            totals.map(|totals| totals.bytes_recv),
            totals.map(|totals| totals.bytes_sent),
            totals.map(|totals| totals.connections),
            peers,
        )
    } else {
        let totals = net_totals.snapshot();
        let peers = peer_registry
            .snapshot()
            .into_iter()
            .map(|peer| PeerRow {
                kind_sort: peer_kind_sort_key(peer.kind),
                kind: peer_kind_label(peer.kind).to_string(),
                inbound: peer.inbound,
                addr: peer.addr.to_string(),
                start_height: peer.start_height,
                version: peer.version,
                user_agent: peer.user_agent,
            })
            .collect::<Vec<_>>();
        (
            Some(totals.bytes_recv),
            Some(totals.bytes_sent),
            Some(totals.connections),
            peers,
        )
    };

    peers.sort_by(|a, b| {
        a.kind_sort
            .cmp(&b.kind_sort)
            .then_with(|| a.inbound.cmp(&b.inbound))
            .then_with(|| a.addr.cmp(&b.addr))
    });

    let total_peers = peers.len();
    let outbound = peers.iter().filter(|p| !p.inbound).count();
    let inbound = total_peers.saturating_sub(outbound);
    let block_n = peers.iter().filter(|p| p.kind == "block").count();
    let header_n = peers.iter().filter(|p| p.kind == "header").count();
    let relay_n = peers.iter().filter(|p| p.kind == "relay").count();
    let rx_str = bytes_recv
        .map(fmt_bytes_short)
        .unwrap_or_else(|| "—".to_string());
    let tx_str = bytes_sent
        .map(fmt_bytes_short)
        .unwrap_or_else(|| "—".to_string());

    let summary_lines = vec![
        Line::from(vec![
            Span::styled("Connected  ", style_muted()),
            Span::styled(
                format!("{total_peers}"),
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({outbound} out · {inbound} in)   "),
                style_muted(),
            ),
            Span::styled(
                "● block ",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::raw(format!("{block_n}  ")),
            Span::styled(
                "● header ",
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
            Span::raw(format!("{header_n}  ")),
            Span::styled(
                "● relay ",
                Style::default()
                    .fg(Color::Rgb(167, 139, 250))
                    .bg(THEME.panel),
            ),
            Span::raw(format!("{relay_n}")),
        ]),
        Line::from(vec![
            Span::styled("Traffic    ", style_muted()),
            Span::styled(
                format!("↓ {rx_str}"),
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ),
            Span::raw("   "),
            Span::styled(
                format!("↑ {tx_str}"),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
            Span::styled(
                "   ·   Protocol 170021 (BIP 152 + addrv2 + sendheaders)",
                style_muted(),
            ),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(summary_lines)
            .block(panel_block_accent("Network Summary", THEME.accent_alt))
            .style(style_panel()),
        chunks[0],
    );

    let block = panel_block(format!("Connected Peers ({total_peers})"));
    let inner = block.inner(chunks[1]);
    frame.render_widget(block, chunks[1]);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let table_area = layout[0];
    let scrollbar_area = layout[1];

    let header_overhead = 2u16;
    let max_rows = table_area.height.saturating_sub(header_overhead).max(1) as usize;
    let peer_count = peers.len();
    let max_scroll = peer_count.saturating_sub(max_rows);
    let scroll = (state.peers_scroll as usize).min(max_scroll);

    if peers.is_empty() {
        let mut lines = vec![
            Line::raw(""),
            Line::from(vec![Span::styled(
                "Discovering Flux P2P peers...",
                style_muted(),
            )]),
        ];
        if state.is_remote {
            lines.push(Line::raw("Remote attach mode may be waiting on /peers."));
        }
        let widget = Paragraph::new(lines).style(style_panel());
        frame.render_widget(widget, inner);
        return;
    }

    let header_row = Row::new(vec![
        Cell::from("ROLE"),
        Cell::from("DIR"),
        Cell::from("ENDPOINT"),
        Cell::from("HEIGHT"),
        Cell::from("PROTO"),
        Cell::from("CLIENT"),
    ])
    .style(
        Style::default()
            .fg(THEME.muted)
            .bg(THEME.panel)
            .add_modifier(Modifier::BOLD),
    )
    .bottom_margin(1);

    let table_rows = peers
        .into_iter()
        .skip(scroll)
        .take(max_rows)
        .enumerate()
        .map(|(row_idx, peer)| {
            let row_bg = if row_idx % 2 == 1 {
                Color::Rgb(18, 25, 40)
            } else {
                THEME.panel
            };
            let role_color = match peer.kind.as_str() {
                "block" => THEME.accent,
                "header" => THEME.accent_alt,
                "relay" => Color::Rgb(167, 139, 250),
                _ => THEME.muted,
            };
            let (dir, dir_color) = if peer.inbound {
                ("in", THEME.accent_alt)
            } else {
                ("out", THEME.muted)
            };
            let height_str = if peer.start_height >= 0 {
                fmt_int(peer.start_height as i64)
            } else {
                "—".to_string()
            };
            let ver_str = if peer.version > 0 {
                peer.version.to_string()
            } else {
                "—".to_string()
            };
            let ua_cell = if peer.user_agent.trim().is_empty() {
                Cell::from(Span::styled(
                    "handshaking…",
                    Style::default().fg(THEME.muted).bg(row_bg),
                ))
            } else {
                Cell::from(shorten(&peer.user_agent, 34))
            };
            Row::new(vec![
                Cell::from(Span::styled(
                    peer.kind,
                    Style::default()
                        .fg(role_color)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                )),
                Cell::from(Span::styled(dir, Style::default().fg(dir_color).bg(row_bg))),
                Cell::from(peer.addr),
                Cell::from(height_str),
                Cell::from(ver_str),
                ua_cell,
            ])
            .style(Style::default().fg(THEME.text).bg(row_bg))
        });

    let widths = [
        Constraint::Length(7),
        Constraint::Length(4),
        Constraint::Length(22),
        Constraint::Length(10),
        Constraint::Length(7),
        Constraint::Min(12),
    ];
    let table = Table::new(table_rows, widths)
        .header(header_row)
        .style(style_panel())
        .column_spacing(1);
    frame.render_widget(table, table_area);
    render_vertical_scrollbar(frame, scrollbar_area, peer_count, scroll, max_rows);
}

fn draw_db(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(10)])
        .split(area);

    let summary_block = panel_block_accent("Fjall 3.1 LSM Engine", THEME.flux_blue);
    let summary_inner = summary_block.inner(chunks[0]);
    frame.render_widget(summary_block, chunks[0]);

    let mut summary = Vec::new();
    match state.last_snapshot.as_ref() {
        Some(snapshot) => {
            let meter_w = summary_inner.width.saturating_sub(40).clamp(12, 28) as usize;
            let writebuf = fmt_opt_mib(snapshot.db_write_buffer_bytes);
            let writebuf_max = fmt_opt_mib(snapshot.db_max_write_buffer_bytes);
            let wb_ratio = match (
                snapshot.db_write_buffer_bytes,
                snapshot.db_max_write_buffer_bytes,
            ) {
                (Some(cur), Some(max)) if max > 0 => (cur as f64 / max as f64).clamp(0.0, 1.0),
                _ => 0.0,
            };
            let journal_bytes = fmt_opt_mib(snapshot.db_journal_disk_space_bytes);
            let journal_max = fmt_opt_mib(snapshot.db_max_journal_bytes);
            let j_ratio = match (
                snapshot.db_journal_disk_space_bytes,
                snapshot.db_max_journal_bytes,
            ) {
                (Some(cur), Some(max)) if max > 0 => (cur as f64 / max as f64).clamp(0.0, 1.0),
                _ => 0.0,
            };
            let journals = fmt_opt_u64(snapshot.db_journal_count);
            let flushes = fmt_opt_u64(snapshot.db_flushes_completed);
            let compactions_active = fmt_opt_u64(snapshot.db_active_compactions);
            let compactions_done = fmt_opt_u64(snapshot.db_compactions_completed);
            let compact_s = snapshot
                .db_time_compacting_us
                .map(|us| format!("{:.1}s", us as f64 / 1_000_000.0))
                .unwrap_or_else(|| "—".to_string());
            let rss = fmt_opt_mib(snapshot.process_rss_bytes);
            let ov_dirty = format!(
                "{:.1} MiB",
                snapshot.ibd_overlay_dirty_bytes as f64 / (1024.0 * 1024.0)
            );
            let saved_pct = if snapshot.ibd_overlay_absorbed_ops > 0 {
                format!(
                    "{:.0}% coalesced",
                    (snapshot.ibd_overlay_coalesced_ops as f64
                        / snapshot.ibd_overlay_absorbed_ops as f64)
                        * 100.0
                )
            } else {
                "—".to_string()
            };

            let mut wb_line = vec![
                Span::styled("Write Buffer  ", style_muted()),
                Span::styled(
                    format!("{writebuf:>8}/{writebuf_max:<8}  "),
                    Style::default().fg(THEME.text).bg(THEME.panel),
                ),
            ];
            wb_line.extend(render_meter_spans(wb_ratio, meter_w, THEME.accent));
            summary.push(Line::from(wb_line));

            let mut j_line = vec![
                Span::styled("WAL Journal   ", style_muted()),
                Span::styled(
                    format!("{journal_bytes:>8}/{journal_max:<8}  "),
                    Style::default().fg(THEME.text).bg(THEME.panel),
                ),
            ];
            j_line.extend(render_meter_spans(j_ratio, meter_w, THEME.accent_alt));
            j_line.push(Span::styled(format!("  ({journals} files)"), style_muted()));
            summary.push(Line::from(j_line));

            summary.push(Line::raw(""));
            summary.push(Line::from(vec![
                Span::styled("Process RSS   ", style_muted()),
                Span::styled(
                    rss,
                    Style::default()
                        .fg(THEME.accent)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("   Flushes: ", style_muted()),
                Span::raw(flushes),
                Span::styled("   Compactions: ", style_muted()),
                Span::raw(format!(
                    "{compactions_active} active · {compactions_done} done ({compact_s})"
                )),
            ]));
            summary.push(Line::from(vec![
                Span::styled("IBD Overlay   ", style_muted()),
                Span::styled(
                    if snapshot.ibd_overlay_active {
                        "● ACTIVE"
                    } else {
                        "○ standby"
                    },
                    Style::default()
                        .fg(if snapshot.ibd_overlay_active {
                            THEME.accent_alt
                        } else {
                            THEME.muted
                        })
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "  dirty {ov_dirty} · flushes {} · {} ({saved_pct})",
                    fmt_int(snapshot.ibd_overlay_flushes as i64),
                    fmt_int(snapshot.ibd_overlay_coalesced_ops as i64)
                )),
            ]));
        }
        None => summary.push(Line::styled(
            "Waiting for database telemetry...",
            style_muted(),
        )),
    }

    if let Some(err) = state.last_error.as_ref() {
        summary.push(Line::from(vec![
            Span::styled("Error: ", style_error()),
            Span::raw(err),
        ]));
    }

    frame.render_widget(Paragraph::new(summary).style(style_panel()), summary_inner);

    let Some(snapshot) = state.last_snapshot.as_ref() else {
        return;
    };

    let rows = vec![
        (
            "utxo",
            snapshot.db_utxo_segments.unwrap_or(0),
            snapshot.db_utxo_sealed_memtables.unwrap_or(0),
        ),
        (
            "txindex",
            snapshot.db_tx_index_segments.unwrap_or(0),
            snapshot.db_tx_index_sealed_memtables.unwrap_or(0),
        ),
        (
            "spentindex",
            snapshot.db_spent_index_segments.unwrap_or(0),
            snapshot.db_spent_index_sealed_memtables.unwrap_or(0),
        ),
        (
            "address_outpoint",
            snapshot.db_address_outpoint_segments.unwrap_or(0),
            snapshot.db_address_outpoint_sealed_memtables.unwrap_or(0),
        ),
        (
            "address_delta",
            snapshot.db_address_delta_segments.unwrap_or(0),
            snapshot.db_address_delta_sealed_memtables.unwrap_or(0),
        ),
        (
            "header_index",
            snapshot.db_header_index_segments.unwrap_or(0),
            snapshot.db_header_index_sealed_memtables.unwrap_or(0),
        ),
    ];

    let max_segs = rows.iter().map(|(_, s, _)| *s).max().unwrap_or(1).max(1);
    let header_row = Row::new(vec![
        Cell::from("KEYSPACE"),
        Cell::from("SEGMENTS"),
        Cell::from("SEALED"),
        Cell::from("DISTRIBUTION"),
    ])
    .style(
        Style::default()
            .fg(THEME.muted)
            .bg(THEME.panel)
            .add_modifier(Modifier::BOLD),
    )
    .bottom_margin(1);

    let table_rows = rows
        .into_iter()
        .enumerate()
        .map(|(idx, (name, segments, flushes))| {
            let row_bg = if idx % 2 == 1 {
                Color::Rgb(18, 25, 40)
            } else {
                THEME.panel
            };
            let ratio = (segments as f64 / max_segs as f64).clamp(0.0, 1.0);
            let filled = (ratio * 18.0).round() as usize;
            let empty = 18usize.saturating_sub(filled);
            let mut bar_spans = Vec::with_capacity(2);
            if filled > 0 {
                bar_spans.push(Span::styled(
                    "━".repeat(filled),
                    Style::default().fg(THEME.flux_blue).bg(row_bg),
                ));
            }
            if empty > 0 {
                bar_spans.push(Span::styled(
                    "─".repeat(empty),
                    Style::default().fg(THEME.border).bg(row_bg),
                ));
            }
            Row::new(vec![
                Cell::from(Span::styled(
                    name,
                    Style::default().fg(THEME.accent).bg(row_bg),
                )),
                Cell::from(fmt_int(segments as i64)),
                Cell::from(fmt_int(flushes as i64)),
                Cell::from(Line::from(bar_spans)),
            ])
            .style(Style::default().fg(THEME.text).bg(row_bg))
        });

    let widths = [
        Constraint::Length(18),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Min(20),
    ];
    let table = Table::new(table_rows, widths)
        .header(header_row)
        .block(panel_block("LSM Keyspaces"))
        .style(style_panel())
        .column_spacing(1);
    frame.render_widget(table, chunks[1]);
}

fn draw_mempool(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let block = panel_block_accent("Transaction Pool", THEME.accent_alt);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::new();
    let bar_w = inner.width.saturating_sub(2).clamp(16, 48) as usize;

    match state.last_snapshot.as_ref() {
        Some(snapshot) => {
            let mempool_mb = snapshot.mempool_bytes as f64 / (1024.0 * 1024.0);
            let mempool_cap_mb = snapshot.mempool_max_bytes as f64 / (1024.0 * 1024.0);
            let ratio = if snapshot.mempool_max_bytes > 0 {
                (snapshot.mempool_bytes as f64 / snapshot.mempool_max_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let orphan_count = state
                .orphan_count
                .map(|value| fmt_int(value as i64))
                .unwrap_or_else(|| "—".to_string());
            let orphan_mb = state
                .orphan_bytes
                .map(|bytes| bytes as f64 / (1024.0 * 1024.0))
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "—".to_string());

            lines.push(Line::from(vec![
                Span::styled("Capacity   ", style_muted()),
                Span::styled(
                    format!("{} tx", fmt_int(snapshot.mempool_size as i64)),
                    Style::default()
                        .fg(THEME.text)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "  ({mempool_mb:.2} / {mempool_cap_mb:.0} MiB · {:.1}%)",
                        ratio * 100.0
                    ),
                    style_muted(),
                ),
            ]));
            lines.push(Line::from(render_meter_spans(
                ratio,
                bar_w,
                THEME.accent_alt,
            )));
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::styled("Orphans    ", style_muted()),
                Span::raw(format!("{orphan_count} tx  ({orphan_mb} MiB)")),
            ]));
            lines.push(Line::from(vec![
                Span::styled("RPC        ", style_muted()),
                Span::styled(
                    format!("✓ {}", fmt_int(snapshot.mempool_rpc_accept as i64)),
                    Style::default().fg(THEME.success).bg(THEME.panel),
                ),
                Span::raw("   "),
                Span::styled(
                    format!("✕ {}", fmt_int(snapshot.mempool_rpc_reject as i64)),
                    Style::default().fg(THEME.danger).bg(THEME.panel),
                ),
                Span::styled("     P2P Relay  ", style_muted()),
                Span::styled(
                    format!("✓ {}", fmt_int(snapshot.mempool_relay_accept as i64)),
                    Style::default().fg(THEME.success).bg(THEME.panel),
                ),
                Span::raw("   "),
                Span::styled(
                    format!("✕ {}", fmt_int(snapshot.mempool_relay_reject as i64)),
                    Style::default().fg(THEME.danger).bg(THEME.panel),
                ),
            ]));

            if state.advanced {
                let evicted_mb = snapshot.mempool_evicted_bytes as f64 / (1024.0 * 1024.0);
                let persisted_mb = snapshot.mempool_persisted_bytes as f64 / (1024.0 * 1024.0);
                lines.push(Line::raw(""));
                lines.push(Line::from(vec![
                    Span::styled("Evicted    ", style_muted()),
                    Span::raw(format!(
                        "{} ({:.2} MiB)",
                        fmt_int(snapshot.mempool_evicted as i64),
                        evicted_mb
                    )),
                    Span::styled("     Loaded  ", style_muted()),
                    Span::raw(format!(
                        "{} (reject {})",
                        fmt_int(snapshot.mempool_loaded as i64),
                        fmt_int(snapshot.mempool_load_reject as i64)
                    )),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("Persist    ", style_muted()),
                    Span::raw(format!(
                        "{} writes · {:.2} MiB",
                        fmt_int(snapshot.mempool_persisted_writes as i64),
                        persisted_mb
                    )),
                ]));

                if let Some(detail) = state.mempool_detail.as_ref() {
                    lines.push(Line::from(vec![
                        Span::styled("Detail     ", style_muted()),
                        Span::raw(format!(
                            "{} tx · {:.1} KiB",
                            detail.size,
                            detail.bytes as f64 / 1024.0
                        )),
                    ]));
                    let mut version_pairs = detail.versions.clone();
                    version_pairs.sort_by_key(|entry| entry.version);
                    let versions = version_pairs
                        .iter()
                        .map(|entry| format!("v{} {}", entry.version, entry.count))
                        .collect::<Vec<_>>()
                        .join("  ");
                    lines.push(Line::from(vec![
                        Span::styled("Versions   ", style_muted()),
                        Span::raw(versions),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("Fees       ", style_muted()),
                        Span::raw(format!(
                            "zero {} · nonzero {}",
                            detail.fee_zero, detail.fee_nonzero
                        )),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("Ages       ", style_muted()),
                        Span::raw(format!(
                            "newest {} · median {} · oldest {}",
                            format_age(detail.age_secs.newest_secs),
                            format_age(detail.age_secs.median_secs),
                            format_age(detail.age_secs.oldest_secs),
                        )),
                    ]));
                } else if state.is_remote {
                    lines.push(Line::from(vec![
                        Span::styled("Detail     ", style_muted()),
                        Span::raw("waiting on /mempool..."),
                    ]));
                }
            }
        }
        None => lines.push(Line::styled("Waiting for mempool stats...", style_muted())),
    }

    if let Some(err) = state.last_error.as_ref() {
        lines.push(Line::from(vec![
            Span::styled("Error: ", style_error()),
            Span::raw(err),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).style(style_panel()), inner);
}

fn draw_wallet(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let mode_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(WALLET_MODE_BAR_HEIGHT),
            Constraint::Min(10),
        ])
        .split(area);

    draw_wallet_mode_bar(frame, state, mode_chunks[0]);

    match state.wallet_mode {
        WalletMode::Standard => draw_wallet_standard(frame, state, mode_chunks[1]),
        WalletMode::SspMultisig => draw_wallet_ssp(frame, state, mode_chunks[1]),
        WalletMode::PqVault => draw_wallet_pq(frame, state, mode_chunks[1]),
    }

    if state.wallet_modal == Some(WalletModal::Send) {
        draw_wallet_send_modal(frame, state);
    } else if state.wallet_modal == Some(WalletModal::SspSend) {
        draw_wallet_ssp_send_modal(frame, state);
    } else if state.wallet_modal == Some(WalletModal::PqSweep) {
        draw_wallet_pq_sweep_modal(frame, state);
    } else if state.wallet_modal == Some(WalletModal::PqSeed) {
        draw_wallet_pq_seed_modal(frame, state);
    } else if state.wallet_modal == Some(WalletModal::PqRecover) {
        draw_wallet_pq_recover_modal(frame, state);
    } else if state.wallet_modal == Some(WalletModal::ImportWatch) {
        draw_wallet_import_watch_modal(frame, state);
    }

    if state.wallet_qr_expanded {
        draw_wallet_qr_modal(frame, state);
    }
}

fn draw_wallet_mode_bar(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let accent = match state.wallet_mode {
        WalletMode::Standard => THEME.flux_blue,
        WalletMode::SspMultisig => THEME.accent,
        WalletMode::PqVault => THEME.accent_alt,
    };
    let block = panel_block_accent("Wallet Type", accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cursor_x = inner.x;
    let max_x = inner.x.saturating_add(inner.width);

    for mode in [
        WalletMode::Standard,
        WalletMode::SspMultisig,
        WalletMode::PqVault,
    ] {
        let tone = if state.wallet_mode == mode {
            PillTone::Accent
        } else {
            PillTone::Normal
        };
        push_pill_button(
            &mut spans,
            state,
            &mut cursor_x,
            inner.y,
            max_x,
            mode.label(),
            UiButtonAction::WalletSetMode(mode),
            tone,
        );
    }

    let ssp_paired = state.ssp_vault.as_ref().is_some_and(|v| v.is_paired_flux());
    let pq_count = state.pq_vault.as_ref().map(|v| v.vaults.len()).unwrap_or(0);
    let right_hint = format!(
        "  [ / ] switch · SSP:{} · PQ:{}",
        if ssp_paired { "paired" } else { "ready" },
        pq_count
    );
    if cursor_x.saturating_add(right_hint.chars().count() as u16) <= max_x {
        spans.push(Span::styled(right_hint, style_muted()));
    }

    let widget = Paragraph::new(Line::from(spans)).style(style_panel());
    frame.render_widget(widget, inner);
}

fn draw_wallet_ssp(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(WALLET_ALT_SUMMARY_HEIGHT),
            Constraint::Min(10),
        ])
        .split(area);

    let vault_opt = state.ssp_vault.clone();
    let active_relay = vault_opt
        .as_ref()
        .map(|v| v.relay_url.clone())
        .unwrap_or_else(crate::configured_ssp_relay_url);
    let is_public_relay = active_relay.contains("relay.sspwallet.io");
    let built_in_relay = crate::built_in_ssp_relay_addr();

    let (badge, badge_color) = match vault_opt.as_ref() {
        None => ("○ NOT INITIALIZED", THEME.muted),
        Some(_) if state.ssp_pending_tx.is_some() => ("◐ AWAITING PHONE APPROVAL", THEME.warning),
        Some(v) if v.is_paired_flux() => ("● PAIRED · 2-of-2 READY", THEME.success),
        Some(v) if v.is_paired_identity() => ("◐ BTC PAIRED · ONE-TAP FLUX", THEME.warning),
        Some(_) => ("◐ AUTO-POLLING PHONE SCAN", THEME.warning),
    };

    let summary_block = panel_block_accent(
        "SSP 2-of-2 Mobile Multisig (RunOnFlux/ssp-wallet)",
        THEME.accent,
    );
    let summary_inner = summary_block.inner(chunks[0]);
    frame.render_widget(summary_block, chunks[0]);

    if summary_inner.width > 0 && summary_inner.height > 0 {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let relay_tag = if is_public_relay {
            "Public"
        } else if built_in_relay.is_some() {
            "Built-in"
        } else {
            "Custom"
        };
        let mut row1 = vec![
            Span::styled("Status  ", style_muted()),
            Span::styled(
                badge,
                Style::default()
                    .fg(badge_color)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(bal) = state.ssp_balance_zat {
            row1.push(Span::styled("  Bal: ", style_muted()));
            row1.push(Span::styled(
                format!("{} FLUX", crate::format_amount(bal as i128)),
                Style::default()
                    .fg(THEME.success)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        row1.push(Span::styled("  Relay: ", style_muted()));
        row1.push(Span::styled(
            format!("{active_relay} ({relay_tag})"),
            Style::default().fg(THEME.accent).bg(THEME.panel),
        ));
        lines.push(Line::from(row1));

        // Row 2: Clickable action pill strip
        let mut btn_spans: Vec<Span<'static>> = Vec::new();
        let mut cx = summary_inner.x;
        let max_x = summary_inner.x.saturating_add(summary_inner.width);
        let btn_y = summary_inner.y.saturating_add(1);
        let is_paired = vault_opt.as_ref().is_some_and(|v| v.is_paired_flux());
        if is_paired {
            push_pill_button(
                &mut btn_spans,
                state,
                &mut cx,
                btn_y,
                max_x,
                "Send SSP (x)",
                UiButtonAction::SspOpenSend,
                PillTone::Accent,
            );
            push_pill_button(
                &mut btn_spans,
                state,
                &mut cx,
                btn_y,
                max_x,
                "+ Addr (n)",
                UiButtonAction::SspInitOrNewAddr,
                PillTone::Active,
            );
        } else {
            let primary_label = match vault_opt.as_ref() {
                None => "+ Init SSP (n)",
                Some(_) => "Pairing QR (n)",
            };
            push_pill_button(
                &mut btn_spans,
                state,
                &mut cx,
                btn_y,
                max_x,
                primary_label,
                UiButtonAction::SspInitOrNewAddr,
                PillTone::Accent,
            );
            push_pill_button(
                &mut btn_spans,
                state,
                &mut cx,
                btn_y,
                max_x,
                "Sync Now (N)",
                UiButtonAction::SspPollRelay,
                PillTone::Active,
            );
        }
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            if is_public_relay {
                "Relay: Public (r)"
            } else {
                "Relay: Local (r)"
            },
            UiButtonAction::SspToggleRelay,
            PillTone::Normal,
        );
        let qr_btn = match state.ssp_qr_step {
            0 => "QR: 1·BTC (k)",
            1 => "QR: 2·Flux (k)",
            3 => "QR: Offline (k)",
            _ => "QR: Recv (k)",
        };
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            qr_btn,
            UiButtonAction::SspCycleQr,
            PillTone::Normal,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Expand QR",
            UiButtonAction::WalletExpandQr,
            PillTone::Normal,
        );
        lines.push(Line::from(btn_spans));

        if let Some(pending) = state.ssp_pending_tx.as_ref() {
            let secs = pending.started_at.elapsed().as_secs();
            lines.push(Line::from(vec![
                Span::styled("Phone   ", style_warn()),
                Span::raw(format!(
                    "Tap Approve in SSP Key: {} FLUX (fee {}) → {} ({secs}s · k offline QR)",
                    crate::format_amount(pending.amount_zat as i128),
                    crate::format_amount(pending.fee_zat as i128),
                    shorten(&pending.to_address, 14)
                )),
            ]));
        } else if let Some(status) = state.wallet_status.as_ref() {
            lines.push(Line::from(vec![
                Span::styled("Notice  ", style_warn()),
                Span::raw(status.clone()),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Guide   ", style_muted()),
                Span::raw(if is_paired {
                    "Press x to send with phone push notification · n for fresh 2-of-2 receive address."
                } else {
                    "Scan Step 1 BTC QR in SSP Key — Flux syncs automatically via one-tap push notification!"
                }),
            ]));
        }

        frame.render_widget(Paragraph::new(lines).style(style_panel()), summary_inner);
    }

    let lower = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(chunks[1]);

    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
        .split(lower[0]);

    // Left Top: Identity & Pairing Checklist
    let mut id_lines: Vec<Line<'static>> = Vec::new();
    if let Some(vault) = vault_opt.as_ref() {
        let id_w = left[0].width.saturating_sub(16).max(14) as usize;
        id_lines.push(Line::from(vec![
            Span::styled("Path       ", style_muted()),
            Span::styled("m/48'/19167'/0'/0' · 71B P2SH", style_panel()),
        ]));
        id_lines.push(Line::from(vec![
            Span::styled("Wallet ID  ", style_muted()),
            Span::styled(
                shorten(&vault.wallet_identity, id_w),
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ),
        ]));
        let wk_display = vault
            .wk_identity
            .as_deref()
            .map(|s| shorten(s, id_w))
            .unwrap_or_else(|| "Pending phone scan →".to_string());
        id_lines.push(Line::from(vec![
            Span::styled("Paired wk  ", style_muted()),
            Span::styled(
                wk_display,
                if vault.wk_identity.is_some() {
                    Style::default()
                        .fg(THEME.success)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD)
                } else {
                    style_warn()
                },
            ),
        ]));
        let s1_ok = vault.is_paired_identity();
        let s2_ok = vault.is_paired_flux();
        id_lines.push(Line::from(vec![
            Span::styled("Step 1     ", style_muted()),
            Span::styled(
                if s1_ok {
                    "✓ BTC identity paired"
                } else {
                    "○ Scan btc:xpub in SSP Key"
                },
                if s1_ok {
                    Style::default().fg(THEME.success).bg(THEME.panel)
                } else {
                    style_panel()
                },
            ),
        ]));
        id_lines.push(Line::from(vec![
            Span::styled("Step 2     ", style_muted()),
            Span::styled(
                if s2_ok {
                    "✓ Flux 2-of-2 chain synced"
                } else {
                    "○ Scan flux:xpub or Poll Relay"
                },
                if s2_ok {
                    Style::default().fg(THEME.success).bg(THEME.panel)
                } else {
                    style_panel()
                },
            ),
        ]));
        if let Some(local) = built_in_relay {
            id_lines.push(Line::from(vec![
                Span::styled("Self-Host  ", style_muted()),
                Span::styled(
                    format!("Built-in relay live at http://{local}"),
                    Style::default().fg(THEME.success).bg(THEME.panel),
                ),
            ]));
        } else {
            id_lines.push(Line::from(vec![
                Span::styled("Self-Host  ", style_muted()),
                Span::styled(
                    "Tip: --ssp-relay-server 0.0.0.0:3080 runs your own relay",
                    style_muted(),
                ),
            ]));
        }
    } else {
        id_lines.push(Line::styled(
            "SSP 2-of-2 Multisig protects your Flux with phone 2FA.",
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        id_lines.push(Line::raw(""));
        id_lines.push(Line::raw(
            "• Uses standard BIP 48 m/48'/19167'/0'/0' 2-of-2 P2SH",
        ));
        id_lines.push(Line::raw(
            "• Compatible with official RunOnFlux SSP Key phone app",
        ));
        id_lines.push(Line::raw(
            "• Works over relay.sspwallet.io OR your own built-in relay",
        ));
        id_lines.push(Line::raw(""));
        id_lines.push(Line::from(vec![
            Span::styled("Press ", style_muted()),
            Span::styled("n", style_key()),
            Span::styled(" or click ", style_muted()),
            Span::styled("+ Init SSP", style_key()),
            Span::styled(" above to generate keys & QR.", style_muted()),
        ]));
    }
    frame.render_widget(
        Paragraph::new(id_lines)
            .block(panel_block("SSP Identity & Pairing"))
            .style(style_panel())
            .wrap(Wrap { trim: false }),
        left[0],
    );

    // Left Bottom: Derived 2-of-2 Flux Addresses
    let mut addr_lines: Vec<Line<'static>> = Vec::new();
    if let Some(vault) = vault_opt.as_ref() {
        let derived = vault
            .derive_flux_receive_addresses(state.network)
            .unwrap_or_default();
        if derived.is_empty() {
            addr_lines.push(Line::styled(
                "No 2-of-2 Flux addresses derived yet.",
                style_muted(),
            ));
            addr_lines.push(Line::raw(
                "After scanning the QR in SSP Key, press N (Poll Relay) or run:",
            ));
            addr_lines.push(Line::styled(
                "  fluxd-rust ssp pair <key_btc_xpub> <key_flux_xpub>",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ));
        } else {
            let max_w = left[1].width.saturating_sub(14).max(16) as usize;
            let sel = state.ssp_selected_addr.min(derived.len().saturating_sub(1));
            for (idx, item) in derived.iter().enumerate() {
                let selected = idx == sel;
                let style = if selected {
                    Style::default()
                        .fg(THEME.accent)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD)
                } else {
                    style_panel()
                };
                addr_lines.push(Line::from(vec![
                    Span::styled(if selected { "▶ " } else { "  " }, style),
                    Span::styled(format!("[{}] ", item.address_index), style_muted()),
                    Span::styled(shorten(&item.address, max_w), style),
                ]));
            }
        }
    } else {
        addr_lines.push(Line::styled("Initialize SSP vault first.", style_muted()));
    }
    frame.render_widget(
        Paragraph::new(addr_lines)
            .block(panel_block("2-of-2 Flux Addresses (t3…)"))
            .style(style_panel())
            .wrap(Wrap { trim: false }),
        left[1],
    );

    // Right Full Height: Scannable Pairing / Receive QR
    let qr_payload = state.active_wallet_qr_payload();
    let qr_title = qr_payload
        .as_ref()
        .map(|(t, _)| t.as_str())
        .unwrap_or("SSP Key Pairing QR");
    let qr_block = panel_block_accent(qr_title, THEME.accent);
    let qr_inner = qr_block.inner(lower[1]);
    frame.render_widget(qr_block, lower[1]);

    if qr_inner.width > 0 && qr_inner.height > 0 {
        let mut qr_lines: Vec<Line<'static>> = Vec::new();
        let is_pairing_qr = vault_opt
            .as_ref()
            .is_some_and(|v| !v.is_paired_flux() && state.ssp_pending_tx.is_none());
        let reserve_warn = if is_pairing_qr && qr_inner.height >= 24 {
            2usize
        } else {
            0usize
        };
        if let Some((_, payload)) = qr_payload {
            let rendered = build_qr_lines(
                &payload,
                qr_inner.width as usize,
                (qr_inner.height as usize).saturating_sub(reserve_warn),
            );
            if !rendered.is_empty() {
                qr_lines.extend(rendered);
                if reserve_warn > 0 {
                    qr_lines.push(Line::raw(""));
                    qr_lines.push(Line::styled(
                        "⚠ Private pairing QR — scan with YOUR phone only (do not share)",
                        style_warn(),
                    ));
                }
            } else {
                // Terminal too small for inline Version 6 xpub QR — show crisp preview + Enter modal prompt.
                let w = qr_inner.width.saturating_sub(2).max(16) as usize;
                qr_lines.push(Line::styled(
                    shorten(&payload, w),
                    Style::default()
                        .fg(THEME.accent)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ));
                qr_lines.push(Line::raw(""));
                qr_lines.push(Line::from(vec![
                    Span::styled("Press ", style_muted()),
                    Span::styled("Enter", style_key()),
                    Span::styled(" or click here to open full-size QR", style_muted()),
                ]));
                qr_lines.push(Line::from(vec![
                    Span::styled("Press ", style_muted()),
                    Span::styled("c", style_key()),
                    Span::styled(" to copy full payload", style_muted()),
                ]));
            }
        } else {
            qr_lines.push(Line::raw(""));
            qr_lines.push(Line::styled(
                "  Click '+ Init SSP (n)' to generate",
                Style::default().fg(THEME.accent).bg(THEME.panel),
            ));
            qr_lines.push(Line::styled(
                "  your scannable SSP Key pairing QR.",
                style_muted(),
            ));
        }
        frame.render_widget(Paragraph::new(qr_lines).style(style_panel()), qr_inner);
    }
}

fn draw_wallet_pq(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(WALLET_ALT_SUMMARY_HEIGHT),
            Constraint::Min(10),
        ])
        .split(area);

    let all_vaults = state
        .pq_vault
        .as_ref()
        .map(|v| v.vaults.clone())
        .unwrap_or_default();
    let visible_indices = state.visible_pq_vault_indices();
    let active_count = all_vaults.iter().filter(|v| !v.archived).count();
    let archived_count = all_vaults.len().saturating_sub(active_count);
    let total_confirmed_zat: i64 = all_vaults
        .iter()
        .map(|v| state.pq_balance_for(&v.address).confirmed_zat)
        .fold(0i64, |acc, v| acc.saturating_add(v));
    let total_unconfirmed_zat: i64 = all_vaults
        .iter()
        .map(|v| state.pq_balance_for(&v.address).unconfirmed_zat)
        .fold(0i64, |acc, v| acc.saturating_add(v));

    let selected_vis = state
        .pq_selected
        .min(visible_indices.len().saturating_sub(1));
    let selected_rec = visible_indices
        .get(selected_vis)
        .and_then(|&idx| all_vaults.get(idx))
        .cloned();
    let selected_has_funds = selected_rec
        .as_ref()
        .is_some_and(|r| state.pq_balance_for(&r.address).total_zat() > 10_000);
    let selected_is_archived = selected_rec.as_ref().is_some_and(|r| r.archived);

    let summary_block = panel_block_accent(
        "Post Quantum Hash Vaults (128-bit SHA-256 + ECDSA)",
        THEME.accent_alt,
    );
    let summary_inner = summary_block.inner(chunks[0]);
    frame.render_widget(summary_block, chunks[0]);

    if summary_inner.width > 0 && summary_inner.height > 0 {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut row1 = vec![
            Span::styled("Balance   ", style_muted()),
            Span::styled(
                format!("{} FLUX", crate::format_amount(total_confirmed_zat as i128)),
                Style::default()
                    .fg(THEME.success)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if total_unconfirmed_zat > 0 {
            row1.push(Span::styled(
                format!(
                    " (+{} pending)",
                    crate::format_amount(total_unconfirmed_zat as i128)
                ),
                Style::default().fg(THEME.warning).bg(THEME.panel),
            ));
        }
        row1.push(Span::styled(
            format!(
                "   Active: {active_count} · Archived: {archived_count} · Auto-archive on spend"
            ),
            style_muted(),
        ));
        lines.push(Line::from(row1));

        let mut btn_spans: Vec<Span<'static>> = Vec::new();
        let mut cx = summary_inner.x;
        let max_x = summary_inner.x.saturating_add(summary_inner.width);
        let btn_y = summary_inner.y.saturating_add(1);
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Sweep / Send (x)",
            UiButtonAction::PqOpenSweep,
            if selected_has_funds {
                PillTone::Accent
            } else {
                PillTone::Normal
            },
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "+ 1-of-1 (n)",
            UiButtonAction::PqNewSingle,
            PillTone::Active,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "+ 2-of-2 (N)",
            UiButtonAction::PqNewMultisig,
            PillTone::Normal,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Seed (S)",
            UiButtonAction::PqOpenSeed,
            PillTone::Warning,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Recover (R)",
            UiButtonAction::PqOpenRecover,
            PillTone::Normal,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            if selected_is_archived {
                "Unarchive (z)"
            } else {
                "Archive (z)"
            },
            UiButtonAction::PqToggleArchive,
            PillTone::Normal,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            if state.pq_show_archived {
                "Archived:ON (u)"
            } else {
                "Archived:OFF (u)"
            },
            UiButtonAction::PqToggleShowArchived,
            if state.pq_show_archived {
                PillTone::Active
            } else {
                PillTone::Normal
            },
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "QR (Enter)",
            UiButtonAction::WalletExpandQr,
            PillTone::Normal,
        );
        lines.push(Line::from(btn_spans));

        if let Some(status) = state.wallet_status.as_ref() {
            lines.push(Line::from(vec![
                Span::styled("Status    ", style_warn()),
                Span::raw(status.clone()),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("Policy    ", style_muted()),
                Span::raw(
                    "Single-use vaults: sweeping broadcasts PQ spend & auto-archives the address to prevent reuse.",
                ),
            ]));
        }
        frame.render_widget(Paragraph::new(lines).style(style_panel()), summary_inner);
    }

    let lower = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
        .split(chunks[1]);

    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(lower[0]);

    // Left Top: Quantum Vault Inventory (with live FLUX balances)
    let mut inv_lines: Vec<Line<'static>> = Vec::new();
    if visible_indices.is_empty() {
        if all_vaults.is_empty() {
            inv_lines.push(Line::styled(
                "No Post Quantum Hash Vaults created yet.",
                style_muted(),
            ));
            inv_lines.push(Line::raw(""));
            inv_lines.push(Line::from(vec![
                Span::styled("• Press ", style_muted()),
                Span::styled("n", style_key()),
                Span::raw(" for a 1-of-1 Post Quantum Hash Vault (70B P2SH)"),
            ]));
            inv_lines.push(Line::from(vec![
                Span::styled("• Press ", style_muted()),
                Span::styled("N", style_key()),
                Span::raw(" for a 2-of-2 Quantum Multisig Vault (141B P2SH)"),
            ]));
        } else {
            inv_lines.push(Line::styled(
                format!("All {archived_count} vault(s) are archived/spent."),
                style_muted(),
            ));
            inv_lines.push(Line::raw(""));
            inv_lines.push(Line::from(vec![
                Span::styled("• Press ", style_muted()),
                Span::styled("n", style_key()),
                Span::raw(" to create a fresh single-use PQ vault"),
            ]));
            inv_lines.push(Line::from(vec![
                Span::styled("• Press ", style_muted()),
                Span::styled("u", style_key()),
                Span::raw(" to inspect archived / spent vaults"),
            ]));
        }
    } else {
        let max_addr_w = left[0].width.saturating_sub(36).max(14) as usize;
        for (vis_idx, &real_idx) in visible_indices.iter().enumerate() {
            let rec = &all_vaults[real_idx];
            let selected = vis_idx == selected_vis;
            let is_ms = rec.kind == "pq_2of2_multisig";
            let bal = state.pq_balance_for(&rec.address);
            let total_bal = bal.total_zat();
            let badge = if rec.spent_txid.is_some() {
                "[SPENT]"
            } else if rec.archived {
                "[ARCH]"
            } else if is_ms {
                "[2of2]"
            } else {
                "[1of1]"
            };
            let badge_style = if rec.spent_txid.is_some() || rec.archived {
                style_muted()
            } else if is_ms {
                Style::default()
                    .fg(THEME.accent_alt)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(THEME.accent)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            };
            let addr_style = if rec.archived {
                style_muted()
            } else if selected {
                Style::default()
                    .fg(THEME.text)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                style_panel()
            };
            let bal_text = if bal.unconfirmed_zat > 0 && bal.confirmed_zat == 0 {
                format!(
                    " {} FLUX*",
                    crate::format_amount(bal.unconfirmed_zat as i128)
                )
            } else {
                format!(" {} FLUX", crate::format_amount(total_bal as i128))
            };
            let bal_style = if total_bal > 0 {
                Style::default()
                    .fg(if bal.confirmed_zat > 0 {
                        THEME.success
                    } else {
                        THEME.warning
                    })
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                style_muted()
            };
            inv_lines.push(Line::from(vec![
                Span::styled(if selected { "▶ " } else { "  " }, badge_style),
                Span::styled(badge, badge_style),
                Span::raw(" "),
                Span::styled(shorten(&rec.address, max_addr_w), addr_style),
                Span::styled(bal_text, bal_style),
            ]));
        }
    }
    let inv_title = if state.pq_show_archived {
        format!("Quantum Vault Inventory (All: {})", visible_indices.len())
    } else {
        format!(
            "Quantum Vault Inventory (Active: {})",
            visible_indices.len()
        )
    };
    frame.render_widget(
        Paragraph::new(inv_lines)
            .block(panel_block(&inv_title))
            .style(style_panel()),
        left[0],
    );

    // Left Bottom: Selected Vault Balance & Cryptographic Specification
    let mut spec_lines: Vec<Line<'static>> = Vec::new();
    if let Some(rec) = selected_rec.as_ref() {
        let is_ms = rec.kind == "pq_2of2_multisig";
        let bal = state.pq_balance_for(&rec.address);
        let field_w = left[1].width.saturating_sub(18).max(14) as usize;
        spec_lines.push(Line::from(vec![
            Span::styled("Balance    ", style_muted()),
            Span::styled(
                format!("{} FLUX", crate::format_amount(bal.confirmed_zat as i128)),
                Style::default()
                    .fg(if bal.confirmed_zat > 0 {
                        THEME.success
                    } else {
                        THEME.muted
                    })
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                if bal.unconfirmed_zat > 0 {
                    format!(
                        " (+{} unconfirmed · {} UTXO)",
                        crate::format_amount(bal.unconfirmed_zat as i128),
                        bal.utxo_count
                    )
                } else {
                    format!(" ({} UTXO)", bal.utxo_count)
                },
                style_muted(),
            ),
        ]));
        if let Some(txid) = rec.spent_txid.as_ref() {
            spec_lines.push(Line::from(vec![
                Span::styled("Status     ", style_muted()),
                Span::styled(
                    "⚠ SPENT & AUTO-ARCHIVED (DO NOT REUSE)",
                    Style::default()
                        .fg(THEME.danger)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            spec_lines.push(Line::from(vec![
                Span::styled("Spend Tx   ", style_muted()),
                Span::styled(shorten(txid, field_w), style_muted()),
            ]));
        } else if rec.archived {
            spec_lines.push(Line::from(vec![
                Span::styled("Status     ", style_muted()),
                Span::styled("ARCHIVED (press z to unarchive)", style_warn()),
            ]));
        } else {
            spec_lines.push(Line::from(vec![
                Span::styled("Type       ", style_muted()),
                Span::styled(
                    if is_ms {
                        "2-of-2 Quantum Multisig (141B P2SH)"
                    } else {
                        "1-of-1 Post Quantum Hash Vault (70B P2SH)"
                    },
                    Style::default()
                        .fg(if is_ms {
                            THEME.accent_alt
                        } else {
                            THEME.accent
                        })
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        spec_lines.push(Line::from(vec![
            Span::styled("Recovery   ", style_muted()),
            if let Some(idx) = rec.derivation_index {
                Span::styled(
                    format!(
                        "Deterministic (Seed #{idx} · pq_vault.json · press S for 24-word seed)"
                    ),
                    Style::default().fg(THEME.success).bg(THEME.panel),
                )
            } else {
                Span::styled(
                    "Legacy Random (back up wallet.dat + pq_vault.json)",
                    style_muted(),
                )
            },
        ]));
        for (i, c) in rec.commits_hex.iter().enumerate() {
            spec_lines.push(Line::from(vec![
                Span::styled(format!("Commit[{i}]  "), style_muted()),
                Span::styled(shorten(c, field_w), style_panel()),
            ]));
        }
        spec_lines.push(Line::from(vec![
            Span::styled("Actions    ", style_muted()),
            Span::styled("x", style_key()),
            Span::raw(" sweep  "),
            Span::styled("S", style_key()),
            Span::raw(" seed  "),
            Span::styled("R", style_key()),
            Span::raw(" recover  "),
            Span::styled("z", style_key()),
            Span::raw(" archive  "),
            Span::styled("c", style_key()),
            Span::raw(" copy  "),
            Span::styled("o", style_key()),
            Span::raw(" explorer"),
        ]));
    } else {
        spec_lines.push(Line::styled(
            "How Post Quantum Hash Vaults work:",
            Style::default()
                .fg(THEME.accent_alt)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        spec_lines.push(Line::raw(
            "  OP_SHA256 <32B commit> OP_EQUALVERIFY <pubkey> OP_CHECKSIG",
        ));
        spec_lines.push(Line::raw(""));
        spec_lines.push(Line::styled(
            "Deposit to t3… address, then press x to sweep & auto-archive once spent.",
            style_muted(),
        ));
    }
    frame.render_widget(
        Paragraph::new(spec_lines)
            .block(panel_block("Vault Details & Cryptographic Spec"))
            .style(style_panel())
            .wrap(Wrap { trim: false }),
        left[1],
    );

    // Right Full Height: Selected PQ Vault Receive QR (disabled when archived/spent!)
    let qr_block = panel_block_accent("Vault Receive QR", THEME.accent_alt);
    let qr_inner = qr_block.inner(lower[1]);
    frame.render_widget(qr_block, lower[1]);

    if qr_inner.width > 0 && qr_inner.height > 0 {
        let mut qr_lines: Vec<Line<'static>> = Vec::new();
        if let Some(rec) = selected_rec.as_ref() {
            if rec.archived {
                qr_lines.push(Line::raw(""));
                qr_lines.push(Line::styled(
                    if rec.spent_txid.is_some() {
                        "  ⚠ SPENT & AUTO-ARCHIVED VAULT"
                    } else {
                        "  ARCHIVED PQ VAULT"
                    },
                    Style::default()
                        .fg(THEME.danger)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD),
                ));
                qr_lines.push(Line::raw(""));
                qr_lines.push(Line::styled(
                    "  Deposit QR is intentionally disabled.",
                    style_warn(),
                ));
                qr_lines.push(Line::styled(
                    "  Spending exposes the SHA-256 preimage & pubkey on-chain,",
                    style_muted(),
                ));
                qr_lines.push(Line::styled(
                    "  so PQ vaults must NEVER be reused after spending.",
                    style_muted(),
                ));
                qr_lines.push(Line::raw(""));
                qr_lines.push(Line::from(vec![
                    Span::raw("  Press "),
                    Span::styled("n", style_key()),
                    Span::raw(" to create a fresh single-use PQ vault."),
                ]));
            } else {
                let is_ms = rec.kind == "pq_2of2_multisig";
                let w = qr_inner.width.saturating_sub(2).max(16) as usize;
                qr_lines.push(Line::from(vec![
                    Span::styled(
                        if is_ms {
                            "◈ 2-of-2 PQ  "
                        } else {
                            "◈ 1-of-1 PQ  "
                        },
                        Style::default()
                            .fg(THEME.accent_alt)
                            .bg(THEME.panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        shorten(&rec.address, w.saturating_sub(13).max(12)),
                        Style::default()
                            .fg(THEME.accent)
                            .bg(THEME.panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
                let budget_h = (qr_inner.height as usize)
                    .saturating_sub(qr_lines.len())
                    .max(1);
                let rendered = build_qr_lines(&rec.address, qr_inner.width as usize, budget_h);
                if rendered.is_empty() {
                    qr_lines.push(Line::styled(
                        "Press Enter to open full-size QR.",
                        style_muted(),
                    ));
                } else {
                    qr_lines.extend(rendered);
                }
            }
        } else {
            qr_lines.push(Line::raw(""));
            qr_lines.push(Line::styled(
                "  Create a 1-of-1 or 2-of-2 PQ Vault",
                Style::default().fg(THEME.accent_alt).bg(THEME.panel),
            ));
            qr_lines.push(Line::styled(
                "  to display its scannable t3… QR code.",
                style_muted(),
            ));
        }
        frame.render_widget(
            Paragraph::new(qr_lines)
                .wrap(Wrap { trim: false })
                .style(style_panel()),
            qr_inner,
        );
    }
}

fn draw_wallet_standard(frame: &mut ratatui::Frame<'_>, state: &mut TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(WALLET_SUMMARY_HEIGHT),
            Constraint::Min(10),
        ])
        .split(area);

    let mut lines = Vec::new();

    let now = unix_seconds();
    let encrypted = state.wallet_encrypted;
    let unlocked_until = state.wallet_unlocked_until.unwrap_or(0);
    let locked = encrypted.unwrap_or(false) && (unlocked_until == 0 || unlocked_until <= now);
    let unlocked_left = unlocked_until.saturating_sub(now);

    let (status_badge, status_color) = if encrypted == Some(false) {
        ("○ Unencrypted", THEME.warning)
    } else if locked {
        ("● Locked", THEME.danger)
    } else if encrypted == Some(true) && unlocked_until > now {
        ("● Unlocked", THEME.success)
    } else {
        ("—", THEME.muted)
    };
    let unlocked_for = if encrypted == Some(true) && unlocked_until > now {
        format!(" ({unlocked_left}s)")
    } else {
        String::new()
    };

    let key_count = state
        .wallet_key_count
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string());
    let keypool = state
        .wallet_keypool_size
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string());
    let tx_count = state
        .wallet_tx_count
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string());
    let paytxfee = state
        .wallet_pay_tx_fee_per_kb
        .map(|value| format!("{value} zat/kB"))
        .unwrap_or_else(|| "—".to_string());

    lines.push(Line::from(vec![
        Span::styled("Vault      ", style_muted()),
        Span::styled(
            format!("{status_badge}{unlocked_for}"),
            Style::default()
                .fg(status_color)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("   Keys: ", style_muted()),
        Span::raw(format!("{key_count} (pool {keypool})")),
        Span::styled("   Txs: ", style_muted()),
        Span::raw(tx_count),
        Span::styled("   Fee: ", style_muted()),
        Span::raw(paytxfee),
    ]));

    let transparent = state.wallet_transparent.as_ref();
    let watch = state.wallet_transparent_watchonly.as_ref();
    let sapling_spendable = fmt_opt_amount(state.wallet_sapling_spendable);
    let sapling_watchonly = fmt_opt_amount(state.wallet_sapling_watchonly);
    let sapling_notes = state
        .wallet_sapling_note_count
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string());
    let scan_height = state
        .wallet_sapling_scan_height
        .and_then(|value| (value >= 0).then_some(value))
        .map(|value| fmt_int(value as i64))
        .unwrap_or_else(|| "—".to_string());

    lines.push(Line::from(vec![
        Span::styled("Transparent", style_muted()),
        Span::raw("  "),
        Span::styled(
            fmt_opt_amount(transparent.map(|b| b.confirmed)),
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" FLUX  ", style_muted()),
        Span::raw(format!(
            "unconf {} · immature {} · watch {}",
            fmt_opt_amount(transparent.map(|b| b.unconfirmed)),
            fmt_opt_amount(transparent.map(|b| b.immature)),
            fmt_opt_amount(watch.map(|b| b.confirmed)),
        )),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Shielded   ", style_muted()),
        Span::styled(
            sapling_spendable,
            Style::default()
                .fg(THEME.accent_alt)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" FLUX  ", style_muted()),
        Span::raw(format!(
            "watch {sapling_watchonly} · scan h{scan_height} · {sapling_notes} notes"
        )),
    ]));

    let summary_block = panel_block_accent("Standard Wallet & Balances", THEME.flux_blue);
    let summary_inner = summary_block.inner(chunks[0]);
    frame.render_widget(summary_block, chunks[0]);

    if state.is_remote {
        lines.push(Line::from(vec![
            Span::styled("Note       ", style_warn()),
            Span::raw("wallet controls require local in-process TUI"),
        ]));
    } else {
        let mut action_spans = vec![Span::styled("Actions    ", style_muted())];
        let mut cx = summary_inner.x.saturating_add(11);
        let max_x = summary_inner.x.saturating_add(summary_inner.width);
        let btn_y = summary_inner.y.saturating_add(3);
        push_pill_button(
            &mut action_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "+ t-addr (n)",
            UiButtonAction::WalletNewTransparent,
            PillTone::Accent,
        );
        push_pill_button(
            &mut action_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "+ z-addr (N)",
            UiButtonAction::WalletNewSapling,
            PillTone::Active,
        );
        push_pill_button(
            &mut action_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Send (x)",
            UiButtonAction::WalletOpenSend,
            PillTone::Normal,
        );
        push_pill_button(
            &mut action_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Watch (i)",
            UiButtonAction::WalletOpenWatch,
            PillTone::Normal,
        );
        push_pill_button(
            &mut action_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "QR (Enter)",
            UiButtonAction::WalletExpandQr,
            PillTone::Normal,
        );
        lines.push(Line::from(action_spans));

        if let Some(status) = state.wallet_status.as_ref() {
            lines.push(Line::from(vec![
                Span::styled("Status     ", style_warn()),
                Span::raw(status.clone()),
            ]));
        } else if let Some(err) = state.wallet_detail_error.as_ref() {
            lines.push(Line::from(vec![
                Span::styled("Wallet     ", style_error()),
                Span::raw(err.clone()),
            ]));
        }
    }

    let summary_widget = Paragraph::new(lines).style(style_panel());
    frame.render_widget(summary_widget, summary_inner);

    let lower_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
        .split(chunks[1]);

    let left_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(lower_chunks[0]);

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(lower_chunks[1]);

    let tx_header = Row::new(vec![Cell::from("age"), Cell::from("txid")])
        .style(style_title())
        .bottom_margin(1);
    let tx_inner = panel_block("Recent wallet transactions").inner(left_chunks[0]);
    let txid_width = tx_inner.width.saturating_sub(12).max(12) as usize;
    let tx_rows = state.wallet_recent_txs.iter().map(|entry| {
        let age = unix_seconds().saturating_sub(entry.received_at);
        let txid = stats::hash256_to_hex(&entry.txid);
        Row::new(vec![
            Cell::from(format_age(age)),
            Cell::from(shorten(&txid, txid_width)),
        ])
    });
    let tx_table = Table::new(tx_rows, [Constraint::Length(10), Constraint::Min(32)])
        .header(tx_header)
        .block(panel_block("Recent wallet transactions"))
        .style(style_panel())
        .column_spacing(1);
    frame.render_widget(tx_table, left_chunks[0]);

    if state.wallet_pending_ops.is_empty() {
        let op_widget = Paragraph::new(vec![
            Line::raw("No async ops yet."),
            Line::raw("This panel tracks shielded RPC jobs"),
            Line::raw("like z_sendmany / z_shieldcoinbase."),
        ])
        .block(panel_block("Async ops"))
        .style(style_panel())
        .wrap(Wrap { trim: false });
        frame.render_widget(op_widget, left_chunks[1]);
    } else {
        let op_header = Row::new(vec![
            Cell::from("status"),
            Cell::from("method"),
            Cell::from("age"),
            Cell::from("opid"),
        ])
        .style(style_title())
        .bottom_margin(1);
        let op_rows = state.wallet_pending_ops.iter().map(|entry| {
            let age_base = entry
                .finished_time
                .or(entry.started_time)
                .unwrap_or(entry.creation_time);
            let age = unix_seconds().saturating_sub(age_base);
            let status_style = match entry.status.as_str() {
                "queued" => Style::default()
                    .fg(THEME.warning)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
                "executing" => Style::default()
                    .fg(THEME.accent_alt)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
                "failed" => Style::default()
                    .fg(THEME.danger)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
                "success" => Style::default()
                    .fg(THEME.success)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD),
                _ => style_panel(),
            };
            Row::new(vec![
                Cell::from(Span::styled(entry.status.clone(), status_style)),
                Cell::from(shorten(&entry.method, 12)),
                Cell::from(format_age(age)),
                Cell::from(shorten_suffix(&entry.operationid, 18)),
            ])
        });
        let op_table = Table::new(
            op_rows,
            [
                Constraint::Length(9),
                Constraint::Length(14),
                Constraint::Length(8),
                Constraint::Min(10),
            ],
        )
        .header(op_header)
        .block(panel_block("Async ops"))
        .style(style_panel())
        .column_spacing(1);
        frame.render_widget(op_table, left_chunks[1]);
    }

    let visible = state.wallet_visible_indices();
    let addr_block = panel_block("Addresses");
    let addr_inner = addr_block.inner(right_chunks[0]);
    frame.render_widget(addr_block, right_chunks[0]);

    if addr_inner.width > 0 && addr_inner.height > 0 {
        let layout = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(addr_inner);
        let list_area = layout[0];
        let scrollbar_area = layout[1];

        let mut addr_lines: Vec<Line> = Vec::new();
        if state.is_remote {
            addr_lines.push(Line::raw("Remote attach mode: wallet unavailable."));
        } else if visible.is_empty() {
            addr_lines.push(Line::raw("No wallet addresses yet."));
            addr_lines.push(Line::raw("Press n to generate a new receive address."));
        } else {
            let selected_pos = visible
                .iter()
                .position(|idx| *idx == state.wallet_selected_address)
                .unwrap_or(0);

            let view_height = list_area.height.max(1) as usize;
            let max_start = visible.len().saturating_sub(view_height);
            let mut start = selected_pos.saturating_sub(view_height / 2);
            start = start.min(max_start);
            let end = (start + view_height).min(visible.len());

            let available_width = list_area.width.max(1) as usize;
            for &idx in &visible[start..end] {
                let row = &state.wallet_addresses[idx];
                let selected = idx == state.wallet_selected_address;
                let prefix = if selected { "▶" } else { " " };
                let kind = row.kind.label();
                let balance_total = row
                    .transparent_balance
                    .as_ref()
                    .map(|b| {
                        b.confirmed
                            .saturating_add(b.unconfirmed)
                            .saturating_add(b.immature)
                    })
                    .unwrap_or(0);
                let show_balance = matches!(
                    row.kind,
                    WalletAddressKind::TransparentReceive
                        | WalletAddressKind::TransparentChange
                        | WalletAddressKind::TransparentWatch
                ) && (balance_total != 0 || selected);
                let balance = if show_balance {
                    format!(" {}", crate::format_amount(balance_total as i128))
                } else {
                    String::new()
                };
                let balance_width = balance.chars().count();
                let prefix_width = 2usize;
                let kind_width = kind.len() + 1;
                let mut label = String::new();
                if let Some(value) = row.label.as_ref() {
                    let max_label = available_width
                        .saturating_sub(prefix_width + kind_width + balance_width + 20)
                        .min(12);
                    if max_label > 0 {
                        let shortened = shorten(value, max_label);
                        if !shortened.is_empty() {
                            label = format!(" ({shortened})");
                        }
                    }
                }
                let mut label_width = label.chars().count();
                let min_addr = 12usize;
                let fixed = prefix_width + kind_width + balance_width + label_width + min_addr;
                if fixed > available_width && !label.is_empty() {
                    label.clear();
                    label_width = 0;
                }
                let max_addr = available_width
                    .saturating_sub(prefix_width + kind_width + balance_width + label_width)
                    .max(min_addr);
                let addr = shorten(&row.address, max_addr);
                let style = if selected {
                    Style::default()
                        .fg(THEME.accent)
                        .bg(THEME.panel)
                        .add_modifier(Modifier::BOLD)
                } else {
                    style_panel()
                };
                addr_lines.push(Line::from(vec![
                    Span::styled(prefix, style),
                    Span::raw(" "),
                    Span::styled(kind, style_muted()),
                    Span::raw(" "),
                    Span::styled(addr, style),
                    Span::styled(label, style_muted()),
                    Span::styled(balance, style_muted()),
                ]));
            }

            render_vertical_scrollbar(frame, scrollbar_area, visible.len(), start, view_height);
        }

        let addr_widget = Paragraph::new(addr_lines).style(style_panel());
        frame.render_widget(addr_widget, list_area);
    }

    let qr_inner = panel_block("Receive QR").inner(right_chunks[1]);
    let qr_inner_width = qr_inner.width as usize;
    let qr_inner_height = qr_inner.height as usize;
    let qr_can_render = qr_inner_width >= 25 && qr_inner_height >= 12;

    let mut qr_lines: Vec<Line> = Vec::new();
    if state.is_remote {
        qr_lines.push(Line::raw("Remote attach mode: wallet unavailable."));
    } else if !state.wallet_show_qr {
        qr_lines.push(Line::raw("QR hidden. Press Enter to open."));
    } else if let Some(selected) = state.wallet_addresses.get(state.wallet_selected_address) {
        let addr_width = qr_inner_width.saturating_sub(4).max(20);
        qr_lines.push(Line::from(vec![Span::styled(
            shorten(&selected.address, addr_width),
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        )]));
        if qr_inner_height >= 19 {
            qr_lines.push(Line::from(vec![
                Span::styled("Enter", style_key()),
                Span::styled(" expand · Click copy · ", style_muted()),
                Span::styled("o", style_key()),
                Span::styled(" explorer", style_muted()),
            ]));
        }
        if qr_can_render {
            let reserved = qr_lines.len();
            let qr_budget_height = qr_inner_height.saturating_sub(reserved).max(1);
            let qr_lines_rendered =
                build_qr_lines(&selected.address, qr_inner_width, qr_budget_height);
            if qr_lines_rendered.is_empty() {
                qr_lines.push(Line::styled(
                    "Press Enter to open full-size QR modal.",
                    style_muted(),
                ));
            } else {
                qr_lines.extend(qr_lines_rendered);
            }
        } else {
            qr_lines.push(Line::styled(
                "Press Enter to open full-size QR modal.",
                style_muted(),
            ));
        }
    } else {
        qr_lines.push(Line::styled(
            "Press n to generate a receive address.",
            style_muted(),
        ));
    }
    let qr_widget = Paragraph::new(qr_lines)
        .wrap(Wrap { trim: false })
        .block(panel_block_accent("Receive QR", THEME.accent))
        .style(style_panel());
    frame.render_widget(qr_widget, right_chunks[1]);
}

fn build_qr_lines(address: &str, max_width: usize, max_height: usize) -> Vec<Line<'static>> {
    if max_width == 0 || max_height == 0 {
        return Vec::new();
    }

    let ec = if address.len() > 64 {
        qrcode::EcLevel::L
    } else {
        qrcode::EcLevel::M
    };
    let code = match QrCode::with_error_correction_level(address.as_bytes(), ec) {
        Ok(code) => code,
        Err(_) => return vec![Line::raw("Failed to render QR.")],
    };

    let max_w = max_width.clamp(1, QR_MAX_DIM) as u32;
    let max_h = max_height.clamp(1, QR_MAX_DIM) as u32;
    let qr = code
        .render::<unicode::Dense1x2>()
        .quiet_zone(false)
        .max_dimensions(max_w, max_h)
        .build();

    let mut raw_lines = qr.lines().map(str::to_string).collect::<Vec<_>>();
    if raw_lines.is_empty() {
        return Vec::new();
    }

    let content_width = raw_lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
        .min(max_width);

    let mut centered: Vec<Line<'static>> = Vec::new();
    let top_padding = max_height.saturating_sub(raw_lines.len()) / 2;
    for _ in 0..top_padding {
        centered.push(Line::raw(""));
    }

    for line in raw_lines.drain(..) {
        if line.chars().count() > max_width {
            return Vec::new();
        }
        let pad = max_width.saturating_sub(content_width) / 2;
        let padded = if pad == 0 {
            line
        } else {
            format!("{:<pad$}{}", "", line, pad = pad)
        };
        centered.push(Line::styled(
            padded,
            Style::default().fg(THEME.accent).bg(THEME.panel),
        ));
    }

    centered
}

fn draw_wallet_qr_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = wallet_qr_modal_area(frame.area());
    frame.render_widget(Clear, area);
    let qr_payload = state.active_wallet_qr_payload();
    let title = qr_payload
        .as_ref()
        .map(|(t, _)| t.as_str())
        .unwrap_or("Receive QR");
    let block = panel_block_accent(title, THEME.accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    let allow_qr = !state.is_remote
        || (state.local_ssp_enabled && matches!(state.wallet_mode, WalletMode::SspMultisig));
    if !allow_qr {
        lines.push(Line::raw(
            "Read-only remote attach mode: wallet & SSP keys stay on the local node.",
        ));
        lines.push(Line::raw(""));
        lines.push(Line::raw(
            "To generate & scan your SSP Key QR right now, run in a terminal:",
        ));
        lines.push(Line::styled(
            "  fluxd-rust ssp init && fluxd-rust ssp pair",
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(""));
        lines.push(Line::raw(
            "Or stop the background daemon (`fluxd-rust stop`) and launch `fluxd-rust start` for full local TUI wallet control.",
        ));
    } else if let Some((_, payload)) = qr_payload {
        let address_width = inner.width.saturating_sub(10).max(24) as usize;
        lines.push(Line::from(vec![
            Span::styled("Payload:", style_muted()),
            Span::raw(" "),
            Span::raw(shorten(payload.as_str(), address_width)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Actions:", style_muted()),
            Span::raw(" Click / c copy  Right-click / o explorer  Enter close"),
        ]));
        lines.push(Line::raw(""));
        let reserved = lines.len();
        let qr_budget_height = inner.height.saturating_sub(reserved as u16) as usize;
        let qr_lines = build_qr_lines(payload.as_str(), inner.width as usize, qr_budget_height);
        if qr_lines.is_empty() {
            lines.push(Line::styled("QR unavailable for this size.", style_warn()));
        } else {
            lines.extend(qr_lines);
        }
    } else {
        lines.push(Line::raw("No wallet addresses or pairing QR yet."));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .style(style_panel());
    frame.render_widget(widget, inner);
}

fn draw_wallet_send_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = centered_rect(80, 50, frame.area());
    frame.render_widget(Clear, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::raw("Enter transaction details:"));
    lines.push(Line::raw(""));

    if state.is_remote {
        lines.push(Line::raw("Remote attach mode: wallet send is unavailable."));
    } else {
        lines.push(Line::from(vec![
            Span::styled("Keys:", style_muted()),
            Span::raw(" Tab switch  "),
            Span::styled("f", style_key()),
            Span::raw(" subtract-fee  "),
            Span::styled("Enter", style_key()),
            Span::raw(" send  "),
            Span::styled("Esc", style_key()),
            Span::raw(" close"),
        ]));
        lines.push(Line::raw(""));

        let to_focused = state.wallet_send_form.focus == WalletSendField::To;
        let amount_focused = state.wallet_send_form.focus == WalletSendField::Amount;
        let to = input_with_cursor(&state.wallet_send_form.to, to_focused);
        let amount = input_with_cursor(&state.wallet_send_form.amount, amount_focused);
        let field_style = |focused: bool| {
            if focused {
                Style::default()
                    .fg(THEME.accent)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                style_panel()
            }
        };

        lines.push(Line::from(vec![
            Span::styled("To:", style_muted()),
            Span::raw(" "),
            Span::styled(to, field_style(to_focused)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Amount:", style_muted()),
            Span::raw(" "),
            Span::styled(amount, field_style(amount_focused)),
            Span::raw(" FLUX"),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Subtract fee:", style_muted()),
            Span::raw(if state.wallet_send_form.subtract_fee {
                " yes"
            } else {
                " no"
            }),
        ]));
    }

    if let Some(status) = state.wallet_status.as_ref() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Status:", style_warn()),
            Span::raw(" "),
            Span::raw(status),
        ]));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block("Send"))
        .style(style_panel());
    frame.render_widget(widget, area);
}

fn draw_wallet_ssp_send_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = centered_rect(80, 52, frame.area());
    frame.render_widget(Clear, area);

    let mut lines: Vec<Line> = Vec::new();
    let bal_str = state
        .ssp_balance_zat
        .map(|b| format!("{} FLUX", crate::format_amount(b as i128)))
        .unwrap_or_else(|| "0.00000000 FLUX".to_string());
    let relay = state
        .ssp_vault
        .as_ref()
        .map(|v| v.relay_url.as_str())
        .unwrap_or(crate::ssp::DEFAULT_SSP_RELAY_URL);

    lines.push(Line::from(vec![
        Span::styled("SSP 2-of-2 Balance: ", style_muted()),
        Span::styled(
            bal_str,
            Style::default()
                .fg(THEME.success)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("   Relay: {relay}"), style_muted()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Keys: ", style_muted()),
        Span::styled("Tab/↑/↓", style_key()),
        Span::raw(" switch field  "),
        Span::styled("Enter", style_key()),
        Span::raw(" notify phone & send  "),
        Span::styled("Esc", style_key()),
        Span::raw(" cancel"),
    ]));
    lines.push(Line::raw(""));

    let to_focused = state.wallet_send_form.focus == WalletSendField::To;
    let amount_focused = state.wallet_send_form.focus == WalletSendField::Amount;
    let to = input_with_cursor(&state.wallet_send_form.to, to_focused);
    let amount = input_with_cursor(&state.wallet_send_form.amount, amount_focused);
    let field_style = |focused: bool| {
        if focused {
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD)
        } else {
            style_panel()
        }
    };

    lines.push(Line::from(vec![
        Span::styled("To:      ", style_muted()),
        Span::styled(to, field_style(to_focused)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Amount:  ", style_muted()),
        Span::styled(amount, field_style(amount_focused)),
        Span::raw(" FLUX   (fee: 0.0001 FLUX)"),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Submitting signs half #1 locally and pushes a 2FA approval request to your SSP Key phone.",
        style_muted(),
    ));

    if let Some(status) = state.wallet_status.as_ref() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Status: ", style_warn()),
            Span::raw(status),
        ]));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block_accent(
            "Send via SSP 2-of-2 (Phone Approval)",
            THEME.accent,
        ))
        .style(style_panel());
    frame.render_widget(widget, area);
}

fn draw_wallet_pq_sweep_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = centered_rect(82, 54, frame.area());
    frame.render_widget(Clear, area);

    let mut lines: Vec<Line> = Vec::new();
    let rec = state.selected_pq_vault();
    let addr_str = rec.map(|r| r.address.as_str()).unwrap_or("-");
    let bal = rec
        .map(|r| state.pq_balance_for(&r.address))
        .unwrap_or_default();
    let total_str = format!("{} FLUX", crate::format_amount(bal.total_zat() as i128));

    lines.push(Line::from(vec![
        Span::styled("From PQ Vault: ", style_muted()),
        Span::styled(
            shorten(addr_str, 40),
            Style::default()
                .fg(THEME.accent_alt)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Available:     ", style_muted()),
        Span::styled(
            total_str,
            Style::default()
                .fg(THEME.success)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  ({} UTXO · fee 0.0001 FLUX)", bal.utxo_count),
            style_muted(),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Keys: ", style_muted()),
        Span::styled("Tab/↑/↓", style_key()),
        Span::raw(" switch field  "),
        Span::styled("Enter", style_key()),
        Span::raw(" sign, broadcast & auto-archive  "),
        Span::styled("Esc", style_key()),
        Span::raw(" cancel"),
    ]));
    lines.push(Line::raw(""));

    let to_focused = state.wallet_send_form.focus == WalletSendField::To;
    let amount_focused = state.wallet_send_form.focus == WalletSendField::Amount;
    let to = input_with_cursor(&state.wallet_send_form.to, to_focused);
    let amount = input_with_cursor(&state.wallet_send_form.amount, amount_focused);
    let field_style = |focused: bool| {
        if focused {
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD)
        } else {
            style_panel()
        }
    };

    lines.push(Line::from(vec![
        Span::styled("To:      ", style_muted()),
        Span::styled(to, field_style(to_focused)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Amount:  ", style_muted()),
        Span::styled(amount, field_style(amount_focused)),
        Span::raw(" FLUX   (pre-filled MAX sweep)"),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Sweeping reveals the SHA-256 preimage & pubkey on-chain and automatically archives this single-use vault.",
        style_muted(),
    ));

    if let Some(status) = state.wallet_status.as_ref() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Status: ", style_warn()),
            Span::raw(status),
        ]));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block_accent(
            "Sweep / Send from Post-Quantum Vault",
            THEME.accent_alt,
        ))
        .style(style_panel());
    frame.render_widget(widget, area);
}

fn draw_wallet_pq_seed_modal(frame: &mut ratatui::Frame<'_>, state: &mut TuiState) {
    let area = centered_rect(84, 62, frame.area());
    frame.render_widget(Clear, area);
    // While the seed modal is open, restrict mouse hit-testing strictly to modal actions.
    state.ui_buttons.clear();

    let (title, accent) = if !state.pq_seed_revealed {
        (
            "⚠ Post-Quantum Master Seed — Security Warning",
            THEME.danger,
        )
    } else if state.pq_seed_confirm_rotate {
        ("⚠ Confirm Generate New Post-Quantum Seed", THEME.danger)
    } else {
        ("Post-Quantum Master Seed (24-Word BIP-39)", THEME.warning)
    };
    let block = panel_block_accent(title, accent);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let modal_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut btn_spans: Vec<Span<'static>> = Vec::new();
    let mut cx = modal_chunks[2].x;
    let btn_y = modal_chunks[2].y;
    let max_x = modal_chunks[2].x.saturating_add(modal_chunks[2].width);

    if !state.pq_seed_revealed {
        lines.push(Line::styled(
            "STOP — READ BEFORE REVEALING YOUR PRIVATE PQ MASTER SEED",
            Style::default()
                .fg(THEME.danger)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(""));
        lines.push(Line::raw(
            "• Your 24-word BIP-39 phrase controls ALL deterministic 1-of-1 and 2-of-2 Post-Quantum vaults.",
        ));
        lines.push(Line::raw(
            "• Anyone who sees these words can reconstruct your SHA-256 preimages & signing keys and steal funds.",
        ));
        lines.push(Line::raw(
            "• Confirm nobody is watching your screen and you are NOT screen-sharing, streaming, or taking a screenshot.",
        ));
        lines.push(Line::raw(
            "• Write the 24 words down offline on paper or metal. Never paste them into chat, cloud notes, or websites.",
        ));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Vault File: ", style_muted()),
            Span::styled(
                crate::pq_vault::PqVaultStore::path_for(&state.data_dir)
                    .display()
                    .to_string(),
                style_panel(),
            ),
            Span::styled("  (completely separate from ssp_vault.json)", style_muted()),
        ]));

        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "I Understand — Show Seed (Enter)",
            UiButtonAction::PqSeedReveal,
            PillTone::Danger,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Cancel (Esc)",
            UiButtonAction::PqSeedClose,
            PillTone::Normal,
        );
    } else if state.pq_seed_confirm_rotate {
        let det_count = state
            .pq_vault
            .as_ref()
            .map(|s| {
                s.vaults
                    .iter()
                    .filter(|v| v.derivation_index.is_some())
                    .count()
            })
            .unwrap_or(0);
        lines.push(Line::styled(
            "GENERATE A BRAND-NEW INDEPENDENT 256-BIT POST-QUANTUM SEED?",
            Style::default()
                .fg(THEME.danger)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(""));
        lines.push(Line::raw(format!(
            "• Current deterministic PQ vaults on this seed: {det_count}"
        )));
        lines.push(Line::raw(
            "• Replacing the seed resets Seed #0 for future vaults. If any existing deterministic vault holds FLUX, make sure you have written down your current 24 words first!",
        ));
        lines.push(Line::raw(
            "• Legacy random PQ vaults (whose keys live in wallet.dat) and your SSP 2-of-2 vault are NOT affected.",
        ));

        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Confirm New Seed (Enter)",
            UiButtonAction::PqSeedConfirmRotate,
            PillTone::Danger,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Keep Current Seed (Esc)",
            UiButtonAction::PqSeedCancelRotate,
            PillTone::Normal,
        );
    } else if let Some(store) = state.pq_vault.as_ref() {
        lines.push(Line::styled(
            "⚠ PRIVATE — DO NOT SCREENSHOT OR SHARE · WRITE THESE 24 WORDS DOWN IN ORDER:",
            Style::default()
                .fg(THEME.warning)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(""));
        match store.mnemonic_24() {
            Ok(words) if words.len() == 24 => {
                for row in 0..6 {
                    let mut spans = Vec::with_capacity(8);
                    for col in 0..4 {
                        let idx = col * 6 + row;
                        spans.push(Span::styled(format!("{:>2}. ", idx + 1), style_muted()));
                        spans.push(Span::styled(
                            format!("{:<12}", words[idx]),
                            Style::default()
                                .fg(THEME.accent)
                                .bg(THEME.panel)
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
            }
            Ok(_) | Err(_) => {
                lines.push(Line::styled(
                    "Custom non-256-bit seed (use Raw Hex below to back up).",
                    style_warn(),
                ));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Raw Hex:   ", style_muted()),
            Span::styled(store.master_seed_hex.clone(), style_panel()),
        ]));
        let det_count = store
            .vaults
            .iter()
            .filter(|v| v.derivation_index.is_some())
            .count();
        let leg_count = store.vaults.len().saturating_sub(det_count);
        lines.push(Line::from(vec![
            Span::styled("File:      ", style_muted()),
            Span::styled(
                format!(
                    "{}  (det: {det_count}, legacy: {leg_count})",
                    crate::pq_vault::PqVaultStore::path_for(&state.data_dir).display()
                ),
                style_muted(),
            ),
        ]));

        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Generate New Seed (g)",
            UiButtonAction::PqSeedPromptRotate,
            PillTone::Warning,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Hide Seed (h)",
            UiButtonAction::PqSeedHide,
            PillTone::Normal,
        );
        push_pill_button(
            &mut btn_spans,
            state,
            &mut cx,
            btn_y,
            max_x,
            "Close (Esc)",
            UiButtonAction::PqSeedClose,
            PillTone::Active,
        );
    }

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(style_panel()),
        modal_chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(btn_spans)).style(style_panel()),
        modal_chunks[2],
    );
}

fn draw_wallet_pq_recover_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = centered_rect(82, 52, frame.area());
    frame.render_widget(Clear, area);

    let mut lines: Vec<Line> = vec![
        Line::styled(
            "Reconstruct deterministic 1-of-1 & 2-of-2 PQ Vaults (keys + SHA-256 preimages) from your PQ seed.",
            style_panel(),
        ),
        Line::raw(""),
        Line::from(vec![
            Span::styled("• Leave blank ", style_muted()),
            Span::raw("and press "),
            Span::styled("Enter", style_key()),
            Span::raw(" to rescan this node's existing PQ seed (gap limit 20)."),
        ]),
        Line::from(vec![
            Span::styled("• Type or paste ", style_muted()),
            Span::raw("your "),
            Span::styled("24-word BIP-39 phrase", style_key()),
            Span::raw(" OR "),
            Span::styled("64-hex seed", style_key()),
            Span::raw(" to recover on a fresh machine."),
        ]),
        Line::raw(""),
    ];

    let seed_display = input_with_cursor(&state.pq_recover_seed_input, true);
    lines.push(Line::from(vec![
        Span::styled("PQ Seed (24 words or hex): ", style_muted()),
        Span::styled(
            seed_display,
            Style::default()
                .fg(THEME.accent)
                .bg(THEME.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::styled("Keys: ", style_muted()),
        Span::styled("Enter", style_key()),
        Span::raw(" scan & recover funded PQ vaults  "),
        Span::styled("Esc", style_key()),
        Span::raw(" cancel"),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Legacy random PQ vaults already in pq_vault.json and your SSP 2-of-2 vault are preserved untouched.",
        style_muted(),
    ));

    if let Some(status) = state.wallet_status.as_ref() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Status: ", style_warn()),
            Span::raw(status),
        ]));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block_accent(
            "Recover Post-Quantum Vaults from Seed",
            THEME.accent_alt,
        ))
        .style(style_panel());
    frame.render_widget(widget, area);
}

fn draw_wallet_import_watch_modal(frame: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = centered_rect(80, 55, frame.area());
    frame.render_widget(Clear, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::raw(
        "Add a watch-only address (visible, not spendable):",
    ));
    lines.push(Line::raw(""));

    if state.is_remote {
        lines.push(Line::raw("Remote attach mode: wallet unavailable."));
    } else {
        lines.push(Line::from(vec![
            Span::styled("Keys:", style_muted()),
            Span::raw(" Tab switch  "),
            Span::styled("Enter", style_key()),
            Span::raw(" watch  "),
            Span::styled("Esc", style_key()),
            Span::raw(" close"),
        ]));
        lines.push(Line::raw(""));

        let address_focused =
            state.wallet_import_watch_form.focus == WalletImportWatchField::Address;
        let label_focused = state.wallet_import_watch_form.focus == WalletImportWatchField::Label;
        let address = input_with_cursor(&state.wallet_import_watch_form.address, address_focused);
        let label = input_with_cursor(&state.wallet_import_watch_form.label, label_focused);
        let field_style = |focused: bool| {
            if focused {
                Style::default()
                    .fg(THEME.accent)
                    .bg(THEME.panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                style_panel()
            }
        };

        lines.push(Line::from(vec![
            Span::styled("Address:", style_muted()),
            Span::raw(" "),
            Span::styled(address, field_style(address_focused)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Label:", style_muted()),
            Span::raw(" "),
            Span::styled(label, field_style(label_focused)),
        ]));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Tip:", style_muted()),
            Span::raw(" use RPC "),
            Span::styled("importaddress", style_key()),
            Span::raw(" for advanced options (rescan/script)."),
        ]));
    }

    if let Some(status) = state.wallet_status.as_ref() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled("Status:", style_warn()),
            Span::raw(" "),
            Span::raw(status),
        ]));
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block("Watch address"))
        .style(style_panel());
    frame.render_widget(widget, area);
}

fn input_with_cursor(value: &str, focused: bool) -> String {
    if focused {
        format!("{value}▌")
    } else {
        value.to_string()
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let percent_x = percent_x.min(100);
    let percent_y = percent_y.min(100);

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1]);

    horizontal[1]
}

fn draw_logs(frame: &mut ratatui::Frame<'_>, state: &TuiState, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(6), Constraint::Min(10)])
        .split(area);

    let paused = if state.logs_paused { "yes" } else { "no" };
    let follow = if state.logs_follow { "yes" } else { "no" };
    let min_level = state.logs_min_level.as_str();
    let total = if state.is_remote {
        state.remote_logs.len()
    } else {
        state.logs.len()
    };

    let mut summary = Vec::new();
    summary.push(Line::from(vec![
        Span::styled("Filter:", style_muted()),
        Span::raw(format!(" <= {min_level}  ")),
        Span::styled("Paused:", style_muted()),
        Span::raw(format!(" {paused}  ")),
        Span::styled("Follow:", style_muted()),
        Span::raw(format!(" {follow}  ")),
        Span::styled("Lines:", style_muted()),
        Span::raw(format!(" {total}")),
    ]));
    if state.is_remote && !state.remote_logs_supported && state.remote_logs.is_empty() {
        summary.push(Line::from(vec![
            Span::styled("Attach mode:", style_warn()),
            Span::raw(" daemon did not expose /logs yet (restart with updated fluxd-rust or run "),
            Span::styled("fluxd-rust logs -f", style_key()),
            Span::raw(")."),
        ]));
    } else {
        summary.push(Line::from(vec![
            Span::styled("Keys:", style_muted()),
            Span::raw(" f filter  Space pause/follow  c clear  Up/Down scroll  End follow"),
        ]));
    }

    if let Some(err) = state.last_error.as_ref() {
        summary.push(Line::from(vec![
            Span::styled("Error:", style_error()),
            Span::raw(" "),
            Span::raw(err),
        ]));
    }

    let summary_widget = Paragraph::new(summary)
        .block(panel_block("Log capture"))
        .style(style_panel());
    frame.render_widget(summary_widget, chunks[0]);

    let mut lines: Vec<Line> = Vec::new();
    let mut push_log_line =
        |ts_ms: u64, level: logging::Level, target: &str, file: &str, line: u32, msg: &str| {
            if (level as u8) > (state.logs_min_level as u8) {
                return;
            }
            let ts = format_log_ts(ts_ms);
            let level_style = log_level_style(level);
            let level_str = level.as_str();
            let target_s = shorten_suffix(target, 36);
            let clean_msg = sanitize_log_message(msg);
            if state.advanced {
                let location = format!("{}:{}", shorten_suffix(file, 24), line);
                lines.push(Line::from(vec![
                    Span::styled(ts, style_muted()),
                    Span::raw(" "),
                    Span::styled(level_str, level_style),
                    Span::raw(" "),
                    Span::styled(
                        target_s,
                        Style::default().fg(THEME.accent_alt).bg(THEME.panel),
                    ),
                    Span::raw(" "),
                    Span::styled(location, style_muted()),
                    Span::raw(" "),
                    Span::raw(clean_msg),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(ts, style_muted()),
                    Span::raw(" "),
                    Span::styled(level_str, level_style),
                    Span::raw(" "),
                    Span::styled(
                        target_s,
                        Style::default().fg(THEME.accent_alt).bg(THEME.panel),
                    ),
                    Span::raw(" "),
                    Span::raw(clean_msg),
                ]));
            }
        };
    if state.is_remote {
        for entry in state.remote_logs.iter() {
            push_log_line(
                entry.ts_ms,
                entry.parsed_level(),
                &entry.target,
                &entry.file,
                entry.line,
                &entry.msg,
            );
        }
    } else {
        for entry in state.logs.iter() {
            push_log_line(
                entry.ts_ms,
                entry.level,
                entry.target,
                entry.file,
                entry.line,
                &entry.msg,
            );
        }
    }
    if lines.is_empty() {
        if state.is_remote && !state.remote_logs_supported {
            lines.push(Line::raw(
                "No live /logs stream from daemon yet (restart daemon after updating, or run `fluxd-rust logs -f`).",
            ));
        } else {
            lines.push(Line::raw("No captured logs matching current filter."));
        }
    }

    let block = panel_block("Log lines");
    let inner = block.inner(chunks[1]);
    frame.render_widget(block, chunks[1]);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let content_area = layout[0];
    let scrollbar_area = layout[1];

    let view_height = content_area.height.max(1) as usize;
    let content_len = lines.len();
    let max_scroll = content_len.saturating_sub(view_height);
    let scroll = if state.logs_follow {
        max_scroll
    } else {
        (state.logs_scroll as usize).min(max_scroll)
    };
    let scroll_u16 = u16::try_from(scroll).unwrap_or(u16::MAX);

    let widget = Paragraph::new(lines)
        .scroll((scroll_u16, 0))
        .wrap(Wrap { trim: false })
        .style(style_panel());
    frame.render_widget(widget, content_area);
    render_vertical_scrollbar(frame, scrollbar_area, content_len, scroll, view_height);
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

fn peer_kind_sort_key(kind: PeerKind) -> u8 {
    match kind {
        PeerKind::Block => 0,
        PeerKind::Header => 1,
        PeerKind::Relay => 2,
    }
}

fn peer_kind_label(kind: PeerKind) -> &'static str {
    match kind {
        PeerKind::Block => "block",
        PeerKind::Header => "header",
        PeerKind::Relay => "relay",
    }
}

fn shorten(value: &str, max: usize) -> String {
    let trimmed = value.trim();
    if trimmed.len() <= max {
        return trimmed.to_string();
    }
    let end = trimmed
        .char_indices()
        .nth(max)
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    format!("{}…", trimmed[..end].trim_end())
}

fn shorten_suffix(value: &str, max: usize) -> String {
    let trimmed = value.trim();
    if max == 0 {
        return String::new();
    }
    let char_count = trimmed.chars().count();
    if char_count <= max {
        return trimmed.to_string();
    }
    let keep = max.saturating_sub(1);
    if keep == 0 {
        return "…".to_string();
    }
    let skip = char_count.saturating_sub(keep);
    let start = trimmed
        .char_indices()
        .nth(skip)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    format!("…{}", &trimmed[start..])
}

fn log_level_style(level: logging::Level) -> Style {
    match level {
        logging::Level::Error => Style::default()
            .fg(THEME.danger)
            .bg(THEME.panel)
            .add_modifier(Modifier::BOLD),
        logging::Level::Warn => Style::default()
            .fg(THEME.warning)
            .bg(THEME.panel)
            .add_modifier(Modifier::BOLD),
        logging::Level::Info => Style::default().fg(THEME.text).bg(THEME.panel),
        logging::Level::Debug => Style::default().fg(THEME.accent_alt).bg(THEME.panel),
        logging::Level::Trace => Style::default().fg(THEME.muted).bg(THEME.panel),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(name: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("fluxd-rust-{name}-{nanos}"))
    }

    #[test]
    fn setup_create_new_dataset_writes_starter_config() {
        let root = unique_temp_dir("tui-setup");
        fs::create_dir_all(&root).expect("create root");
        let active = root.join("data-active");
        fs::create_dir_all(&active).expect("create active");

        let mut setup = SetupWizard {
            data_dir: active.clone(),
            active_data_dir: active,
            conf_path: root.join("data-active").join("flux.conf"),
            data_sets: Vec::new(),
            data_set_index: 0,
            delete_confirm: None,
            network: Network::Mainnet,
            profile: RunProfile::High,
            header_lead: 123,
            rpc_user: "rpcuser".to_string(),
            rpc_pass: "rpcpass".to_string(),
            show_pass: false,
            status: None,
        };

        setup.create_new_data_set().expect("create dataset");

        let conf_path = root.join("data-new").join("flux.conf");
        let contents = fs::read_to_string(&conf_path).expect("read config");
        assert!(contents.contains("profile=fast"));
        assert!(contents.contains("rpcuser=rpcuser"));
        assert!(contents.contains("rpcpassword=rpcpass"));
        assert!(contents.contains("headerlead=123"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_write_config_for_data_dir_is_noop_when_config_exists() {
        let root = unique_temp_dir("tui-setup-existing");
        fs::create_dir_all(&root).expect("create root");
        let active = root.join("data-active");
        fs::create_dir_all(&active).expect("create active");
        let existing = root.join("data-existing");
        fs::create_dir_all(&existing).expect("create existing");

        let existing_conf = existing.join("flux.conf");
        fs::write(&existing_conf, "sentinel=1\n").expect("write sentinel");

        let mut setup = SetupWizard {
            data_dir: active.clone(),
            active_data_dir: active,
            conf_path: root.join("data-active").join("flux.conf"),
            data_sets: Vec::new(),
            data_set_index: 0,
            delete_confirm: None,
            network: Network::Mainnet,
            profile: RunProfile::High,
            header_lead: 0,
            rpc_user: "rpcuser".to_string(),
            rpc_pass: "rpcpass".to_string(),
            show_pass: false,
            status: None,
        };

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

        let spike_count = buckets.iter().filter(|v| **v > 0.0).count();
        assert_eq!(spike_count, 12);

        let mid = width / 2;
        assert_eq!(buckets[mid], 1.0);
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

        // Clicking Cancel button dismisses quit confirmation.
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
        let dir = std::env::temp_dir().join(format!(
            "fluxd-tui-wallet-modes-{}-{}",
            std::process::id(),
            unix_seconds()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = TuiState::new();
        state.data_dir = dir.clone();
        state.network = Network::Mainnet;
        state.screen = Screen::Wallet;
        let (shutdown_tx, _) = watch::channel(false);

        assert_eq!(state.wallet_mode, WalletMode::Standard);

        // Cycle mode with `]` -> SSP 2-of-2
        handle_key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("switch to ssp");
        assert_eq!(state.wallet_mode, WalletMode::SspMultisig);

        // Init SSP vault via button action, verify pairing QR and relay toggle.
        execute_ui_button(
            UiButtonAction::SspInitOrNewAddr,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("init ssp");
        let (_, qr0) = state.active_wallet_qr_payload().expect("btc pairing qr");
        assert!(qr0.starts_with("btc:xpub"));

        execute_ui_button(UiButtonAction::SspCycleQr, &mut state, &shutdown_tx, None)
            .expect("cycle qr");
        let (_, qr1) = state.active_wallet_qr_payload().expect("flux pairing qr");
        assert!(qr1.starts_with("flux:xpub"));

        execute_ui_button(
            UiButtonAction::SspToggleRelay,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("toggle relay");
        assert!(state
            .ssp_vault
            .as_ref()
            .unwrap()
            .relay_url
            .starts_with("http://127.0.0.1"));

        // Switch to PQ Vaults via `]`, create 1-of-1 and 2-of-2 Quantum Multisig Vault.
        handle_key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("switch to pq");
        assert_eq!(state.wallet_mode, WalletMode::PqVault);

        execute_ui_button(UiButtonAction::PqNewSingle, &mut state, &shutdown_tx, None)
            .expect("pq 1of1");
        execute_ui_button(
            UiButtonAction::PqNewMultisig,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("pq 2of2");

        let vaults = &state.pq_vault.as_ref().unwrap().vaults;
        assert_eq!(vaults.len(), 2);
        assert_eq!(vaults[0].kind, "pq_1of1");
        assert_eq!(vaults[0].derivation_index, Some(0));
        assert_eq!(vaults[1].kind, "pq_2of2_multisig");
        assert_eq!(vaults[1].derivation_index, Some(0));
        assert!(vaults[1].address.starts_with("t3"));
        assert_ne!(
            state.pq_vault.as_ref().unwrap().master_seed_hex,
            state.ssp_vault.as_ref().unwrap().master_seed_hex,
            "PQ vault seed must be independent of SSP vault seed"
        );
        let (label, qr_pq) = state.active_wallet_qr_payload().expect("pq qr");
        assert!(label.contains("2-of-2"));
        assert_eq!(qr_pq, vaults[1].address);

        // Archiving selected PQ vault hides it from active list; toggling Archived shows it with QR disabled.
        execute_ui_button(
            UiButtonAction::PqToggleArchive,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("archive pq");
        assert_eq!(state.visible_pq_vault_indices().len(), 1);
        assert!(state.pq_vault.as_ref().unwrap().vaults[1].archived);

        execute_ui_button(
            UiButtonAction::PqToggleShowArchived,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("show archived");
        assert_eq!(state.visible_pq_vault_indices().len(), 2);
        state.pq_selected = 1;
        assert!(
            state.active_wallet_qr_payload().is_none(),
            "archived PQ vault must disable deposit QR"
        );

        // Unarchiving re-enables QR and active inventory membership.
        execute_ui_button(
            UiButtonAction::PqToggleArchive,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("unarchive pq");
        assert!(!state.pq_vault.as_ref().unwrap().vaults[1].archived);
        assert!(state.active_wallet_qr_payload().is_some());

        // Seed modal opens behind warning gate, reveals on consent, rotates cleanly, and re-locks on close.
        let orig_seed = state.pq_vault.as_ref().unwrap().master_seed_hex.clone();
        execute_ui_button(UiButtonAction::PqOpenSeed, &mut state, &shutdown_tx, None)
            .expect("open seed modal");
        assert_eq!(state.wallet_modal, Some(WalletModal::PqSeed));
        assert!(!state.pq_seed_revealed);
        execute_ui_button(UiButtonAction::PqSeedReveal, &mut state, &shutdown_tx, None)
            .expect("reveal seed");
        assert!(state.pq_seed_revealed);
        execute_ui_button(
            UiButtonAction::PqSeedPromptRotate,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("prompt rotate");
        assert!(state.pq_seed_confirm_rotate);
        execute_ui_button(
            UiButtonAction::PqSeedConfirmRotate,
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("confirm rotate without in-process wallet");
        assert!(!state.pq_seed_confirm_rotate);
        // Without an active in-process wallet/chainstate to check funded balance & lock state,
        // TUI seed rotation must fail-closed and preserve the existing seed.
        assert_eq!(state.pq_vault.as_ref().unwrap().master_seed_hex, orig_seed);
        assert!(state
            .wallet_status
            .as_deref()
            .unwrap_or("")
            .contains("active local wallet"));
        execute_ui_button(UiButtonAction::PqSeedClose, &mut state, &shutdown_tx, None)
            .expect("close seed modal");
        assert_eq!(state.wallet_modal, None);
        assert!(!state.pq_seed_revealed);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_fluxnode_tab_and_visual_helpers() {
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(999), "999");
        assert_eq!(fmt_int(1_234_567), "1,234,567");
        assert_eq!(fmt_int(-42_000), "-42,000");

        let spans = render_meter_spans(0.5, 10, THEME.accent);
        let rendered: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(rendered.chars().count(), 10);

        let mut state = TuiState::new();
        let (shutdown_tx, _) = watch::channel(false);
        assert_eq!(state.screen, Screen::Monitor);
        handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &mut state,
            &shutdown_tx,
            None,
        )
        .expect("key 2");
        assert_eq!(state.screen, Screen::Fluxnode);
        state.cycle_screen();
        assert_eq!(state.screen, Screen::Peers);
        state.cycle_screen_reverse();
        assert_eq!(state.screen, Screen::Fluxnode);
    }

    #[test]
    fn tui_ssp_auto_pairing_one_tap_sync_and_phone_approval_drain() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-tui-ssp-auto-{}-{}",
            std::process::id(),
            unix_seconds()
        ));
        let _ = fs::remove_dir_all(&dir);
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

        // 1. Phone scans Step 1 BTC QR and posts BTC sync record.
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

        // 2. Background TUI auto-poll picks up BTC sync and auto-sends one-tap Flux chainsyncrequest.
        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        spawn_ssp_sync_poll(&mut state, true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.ssp_poll_inflight && Instant::now() < deadline {
            let _ = drain_ssp_async_events(&mut state, None, None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(state.ssp_vault.as_ref().unwrap().is_paired_identity());
        assert_eq!(state.ssp_qr_step, 1);

        // 3. Phone approves one-tap Flux sync and posts Flux xpub -> background poll completes pairing.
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
            let _ = drain_ssp_async_events(&mut state, None, None, &params);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(state.ssp_vault.as_ref().unwrap().is_paired_flux());
        assert_eq!(state.ssp_qr_step, 2);

        // 4. Simulate pending send waiting on phone, phone posts `action: "txid"`, TUI drains & confirms!
        state.ssp_pending_tx = Some(SspPendingApproval {
            to_address: "t1ReceiverExample".to_string(),
            amount_zat: 100_000_000,
            fee_zat: 10_000,
            started_at: Instant::now(),
            offline_qr: "flux:0-0:deadbeef".to_string(),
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
    fn parse_remote_host_port_strips_paths_and_schemes() {
        assert_eq!(
            parse_remote_host_port("http://127.0.0.1:18081/stats").unwrap(),
            ("127.0.0.1".to_string(), 18081)
        );
        assert_eq!(
            parse_remote_host_port("https://node.example.org:8443/v1/stats/").unwrap(),
            ("node.example.org".to_string(), 8443)
        );
        assert_eq!(
            parse_remote_host_port("127.0.0.1:18080").unwrap(),
            ("127.0.0.1".to_string(), 18080)
        );
        assert_eq!(
            parse_remote_host_port("127.0.0.1").unwrap(),
            ("127.0.0.1".to_string(), 8080)
        );
        assert!(parse_remote_host_port("   ").is_err());
    }
}
