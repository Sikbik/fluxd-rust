use super::*;
use crate::fluxnode_manager::FluxnodeOwnershipKind as Owner;

fn wallet_with_ssp() -> (Harness, String, String, String) {
    let mut h = Harness::new("fusion-receive").with_wallet();
    let vault = paired_ssp_vault();
    let ssp = vault
        .derive_flux_receive_addresses(Network::Mainnet)
        .unwrap();
    let env = h.wallet_env.as_ref().unwrap();
    let standard = env
        .wallet
        .lock()
        .unwrap()
        .generate_new_address(true)
        .unwrap();
    {
        let _ssp = crate::ssp::ssp_vault_lock().lock().unwrap();
        vault
            .save_with_wallet(&h.data_dir, &env.wallet.lock().unwrap())
            .unwrap();
    }
    wallet_refresh::WalletRefresh::default().start(&mut h.state, &env.to_tui_init());
    assert_eq!(h.state.wallet_detail_error, None);
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::FluxNodes);
    h.key(KeyCode::Char('r'));
    (
        h,
        standard,
        ssp[0].address.clone(),
        vault.external_flux_id().unwrap(),
    )
}

#[test]
fn fusion_can_choose_a_paired_ssp_receive_address_without_collateral() {
    let (mut h, standard, ssp, flux_id) = wallet_with_ssp();
    assert!(h.state.managed_fluxnodes.claimable_addresses.is_empty());
    assert!(h.render(80, 24).contains(&standard));
    assert_eq!(h.state.fusion_check_target(), Ok((standard.clone(), None)));
    h.key(KeyCode::Char('n'));
    let (address, _, is_ssp) = h.state.active_fusion_pa_address().unwrap();
    assert_eq!(address, ssp);
    assert!(is_ssp && address.starts_with("t3"));
    assert_eq!(
        h.state.fusion_check_target(),
        Ok((ssp.clone(), Some(flux_id)))
    );
    assert!(h.render(80, 24).contains(&address));
    h.key(KeyCode::Char('r'));
    assert_eq!(h.state.active_fusion_pa_address().unwrap().0, ssp);
    h.key(KeyCode::Char('C'));
    assert_eq!(h.state.wallet_modal, None);
    assert!(!h.state.fusion_pa_inflight);

    // Browsing via the visible address line and confirming with the mouse are local.
    let text = h.render(80, 24);
    let line = text.lines().position(|s| s.contains(&ssp)).unwrap();
    h.click(40, line as u16);
    assert_eq!(h.state.wallet_modal, Some(WalletModal::FusionAddress));
    let list = h.render(80, 24);
    assert!(list.contains("SSP 2-of-2 (t3)") && list.contains(&standard));
    assert!(!h
        .state
        .hit
        .buttons
        .iter()
        .any(|b| b.action == UiButtonAction::FluxnodeCheckPa));
    let rect = h.button_rect(UiButtonAction::FusionSelectAddress(0));
    h.click(rect.x + 3, rect.y);
    assert_eq!(h.state.wallet_modal, None);
    assert_eq!(h.state.fusion_check_target(), Ok((standard, None)));
    assert!(!h.state.fusion_pa_inflight);
}

#[test]
fn fusion_follows_node_owners_and_preserves_manual_choice_on_reorder() {
    use fluxd_storage::KeyValueStore;
    let (mut h, standard, ssp, flux_id) = wallet_with_ssp();
    let env = h.wallet_env.as_ref().unwrap();
    let mut batch = fluxd_storage::WriteBatch::new();
    for (id, owner) in [(1, &standard), (2, &ssp), (3, &ssp)] {
        let op = OutPoint {
            hash: [id; 32],
            index: 0,
        };
        let script_pubkey = address_to_script_pubkey(owner, Network::Mainnet).unwrap();
        batch.put(
            fluxd_storage::Column::AddressOutpoint,
            fluxd_chainstate::address_index::address_outpoint_key(&script_pubkey, &op).unwrap(),
            [],
        );
        batch.put(
            fluxd_storage::Column::Utxo,
            fluxd_chainstate::utxo::OutPointKey::new(&op).as_bytes(),
            fluxd_chainstate::utxo::UtxoEntry {
                value: crate::coin_control::CUMULUS_COLLATERAL_ZAT,
                script_pubkey,
                height: 1,
                tx_version: None,
                is_coinbase: false,
            }
            .encode(),
        );
    }
    env.chainstate.store().write_batch(&batch).unwrap();
    h.key(KeyCode::Char('r'));
    assert_eq!(h.state.managed_fluxnodes.nodes.len(), 3);
    assert_eq!(h.state.fusion_addresses.rows.len(), 2);
    assert_eq!(h.state.fusion_check_target(), Ok((standard.clone(), None)));
    h.state.fusion_last_claim_txid = Some("previous".into());
    h.key(KeyCode::Down);
    assert!(h.state.fusion_last_claim_txid.is_none());
    assert_eq!(
        h.state.fusion_check_target(),
        Ok((ssp.clone(), Some(flux_id)))
    );
    let outpoint = h.state.selected_managed_fluxnode().unwrap().outpoint_str();
    h.key(KeyCode::Char('N'));
    assert!(h.render(80, 24).contains("2 nodes"));
    h.key(KeyCode::Home);
    h.key(KeyCode::Enter);
    let mut snap = h.state.managed_fluxnodes.clone();
    snap.nodes.swap(0, 1);
    snap.claimable_addresses.reverse();
    h.state.update_managed_fluxnodes(snap);
    assert_eq!(
        h.state.selected_managed_fluxnode().unwrap().outpoint_str(),
        outpoint
    );
    assert_eq!(h.state.fusion_check_target(), Ok((standard.clone(), None)));
    h.key(KeyCode::Down);
    assert_eq!(
        h.state.selected_managed_fluxnode().unwrap().address,
        standard
    );
    assert_eq!(h.state.fusion_check_target(), Ok((standard, None)));
    h.key(KeyCode::Down);
    assert_eq!(h.state.selected_managed_fluxnode().unwrap().address, ssp);
    assert_eq!(h.state.active_fusion_pa_address().unwrap().0, ssp);
    assert!(!h.state.fusion_pa_inflight);
}

