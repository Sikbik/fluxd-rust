use super::super::address_details as details;
use super::*;

const PASS: &str = "regtest-only export passphrase 42!";

fn wallet(locked: bool) -> (Harness, String, Zeroizing<String>) {
    let mut h = Harness::new("export-address").with_wallet();
    let env = h.wallet_env.as_ref().unwrap();
    let mut guard = env.wallet.lock().unwrap();
    guard.encryptwallet(PASS).unwrap();
    guard.walletpassphrase(PASS, 600).unwrap();
    let address = guard.generate_new_address(true).unwrap();
    let key = Zeroizing::new(guard.dump_wif_for_address(&address).unwrap().unwrap());
    if locked {
        guard.walletlock().unwrap();
    }
    h.state.wallet_encrypted = Some(true);
    h.state.wallet_unlocked_until = Some(guard.unlocked_until());
    h.state.wallet_hd_meta = guard.hd_meta().cloned();
    drop(guard);
    let details = refresh_wallet_details(&env.chainstate, &env.mempool, &env.wallet, None).unwrap();
    h.state.update_wallet_addresses(details.addresses);
    h.state.set_screen(Screen::Wallet);
    h.state.wallet_selected_address = h
        .state
        .wallet_addresses
        .iter()
        .position(|row| row.address == address)
        .unwrap();
    (h, address, key)
}

#[test]
fn export_is_address_bound_and_masked_until_fresh_auth_and_reveal() {
    let (mut h, address, key) = wallet(false);
    assert!(h.render(80, 24).contains("Details"));
    h.key(KeyCode::Char('D'));
    let details = h.render(80, 24);
    assert!(details.contains(&address) && details.contains("Export private key"));
    h.key(KeyCode::Char('e'));
    h.paste("wrong");
    h.key(KeyCode::Enter);
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.focused_input().is_some());
    h.paste(PASS);
    assert!(!h.render(80, 24).contains(PASS));
    h.key(KeyCode::Enter);
    let masked = h.render(80, 24);
    assert!(masked.contains("Reveal") && !masked.contains(key.as_str()));
    h.key(KeyCode::Char('r'));
    assert!(h.render(80, 24).contains(key.as_str()));
    h.key(KeyCode::Char('r'));
    assert!(!h.render(80, 24).contains(key.as_str()));
    h.key(KeyCode::Esc);
    assert!(h.state.wallet_modal.is_none());
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .wallet
        .lock()
        .unwrap()
        .require_unlocked_ref()
        .is_ok());
}

fn authenticate(h: &mut Harness) {
    h.key(KeyCode::Char('D'));
    h.key(KeyCode::Char('e'));
    assert!(h.state.focused_input().is_some());
    h.paste(PASS);
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Reveal"));
}

#[test]
fn exporting_one_key_keeps_the_daemon_locked_and_respects_a_later_unlock() {
    let (mut h, _, key) = wallet(true);
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    authenticate(&mut h);
    assert!(!wallet.lock().unwrap().is_unlocked_in_memory());
    h.key(KeyCode::Char('r'));
    assert!(h.render(80, 24).contains(key.as_str()));
    assert!(wallet.lock().unwrap().require_unlocked_ref().is_err());
    dispatch_event(Event::FocusLost, &mut h.state, &h.shutdown_tx, None).unwrap();
    assert!(h.state.address_details.is_none());
    assert!(wallet.lock().unwrap().require_unlocked_ref().is_err());
    assert!(!h.render(80, 24).contains(key.as_str()));

    authenticate(&mut h);
    h.key(KeyCode::Char('r'));
    wallet.lock().unwrap().walletpassphrase(PASS, 90).unwrap();
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());
    assert!(wallet.lock().unwrap().require_unlocked_ref().is_ok());
}

