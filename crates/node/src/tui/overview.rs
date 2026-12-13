//! The monitor gives progress the space it needs during sync. At the tip the same space
//! identifies the latest block, with charts and the newest observations immediately below.
use super::*;

fn chain_summary(frame: Frame<'_, '_>, plots: &mut Plots, state: &TuiState, area: Rect) {
    let Some(snap) = &state.last_snapshot else {
        let block = panel_block("Connecting to the node");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let message = state
            .last_error
            .as_ref()
            .or(state.startup_status.as_ref())
            .map(|s| sanitize_terminal_text(s))
            .unwrap_or_else(|| "Waiting for the first status update…".to_string());
        render_wrapped(
            frame,
            inner,
            vec![Line::from(Span::styled(message, style_warn()))],
            style_panel(),
        );
        return;
    };
    let synced = is_synced(snap);
    let mut lines = Vec::new();
    let w = area.width.saturating_sub(4) as usize;
    let mut title = PillRow::new(Rect::new(0, 0, w as u16, 1));
    if synced {
        title.text("Live Tip  ", style_key());
        title.text(
            format!("#{}", fmt_int(i64::from(snap.best_block_height))),
            style_value(),
        );
        if let Some(last) = state
            .recent_blocks
            .back()
            .filter(|b| b.height == snap.best_block_height)
        {
            title.text(format!("   {}s interval", last.interval_secs), style_text());
            if let Some(n) = last.tx_count {
                title.text(format!("   {n} tx"), style_text());
            }
        }
        let uptime = format!("Uptime {}", format_hms(snap.uptime_secs));
        if title.remaining() >= width_u16(&uptime) + 2 {
            title.pad_to(title.max_x - width_u16(&uptime));
            title.text(uptime, style_muted());
        }
        lines.push(title.line());
    } else {
        let pct = sync_ratio(snap);
        let heights = format!(
            "{} / {}",
            fmt_int(i64::from(snap.best_block_height)),
            fmt_int(i64::from(snap.best_header_height))
        );
        let status = if snap.best_header_height <= 0 {
            "Waiting for headers".to_owned()
        } else {
            format!(
                "{:.2}%   {}",
                pct * 100.0,
                estimate_sync_eta(snap.header_gap, state.blocks_per_sec)
            )
        };
        lines.push(spread_line(
            &if snap.best_header_height > 0 && snap.header_gap <= NEAR_TIP_GAP {
                format!("Catching up to Live Tip   {heights}")
            } else {
                format!("Chain · Syncing   {heights}")
            },
            style_value(),
            &status,
            style_key(),
            w,
        ));
        lines.push(Line::from(plots.gauge(
            plot_row(area, lines.len(), 2, w),
            pct,
            th().brand,
        )));
    }
    let detail = if snap.assumeutxo_mismatch {
        Line::from(Span::styled(
            "! ASSUMEUTXO MISMATCH · Fail-closed shutdown active",
            style_error(),
        ))
    } else if let Some(error) = &state.last_error {
        Line::from(Span::styled(
            shorten(&sanitize_terminal_text(error), w),
            style_error(),
        ))
    } else {
        let mut row = PillRow::new(Rect::new(0, 0, w as u16, 1));
        match (snap.assumeutxo_verified, snap.assumeutxo_progress) {
            (Some(true), _) => row.text("AssumeUTXO verified   ", style_ok()),
            (Some(false), Some(p)) => row.text(
                format!("Verifying snapshot {:.1}%   ", p.clamp(0., 1.) * 100.),
                style_warn(),
            ),
            (Some(false), None) => row.text("Verifying snapshot   ", style_warn()),
            _ => {}
        }
        if snap.best_header_height <= 0 {
            row.text("Connecting   ", style_muted());
        } else if !synced || snap.header_gap > 0 {
            row.text(
                format!("{} blocks behind   ", fmt_int(snap.header_gap.max(0))),
                style_muted(),
            );
        } else {
            row.text(
                format!("{} headers   ", fmt_int(i64::from(snap.best_header_height))),
                style_muted(),
            );
        }
        let uptime = format!("Uptime {}   ", format_hms(snap.uptime_secs));
        if !synced && row.remaining() >= width_u16(&uptime) {
            row.text(uptime, style_muted());
        }
        if state.advanced {
            let stages = latency_stages(snap);
            for stage in stages.iter().filter(|s| s.samples > 0) {
                let text = format!(
                    "{} {}   ",
                    stage.name,
                    fmt_duration_us(stage.total_us as f64 / stage.samples as f64)
                );
                if row.remaining() < width_u16(&text) {
                    break;
                }
                row.text(text, style_accent());
            }
        }
        if let Some(hash) = snap.best_block_hash.as_ref().filter(|_| synced) {
            let room = row.remaining().saturating_sub(2).min(64);
            if room >= 16 {
                row.pad_to(row.max_x - room);
                row.text(
                    shorten_middle(&sanitize_terminal_text(hash), room as usize),
                    style_muted(),
                );
            }
        }
        row.line()
    };
    lines.push(detail);
    let inner = area.inner(ratatui::layout::Margin {
        horizontal: 2,
        vertical: 0,
    });
    frame.render_widget(Block::default().style(style_panel()), area);
    render_lines(frame, inner, lines, style_panel());
}

