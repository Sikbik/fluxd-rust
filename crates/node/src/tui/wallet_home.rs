//! The standard wallet groups payments, recovery, and address management separately.
use super::*;
use UiButtonAction::*;

/// Soften only insignificant fractional padding. Keep every digit, the
/// decimal point and the unit in place. Privacy masks pass through unchanged.
pub(super) fn amount_spans(amount: &str, ink: Style) -> Vec<Span<'static>> {
    let value = amount.strip_suffix(" FLUX").unwrap_or(amount);
    let Some((whole, fraction)) = value
        .split_once('.')
        .filter(|(_, s)| s.bytes().all(|b| b.is_ascii_digit()))
    else {
        return vec![Span::styled(amount.to_owned(), ink)];
    };
    let digits = fraction
        .trim_end_matches('0')
        .len()
        .max(2)
        .min(fraction.len());
    let cut = whole.len() + 1 + digits;
    vec![
        Span::styled(amount[..cut].to_owned(), ink),
        Span::styled(amount[cut..].to_owned(), style_muted()),
    ]
}

fn balance_lines(state: &TuiState, w: usize) -> Vec<Line<'static>> {
    let t = state.wallet_transparent.as_ref();
    let mut lines = Vec::new();
    let mut amount = |label: &str, value: Option<i64>, style: Style| {
        let text = if state.privacy_mode {
            crate::tui_features::MASKED_FLUX.to_owned()
        } else {
            value.map(fmt_flux).unwrap_or_else(|| NA.to_owned())
        };
        if text_width(&text) + text_width(label) < w {
            let mut spans = vec![Span::styled(
                pad_right(label, w - text_width(&text)),
                style_muted(),
            )];
            spans.extend(amount_spans(&text, style));
            lines.push(Line::from(spans));
        } else {
            lines.push(spread_line(label, style_muted(), &text, style, w));
        }
    };
    amount("Transparent", t.map(|b| b.confirmed), style_key());
    amount("Shielded", state.wallet_sapling_spendable, style_violet());
    amount("Pending", t.map(|b| b.unconfirmed), style_text());
    amount("Immature", t.map(|b| b.immature), style_text());
    for (label, value) in [
        (
            "Watch only t",
            state
                .wallet_transparent_watchonly
                .as_ref()
                .map(|b| b.confirmed),
        ),
        ("Watch only z", state.wallet_sapling_watchonly),
    ] {
        if state.advanced || value.is_some_and(|v| v != 0) {
            amount(label, value, style_text());
        }
    }
    lines
}

fn payments(state: &mut TuiState, area: Rect) -> Line<'static> {
    let coins = state.wallet_coin_control_open;
    let mut row = PillRow::new(area);
    row.pill(
        state,
        if coins { "S Send" } else { "x Send" },
        WalletOpenSend,
        PillTone::Primary,
    );
    row.pill(
        state,
        if area.width >= 34 {
            "Enter Receive"
        } else {
            "Enter QR"
        },
        WalletExpandQr,
        PillTone::Active,
    );
    row.pill(
        state,
        if coins {
            "u Back"
        } else if area.width >= 42 {
            "u Coin control"
        } else {
            "u Coins"
        },
        WalletToggleCoinControl,
        tone_if(coins, PillTone::Active),
    );
    row.line()
}

