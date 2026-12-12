//! Supplement the active workspace with related information. Taller terminals can show
//! traffic, storage and validation without crowding out the operator and privacy controls.
use super::*;

struct Section {
    inner: Rect,
    lines: Vec<Line<'static>>,
    style: Style,
}

impl Section {
    fn new(
        frame: Frame<'_, '_>,
        state: &mut TuiState,
        area: Rect,
        title: &str,
        target: Screen,
    ) -> Self {
        let action = UiButtonAction::Screen(target);
        let hover = state.is_hovered(area, action);
        let accent = match target {
            Screen::Peers => th().cyan,
            Screen::Mempool => th().violet,
            _ => th().brand,
        };
        let block = panel_block_hover(title, accent, hover);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        state.register_button(area, action);
        let style = if hover {
            style_panel().bg(th().raised)
        } else {
            style_panel()
        };
        Self {
            inner,
            lines: Vec::new(),
            style,
        }
    }

    fn metric(&mut self, label: &str, value: impl AsRef<str>, style: Style) {
        self.lines.push(spread_line(
            label,
            style_muted(),
            value.as_ref(),
            style,
            self.inner.width as usize,
        ));
    }

    fn finish(self, frame: Frame<'_, '_>) {
        render_lines(frame, self.inner, self.lines, self.style);
    }
}

