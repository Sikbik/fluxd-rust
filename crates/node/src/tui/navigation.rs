//! Terminal navigation. Measure each row as a whole before registering any click targets.
use super::*;

#[derive(Clone, Copy)]
enum TabStyle {
    Full,
    Short,
    Names,
    Numbers,
}

fn tab_name(index: usize, style: TabStyle) -> String {
    let (_, name, short) = HEADER_TABS[index];
    match style {
        TabStyle::Full => format!("{} {name}", index + 1),
        TabStyle::Short => format!("{} {short}", index + 1),
        TabStyle::Names => short.to_owned(),
        TabStyle::Numbers => (index + 1).to_string(),
    }
}

impl PillRow {
    /// No implicit padding. The painted cells and the mouse target must have identical bounds.
    fn control(&mut self, state: &mut TuiState, label: &str, action: UiButtonAction, style: Style) {
        let width = width_u16(label);
        if width > self.remaining() {
            return;
        }
        let rect = Rect::new(self.x, self.y, width, 1);
        let hovered = state.is_hovered(rect, action);
        let style = if hovered {
            if is_mono() {
                style.add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
            } else {
                style
                    .fg(th().accent)
                    .bg(th().raised)
                    .add_modifier(Modifier::BOLD)
            }
        } else {
            style
        };
        state.register_button(rect, action);
        // Keep the tab number and the footer shortcut visually distinct from
        // the destination, with no extra glyphs or changes to the hit map.
        let key = label.trim_start().split_once(' ');
        if !is_mono() && !hovered {
            if let Some((key, _)) = key.filter(|(k, _)| k.len() <= 2 && !k.is_empty()) {
                let end = label.len() - label.trim_start().len() + key.len();
                let ink = match action {
                    UiButtonAction::Screen(screen) if state.screen == screen => style,
                    UiButtonAction::Screen(_) => style_muted(),
                    _ => style_key(),
                };
                self.text(&label[..end], ink);
                self.text(&label[end..], style);
                return;
            }
        }
        self.text(label, style);
    }
}

