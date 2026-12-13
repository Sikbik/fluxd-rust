//! Verify what users can actually read and click, including at the layout boundaries.
use super::*;

const SIZES: &[(u16, u16)] = &[
    (80, 24),
    (96, 26),
    (116, 32),
    (120, 32),
    (139, 36),
    (140, 36),
    (144, 42),
    (180, 52),
    (200, 56),
];

fn painted(text: &str, rect: Rect) -> String {
    text.lines()
        .nth(rect.y as usize)
        .unwrap()
        .chars()
        .skip(rect.x as usize)
        .take(rect.width as usize)
        .collect()
}

#[test]
fn named_tabs_stay_in_order_when_badges_and_terminal_size_change() {
    let mut h = Harness::new("named-tabs");
    populate(&mut h.state, 0);
    for remote in [false, true] {
        h.state.is_remote = remote;
        h.state.set_privacy_mode(remote);
        let mut snap = sample_snapshot(0);
        snap.tor_active = remote;
        h.state.update_snapshot(snap);
        for &(width, height) in SIZES {
            let frame = h.render(width, height);
            let header = frame.lines().next().unwrap();
            if remote {
                for badge in ["REMOTE", "TOR", "PRIV", "SYNCED"] {
                    assert!(header.contains(badge), "{header}");
                }
            }
            let mut previous = 0;
            for (index, &(screen, full, short)) in HEADER_TABS.iter().enumerate() {
                // The brand, several metrics and the tabs can navigate to the same view.
                let target = h
                    .state
                    .hit
                    .buttons
                    .iter()
                    .find(|b| {
                        b.rect.y == 0 && b.rect.x > 0 && b.action == UiButtonAction::Screen(screen)
                    })
                    .unwrap_or_else(|| panic!("missing {screen:?} in {header}"))
                    .rect;
                assert!(target.x > previous && target.right() <= width);
                let label = painted(&frame, target);
                assert!(label.contains(full) || label.contains(short), "{header}");
                if width >= 140 {
                    assert_eq!(label.trim(), format!("{} {full}", index + 1));
                }
                for x in target.x..target.right() {
                    assert_eq!(
                        h.state.button_at(x, target.y),
                        Some(UiButtonAction::Screen(screen))
                    );
                }
                previous = target.right();
            }
        }
    }
}

#[test]
fn payment_security_and_address_controls_fit_and_follow_their_sections() {
    use UiButtonAction::*;
    let mut h = Harness::new("wallet-layout");
    populate(&mut h.state, 0);
    h.state.set_screen(super::Screen::Wallet);
    // Include intermediate widths where the labels change but the rail does not.
    for width in 80..=200 {
        let text = h.render(width, 24);
        let mut last_y = 0;
        for (action, label) in [
            (WalletLockNow, "Lock"),
            (WalletOpenSend, "Send"),
            (WalletExpandQr, "Receive"),
            (WalletToggleCoinControl, "Coin"),
            (WalletOpenHdSeed, "Seed"),
            (WalletOpenBackupFile, "Backup"),
            (WalletOpenHdRestore, "Restore"),
            (WalletNewTransparent, "New"),
            (WalletNewSapling, "New"),
            (WalletOpenImportKey, "Import"),
            (WalletOpenWatch, "Watch"),
            (WalletOpenTxSimulate, "Test"),
        ] {
            let rect = h
                .state
                .hit
                .buttons
                .iter()
                .find(|b| b.action == action)
                .unwrap_or_else(|| panic!("{action:?} missing at {width}"))
                .rect;
            assert!(
                painted(&text, rect).contains(label),
                "{action:?} at {width}"
            );
            assert!(rect.y >= last_y && rect.right() <= width);
            assert_eq!(h.state.button_at(rect.x + 1, rect.y), Some(action));
            last_y = rect.y;
        }
        assert!(h.button_rect(WalletSelectAddress(0)).y > last_y);
    }
    h.state.rail_override = Some(true);
    h.state.advanced = true;
    let compact = h.render(80, 24);
    assert!(!h.state.rail_visible());
    assert!(compact.contains("Addresses"));
    h.key(KeyCode::Char('T'));
    assert!(h.render(80, 24).contains("Recent Transactions"));
    h.state.is_remote = true;
    let remote = h.render(120, 32);
    assert!(remote.contains("read-only"));
    assert!(!h.state.hit.buttons.iter().any(|b| matches!(
        b.action,
        WalletOpenSend | WalletOpenImportKey | WalletLockNow
    )));
}