#[test]
fn a_failed_export_never_unlocks_the_daemon_and_can_be_retried() {
    let (mut h, _, key) = wallet(true);
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    h.key(KeyCode::Char('D'));
    h.key(KeyCode::Char('e'));
    h.paste("wrong");
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Incorrect wallet passphrase"));
    assert!(!wallet.lock().unwrap().is_unlocked_in_memory());
    h.paste("partial");
    dispatch_event(Event::FocusLost, &mut h.state, &h.shutdown_tx, None).unwrap();
    assert!(h
        .state
        .focused_input()
        .is_some_and(|(_, input)| input.is_empty()));
    h.paste(PASS);
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('r'));
    assert!(h.render(80, 24).contains(key.as_str()));
    wallet.lock().unwrap().walletlock().unwrap();
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());

    let index = h.state.wallet_selected_address;
    h.state.wallet_addresses[index].address = sample_address(35);
    h.key(KeyCode::Char('D'));
    h.key(KeyCode::Char('e'));
    h.paste(PASS);
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("No spending key"));
    assert!(!wallet.lock().unwrap().is_unlocked_in_memory());
}

#[test]
fn imported_key_round_trips_and_resizing_hides_it() {
    let (mut h, _, other) = wallet(false);
    let env = h.wallet_env.as_ref().unwrap();
    let key = Zeroizing::new(fluxd_primitives::secret_key_to_wif(
        &[37; 32],
        h.state.network,
        false,
    ));
    let imported = env
        .wallet
        .lock()
        .unwrap()
        .import_wif_with_details(&key)
        .unwrap();
    let details = refresh_wallet_details(&env.chainstate, &env.mempool, &env.wallet, None).unwrap();
    h.state.update_wallet_addresses(details.addresses);
    h.state.wallet_selected_address = h
        .state
        .wallet_addresses
        .iter()
        .position(|row| row.address == imported.address)
        .unwrap();
    h.key(KeyCode::Char('D'));
    let view = h.render(80, 24);
    assert!(view.contains("Imported key") && view.contains("separate backup"));
    h.key(KeyCode::Char('e'));
    h.paste(PASS);
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('r'));
    let output = Zeroizing::new(h.render(80, 24));
    assert!(output.contains(key.as_str()) && !output.contains(other.as_str()));
    dispatch_event(Event::Resize(72, 22), &mut h.state, &h.shutdown_tx, None).unwrap();
    let output = h.render(72, 22);
    assert!(output.contains("Reveal") && !output.contains(key.as_str()));
}

#[test]
fn export_rejects_watch_only_remote_privacy_and_integrity_states() {
    let mut h = Harness::new("export-unavailable").with_wallet();
    h.state.set_screen(Screen::Wallet);
    h.state.advanced = true;
    h.state.wallet_addresses = vec![WalletAddressRow {
        kind: WalletAddressKind::TransparentWatch,
        address: sample_address(1),
        label: None,
        transparent_balance: None,
    }];
    h.state.wallet_encrypted = Some(true);
    for kind in [
        WalletAddressKind::TransparentWatch,
        WalletAddressKind::SaplingWatch,
    ] {
        h.state.wallet_addresses[0].kind = kind;
        h.key(KeyCode::Char('D'));
        let view = h.render(80, 24);
        assert!(view.contains("Watch only") && !view.contains("Export private key"));
        h.key(KeyCode::Char('e'));
        assert!(h.state.focused_input().is_none());
        h.key(KeyCode::Esc);
    }
    h.state.wallet_addresses[0].kind = WalletAddressKind::TransparentImported;
    h.state.is_remote = true;
    h.key(KeyCode::Char('D'));
    assert!(h.state.address_details.is_none());
    h.state.is_remote = false;
    h.state.set_privacy_mode(true);
    h.key(KeyCode::Char('D'));
    assert!(h.state.address_details.is_none());
    h.state.set_privacy_mode(false);
    h.state.wallet_encrypted = Some(false);
    h.key(KeyCode::Char('D'));
    assert!(h.render(80, 24).contains("Encrypt the wallet"));
    h.state.wallet_encrypted = Some(true);
    h.state.wallet_integrity_alert = Some("test alert".into());
    h.key(KeyCode::Char('e'));
    assert!(h.state.focused_input().is_none());
    assert!(h.render(80, 24).contains("Export blocked"));
}