fn security(state: &mut TuiState, area: Rect) -> Vec<Line<'static>> {
    let w = area.width as usize;
    let now = unix_seconds();
    let until = state.wallet_unlocked_until.unwrap_or(0);
    let (badge, style, label, action) = match state.wallet_encrypted {
        Some(true) if until > now => {
            let duration = if until == crate::wallet::WALLET_UNLOCK_NO_TIMEOUT {
                "no auto-lock".to_owned()
            } else {
                format_unlock_duration(until - now)
            };
            (
                format!("Unlocked · {duration}"),
                style_ok(),
                "L Lock",
                WalletLockNow,
            )
        }
        Some(true) => (
            "Locked".to_owned(),
            style_value(),
            "E Unlock",
            WalletOpenUnlock,
        ),
        Some(false) => (
            "Unencrypted".to_owned(),
            style_warn(),
            "E Encrypt",
            WalletOpenEncrypt,
        ),
        None => (
            "Checking wallet…".to_owned(),
            style_muted(),
            "",
            WalletOpenEncrypt,
        ),
    };
    let mut row = PillRow::new(area);
    if !state.is_remote && !label.is_empty() {
        let target = area.right().saturating_sub(width_u16(label) + 2);
        row.text(
            shorten(&badge, target.saturating_sub(area.x + 1) as usize),
            style,
        );
        row.pad_to(target);
        row.pill(state, label, action, PillTone::Active);
    } else {
        row.text(badge, style);
    }
    let mut lines = vec![row.line()];
    if state.is_remote {
        lines.push(muted_line("Attached in read-only mode."));
        lines.push(muted_line("Use the node to manage keys."));
        return lines;
    }

    let backup_due = state
        .wallet_hd_meta
        .as_ref()
        .is_some_and(|meta| !meta.seed_backed_up);
    if let Some(meta) = &state.wallet_hd_meta {
        let fingerprint = if state.privacy_mode {
            "••••••••".to_owned()
        } else {
            meta.fingerprint_hex()
        };
        let (status, style) = if backup_due {
            ("Back up seed", style_warn())
        } else {
            ("Backed up", style_ok())
        };
        lines.push(spread_line(
            &format!("HD · {fingerprint}"),
            style_muted(),
            status,
            style,
            w,
        ));
    } else if state.wallet_encrypted.is_some() {
        lines.push(Line::from(Span::styled(
            "Legacy wallet · back up wallet.dat",
            style_warn(),
        )));
    }
    let imported = state.wallet_imported_keys.unwrap_or(0);
    let retired = state.wallet_retired_seeds.unwrap_or(0);
    if imported > 0 {
        lines.push(Line::from(Span::styled(
            format!("{imported} imported · wallet.dat only"),
            style_warn(),
        )));
    }
    if retired > 0 {
        lines.push(Line::from(Span::styled(
            format!("{retired} retired seed(s) · keep backup"),
            style_warn(),
        )));
    }
    let count = |v: Option<usize>| {
        v.map(|n| fmt_int(n as i64))
            .unwrap_or_else(|| NA.to_owned())
    };
    let scan = state
        .wallet_sapling_scan_height
        .filter(|h| *h >= 0)
        .map(|h| fmt_int(i64::from(h)))
        .unwrap_or_else(|| NA.to_owned());
    let details = [
        (
            "Keys",
            format!(
                "{} · pool {}",
                count(state.wallet_key_count),
                count(state.wallet_keypool_size)
            ),
        ),
        (
            "Sapling",
            format!("{} notes · #{scan}", count(state.wallet_sapling_note_count)),
        ),
    ];
    for (label, value) in details {
        if lines.len() + 1 >= area.height as usize {
            break;
        }
        lines.push(spread_line(label, style_muted(), &value, style_text(), w));
    }
    if area.height > 0 {
        let mut row = PillRow::new(Rect::new(area.x, area.bottom() - 1, area.width, 1));
        row.pill(
            state,
            if w >= 49 && state.wallet_hd_meta.is_some() {
                "B 24-word seed"
            } else {
                "B Seed"
            },
            WalletOpenHdSeed,
            tone_if(backup_due, PillTone::Warning),
        );
        row.pill(state, "W Backup", WalletOpenBackupFile, PillTone::Normal);
        row.pill(state, "R Restore", WalletOpenHdRestore, PillTone::Normal);
        lines.resize(area.height.saturating_sub(1) as usize, Line::raw(""));
        lines.push(row.line());
    }
    lines
}