#[test]
fn fusion_picker_scrolls_masks_labels_and_skips_unconfirmed_and_watch_only() {
    let (mut h, standard, ssp, _) = wallet_with_ssp();
    h.state.ssp_vault.as_mut().unwrap().flux_address_confirmed = false;
    for kind in [
        WalletAddressKind::TransparentWatch,
        WalletAddressKind::TransparentChange,
        WalletAddressKind::Sapling,
    ] {
        h.state.wallet_addresses.push(WalletAddressRow {
            kind,
            address: format!("excluded-{kind:?}"),
            label: None,
            transparent_balance: None,
        });
    }
    h.state.refresh_fusion_addresses();
    assert_eq!(h.state.fusion_addresses.rows.len(), 1);
    let only = h.render(80, 24);
    assert!(only.contains("Choose address (N)") && only.contains("SSP wallet (t3)"));
    h.key(KeyCode::Char('N'));
    let single = h.render(80, 24);
    assert!(single.contains(&standard) && !single.contains(&ssp));
    h.key(KeyCode::Esc);

    for i in 0..24 {
        h.state.wallet_addresses.push(WalletAddressRow {
            kind: WalletAddressKind::TransparentImported,
            address: sample_address(i),
            label: Some("private label".to_owned()),
            transparent_balance: None,
        });
    }
    h.state.refresh_fusion_addresses();
    h.state.set_privacy_mode(true);
    h.key(KeyCode::Char('N'));
    h.key(KeyCode::End);
    let masked = h.render(80, 24);
    assert!(!masked.contains("private label") && !masked.contains(&standard));
    assert!(!masked.contains(&sample_address(23)));
    let last = h.button_rect(UiButtonAction::FusionSelectAddress(24));
    h.mouse(MouseEventKind::ScrollUp, last.x, last.y);
    assert_eq!(h.state.fusion_addresses.cursor, 23);
    h.key(KeyCode::Esc);
    assert_eq!(h.state.fusion_check_target(), Ok((standard, None)));
    h.key(KeyCode::Char('N'));
    h.key(KeyCode::End);
    h.key(KeyCode::Enter);
    assert_eq!(
        h.state.fusion_check_target(),
        Ok((sample_address(23), None))
    );
    h.state.ssp_vault.as_mut().unwrap().flux_address_confirmed = true;
    h.state.refresh_fusion_addresses();
    h.key(KeyCode::Char('N'));
    h.key(KeyCode::Home);
    h.render(80, 24);
    let jump = h.button_rect(UiButtonAction::FusionJumpToSsp);
    h.click(jump.x, jump.y);
    let list = h.render(80, 24);
    assert!(list.contains("SSP 2-of-2 (t3)") && !list.contains(&ssp));
    h.key(KeyCode::Enter);
    assert_eq!(h.state.active_fusion_pa_address().unwrap().0, ssp);
    assert!(!h.state.fusion_pa_inflight);
}