/// Keep identifiers in the same place when switching tabs. Save space on status decoration
/// and RAM before abbreviating names. Even with Tor and privacy enabled, keep the network,
/// attach mode and sync state visible.
pub(super) fn draw_header(
    frame: Frame<'_, '_>,
    plots: &mut Plots,
    state: &mut TuiState,
    area: Rect,
) {
    let mut row = PillRow::new(area);
    let snap = state.last_snapshot.as_ref();
    let network = match state.network {
        Network::Mainnet => "MAINNET",
        Network::Testnet => "TESTNET",
        Network::Regtest => "REGTEST",
    };
    let network = snap
        .map(|s| sanitize_terminal_text(&s.network).to_ascii_uppercase())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| network.to_owned());
    let mut badges = Vec::new();
    if state.is_remote {
        badges.push((
            if state.local_ssp_enabled {
                "ATTACH"
            } else {
                "REMOTE"
            }
            .to_owned(),
            style_warn(),
        ));
    }
    badges.push((shorten(&network, 8), style_value()));
    if state.privacy_mode_active() {
        badges.push(("TOR".to_owned(), style_violet()));
    }
    if state.privacy_mode {
        badges.push(("PRIV".to_owned(), style_warn()));
    }
    if snap.is_some_and(|s| s.upgrade_notice.is_some() && !s.assumeutxo_mismatch) {
        badges.push(("UPGRADE?".to_owned(), style_warn()));
    }
    badges.push(match snap {
        Some(s) if s.assumeutxo_mismatch => ("MISMATCH".to_owned(), style_error()),
        Some(s) if is_synced(s) => ("SYNCED".to_owned(), style_ok()),
        Some(s) if s.best_header_height > 0 => {
            (format!("{:.1}%", sync_ratio(s) * 100.0), style_warn())
        }
        _ => ("STARTING".to_owned(), style_warn()),
    });
    let badge_cells = badges.iter().map(|(s, _)| width_u16(s) + 1).sum::<u16>();
    // The widest status is eight cells. Leave space for it so percentage changes
    // and reaching the tip cannot move the tabs out from under the mouse.
    let reserved = badge_cells
        + badges
            .last()
            .map_or(0, |(status, _)| 8u16.saturating_sub(width_u16(status)));
    let (style, brand, pad) = [
        (TabStyle::Full, " ◆ FLUX  ", 2),
        (TabStyle::Full, " ◆ FLUX  ", 1),
        (TabStyle::Full, " ◆ FLUX ", 0),
        (TabStyle::Short, " ◆ ", 0),
        (TabStyle::Names, " ◆ ", 0),
        (TabStyle::Numbers, " ◆ ", 0),
    ]
    .into_iter()
    .find(|&(style, brand, pad)| {
        let tabs = (0..HEADER_TABS.len())
            .map(|i| width_u16(&tab_name(i, style)) + 1 + pad * 2)
            .sum::<u16>();
        width_u16(brand) + tabs + reserved <= area.width
    })
    .unwrap_or((TabStyle::Numbers, "◆ ", 0));

    plots.brand(plot_row(area, 0, 0, text_width(brand).min(3)));
    row.control(
        state,
        brand,
        UiButtonAction::Screen(Screen::Monitor),
        fg_bold(th().brand),
    );
    let icons = pad == 2 && plots.has_pixels();
    let pad = " ".repeat(pad as usize);
    for (i, &(screen, _, _)) in HEADER_TABS.iter().enumerate() {
        // Redistribute the existing padding without moving any click targets.
        let name = tab_name(i, style);
        let label = if icons {
            format!("   {name} ")
        } else {
            format!("{pad}{name}{pad}")
        };
        if row.remaining() < width_u16(&label) + badge_cells {
            break;
        }
        if icons {
            plots.icon(Rect::new(row.x, area.y, 3, 1), graphics::Icon::Tab(screen));
        }
        let ink = if state.screen == screen {
            if !is_mono() && frame.area().height >= 38 {
                // The top gutter has room for a two-pixel focus line.
                let edge = Rect::new(row.x, area.y + 1, width_u16(&label), 1);
                frame.render_widget(
                    Line::styled("▔".repeat(edge.width as usize), fg(th().brand)),
                    edge,
                );
                style_key().bg(th().accent_bg)
            } else {
                pill_style(PillTone::Primary, false)
            }
        } else {
            style_text()
        };
        row.control(state, &label, UiButtonAction::Screen(screen), ink);
        row.gap(1);
    }

    let roomy = row.remaining() >= badge_cells + badges.len() as u16 * 2 + 2;
    if roomy && !is_mono() {
        if let Some((label, ink)) = badges.last_mut().filter(|(s, _)| s == "SYNCED") {
            *label = "● SYNCED".to_owned();
            *ink = style_ok().bg(th().success_bg);
        }
    }
    if roomy && state.screen != Screen::Monitor && !state.rail_visible() {
        if let Some(rss) = state
            .last_snapshot
            .as_ref()
            .and_then(|s| s.process_rss_bytes)
        {
            let memory = format!("RAM {}", fmt_mib(rss));
            if row.remaining() >= badge_cells + badges.len() as u16 * 2 + width_u16(&memory) + 6 {
                badges.push((memory, style_muted()));
            }
        }
    }
    let spacing = if roomy { 3 } else { 1 };
    let width = badges
        .iter()
        .map(|(s, _)| width_u16(s) + spacing)
        .sum::<u16>();
    row.pad_to(
        area.right()
            .saturating_sub(width)
            .saturating_add(spacing - 1),
    );
    for (label, ink) in badges {
        row.text(label, ink);
        row.gap(spacing);
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_surface()), area);
}

fn hints(state: &TuiState) -> &'static [&'static str] {
    match state.screen {
        Screen::Monitor => &["Tab switch", "1-8 jump"],
        Screen::Fluxnode if state.is_remote => &["Tab switch", "1-8 jump"],
        Screen::Fluxnode => &["g manage nodes"],
        Screen::Peers | Screen::Mempool => &["↑↓ select", "s sort", "S reverse"],
        Screen::Db | Screen::Stats => &["Tab switch", "1-8 jump"],
        Screen::Logs if state.logs_search_active => &["Enter apply", "Esc clear"],
        Screen::Logs => &["/ search", "Space pause", "f level"],
        Screen::Wallet if state.is_remote => &["[ ] mode"],
        Screen::Wallet => match state.wallet_mode {
            WalletMode::Standard if state.wallet_coin_control_open => {
                &["Space lock", "x select", "S send"]
            }
            WalletMode::Standard if state.wallet_pane == WalletPane::Transactions => {
                &["T addresses", "c copy", "o explorer"]
            }
            WalletMode::Standard => &["T history", "c copy", "o explorer"],
            WalletMode::SspMultisig if state.ssp_vault.is_none() => &["n initialize", "r relay"],
            WalletMode::SspMultisig => &["k switch QR", "v show/hide"],
            WalletMode::Timelock if state.showing_legacy_vaults() => &["k timelocks", "x sweep"],
            WalletMode::Timelock if state.has_legacy_vaults() => &["k legacy sweep"],
            WalletMode::Timelock => &["m test transaction"],
            WalletMode::FluxNodes if state.managed_nodes_origin.is_some() => {
                &["Esc back", "N addresses", "F check PA"]
            }
            WalletMode::FluxNodes if state.managed_fluxnodes.nodes.is_empty() => {
                &["N addresses", "F check PA", "r refresh"]
            }
            WalletMode::FluxNodes => &["N addresses", "F check PA", "c copy outpoint"],
        },
    }
}

