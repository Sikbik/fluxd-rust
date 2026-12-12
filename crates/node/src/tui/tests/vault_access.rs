use super::*;

#[test]
fn timelocks_are_primary_and_old_shortcuts_cannot_create_deposits() {
    let mut h = Harness::new("timelocks-only").with_wallet();
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::Timelock);
    h.state.wallet_encrypted = Some(false);
    assert!(h.render(MIN_TERM_WIDTH, 24).contains("E Encrypt"));
    let wallet_help = HELP_SECTIONS
        .iter()
        .find(|(name, _)| *name == "Wallet")
        .unwrap()
        .1;
    assert!(wallet_help.iter().any(|(key, _)| *key == "/timelock"));
    assert!(wallet_help
        .iter()
        .all(|(_, label)| !matches!(*label, "New address / vault" | "Hash vault seed / recover")));
    let path = crate::pq_vault::PqVaultStore::path_for(&h.data_dir);
    for size in [(80, 24), (160, 44)] {
        let screen = h.render(size.0, size.1);
        assert!(screen.contains("Timelocked Vaults"));
        assert!(screen.contains("Inheritance") && screen.contains("Clawback"));
        for obsolete in [
            "1-of-1",
            "2-of-2 (N)",
            "Hash Vault",
            "Legacy sweep",
            "Seed (S)",
            "Recover (R)",
        ] {
            assert!(!screen.contains(obsolete), "{obsolete}");
        }
    }
    for key in ['n', 'N', 'k', 'S', 'B', 'R', 'x', 'z', 'u'] {
        h.key(KeyCode::Char(key));
        assert_eq!(h.state.wallet_modal, None, "{key}");
        assert!(!h.state.legacy_vaults_open);
        assert!(!path.exists());
    }
    // An old seed-only sidecar also has no deposits to show.
    let store = crate::pq_vault::PqVaultStore::generate_new().unwrap();
    let wallet = &h.wallet_env.as_ref().unwrap().wallet;
    store
        .save_with_wallet(&h.data_dir, &wallet.lock().unwrap())
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    h.state.reload_ssp_vault();
    h.key(KeyCode::Char('k'));
    assert!(!h.render(96, 28).contains("Legacy sweep"));
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn legacy_sweep_is_opt_in_and_cannot_offer_another_deposit() {
    let mut h = Harness::new("legacy-sweep").with_wallet();
    load_legacy_fixture(&mut h, true);
    let path = crate::pq_vault::PqVaultStore::path_for(&h.data_dir);
    let before = std::fs::read(&path).unwrap();
    h.state.set_wallet_mode(WalletMode::Standard);
    h.state.set_wallet_mode(WalletMode::Timelock);
    assert!(h.render(80, 24).contains("k Legacy sweep"));
    assert!(!h.state.showing_legacy_vaults());
    h.key(KeyCode::Char('x'));
    assert_eq!(h.state.wallet_modal, None);
    let button = h.button_rect(UiButtonAction::ToggleLegacyVaults);
    h.click(button.x + 1, button.y);
    assert!(h.state.showing_legacy_vaults());
    for key in ['n', 'N', 'c'] {
        h.key(KeyCode::Char(key));
    }
    h.key(KeyCode::Enter);
    assert!(!h.state.wallet_qr_expanded);
    let screen = h.render(100, 32);
    assert!(screen.contains("withdrawals only") && screen.contains("Sweep (x)"));
    assert!(!screen.contains("Receive QR"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    h.key(KeyCode::Char('k'));
    assert!(!h.state.showing_legacy_vaults());
    assert!(!h.render(80, 24).contains("Sweep (x)"));
}

#[test]
fn encrypted_wallet_unlock_and_lock_work_without_leaving_the_active_view() {
    let mut h = Harness::new("vault-unlock").with_wallet();
    const PASS: &str = "disposable vault test";
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    {
        let mut w = wallet.lock().unwrap();
        w.encryptwallet(PASS).unwrap();
        w.walletlock().unwrap();
    }
    h.state.wallet_encrypted = Some(true);
    h.state.wallet_unlocked_until = Some(0);
    h.state.set_screen(Screen::Wallet);
    for mode in [
        WalletMode::Timelock,
        WalletMode::SspMultisig,
        WalletMode::FluxNodes,
    ] {
        h.state.set_wallet_mode(mode);
        for (width, height) in [(MIN_TERM_WIDTH, 24), (52, 24), (80, 24), (140, 38)] {
            let screen = h.render(width, height);
            assert!(screen.contains("E Unlock"), "{mode:?}, {width}");
            let b = h.button_rect(UiButtonAction::WalletOpenUnlock);
            for tab in WalletMode::ALL {
                let pill = h.button_rect(UiButtonAction::WalletSetMode(tab));
                assert!(pill.right() <= b.x, "{tab:?}, {width}");
            }
            h.click(b.x + 1, b.y);
            assert_eq!(h.state.wallet_modal, Some(WalletModal::Unlock));
            h.key(KeyCode::Esc);
        }
        h.key(KeyCode::Char('E'));
        assert_eq!(h.state.wallet_modal, Some(WalletModal::Unlock));
        h.paste(PASS);
        assert!(!h.render(96, 32).contains(PASS));
        h.key(KeyCode::Enter);
        assert_eq!(h.state.wallet_modal, None, "{:?}", h.state.wallet_status);
        assert_eq!(h.state.wallet_mode, mode);
        assert!(wallet.lock().unwrap().require_unlocked_ref().is_ok());
        assert!(h.render(MIN_TERM_WIDTH, 24).contains("L Lock"));
        if mode == WalletMode::Timelock {
            let b = h.button_rect(UiButtonAction::WalletLockNow);
            h.click(b.x + 1, b.y);
        } else {
            h.key(KeyCode::Char('L'));
        }
        assert_eq!(h.state.wallet_mode, mode);
        assert!(wallet.lock().unwrap().require_unlocked_ref().is_err());
    }
    h.state.is_remote = true;
    h.state.set_wallet_mode(WalletMode::Timelock);
    assert!(!h.render(100, 30).contains("E Unlock"));
    h.key(KeyCode::Char('E'));
    assert_eq!(h.state.wallet_modal, None);
}

#[test]
fn legacy_seed_display_preserves_word_count_and_hex_only_backups() {
    let mut h = Harness::new("vault-legacy-seed").with_wallet();
    load_legacy_fixture(&mut h, true);
    h.state.wallet_modal = Some(WalletModal::PqSeed);
    h.state.pq_seed_revealed = true;
    for (length, count) in [(16, 12), (20, 15), (24, 18), (28, 21), (32, 24)] {
        h.state.pq_vault.as_mut().unwrap().master_seed_hex = "00".repeat(length);
        let text = h.render(80, 24);
        assert!(
            text.contains(&format!("{count}. ")),
            "missing final word for {length} bytes"
        );
        assert!(!text.contains(&format!("{}. ", count + 1)));
        assert!(!text.contains("Hex only"));
    }
    let raw = (0..64).map(|n| format!("{n:02x}")).collect::<String>();
    h.state.pq_vault.as_mut().unwrap().master_seed_hex = raw.clone();
    let text = h.render(80, 24);
    assert!(text.contains("Hex only"));
    for offset in [0, 32, 64, 96] {
        assert!(text.contains(&raw[offset..offset + 32]));
    }
    let narrow = h.render(48, 18);
    assert!(!narrow.contains(&raw[..16]));
    assert!(narrow.contains("Enlarge"));
}