#[test]
fn fusion_works_with_only_ssp_and_closes_when_pairing_is_removed() {
    let (mut h, _, ssp, flux_id) = wallet_with_ssp();
    h.state.wallet_addresses.clear();
    h.state.refresh_fusion_addresses();
    assert_eq!(
        h.state.fusion_check_target(),
        Ok((ssp.clone(), Some(flux_id)))
    );
    let text = h.render(80, 24);
    assert!(text.contains(&ssp) && text.contains("SSP 2-of-2 (t3)"));
    let choose = h.button_rect(UiButtonAction::FusionOpenAddresses);
    h.click(choose.x + 1, choose.y);
    assert_eq!(h.state.wallet_modal, Some(WalletModal::FusionAddress));
    h.state.ssp_vault = None;
    h.state.refresh_fusion_addresses();
    assert!(h.state.wallet_modal.is_none());
    assert!(h.state.active_fusion_pa_address().is_none());
    let text = h.render(80, 24);
    assert!(!text.contains("Check PA (F)") && !text.contains(&ssp));
    h.key(KeyCode::Char('F'));
    assert!(!h.state.fusion_pa_inflight);
}

#[test]
fn fusion_never_attaches_the_wrong_flux_id_or_reuses_a_stale_result() {
    let (mut h, standard, ssp, _) = wallet_with_ssp();
    h.key(KeyCode::Char('n'));
    h.state.fusion_pa_error = Some("previous request".into());
    h.state.wallet_modal = Some(WalletModal::FusionClaim);
    h.key(KeyCode::Char('n'));
    assert_eq!(h.state.wallet_modal, Some(WalletModal::FusionAddress));
    h.key(KeyCode::Home);
    h.key(KeyCode::Enter);
    assert_eq!(h.state.wallet_modal, None);
    assert!(h.state.fusion_pa_error.is_none() && !h.state.fusion_pa_inflight);
    h.state
        .fusion_tx
        .send(FusionAsyncEvent::QuoteFailed {
            address: ssp,
            error: "old result".into(),
        })
        .unwrap();
    drain_fusion_async_events(&mut h.state);
    assert!(h.state.fusion_pa_error.is_none());

    // An inconsistent cached classification must never disclose the paired FluxID.
    h.state.fusion_addresses.rows[0].ownership = Owner::SspMultisig {
        type_index: 0,
        address_index: 0,
    };
    assert!(h.state.fusion_check_target().is_err());
    h.state.fusion_addresses.rows[0].ownership = Owner::StandardP2sh;
    assert_eq!(h.state.fusion_check_target(), Ok((standard, None)));
    h.key(KeyCode::Char('n'));
    h.state.ssp_vault = None;
    assert!(h.state.fusion_check_target().is_err());
    h.state.refresh_fusion_addresses();
    assert_eq!(h.state.fusion_addresses.rows.len(), 1);
}

#[test]
fn fusion_claim_requires_visible_fresh_review_for_selected_address() {
    let (mut h, address, other, _) = wallet_with_ssp();
    h.state.fusion_pa_quote = Some(crate::fusion::FusionPaQuote {
        address: address.clone(),
        total_claim_flux: 1.0,
        total_mining_fees_flux: 0.0,
        total_swap_fees_flux: 0.0,
        total_fee_flux: 0.0,
        total_reward_flux: 1.0,
        total_claim_zat: 100_000_000,
        total_mining_fees_zat: 0,
        total_swap_fees_zat: 0,
        total_fee_zat: 0,
        total_reward_zat: 100_000_000,
        via_tor_or_proxy: false,
    });
    h.key(KeyCode::Char('C'));
    assert_eq!(h.state.wallet_modal, Some(WalletModal::FusionClaim));
    let api = crate::configured_fusion_api_url();
    for (width, height) in [(80, 24), (100, 28)] {
        let screen = h.render(width, height);
        assert!(screen.contains(&address), "{screen}");
        assert!(screen.contains(&api));
        assert!(screen.contains(crate::fusion::SIGNING_NOTICE));
        assert!(fusion_claim::take_review(&mut h.state, &address, &api).is_some());
        assert!(fusion_claim::take_review(&mut h.state, &address, &api).is_none());
    }
    h.render(80, 24);
    assert!(fusion_claim::take_review(&mut h.state, &other, &api).is_none());
    h.render(80, 24);
    assert!(
        fusion_claim::take_review(&mut h.state, &address, "https://different.example").is_none()
    );
    h.render(80, 24);
    h.state.fusion_pa_quote.as_mut().unwrap().total_reward_zat -= 1;
    assert!(fusion_claim::take_review(&mut h.state, &address, &api).is_none());
    h.render(80, 24);
    h.state.set_privacy_mode(true);
    assert!(!h.render(100, 28).contains(&address));
    assert!(fusion_claim::take_review(&mut h.state, &address, &api).is_none());
    h.state.set_privacy_mode(false);
    h.render(80, 24);
    h.render(35, 10);
    assert!(fusion_claim::take_review(&mut h.state, &address, &api).is_none());
}
