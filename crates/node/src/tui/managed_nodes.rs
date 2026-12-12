//! Wallet-owned nodes, actions for the selected collateral, and on-demand rewards.
use super::*;
use UiButtonAction::*;

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if state.is_remote {
        panel_message(
            frame,
            area,
            vec![muted_line(
                "Open the wallet on the node to manage FluxNodes and check rewards.",
            )],
        );
        return;
    }
    let detail_rows = if area.height >= 16 && state.selected_managed_fluxnode().is_some() {
        5
    } else {
        0
    };
    // Keep the selected details close to short tables, including in a maximized terminal.
    let inventory_rows = u16::try_from(state.managed_fluxnodes.nodes.len())
        .unwrap_or(u16::MAX)
        .saturating_add(6)
        .max(12);
    let [nodes, detail, rewards, _] = Layout::vertical([
        Constraint::Length(inventory_rows.min(area.height.saturating_sub(detail_rows + 5))),
        Constraint::Length(detail_rows),
        Constraint::Length(5),
        Constraint::Min(0),
    ])
    .areas(area);
    inventory(frame, state, nodes);
    if detail.height > 0 {
        selected(frame, state, detail);
    }
    rewards_panel(frame, state, rewards);
}

fn rewards_panel(frame: Frame<'_, '_>, state: &mut TuiState, pa_area: Rect) {
    let theme = th();
    let custom = crate::fusion::is_custom_api(&crate::configured_fusion_api_url());
    let route_badge = match (custom, state.privacy_mode_active()) {
        (true, true) => "custom server via Tor/SOCKS5 · on-demand",
        (true, false) => "custom server · on-demand",
        (false, true) => "via Tor/SOCKS5 · on-demand",
        (false, false) => "HTTPS · on-demand",
    };
    let pa_title = format!("Fusion Parallel Assets (PA) · {route_badge}");
    let pa_block = panel_block_accent(&pa_title, theme.brand);
    let pa_inner = pa_block.inner(pa_area);
    frame.render_widget(pa_block, pa_area);
    if pa_inner.width >= 24 && pa_inner.height > 0 {
        let w = pa_inner.width as usize;
        let mut stack = RowStack::new(pa_inner);
        let active_pa = state.active_fusion_pa_address();
        let addr_count = state.fusion_addresses.rows.len();
        let paired = state.ssp_vault.as_ref().is_some_and(|v| v.is_paired_flux());
        let addr_line = match active_pa.as_ref() {
            Some((addr, label, _is_ssp)) => {
                let shown_addr = if state.privacy_mode {
                    crate::tui_features::mask_address(addr)
                } else {
                    addr.clone()
                };
                let index = state.fusion_addresses.selected + 1;
                let prefix = format!("Address {index}/{addr_count} ▾  ");
                let mut style = style_key();
                if let Some(rect) = stack.next_row() {
                    state.register_button(rect, FusionOpenAddresses);
                    if state.is_hovered(rect, FusionOpenAddresses) {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                }
                let available = w.saturating_sub(text_width(&prefix) + text_width(label) + 2);
                Line::from(vec![
                    Span::styled(prefix, style),
                    Span::styled(format!("{label}  "), style_muted()),
                    Span::styled(shorten_middle(&shown_addr, available), style_text()),
                ])
            }
            None => Line::from(Span::styled(
                shorten("No eligible wallet address yet.", w),
                style_muted(),
            )),
        };
        stack.push(addr_line);

        let quote = state.fusion_pa_quote.as_ref().filter(|q| {
            active_pa
                .as_ref()
                .is_some_and(|(addr, _, _)| q.address == *addr)
        });
        let status_line = if state.fusion_pa_inflight {
            Line::from(Span::styled("◐ Contacting Fusion API...", style_warn()))
        } else if let Some(err) = state.fusion_pa_error.as_ref() {
            let message = if state.privacy_mode {
                "Fusion request failed. Details hidden.".to_owned()
            } else {
                sanitize_terminal_text(err)
            };
            Line::from(Span::styled(shorten(&message, w), style_error()))
        } else if let Some(txid) = state.fusion_last_claim_txid.as_ref() {
            let shown_txid = if state.privacy_mode {
                "•••••••••••• (privacy mode)".to_string()
            } else {
                shorten(txid, w.saturating_sub(29))
            };
            Line::from(vec![
                Span::styled("✓ Claimed native FLUX · txid ", style_ok()),
                Span::styled(shown_txid, style_accent()),
            ])
        } else if let Some(q) = quote {
            if state.privacy_mode {
                Line::from(vec![
                    Span::styled("Claimable  ", style_muted()),
                    Span::styled(crate::tui_features::MASKED_FLUX, style_ok()),
                    Span::styled(" (privacy mode active)", style_faint()),
                ])
            } else {
                let net_style = if q.is_claimable() {
                    fg_bold(theme.success)
                } else {
                    style_muted()
                };
                Line::from(vec![
                    Span::styled("Gross ", style_muted()),
                    Span::styled(
                        crate::fusion::display_amount(q.total_claim_zat),
                        style_text(),
                    ),
                    Span::styled("  ·  Fee ", style_muted()),
                    Span::styled(crate::fusion::display_amount(q.total_fee_zat), style_warn()),
                    Span::styled("  ·  Net Native FLUX ", style_muted()),
                    Span::styled(
                        format!("{} FLUX", crate::fusion::display_amount(q.total_reward_zat)),
                        net_style,
                    ),
                ])
            }
        } else {
            Line::from(Span::styled(
                shorten(
                    if active_pa.is_none() {
                        "Create a transparent address in Standard or pair an SSP wallet."
                    } else if addr_count == 1 && !paired {
                        "F checks this address. Pair SSP to include its t3 addresses."
                    } else if paired && addr_count > 1 {
                        "N lists wallet addresses, including SSP (t3). F checks this address."
                    } else {
                        "Click the address or press N to choose. F checks only this address."
                    },
                    w,
                ),
                style_faint(),
            ))
        };
        stack.push(status_line);

        if let Some(rect) = stack.next_row() {
            let mut row = PillRow::new(rect);
            let can_claim = quote.is_some_and(crate::fusion::FusionPaQuote::is_claimable);
            if active_pa.is_some() {
                if !state.fusion_pa_inflight {
                    row.pill(state, "Check PA (F)", FluxnodeCheckPa, PillTone::Active);
                }
                row.pill(
                    state,
                    "Choose address (N)",
                    FusionOpenAddresses,
                    PillTone::Normal,
                );
                if !state.fusion_pa_inflight
                    && can_claim
                    && state.fusion_pa_error.is_none()
                    && state.fusion_last_claim_txid.is_none()
                {
                    row.pill(
                        state,
                        "Claim PA (C)",
                        FluxnodeOpenFusionClaim,
                        PillTone::Success,
                    );
                }
            } else {
                row.pill(
                    state,
                    "Standard wallet",
                    WalletSetMode(WalletMode::Standard),
                    PillTone::Active,
                );
            }
            if !paired {
                row.pill(
                    state,
                    "SSP wallet (t3)",
                    WalletSetMode(WalletMode::SspMultisig),
                    PillTone::Normal,
                );
            }
            stack.push(row.line());
        }
        stack.render(frame, style_panel());
    }
}

fn inventory(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let theme = th();
    let total = state.managed_fluxnodes.nodes.len();
    let block = panel_block_accent(format!("My FluxNodes ({total})"), theme.success);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 24 || inner.height < 2 {
        return;
    }

    let startable = state.managed_fluxnodes.startable_nodes().count();
    let start_all = if startable > 0 {
        format!("Start All ({startable}) (A)")
    } else {
        "Start All (A)".to_owned()
    };
    let delegates = format!(
        "Saved delegates {}/{} (D)",
        state.managed_fluxnodes.delegates.len(),
        crate::fluxnode_manager::MAX_NAMED_DELEGATES
    );
    let mut actions = Vec::new();
    if let Some(node) = state.selected_managed_fluxnode() {
        actions.push((
            "Setup (e)",
            FluxnodeOpenSetup,
            tone_if(node.name.is_none(), PillTone::Primary),
        ));
        actions.push((
            "Start (S)",
            FluxnodeOpenStart,
            tone_if(node.can_start, PillTone::Success),
        ));
        actions.push(("VPS Info (V)", FluxnodeOpenInfo, PillTone::Normal));
        actions.push(("Delete (X)", FluxnodeDelete, PillTone::Normal));
        actions.push((
            start_all.as_str(),
            FluxnodeOpenStartAll,
            tone_if(startable > 0, PillTone::Success),
        ));
    }
    actions.push((&delegates, FluxnodeOpenDelegates, PillTone::Normal));
    actions.push(("Refresh (r)", FluxnodeRefresh, PillTone::Normal));

    // A count can grow to several digits. Wrap whole controls using actual cell widths.
    let mut toolbar = RowStack::new(inner);
    let mut row = PillRow::new(inner);
    for (label, action, tone) in actions {
        if !row.pill(state, label, action, tone) {
            toolbar.push(row.line());
            let Some(next) = toolbar.next_row() else {
                toolbar.render(frame, style_panel());
                return;
            };
            row = PillRow::new(next);
            row.pill(state, label, action, tone);
        }
    }
    toolbar.push(row.line());
    if inner.height >= 9 {
        toolbar.blank();
    }
    let Some(first) = toolbar.next_row() else {
        toolbar.render(frame, style_panel());
        return;
    };
    let list_area = Rect::new(first.x, first.y, first.width, inner.bottom() - first.y);
    toolbar.render(frame, style_panel());
    state.hit.push_scroll(list_area, ScrollTarget::FluxNodes);
    state.wallet_view_rows = list_area.height.saturating_sub(1).max(1) as usize;
    if total == 0 {
        let status = if state.managed_fluxnodes.chain_syncing {
            "Syncing · collateral will appear as the wallet catches up."
        } else {
            "No FluxNode collateral found."
        };
        let lines = vec![
            Line::from(Span::styled(status, style_value())),
            muted_line("This wallet finds eligible Standard and SSP outputs automatically."),
            Line::raw(""),
            Line::from(Span::styled(
                "Cumulus  1,000 FLUX    Nimbus  12,500 FLUX    Stratus  40,000 FLUX",
                style_key(),
            )),
            Line::raw(""),
            muted_line("You can check rewards below even without a listed node."),
        ];
        render_wrapped(frame, list_area, lines, style_panel());
    } else {
        let lw = list_area.width as usize;
        let show_ip = lw >= 78;
        let show_coll = lw >= 96;
        let mut stack = RowStack::new(list_area);
        let mut hdr = format!("{:<16} {:<8} {:<6} ", "NAME", "TIER", "WALLET");
        if show_ip {
            hdr.push_str(&format!("{:<16} ", "IP"));
        }
        hdr.push_str(&format!("{:<16}", "STATUS"));
        if show_coll {
            hdr.push_str(" COLLATERAL");
        }
        stack.push(Line::from(Span::styled(
            pad_right(&hdr, lw),
            style_table_header(),
        )));

        let visible_rows = list_area.height.saturating_sub(1) as usize;
        let sel = state.managed_fluxnode_selected.min(total.saturating_sub(1));
        let offset = list_window_start(&mut state.offsets.nodes, sel, total, visible_rows);
        for idx in offset..total.min(offset + visible_rows) {
            let Some(row_rect) = stack.next_row() else {
                break;
            };
            state.register_button(row_rect, FluxnodeSelect(idx));
            let node = &state.managed_fluxnodes.nodes[idx];
            let is_sel = idx == sel;
            let base_style = if is_sel {
                style_selected()
            } else {
                style_text()
            };
            let marker = if is_sel { "▸ " } else { "  " };
            let name_s = pad_right(
                &shorten(&sanitize_terminal_text(node.display_name()), 14),
                14,
            );
            let tier_s = node.tier_label();
            let wal_s = node.ownership.compact_badge();
            let ip_raw = if state.privacy_mode && !node.ip.is_empty() {
                "•••.•••.•••.•••".to_string()
            } else if node.ip.is_empty() {
                "-".to_string()
            } else {
                sanitize_terminal_text(&node.ip)
            };
            let status_s = node.status.label();
            let st_style = if is_sel {
                fluxnode_status_style(&node.status).bg(theme.select)
            } else {
                fluxnode_status_style(&node.status)
            };
            let mut spans = vec![Span::styled(
                format!("{marker}{name_s:<14} {tier_s:<8} {wal_s:<6} "),
                base_style,
            )];
            if show_ip {
                let ip_pad = shorten(&ip_raw, 15);
                spans.push(Span::styled(format!("{ip_pad:<16} "), base_style));
            }
            let st_short = shorten(&status_s, 16);
            spans.push(Span::styled(format!("{st_short:<16}"), st_style));
            if show_coll {
                let coll_disp = if state.privacy_mode {
                    format!(" ••••••••:{}", node.vout)
                } else {
                    format!(
                        " {}:{}",
                        shorten_middle(&sanitize_terminal_text(&node.txid), 13),
                        node.vout
                    )
                };
                spans.push(Span::styled(
                    coll_disp,
                    if is_sel { base_style } else { style_muted() },
                ));
            }
            let used: usize = spans.iter().map(Span::width).sum();
            spans.push(Span::raw(" ".repeat(lw.saturating_sub(used))));
            let ink = if is_sel {
                style_selected()
            } else if state.hovered_button == Some(FluxnodeSelect(idx)) {
                style_panel().bg(theme.raised)
            } else {
                style_panel().bg(zebra_bg(idx))
            };
            stack.push(Line::from(spans).style(ink));
        }
        stack.render(frame, style_panel());
    }
}

fn selected(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let Some(node) = state.selected_managed_fluxnode() else {
        return;
    };
    let block = panel_block("Selected FluxNode");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let dw = inner.width as usize;
    let op = if state.privacy_mode {
        format!("••••••••:{}", node.vout)
    } else {
        sanitize_terminal_text(&node.outpoint_str())
    };
    let addr = if state.privacy_mode && !node.address.is_empty() {
        crate::tui_features::mask_address(&node.address)
    } else if node.address.is_empty() {
        "-".to_string()
    } else {
        sanitize_terminal_text(&node.address)
    };
    let key_mode = if node.has_custom_node_key {
        "custom operator key"
    } else if matches!(
        node.ownership,
        crate::fluxnode_manager::FluxnodeOwnershipKind::SspMultisig { .. }
    ) {
        if node.deterministic_key_supported {
            "SSP-compatible key"
        } else {
            "choose key in Setup"
        }
    } else if node.deterministic_key_supported {
        "auto HD seed"
    } else {
        "custom WIF needed"
    };
    let hint = match &node.status {
        crate::fluxnode_manager::ManagedFluxnodeStatus::Unassigned => {
            "Press e to name this node and configure its key.".to_string()
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Offline if node.can_start => {
            let count = node.on_chain_delegates_count.unwrap_or(0);
            format!("On-chain delegates {count} · S Start · A Start All")
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Immature { confirmations } => {
            format!(
                "Waiting for collateral maturity ({confirmations}/{} confirmations).",
                crate::fluxnode_manager::COLLATERAL_MIN_CONFIRMATIONS
            )
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Confirmed => {
            let dels = node.on_chain_delegates_count.unwrap_or(0);
            let paid = node
                .last_paid_height
                .map(|h| format!("last paid #{h}"))
                .unwrap_or_else(|| "awaiting first payout".to_string());
            format!("Active · {paid} · Delegates {dels} · V for VPS info")
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Started => {
            "Waiting for the VPS daemon to confirm startup.".to_string()
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Starting => {
            "Start sent. Allow up to 20 minutes for confirmation.".to_string()
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Dos { blocks_remaining } => {
            format!("In DoS protection (~{blocks_remaining} blocks remaining) before restart.")
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Syncing => {
            "Syncing. Collateral status will update automatically.".to_string()
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Spent => {
            "Collateral spent. Press X to review removal of this entry.".to_string()
        }
        crate::fluxnode_manager::ManagedFluxnodeStatus::Offline => node
            .start_blocked_reason
            .clone()
            .unwrap_or_else(|| "Node cannot be started right now.".to_string()),
    };

    let confs = format!("{} confirmations", fmt_int(i64::from(node.confirmations)));
    let outpoint = shorten_middle(&op, dw.saturating_sub(13 + text_width(&confs)));
    let lines = vec![
        spread_line(
            &format!("Collateral  {outpoint}"),
            style_text(),
            &confs,
            style_muted(),
            dw,
        ),
        spread_line(
            &format!("Owner       {addr}"),
            style_text(),
            &format!("Key  {key_mode}"),
            style_muted(),
            dw,
        ),
        Line::from(Span::styled(
            shorten(&sanitize_terminal_text(&hint), dw),
            style_key(),
        )),
    ];
    render_lines(frame, inner, lines, style_panel());
}