/// The left group stays at fixed positions. Context shortcuts use only the remaining space,
/// so a partial key binding never appears. A node error takes precedence over shortcuts.
pub(super) fn draw_footer(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    use UiButtonAction::{
        CancelQuit, ConfirmQuit, OpenCommands, PromptQuit, ToggleAdvanced, ToggleHelp, ToggleMouse,
        TogglePrivacyMode, ToggleRail, ToggleSetup,
    };
    let mut row = PillRow::new(area);
    if state.quit_confirm_active() {
        row.text(
            if state.is_remote {
                " Detach? "
            } else {
                " Stop Flux node? "
            },
            style_warn(),
        );
        row.pill(
            state,
            if state.is_remote {
                "Detach (q)"
            } else {
                "Stop (q)"
            },
            ConfirmQuit,
            PillTone::Danger,
        );
        row.pill(state, "Cancel (Esc)", CancelQuit, PillTone::Normal);
    } else {
        let compact = area.width < 80;
        let commands = match (state.screen, compact) {
            (Screen::Logs, true) => ": Cmd",
            (Screen::Logs, false) => ": Commands",
            (_, true) => "/ Cmd",
            _ => "/ Commands",
        };
        let toggle = |on| if on { style_key() } else { style_muted() };
        let privacy = match (state.privacy_mode, compact) {
            (true, true) => "P On",
            (false, true) => "P Off",
            (true, false) => "P Privacy:on",
            (false, false) => "P Privacy:off",
        };
        let notice = state
            .last_error
            .clone()
            .map(|s| (s, style_error()))
            .or_else(|| state.startup_status.clone().map(|s| (s, style_warn())))
            .or_else(|| {
                state
                    .last_snapshot
                    .as_ref()
                    .and_then(|s| s.upgrade_notice)
                    .map(|notice| {
                        let visible = if area.width < 125 {
                            "Check Flux releases"
                        } else {
                            notice.message()
                        };
                        (visible.to_owned(), style_warn())
                    })
            });
        row.gap(1);
        let actions = [
            (commands, OpenCommands, style_key()),
            ("? Help", ToggleHelp, style_text()),
            ("F2 Setup", ToggleSetup, style_text()),
            (
                privacy,
                TogglePrivacyMode,
                if state.privacy_mode {
                    style_warn()
                } else {
                    style_text()
                },
            ),
            (
                if state.is_remote {
                    "q Detach"
                } else {
                    "q Quit"
                },
                PromptQuit,
                style_text(),
            ),
        ];
        for (label, action, ink) in actions {
            row.control(state, label, action, ink);
            row.gap(2);
        }
        if let Some((msg, ink)) = notice {
            row.text(sanitize_terminal_text(&msg), ink);
        } else {
            let extra = [
                ("b Sidebar", ToggleRail, toggle(state.rail_visible())),
                ("a Advanced", ToggleAdvanced, toggle(state.advanced)),
                (
                    if state.mouse_capture {
                        "Mouse:on"
                    } else {
                        "Mouse:off"
                    },
                    ToggleMouse,
                    toggle(!state.mouse_capture),
                ),
            ];
            let hints = hints(state);
            for (label, action, ink) in extra {
                if action == ToggleRail && area.width < state.rail_min_width() {
                    continue;
                }
                if row.remaining() < width_u16(label) + width_u16(hints[0]) + 5 {
                    break;
                }
                row.control(state, label, action, ink);
                row.gap(2);
            }
            let mut width: u16 = 0;
            for hint in hints {
                let next = width + width_u16(hint) + 2;
                if next > row.remaining() {
                    break;
                }
                width = next;
            }
            row.pad_to(area.right().saturating_sub(width));
            for &hint in hints {
                if width_u16(hint) + 2 > row.remaining() {
                    break;
                }
                if let Some((key, action)) = hint.split_once(' ') {
                    row.text(key, style_key());
                    row.text(format!(" {action}"), style_muted());
                } else {
                    row.text(hint, style_muted());
                }
                row.gap(2);
            }
        }
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_surface()), area);
}
