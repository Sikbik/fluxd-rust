use super::*;
use fluxd_primitives::transaction::{FluxnodeDelegates, FluxnodeTx, FluxnodeTxV6};
use UiButtonAction::{
    FluxnodeConfirmStart, FluxnodeRequestClear, FluxnodeToggleDelegate, ModalSubmit,
};

fn fixture(saved_count: u8) -> Harness {
    let mut h = Harness::new("delegate-start");
    h.state.network = Network::Regtest;
    let mut h = h.with_wallet();
    let env = h.wallet_env.as_mut().unwrap();
    crate::fluxnode_manager::start_fixture::seed(
        &env.chainstate,
        &env.store,
        &env.wallet,
        &mut env.chain_params,
        saved_count,
    );
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::FluxNodes);
    h.state.wallet_encrypted = Some(false);
    h.key(KeyCode::Char('r'));
    assert_eq!(h.state.managed_fluxnodes.startable_nodes().count(), 2);
    h
}

fn check_starts(h: &Harness, count: usize, update: Option<&[Vec<u8>]>) {
    let pool = h.wallet_env.as_ref().unwrap().mempool.lock().unwrap();
    assert_eq!(pool.txids().len(), count, "{:?}", h.state.wallet_status);
    for entry in pool.entries() {
        let Some(FluxnodeTx::V6(FluxnodeTxV6::Start(start))) = &entry.tx.fluxnode else {
            panic!("expected a v6 START");
        };
        assert_eq!(start.using_delegates, update.is_some());
        match update {
            None => assert!(start.delegates.is_none()),
            Some(keys) => {
                let delegates = start.delegates.as_ref().unwrap();
                assert_eq!(delegates.kind, FluxnodeDelegates::UPDATE);
                assert_eq!(delegates.delegate_starting_keys, keys);
            }
        }
    }
}

fn click(h: &mut Harness, action: UiButtonAction) {
    let rect = h.button_rect(action);
    h.click(rect.x + 1, rect.y);
}

#[test]
fn single_and_batch_keep_delegates_when_empty_or_unchecked() {
    for saved in [0, 1] {
        let mut h = fixture(saved);
        assert!(h.render(100, 28).contains("On-chain delegates 1"));
        h.key(KeyCode::Char('S'));
        if saved != 0 {
            h.key(KeyCode::Char(' '));
        }
        assert!(h.render(80, 24).contains("Keep 1 on-chain delegate"));
        h.key(KeyCode::Enter);
        check_starts(&h, 1, None);

        h.key(KeyCode::Char('A'));
        if saved != 0 {
            h.render(80, 24);
            click(&mut h, FluxnodeToggleDelegate(0));
        }
        let text = h.render(80, 24);
        assert!(text.contains("All offline nodes (1)"));
        assert!(text.contains("Keep 2 on-chain delegates total"));
        click(&mut h, ModalSubmit);
        check_starts(&h, 2, None);
    }
}

#[test]
fn clearing_delegates_requires_a_separate_confirmation() {
    let mut h = fixture(0);
    h.key(KeyCode::Char('S'));
    h.key(KeyCode::Char('Y'));
    check_starts(&h, 0, None);
    h.key(KeyCode::Char('C'));
    h.key(KeyCode::Char('Y'));
    check_starts(&h, 0, None);
    assert!(h.render(80, 24).contains("Clear 1 on-chain delegate"));
    h.key(KeyCode::Enter);
    h.action(ModalSubmit);
    check_starts(&h, 0, None);
    h.key(KeyCode::Esc);
    assert!(h.state.wallet_modal.is_none());

    h.key(KeyCode::Char('A'));
    let text = h.render(48, 12);
    assert!(text.contains("Keep 3 on-chain delegates total"));
    let request = h.button_rect(FluxnodeRequestClear);
    click(&mut h, FluxnodeRequestClear);
    let text = h.render(48, 12);
    assert!(text.contains("Clear 3 on-chain delegates total"));
    assert!(text.contains("All current delegates will lose access"));
    assert!(request.right() <= h.button_rect(FluxnodeConfirmStart).x);
    h.key(KeyCode::Enter);
    check_starts(&h, 0, None);
    click(&mut h, FluxnodeConfirmStart);
    check_starts(&h, 2, Some(&[]));
}