#[test]
fn visible_rows_stay_under_pointer_and_scroll_at_the_edges() {
    let mut h = Harness::new("steady-selection");
    populate(&mut h.state, 0);
    h.state.set_screen(Screen::Wallet);
    h.render(80, 24);
    let index = h.state.wallet_view_rows - 1;
    assert!(index >= 3);
    let last = h.button_rect(UiButtonAction::WalletSelectAddress(index));
    // Change selection without copying anything to the desktop clipboard.
    h.state.wallet_selected_address = index;
    h.render(80, 24);
    assert_eq!(
        h.button_rect(UiButtonAction::WalletSelectAddress(index)),
        last
    );
    h.key(KeyCode::Down);
    h.render(80, 24);
    assert_eq!(
        h.button_rect(UiButtonAction::WalletSelectAddress(index + 1)),
        last
    );
    h.key(KeyCode::End);
    h.render(80, 24);
    assert_eq!(h.button_rect(UiButtonAction::WalletSelectAddress(23)), last);
    h.render(180, 52);
    assert!(
        h.button_rect(UiButtonAction::WalletSelectAddress(23))
            .bottom()
            < 52
    );
    h.state.wallet_addresses.truncate(2);
    h.state.wallet_clamp_selection();
    h.render(80, 24);
    assert_eq!(h.state.offsets.addresses, 0);
    h.button_rect(UiButtonAction::WalletSelectAddress(1));
}

#[test]
fn send_keeps_memo_disclosure_and_masks_the_source_balance() {
    let mut h = Harness::new("send-disclosure");
    populate(&mut h.state, 0);
    h.state.set_screen(Screen::Wallet);
    h.state.toast(ToastTone::Info, "old address");
    h.state.set_privacy_mode(true);
    h.key(KeyCode::Char('x'));
    for memo in ["", "é", "application"] {
        h.state.wallet_send_form.memo = memo.into();
        let text = h.render(80, 24);
        assert!(!text.contains("123.45678900") && !text.contains("old address"));
        assert!(text.contains("•••• FLUX spendable"));
        assert!(text.contains(&format!(
            "Public on-chain · {}/80 bytes · optional OP_RETURN",
            memo.len()
        )));
        h.button_rect(UiButtonAction::ModalFocusField(2));
        h.button_rect(UiButtonAction::ModalSubmit);
    }
}

#[test]
fn node_shortcut_and_empty_wallet_actions_work_in_compact_layout() {
    let mut h = Harness::new("empty-nodes");
    populate(&mut h.state, 0);
    h.state.set_screen(Screen::Fluxnode);
    h.render(80, 24);
    let entry = h.button_rect(UiButtonAction::ManageNodes);
    h.click(entry.x, entry.y);
    assert_eq!(h.state.screen, Screen::Wallet);
    assert_eq!(h.state.wallet_mode, WalletMode::FluxNodes);
    let text = h.render(80, 24);
    assert!(text.contains("No FluxNode collateral") && !text.contains("Selected FluxNode"));
    assert!(!text.contains("Delete (X)") && !text.contains("Claim PA (C)"));
    let check = h.button_rect(UiButtonAction::FluxnodeCheckPa);
    assert_eq!(painted(&text, check).trim(), "Check PA (F)");
    assert!(!h.state.fusion_pa_inflight);
    h.key(KeyCode::Esc);
    assert_eq!(h.state.screen, Screen::Fluxnode);
    h.key(KeyCode::Char('g'));
    assert_eq!(h.state.wallet_mode, WalletMode::FluxNodes);
    h.state.set_wallet_mode(WalletMode::SspMultisig);
    let text = h.render(80, 24);
    assert!(text.contains("Initialize (n)") && !text.contains("Sync (N)"));
    h.state.set_wallet_mode(WalletMode::Timelock);
    let text = h.render(80, 24);
    assert!(text.contains("No timelocked vaults yet.") && !text.contains("Sweep (x)"));
}