#[test]
fn export_for_sapling_warns_about_scope_and_renders_complete_wrapped_key() {
    let (mut h, _, _) = wallet(false);
    let env = h.wallet_env.as_ref().unwrap();
    let addr = env
        .wallet
        .lock()
        .unwrap()
        .generate_new_sapling_address_bytes()
        .unwrap();
    let details = refresh_wallet_details(&env.chainstate, &env.mempool, &env.wallet, None).unwrap();
    let address = bech32::encode::<Bech32>(Hrp::parse("za").unwrap(), &addr).unwrap();
    let secret = Zeroizing::new(
        env.wallet
            .lock()
            .unwrap()
            .sapling_extsk_for_address(&addr)
            .unwrap()
            .unwrap(),
    );
    let key = Zeroizing::new(
        bech32::encode::<Bech32>(Hrp::parse("secret-extended-key-main").unwrap(), &*secret)
            .unwrap(),
    );
    h.state.update_wallet_addresses(details.addresses);
    h.state.wallet_selected_address = h
        .state
        .wallet_addresses
        .iter()
        .position(|row| row.address == address)
        .unwrap();
    h.key(KeyCode::Char('D'));
    assert!(h.render(80, 24).contains("multiple shielded addresses"));
    h.key(KeyCode::Char('e'));
    assert!(h.render(80, 24).contains("Sapling account"));
    h.paste(PASS);
    h.key(KeyCode::Enter);
    assert!(!h.render(80, 24).contains("secret-extended-key"));
    h.key(KeyCode::Char('r'));
    for (width, height) in [(80, 24), (112, 32), (64, 24)] {
        let output = Zeroizing::new(h.render(width, height));
        // Ignore the dimmed wallet visible on either side of the panel.
        let mut rows = output
            .lines()
            .skip_while(|line| !line.contains("secret-extended-key"));
        let first = rows.next().expect("visible Sapling key");
        let column = first
            .split_once("secret-extended-key")
            .unwrap()
            .0
            .chars()
            .count();
        let mut cells = Zeroizing::new(String::with_capacity(key.len()));
        for row in std::iter::once(first).chain(rows) {
            cells.extend(
                row.chars()
                    .skip(column)
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-'),
            );
            if cells.len() >= key.len() {
                break;
            }
        }
        assert!(
            cells.as_str() == key.as_str(),
            "incomplete key at {width}x{height}"
        );
    }
    h.key(KeyCode::Char('c'));
    let prompt = h.render(80, 24);
    assert!(prompt.contains("Clipboard managers") && !prompt.contains("secret-extended-key"));
    h.key(KeyCode::Char('n'));
    assert!(!h.render(80, 24).contains("secret-extended-key"));
    h.state.set_privacy_mode(true);
    assert!(h.state.address_details.is_none());
}

#[test]
fn address_selection_changes_cancel_private_actions_and_relocking_redacts() {
    let (mut h, original, key) = wallet(false);
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    let other = wallet.lock().unwrap().generate_new_address(true).unwrap();
    authenticate(&mut h);
    h.key(KeyCode::Char('r'));
    let index = h.state.wallet_selected_address;
    h.state.wallet_addresses[index].address = other;
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());
    h.state.wallet_addresses[index].address = original;
    authenticate(&mut h);
    h.key(KeyCode::Char('r'));
    wallet.lock().unwrap().walletlock().unwrap();
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());
}

#[test]
fn script_addresses_explain_their_own_recovery_without_a_single_key() {
    let mut h = Harness::new("export-recovery");
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::SspMultisig);
    h.state.ssp_vault = Some(paired_ssp_vault());
    h.state.ssp_vault.as_mut().unwrap().flux_address_confirmed = false;
    h.key(KeyCode::Char('D'));
    assert!(h.state.address_details.is_none());
    h.state.ssp_vault.as_mut().unwrap().flux_address_confirmed = true;
    h.state.ssp_vault_error = Some("Unavailable".into());
    h.key(KeyCode::Char('D'));
    assert!(h.state.address_details.is_none());
    h.state.ssp_vault_error = None;
    h.key(KeyCode::Char('D'));
    let details = h.render(80, 24);
    assert!(details.contains("Both signers") && !details.contains("Export private key"));
    h.key(KeyCode::Esc);
    let _ = funded_pq_vaults(&mut h);
    h.key(KeyCode::Char('D'));
    let details = h.render(80, 24);
    assert!(details.contains("preimages") && !details.contains("Export private key"));
    h.state.pq_show_archived = true;
    h.state.pq_vault.as_mut().unwrap().vaults[h.state.pq_selected].archived = true;
    h.render(80, 24);
    assert!(h.state.address_details.is_none());
    h.key(KeyCode::Char('D'));
    assert!(h.state.address_details.is_none());
}