fn recent_table(frame: Frame<'_, '_>, state: &TuiState, area: Rect) {
    let block = panel_block("Recent blocks");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = vec![Line::from(Span::styled(
        "Height       Interval       Tx",
        style_table_header(),
    ))];
    for (i, b) in state
        .recent_blocks
        .iter()
        .rev()
        .take(inner.height.saturating_sub(1) as usize)
        .enumerate()
    {
        let height = fmt_int(i64::from(b.height));
        let tx = b
            .tx_count
            .map(|n| fmt_int(i64::from(n)))
            .unwrap_or_else(|| NA.to_owned());
        lines.push(
            Line::from(vec![
                Span::styled(
                    format!("{height:<13}"),
                    if i == 0 { style_key() } else { style_text() },
                ),
                Span::styled(format!("{:>7}s", b.interval_secs), style_text()),
                Span::styled(format!("{tx:>9}"), style_muted()),
            ])
            .style(Style::default().bg(zebra_bg(i))),
        );
    }
    render_lines(frame, inner, lines, style_panel());
}

pub(super) fn draw(
    frame: Frame<'_, '_>,
    plots: &mut Plots,
    state: &mut TuiState,
    summary: &PeerSummary,
    area: Rect,
) {
    let snapshot = state.last_snapshot.as_ref();
    let near_tip =
        snapshot.is_some_and(|s| s.header_gap <= NEAR_TIP_GAP && s.best_header_height > 0);
    let syncing = !snapshot.is_some_and(is_synced);
    let tall = area.height >= 32;
    let summary_rows = if syncing { 4 } else { 3 };
    let tiles = if area.height >= 21 && area.width >= 74 && snapshot.is_some() {
        4
    } else {
        0
    };
    let available = area.height.saturating_sub(summary_rows + tiles);
    let chart_rows = if snapshot.is_none() {
        0
    } else if available < 12 {
        available
    } else if tall {
        (available / 2).clamp(12, 18)
    } else {
        available.saturating_sub(5).min(13)
    };
    let [header, kpis, charts, activity] = Layout::vertical([
        Constraint::Length(summary_rows),
        Constraint::Length(tiles),
        Constraint::Length(chart_rows),
        Constraint::Min(0),
    ])
    .areas(area);
    chain_summary(frame, plots, state, header);
    let mut interval_avg = None;
    if charts.height >= 4 {
        if near_tip {
            interval_avg = draw_recent_blocks(frame, plots, state, charts);
        } else {
            let (left, right) = if charts.width >= 72 {
                let [a, _, b] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Length(1),
                    Constraint::Fill(1),
                ])
                .areas(charts);
                (a, b)
            } else if charts.height >= 10 {
                let [a, b] = Layout::vertical([Constraint::Fill(1); 2]).areas(charts);
                (a, b)
            } else {
                (charts, Rect::default())
            };
            draw_throughput_panel(
                frame,
                plots,
                left,
                "Block Throughput",
                &state.bps_history,
                state.blocks_per_sec,
                th().brand,
                (14, 114, 86),
                (52, 240, 178),
                true,
            );
            if right.height > 0 {
                draw_throughput_panel(
                    frame,
                    plots,
                    right,
                    "Header Throughput",
                    &state.hps_history,
                    state.headers_per_sec,
                    th().cyan,
                    (16, 112, 146),
                    (66, 224, 242),
                    false,
                );
            }
        }
    }
    if tiles > 0 {
        draw_monitor_kpi_strip(frame, plots, state, summary, kpis, interval_avg);
    }
    if activity.height < 3 {
        return;
    }
    let feed = if near_tip
        && activity.width >= 98
        && activity.height >= 8
        && !state.recent_blocks.is_empty()
    {
        let [logs, _, blocks] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(35),
        ])
        .areas(activity);
        recent_table(frame, state, blocks);
        logs
    } else {
        activity
    };
    let entries = collect_activity(state, feed.height as usize, |_, _| true);
    draw_activity_feed(
        frame,
        feed,
        "Live Activity · open Logs (7)",
        th().brand,
        &entries,
        "Waiting for network and chain events…",
    );
    state.register_button(feed, UiButtonAction::Screen(Screen::Logs));
}