fn address_actions(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let mut row = PillRow::new(area);
    let full = [
        "n New transparent",
        "N New shielded",
        "D Details",
        "K Import key",
        "i Watch only",
        "m Test transaction",
    ];
    let short = [
        "n New t-address",
        "N New z-address",
        "D Details",
        "K Import key",
        "i Watch",
        "m Test tx",
    ];
    let labels = [full, short]
        .into_iter()
        .find(|labels| pills_width(labels.iter().copied()) <= area.width.saturating_add(1))
        .unwrap_or([
            "n New t",
            "N New z",
            "D Details",
            "K Import",
            "i Watch",
            "m Test",
        ]);
    if pills_width(labels.iter().copied()) + 2 <= area.width {
        row.gap(2);
    }
    for (label, action) in labels.into_iter().zip([
        WalletNewTransparent,
        WalletNewSapling,
        WalletOpenDetails,
        WalletOpenImportKey,
        WalletOpenWatch,
        WalletOpenTxSimulate,
    ]) {
        row.pill(state, label, action, PillTone::Normal);
    }
    frame.render_widget(Paragraph::new(row.line()).style(style_base()), area);
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    let mut alerts = Vec::new();
    if let Some(message) = &state.wallet_integrity_alert {
        alerts.push(format!("⚠ INTEGRITY ALERT: {message}"));
    }
    if !state.is_remote {
        if let Some(message) = &state.wallet_detail_error {
            alerts.push(format!("Wallet: {message}"));
        }
    }
    let side_by_side = area.width >= 78;
    let balance_width = if side_by_side {
        (area.width - 1) / 2
    } else {
        area.width
    };
    let mut amounts = balance_lines(state, balance_width.saturating_sub(4) as usize);
    if area.height >= 28 || state.advanced {
        if let Some(fee) = state.wallet_pay_tx_fee_per_kb {
            amounts.push(spread_line(
                "Fee rate",
                style_muted(),
                &format!("{} zat/kB", fmt_int(fee)),
                style_text(),
                balance_width.saturating_sub(4) as usize,
            ));
        }
    }
    let rows = amounts.len() as u16 + 3;
    let security_rows = if area.height < 20 {
        5 + u16::from(state.wallet_imported_keys.unwrap_or_default() > 0)
            + u16::from(state.wallet_retired_seeds.unwrap_or_default() > 0)
    } else {
        7
    };
    let toolbar = !state.is_remote && !state.wallet_coin_control_open;
    let [notice, summary, actions, lower] = Layout::vertical([
        Constraint::Length(alerts.len() as u16),
        Constraint::Length(if side_by_side {
            rows
        } else {
            rows + security_rows
        }),
        Constraint::Length(if toolbar {
            1 + u16::from(area.height >= 28)
        } else {
            0
        }),
        Constraint::Min(0),
    ])
    .areas(area);
    let alerts = alerts
        .into_iter()
        .map(|s| {
            Line::from(Span::styled(
                shorten(&sanitize_terminal_text(&s), area.width as usize),
                style_error(),
            ))
        })
        .collect();
    render_lines(frame, notice, alerts, style_panel());
    let (funds, keys) = if side_by_side {
        let [a, _, b] = Layout::horizontal([
            Constraint::Length(balance_width),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(summary);
        (a, b)
    } else {
        let [a, b] =
            Layout::vertical([Constraint::Length(rows), Constraint::Min(0)]).areas(summary);
        (a, b)
    };
    let block = panel_block(
        if !state.is_remote
            && state.wallet_transparent.is_none()
            && state.wallet_detail_error.is_none()
        {
            "Balances · Checking..."
        } else if !state.is_remote && state.wallet_balances_stale {
            "Balances · Refreshing..."
        } else {
            "Balances"
        },
    );
    let inner = block.inner(funds);
    frame.render_widget(block, funds);
    if !state.is_remote && inner.height > 0 {
        amounts.truncate(inner.height.saturating_sub(1) as usize);
        amounts.push(payments(
            state,
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        ));
    }
    render_lines(frame, inner, amounts, style_panel());
    let block = panel_block("Security & recovery");
    let inner = block.inner(keys);
    frame.render_widget(block, keys);
    if inner.height > 0 {
        render_lines(frame, inner, security(state, inner), style_panel());
    }
    if actions.height > 0 {
        address_actions(frame, state, actions);
    }
    if lower.height < 3 {
        return;
    }
    if state.wallet_coin_control_open {
        draw_wallet_coin_control(frame, state, lower);
        return;
    }
    let list = if lower.width >= 96 && lower.height >= 20 && !state.is_remote {
        let [left, _, right] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length((lower.width.saturating_mul(2) / 5).clamp(40, 58)),
        ])
        .areas(lower);
        let ops_rows =
            if right.height >= 28 && (state.advanced || !state.wallet_pending_ops.is_empty()) {
                7
            } else {
                0
            };
        let [qr, ops] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(ops_rows)]).areas(right);
        draw_wallet_receive_qr(frame, state, qr);
        if ops_rows > 0 {
            draw_wallet_ops(frame, state, ops);
        }
        left
    } else {
        lower
    };

    // When only one table fits, T must still switch to a visible, usable table.
    if list.height < 9 {
        match state.wallet_pane {
            WalletPane::Addresses => draw_wallet_addresses(frame, state, list),
            WalletPane::Transactions => draw_wallet_txs(frame, state, list),
        }
    } else {
        let tx_rows = (list.height.saturating_mul(2) / 5).clamp(4, 14);
        let [addresses, transactions] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(tx_rows)]).areas(list);
        draw_wallet_addresses(frame, state, addresses);
        draw_wallet_txs(frame, state, transactions);
    }
}