#[test]
fn copying_requires_an_explicit_confirmation_and_uses_only_the_pinned_key() {
    let (mut h, _, key) = wallet(false);
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    let before = wallet.lock().unwrap().unlock_generation();
    h.render(80, 24);
    let btn = h.button_rect(UiButtonAction::WalletOpenDetails);
    h.click(btn.x, btn.y);
    h.render(80, 24);
    let btn = h.button_rect(UiButtonAction::AddressAction(details::Action::Export));
    h.click(btn.x, btn.y);
    h.type_text(PASS);
    h.key(KeyCode::Enter);
    assert_eq!(wallet.lock().unwrap().unlock_generation(), before);
    let mut sent = 0;
    let mut sink = |text: &str| {
        assert!(text == key.as_str());
        sent += 1;
        Ok(())
    };
    let dialog = h.state.address_details.as_ref().unwrap();
    assert!(dialog.copy_confirmed(&mut sink).is_err());
    h.key(KeyCode::Char('c'));
    assert!(!h.render(80, 24).contains(key.as_str()));
    h.key(KeyCode::Char('n'));
    assert!(h
        .state
        .address_details
        .as_ref()
        .unwrap()
        .copy_confirmed(&mut sink)
        .is_err());
    h.key(KeyCode::Char('c'));
    assert!(h
        .state
        .address_details
        .as_ref()
        .unwrap()
        .copy_confirmed(&mut sink)
        .is_err());
    h.render(48, 12);
    assert!(h
        .state
        .address_details
        .as_ref()
        .unwrap()
        .copy_confirmed(&mut sink)
        .is_err());
    assert!(h.render(80, 24).contains("Reveal"));
    h.key(KeyCode::Char('c'));
    assert!(h.render(80, 24).contains("Clipboard managers"));
    h.render(32, 9);
    assert!(h
        .state
        .address_details
        .as_ref()
        .unwrap()
        .copy_confirmed(&mut sink)
        .is_err());
    h.key(KeyCode::Char('c'));
    assert!(h.render(80, 24).contains("Clipboard managers"));
    h.state
        .address_details
        .as_ref()
        .unwrap()
        .copy_confirmed(&mut sink)
        .unwrap();
    assert_eq!(sent, 1);
    h.state.set_screen(Screen::Monitor);
    assert!(h.state.address_details.is_none());
}

#[test]
fn temporary_authorization_expires_even_when_the_wallet_stays_unlocked() {
    let (mut h, _, _) = wallet(false);
    authenticate(&mut h);
    h.key(KeyCode::Char('r'));
    assert!(details::tick(
        &mut h.state,
        Instant::now() + Duration::from_secs(31)
    ));
    assert!(h.state.address_details.is_none());
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .wallet
        .lock()
        .unwrap()
        .require_unlocked_ref()
        .is_ok());
}

#[test]
fn rewrap_or_integrity_alert_cancels_an_existing_export() {
    let (mut h, _, key) = wallet(false);
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    authenticate(&mut h);
    h.key(KeyCode::Char('r'));
    wallet
        .lock()
        .unwrap()
        .walletpassphrasechange(PASS, "new passphrase 48 for export!")
        .unwrap();
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());
    h.key(KeyCode::Char('D'));
    h.key(KeyCode::Char('e'));
    h.paste("new passphrase 48 for export!");
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('r'));
    assert!(h.render(80, 24).contains(key.as_str()));
    wallet.lock().unwrap().set_integrity_alert("test".into());
    assert!(!h.render(80, 24).contains(key.as_str()));
    assert!(h.state.address_details.is_none());
}