#[test]
fn no_match_stays_editable_and_quit_uses_the_normal_confirmation() {
    let mut h = Harness::new("palette-no-match");
    h.key(KeyCode::Char('/'));
    h.type_text("zzqqzzqq");
    assert!(!h.key(KeyCode::Enter));
    assert_eq!(h.state.layer(), Layer::Palette);
    assert!(h.state.toasts.is_empty());
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('/'));
    h.type_text("quit");
    assert!(!h.key(KeyCode::Enter));
    assert!(h.state.quit_confirm_active());
    assert!(!h.shutdown_requested());
    h.key(KeyCode::Esc);
    assert!(!h.state.quit_confirm_active());
}

#[test]
fn recent_chart_averages_follow_visible_bars_and_tip_changes() {
    let render = |state: &mut TuiState, width| {
        let mut terminal = Terminal::new(TestBackend::new(width, 34)).unwrap();
        terminal
            .draw(|frame| {
                overview::draw(
                    frame,
                    &mut Plots::default(),
                    state,
                    &PeerSummary::default(),
                    frame.area(),
                );
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    let mut state = TuiState::new();
    state.last_snapshot = Some(sample_snapshot(0));
    assert!(render(&mut state, 105).contains("Awaiting block"));
    // Mainnet intervals from the two Monitor views. The transaction counts are synthetic.
    let sample = |height| RecentBlock {
        height,
        interval_secs: match height {
            3_207_331 => 34,
            3_207_332 => 26,
            3_207_341 => 60,
            _ => 30,
        },
        tx_count: Some(if height == 3_207_341 { 7 } else { 1 }),
    };
    state.recent_blocks = (3_207_305..=3_207_352).map(sample).collect();
    // Both a side-by-side pair and a stacked pair have room for 12 bars.
    for width in [105, 52] {
        let text = render(&mut state, width);
        assert!(text.contains("Block Interval · avg 32.5s"), "{text}");
        assert!(text.contains("Tx per Block · avg 1.5"), "{text}");
        if width == 105 {
            assert!(text.contains("32.5s avg / 30s"), "{text}");
        }
    }
    // Narrowing hides the 60s block while leaving the history untouched.
    let text = render(&mut state, 85);
    assert!(text.contains("Block Interval · avg 30.0s"), "{text}");
    assert!(text.contains("Tx per Block · avg 1.0"), "{text}");
    let compact = render(&mut state, 74);
    assert!(compact.contains("30.0s / 30s"), "{compact}");

    state.push_recent_block(sample(3_207_353));
    state.push_recent_block(sample(3_207_354));
    let text = render(&mut state, 105);
    assert!(text.contains("Block Interval · avg 30.0s"), "{text}");
    assert!(text.contains("Tx per Block · avg 1.0"), "{text}");
    assert!(text.contains("30.0s avg / 30s"), "{text}");

    // Attach mode has one full-width chart and no transaction counts.
    state.is_remote = true;
    for block in &mut state.recent_blocks {
        block.tx_count = None;
    }
    let text = render(&mut state, 60);
    assert!(text.contains("Block Interval · avg 32.1s"), "{text}");
    assert!(!text.contains("Tx per Block"));
}

#[test]
fn sync_and_tip_use_current_samples_and_readable_badges() {
    let mut h = Harness::new("chain-summary");
    populate(&mut h.state, 60_000);
    let compact = h.render(80, 24);
    assert!(compact.contains("Block Throughput") && compact.contains("Header Throughput"));
    populate(&mut h.state, 0);
    let snap = h.state.last_snapshot.as_ref().unwrap().best_block_height;
    let last = h.state.recent_blocks.back_mut().unwrap();
    last.height = snap - 1;
    last.interval_secs = 124;
    let text = h.render(180, 52);
    assert!(text.contains("Recent blocks") && !text.contains("124s interval"));
    let mut blocks = h.state.recent_blocks.iter_mut().rev();
    blocks.next().unwrap().height = snap;
    blocks.next().unwrap().interval_secs = 123;
    let text = h.render(180, 52);
    assert!(text.contains("124s interval") && text.contains("123 124"));
    h.state.last_snapshot.as_mut().unwrap().assumeutxo_mismatch = true;
    let compact = h.render(80, 24);
    assert!(compact.lines().next().unwrap().contains("MISMATCH"));
    assert!(compact.contains("ASSUMEUTXO MISMATCH"));
}

#[test]
fn receive_controls_respect_privacy_and_escape_returns_from_coin_control() {
    let mut h = Harness::new("wallet-receive");
    populate(&mut h.state, 0);
    h.state.set_screen(Screen::Wallet);
    for width in [139, 140, 141, 142, 143, 144] {
        let frame = h.render(width, 42);
        assert!(
            frame.contains("Receive QR") && frame.contains("Copy address"),
            "missing receive panel at {width}"
        );
    }
    let frame = h.render(180, 52);
    let copy = h.button_rect(UiButtonAction::WalletCopyReceiveAddress);
    assert!(painted(&frame, copy).contains("Copy address (c)"));
    assert_eq!(
        h.state.button_at(copy.x, copy.y),
        Some(UiButtonAction::WalletCopyReceiveAddress)
    );
    h.state.set_privacy_mode(true);
    let frame = h.render(180, 52);
    assert!(!frame.contains("Copy address") && !frame.contains(&sample_address(0)));
    assert!(!h
        .state
        .hit
        .buttons
        .iter()
        .any(|b| b.action == UiButtonAction::WalletCopyReceiveAddress));
    h.key(KeyCode::Char('u'));
    assert!(h.state.wallet_coin_control_open);
    h.key(KeyCode::Esc);
    assert!(!h.state.wallet_coin_control_open);
    assert_eq!(h.state.screen, Screen::Wallet);
}

#[test]
fn header_positions_do_not_jump_during_sync() {
    let mut h = Harness::new("stable-header");
    for w in [80, 94, 96, 97, 108, 110, 112, 120, 128, 130, 180] {
        let mut tabs = Vec::new();
        for gap in [2_099_999, 50_000, 0] {
            h.state.update_snapshot(sample_snapshot(gap));
            h.render(w, 24);
            let positions = h
                .state
                .hit
                .buttons
                .iter()
                .filter(|b| b.rect.y == 0)
                .map(|b| b.rect)
                .collect::<Vec<_>>();
            if tabs.is_empty() {
                tabs = positions;
            } else {
                assert_eq!(tabs, positions, "tabs jumped at {w} columns");
            }
        }
    }
}

#[test]
fn compact_operator_instructions_and_network_units_fit() {
    let mut h = Harness::new("compact-operator");
    populate(&mut h.state, 0);
    h.state.set_screen(Screen::Fluxnode);
    let screen = h.render(80, 24);
    assert!(screen.contains("Starts with fluxnode=1") && screen.contains("--watch-fluxnode <ip>"));
    assert!(!screen.contains('…'));
    h.state.set_screen(Screen::Stats);
    let stats = h.render(80, 24);
    assert!(
        stats.contains("legacy shielded pool (zc)") && stats.contains("current shielded pool (z)")
    );
    h.state.set_screen(Screen::Peers);
    h.state.is_remote = true;
    for peer in &mut h.state.remote_peers {
        peer.user_agent.push('\u{202e}');
    }
    let peers = h.render(80, 24);
    assert!(!peers.contains('\u{202e}'));
    let selected = peers
        .lines()
        .find(|line| line.contains("proto "))
        .expect("selected peer details");
    assert!(
        selected.contains("↓") && selected.contains("↑") && !selected.contains('…'),
        "{selected}"
    );
}

#[test]
fn balance_styling_preserves_all_digits_and_privacy_masks() {
    for text in [
        "123.45678000 FLUX",
        "1.00000001",
        "0.00000000",
        "-0.00500000 FLUX",
        crate::tui_features::MASKED_FLUX,
        NA,
    ] {
        let spans = wallet_home::amount_spans(text, style_key());
        let rendered = Line::from(spans).to_string();
        assert_eq!(rendered, text);
    }
    assert_eq!(
        wallet_home::amount_spans("1.00000001", style_key())[0].content,
        "1.00000001"
    );
    assert_eq!(
        wallet_home::amount_spans("1.23000000", style_key())[0].content,
        "1.23"
    );
}

#[test]
fn pixel_widgets_follow_tabs_and_leave_the_active_overlay_in_control() {
    let mut h = Harness::new("pixel-widgets");
    populate(&mut h.state, 0);
    let mut renderer = graphics::Renderer::default();
    let mut paint = |state: &mut TuiState, w, h| {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut bytes = Vec::new();
        terminal
            .draw(|frame| {
                let mut plots = Plots::new(Some(crate::sixel::CellSize {
                    width: 8,
                    height: 17,
                }));
                draw_frame(
                    frame,
                    state,
                    &PeerRegistry::default(),
                    &NetTotals::default(),
                    None,
                    None,
                    &mut plots,
                );
                renderer.finish(frame.buffer_mut(), plots, &mut bytes);
            })
            .unwrap();
        bytes.windows(2).filter(|w| *w == b"\x1bP").count()
    };
    for (w, hgt) in [(80, 24), (144, 42)] {
        h.state.set_screen(Screen::Monitor);
        let count = paint(&mut h.state, w, hgt);
        // Compact mode fits the logo, both plots, the slot and mempool meters.
        // Wide mode also has eight icons, a cache meter and the side rail.
        assert_eq!(count, if w == 80 { 5 } else { 15 }, "plots at {w} columns");
        let nav: Vec<_> = h
            .state
            .hit
            .buttons
            .iter()
            .filter(|b| b.rect.y == 0)
            .map(|b| b.rect)
            .collect();
        h.render(w, hgt);
        assert_eq!(
            nav,
            h.state
                .hit
                .buttons
                .iter()
                .filter(|b| b.rect.y == 0)
                .map(|b| b.rect)
                .collect::<Vec<_>>()
        );
        h.state.open_palette();
        assert_eq!(paint(&mut h.state, w, hgt), 0);
        h.state.close_palette();
        assert_eq!(paint(&mut h.state, w, hgt), count);

        h.state.set_screen(Screen::Wallet);
        assert!(paint(&mut h.state, w, hgt) >= 4);
        for mode in WalletMode::ALL {
            let action = UiButtonAction::WalletSetMode(mode);
            let rect = h.button_rect(action);
            assert_eq!(h.state.button_at(rect.x + 1, rect.y), Some(action));
        }
        h.state.wallet_modal = Some(WalletModal::Send);
        assert_eq!(paint(&mut h.state, w, hgt), 0);
        h.state.wallet_modal = None;
        h.state.qr_frozen = Some(("Receive".to_owned(), sample_address(1)));
        h.state.wallet_qr_expanded = true;
        assert_eq!(paint(&mut h.state, w, hgt), 0);
        h.state.close_qr_popup();
        assert!(paint(&mut h.state, w, hgt) >= 4);
    }
}

#[test]
fn upgrade_notice_is_visible_without_displacing_chain_mismatch() {
    let mut h = Harness::new("upgrade-notice");
    populate(&mut h.state, 0);
    let mut snap = sample_snapshot(0);
    snap.upgrade_notice = Some(crate::stats::UpgradeNotice::NewerBlock);
    h.state.update_snapshot(snap.clone());
    for &(width, height) in SIZES {
        let output = h.render(width, height);
        assert!(output.lines().next().unwrap().contains("UPGRADE?"));
        assert!(output.lines().next().unwrap().contains("SYNCED"));
        assert!(output.contains("Check Flux releases"), "{output}");
    }
    let mut syncing = sample_snapshot(1_050_000);
    syncing.upgrade_notice = Some(crate::stats::UpgradeNotice::NewerPeers);
    h.state.is_remote = true;
    h.state
        .update_snapshot(serde_json::from_str(&syncing.to_json()).unwrap());
    let output = h.render(80, 24);
    let header = output.lines().next().unwrap();
    assert!(
        header.contains("UPGRADE?") && header.contains("50.0%"),
        "{header}"
    );
    snap.assumeutxo_mismatch = true;
    h.state.update_snapshot(snap);
    assert!(h
        .render(80, 24)
        .lines()
        .next()
        .unwrap()
        .contains("MISMATCH"));
}