#[test]
fn preselected_delegates_show_full_replacement_and_require_review() {
    let mut h = fixture(4);
    let local = crate::ssp::hex_decode(&h.state.managed_fluxnodes.delegates[0].pubkey_hex).unwrap();
    h.key(KeyCode::Char('A'));
    let compact = h.render(48, 12);
    assert!(compact.contains("Replace 3 on-chain delegates total"));
    assert!(compact.contains("4 local keys selected per node"));
    assert!(compact.contains("[✓] Local-4"));
    let review = h.button_rect(ModalSubmit);
    h.key(KeyCode::Char('C'));
    h.key(KeyCode::Enter);
    h.key(KeyCode::Enter);
    check_starts(&h, 0, None);
    h.render(48, 12);
    assert!(review.right() <= h.button_rect(FluxnodeConfirmStart).x);
    let text = h.render(80, 24);
    assert!(text.contains("Replace delegates and start?"));
    assert!(text.contains("Only the selected keys will have access."));
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('S'));
    for _ in 1..4 {
        h.key(KeyCode::Down);
        h.key(KeyCode::Char(' '));
    }
    let text = h.render(80, 24);
    assert!(text.contains("Replace 1 on-chain delegate"));
    assert!(text.contains("1 local key selected"));
    click(&mut h, ModalSubmit);
    check_starts(&h, 0, None);
    h.render(80, 24);
    h.key(KeyCode::Char('Y'));
    check_starts(&h, 1, Some(&[local]));
}

#[test]
fn changed_start_all_targets_invalidate_delegate_confirmation() {
    let mut h = fixture(0);
    // Simulate a second collateral becoming eligible during the confirmation.
    h.state.managed_fluxnodes.nodes[1].can_start = false;
    h.key(KeyCode::Char('A'));
    h.key(KeyCode::Char('C'));
    assert!(h.render(80, 24).contains("Clear 1 on-chain delegate total"));
    h.key(KeyCode::Char('Y'));
    check_starts(&h, 0, None);
    assert!(h.state.wallet_modal.is_none());
    assert_eq!(h.state.managed_fluxnodes.startable_nodes().count(), 2);
}

#[test]
fn inactive_delegates_offer_neither_clear_nor_replacement() {
    use fluxd_consensus::upgrades::UpgradeIndex;
    for upgrade in [UpgradeIndex::Pon, UpgradeIndex::P2ShNodes] {
        let mut h = fixture(1);
        let params = &mut h.wallet_env.as_mut().unwrap().chain_params;
        params.consensus.upgrades[upgrade.as_usize()].activation_height = 200;
        h.key(KeyCode::Char('r'));
        h.key(KeyCode::Char('A'));
        h.key(KeyCode::Char('C'));
        let text = h.render(80, 24);
        assert!(text.contains("Keep 3 on-chain delegates total"));
        assert!(text.contains("Updates require active PoN and P2SH."));
        assert!(!h.state.hit.buttons.iter().any(|button| matches!(
            button.action,
            FluxnodeRequestClear | FluxnodeConfirmStart | FluxnodeToggleDelegate(_)
        )));
    }
}

#[test]
fn ssp_setup_requires_a_choice_and_preserves_the_sealed_key_on_rename() {
    use crate::fluxnode_manager::FluxnodeManagerStore;
    let mut h = Harness::new("ssp-setup-key").with_wallet();
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    {
        let mut w = wallet.lock().unwrap();
        w.encryptwallet("temporary setup test").unwrap();
        w.walletpassphrase("temporary setup test", 600).unwrap();
        h.state.wallet_unlocked_until = Some(w.unlocked_until());
    }
    h.state.wallet_encrypted = Some(true);
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::FluxNodes);
    let open = |h: &mut Harness, name: &str, saved: bool| {
        h.state.wallet_modal = Some(WalletModal::FluxnodeSetup);
        let form = &mut h.state.fluxnode_setup_form;
        form.name = name.into();
        form.txid = "55".repeat(32);
        form.vout = 0;
        form.is_ssp = true;
        form.has_existing_custom_key = saved;
    };
    open(&mut h, "My SSP", false);
    h.key(KeyCode::Enter);
    assert_eq!(h.state.wallet_modal, Some(WalletModal::FluxnodeSetup));
    assert!(h
        .state
        .toasts
        .back()
        .unwrap()
        .text
        .contains("Choose an SSP"));
    assert!(!FluxnodeManagerStore::path_for(&h.data_dir).exists());

    h.key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL);
    h.key(KeyCode::Enter);
    assert_eq!(h.state.wallet_modal, None);
    let dir = h.data_dir.clone();
    let read = || {
        let disk = FluxnodeManagerStore::load(&dir).unwrap().unwrap();
        assert!(disk.is_sealed());
        assert_eq!(disk.nodes.len(), 1);
        assert!(disk.nodes[0]
            .custom_node_wif
            .as_ref()
            .unwrap()
            .starts_with("enc:v1:"));
        FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet.lock().unwrap()).unwrap()
    };
    let original = read();
    assert!(original.nodes[0].is_ssp);
    assert!(original.nodes[0].custom_node_wif.is_some());
    open(&mut h, "Renamed", true);
    h.key(KeyCode::Enter);
    assert_eq!(h.state.wallet_modal, None);
    let edited = read();
    assert_eq!(edited.nodes[0].name, "Renamed");
    assert!(original.nodes[0].custom_node_wif == edited.nodes[0].custom_node_wif);
}