pub(super) fn draw(
    frame: Frame<'_, '_>,
    plots: &mut Plots,
    state: &mut TuiState,
    summary: &PeerSummary,
    area: Rect,
) {
    let h = area.height;
    let [node, pool, net, storage, latency, operator] = Layout::vertical([
        Constraint::Length(if h >= 25 { 9 } else { 7 }),
        Constraint::Length(if h >= 25 { 6 } else { 5 }),
        Constraint::Length(if h >= 29 { 6 } else { 0 }),
        Constraint::Length(if h >= 37 { 6 } else { 0 }),
        Constraint::Length(if h >= 44 { 7 } else { 0 }),
        Constraint::Min(0),
    ])
    .areas(area);
    let monitor = state.screen == Screen::Monitor;
    let (label, destination) = if monitor {
        ("Chain checks", Screen::Stats)
    } else {
        ("Node", Screen::Monitor)
    };
    let mut section = Section::new(frame, state, node, label, destination);
    if let Some(s) = &state.last_snapshot {
        let w = section.inner.width as usize;
        section.metric(
            if state.is_remote {
                "UI version"
            } else {
                "Version"
            },
            format!("v{}", env!("CARGO_PKG_VERSION")),
            style_text(),
        );
        if monitor {
            section.metric("PoN blocks", fmt_int(s.pon_sig_blocks as i64), style_text());
            section.metric(
                "Node signatures",
                fmt_int(s.fluxnode_sig_checks as i64),
                style_text(),
            );
            section.metric(
                "Payout blocks",
                fmt_int(s.payout_blocks as i64),
                style_text(),
            );
            let filter = if s.block_filter_index_enabled {
                s.block_filter_index_height
                    .map(|n| format!("#{}", fmt_int(i64::from(n))))
                    .unwrap_or_else(|| "Unavailable".into())
            } else {
                "Off".into()
            };
            section.metric("Block filters", filter, style_text());
            if section.inner.height >= 7 {
                section.metric(
                    "Headers checked",
                    fmt_int(s.header_validate_headers as i64),
                    style_text(),
                );
                section.metric(
                    "Blocks checked",
                    fmt_int(s.verify_blocks as i64),
                    style_text(),
                );
            }
        } else {
            section.metric("Uptime", format_hms(s.uptime_secs), style_text());
            section.metric(
                "Height",
                fmt_int(i64::from(s.best_block_height)),
                style_key(),
            );
            section.metric(
                "Header gap",
                fmt_int(s.header_gap.max(0)),
                if is_synced(s) {
                    style_ok()
                } else {
                    style_warn()
                },
            );
            if s.assumeutxo_mismatch {
                section.lines.push(Line::from(Span::styled(
                    "! ASSUMEUTXO MISMATCH",
                    style_error(),
                )));
            } else if s.assumeutxo_verified == Some(false) {
                let progress = s
                    .assumeutxo_progress
                    .map(|p| format!("{:.1}%", p.clamp(0., 1.) * 100.))
                    .unwrap_or_else(|| "Checking".to_owned());
                section.metric("AssumeUTXO", progress, style_warn());
            } else {
                section.metric("Memory", fmt_opt_mib(s.process_rss_bytes), style_text());
            }
            if section.inner.height >= 7 {
                if is_synced(s) {
                    section.metric(
                        "Headers",
                        fmt_int(i64::from(s.best_header_height)),
                        style_text(),
                    );
                    if let Some(hash) = &s.best_block_hash {
                        section.metric(
                            "Tip",
                            shorten_middle(&sanitize_terminal_text(hash), w.saturating_sub(6)),
                            style_muted(),
                        );
                    }
                } else {
                    section.metric(
                        "Sync",
                        estimate_sync_eta(s.header_gap, state.blocks_per_sec),
                        style_warn(),
                    );
                    section.lines.push(Line::from(plots.meter(
                        plot_row(section.inner, section.lines.len(), 0, w),
                        sync_ratio(s),
                        th().brand,
                    )));
                }
            }
        }
    } else {
        section.lines.push(muted_line("Waiting for node data…"));
    }
    section.finish(frame);

    let mut section = Section::new(frame, state, pool, "Mempool", Screen::Mempool);
    if let Some(s) = &state.last_snapshot {
        let w = section.inner.width as usize;
        if monitor {
            section.metric(
                "Relay accepts",
                fmt_int(s.mempool_relay_accept as i64),
                style_text(),
            );
        } else {
            section.metric(
                "Transactions",
                fmt_int(s.mempool_size as i64),
                style_value(),
            );
        }
        let ratio = s.mempool_bytes as f64 / s.mempool_max_bytes.max(1) as f64;
        section.metric(
            "Used",
            format!(
                "{} / {}",
                fmt_bytes_short(s.mempool_bytes),
                fmt_bytes_short(s.mempool_max_bytes)
            ),
            style_text(),
        );
        section.lines.push(Line::from(plots.meter(
            plot_row(section.inner, section.lines.len(), 0, w),
            ratio,
            load_color(ratio),
        )));
        if monitor && section.inner.height >= 4 {
            section.metric("Evicted", fmt_int(s.mempool_evicted as i64), style_text());
        } else if section.inner.height >= 4 {
            let values: Vec<_> = state
                .recent_blocks
                .iter()
                .filter_map(|b| b.tx_count.map(f64::from))
                .collect();
            if values.is_empty() {
                section.metric(
                    "Relay accepts",
                    fmt_int(s.mempool_relay_accept as i64),
                    style_text(),
                );
            } else {
                let mut spans = vec![Span::styled("Tx/block ", style_muted())];
                spans.extend(plots.spark(
                    plot_row(section.inner, section.lines.len(), 9, w.saturating_sub(9)),
                    &values,
                ));
                section.lines.push(Line::from(spans));
            }
        }
    }
    section.finish(frame);

    if net.height > 0 {
        let mut section = Section::new(frame, state, net, "Network", Screen::Peers);
        let bytes = |b: Option<u64>| b.map(fmt_bytes_short).unwrap_or_else(|| NA.to_string());
        section.metric(
            "Peers",
            format!("{} out · {} in", summary.outbound, summary.inbound),
            style_text(),
        );
        section.metric("BIP324 v2", summary.v2.to_string(), style_text());
        section.metric("Received", bytes(summary.bytes_recv), style_accent());
        section.metric("Sent", bytes(summary.bytes_sent), fg(th().cyan));
        section.finish(frame);
    }
    if storage.height > 0 {
        let mut section = Section::new(frame, state, storage, "Storage", Screen::Db);
        if let Some(s) = &state.last_snapshot {
            section.metric("Backend", sanitize_terminal_text(&s.backend), style_text());
            section.metric(
                "Write buffer",
                fmt_opt_mib(s.db_write_buffer_bytes),
                style_text(),
            );
            section.metric(
                "Compactions",
                fmt_opt_u64(s.db_compactions_completed),
                style_text(),
            );
            if s.ibd_overlay_active {
                section.metric(
                    "IBD buffer",
                    fmt_mib(s.ibd_overlay_dirty_bytes),
                    style_accent(),
                );
            } else {
                section.metric(
                    "IBD flushes",
                    fmt_int(s.ibd_overlay_flushes as i64),
                    style_text(),
                );
            }
        }
        section.finish(frame);
    }
    if latency.height > 0 {
        let mut section = Section::new(frame, state, latency, "Validation averages", Screen::Stats);
        if let Some(s) = &state.last_snapshot {
            for stage in latency_stages(s) {
                let value = if stage.samples > 0 {
                    format!(
                        "{} / {}",
                        fmt_duration_us(stage.total_us as f64 / stage.samples as f64),
                        stage.unit
                    )
                } else {
                    NA.to_owned()
                };
                section.metric(stage.name, value, style_text());
            }
        }
        section.finish(frame);
    }
    if operator.height >= 3 {
        draw_operator(frame, state, operator);
    }
}

fn draw_operator(frame: Frame<'_, '_>, state: &mut TuiState, fn_rect: Rect) {
    let theme = th();
    let label_w = 9;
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
                    if active.is_pon_minter_halted() {
                        "HALTED"
                    } else if running {
                        "RUNNING"
                    } else {
                        "STANDBY"
                    },
                    if active.is_pon_minter_halted() {
                        style_error()
                    } else if running {
                        style_ok()
                    } else {
                        style_warn()
                    },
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
            if snap.block_filter_index_height.is_some() {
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
        if !state.is_remote {
            row.pill(
                state,
                "My nodes",
                UiButtonAction::ManageNodes,
                PillTone::Active,
            );
        }
        row.pill(
            state,
            "Setup",
            UiButtonAction::ToggleSetup,
            PillTone::Normal,
        );
        if state.local_explorer_url().is_some() {
            row.pill(
                state,
                "Explorer",
                UiButtonAction::OpenLocalExplorer,
                PillTone::Normal,
            );
        }
        lines.push(row.line());
    }
    render_lines(frame, fn_inner, lines, style_panel());
}
