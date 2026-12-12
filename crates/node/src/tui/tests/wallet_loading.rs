use super::super::wallet_refresh::WalletRefresh;
use super::*;
use fluxd_chainstate::{
    index::{ChainIndex, HeaderEntry},
    utxo::{UtxoEntry, UtxoSet},
};
use fluxd_storage::{KeyValueStore, WriteBatch};

fn fixture() -> (Harness, TuiInit, String) {
    let mut h = Harness::new("wallet-refresh").with_wallet();
    let rt = h.wallet_env.as_ref().unwrap().to_tui_init();
    let address = rt
        .wallet
        .lock()
        .unwrap()
        .generate_new_address(true)
        .unwrap();
    h.state.set_screen(Screen::Wallet);
    h.state.wallet_force_refresh = false;
    (h, rt, address)
}

fn fund(rt: &TuiInit, address: &str) {
    let coins = UtxoSet::new(Arc::clone(&rt.store));
    let mut batch = WriteBatch::new();
    coins.put(
        &mut batch,
        &OutPoint {
            hash: [18; 32],
            index: 1,
        },
        &UtxoEntry {
            height: 0,
            value: 123456789,
            is_coinbase: false,
            tx_version: Some(1),
            script_pubkey: address_to_script_pubkey(address, Network::Mainnet).unwrap(),
        },
    );
    rt.store.write_batch(&batch).unwrap();
}

fn set_tip(rt: &TuiInit, hash: Hash256) {
    let index = ChainIndex::new(Arc::clone(&rt.store));
    let mut batch = WriteBatch::new();
    index.put_header(
        &mut batch,
        &hash,
        &HeaderEntry {
            prev_hash: [0; 32],
            skip_hash: [0; 32],
            height: 0,
            time: 1,
            bits: 1,
            chainwork: [0; 32],
            status: 0,
        },
    );
    index.set_best_block(&mut batch, &hash);
    rt.store.write_batch(&batch).unwrap();
}

fn finish(worker: &mut WalletRefresh, h: &mut Harness, rt: &TuiInit) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.pending() {
        worker.poll(&mut h.state, &rt.chainstate, &rt.wallet);
        assert!(
            Instant::now() < deadline,
            "wallet balance check did not finish"
        );
        std::thread::yield_now();
    }
}

#[test]
fn addresses_qr_and_history_are_usable_while_the_balance_check_is_blocked() {
    let (mut h, rt, address) = fixture();
    fund(&rt, &address);
    rt.wallet.lock().unwrap().record_txids([[42; 32]]).unwrap();
    let mut worker = WalletRefresh::default();
    // Hold a lock needed only by the balance worker. No timing assumptions.
    let blocked = rt.mempool.lock().unwrap();
    worker.start(&mut h.state, &rt);
    assert!(worker.pending());
    assert!(rt.wallet.try_lock().is_ok());
    assert!(!worker.poll(&mut h.state, &rt.chainstate, &rt.wallet));
    let output = h.render(152, 40);
    assert!(output.contains(&address));
    assert!(output.contains("Checking..."));
    assert!(!output.contains("0.00000000"));
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, address);
    assert_eq!(h.state.wallet_recent_txs[0].txid, [42; 32]);
    h.state.set_privacy_mode(true);
    assert!(!h.render(152, 40).contains(&address));
    h.state.set_privacy_mode(false);
    h.state.toggle_wallet_coin_control();
    assert!(h.render(152, 40).contains("Checking wallet balances"));
    // Repeat requests coalesce without starting another read.
    let references = Arc::strong_count(&rt.chainstate);
    worker.start(&mut h.state, &rt);
    assert_eq!(Arc::strong_count(&rt.chainstate), references);
    drop(blocked);
    finish(&mut worker, &mut h, &rt);
    assert_eq!(h.state.wallet_detail_error, None);
    assert_eq!(
        h.state.wallet_transparent.as_ref().unwrap().confirmed,
        123456789
    );
    assert_eq!(h.state.wallet_utxos.len(), 1);
    assert_eq!(h.state.wallet_utxo_health.spendable_balance_zat, 123456789);
    assert_eq!(h.state.wallet_recent_txs.len(), 2);
    h.state.toggle_wallet_coin_control();
    assert!(h.render(152, 40).contains("1.23456789"));
    worker.start(&mut h.state, &rt);
    assert!(h.render(152, 40).contains("1.23456789"));
    finish(&mut worker, &mut h, &rt);
}

#[test]
fn address_created_during_scan_is_shown_before_an_old_result_is_discarded() {
    let (mut h, rt, address) = fixture();
    fund(&rt, &address);
    let mut worker = WalletRefresh::default();
    worker.start(&mut h.state, &rt);
    let new = rt
        .wallet
        .lock()
        .unwrap()
        .generate_new_address(true)
        .unwrap();
    h.state.wallet_select_after_refresh = Some(new.clone());
    worker.start(&mut h.state, &rt);
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, new);
    finish(&mut worker, &mut h, &rt);
    assert!(h.state.wallet_force_refresh);
    assert!(h.state.wallet_transparent.is_none());
    assert_eq!(rt.wallet.lock().unwrap().tx_count(), 0);
    worker.start(&mut h.state, &rt);
    finish(&mut worker, &mut h, &rt);
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, new);
    assert_eq!(
        h.state.wallet_transparent.as_ref().unwrap().confirmed,
        123456789
    );
}

#[test]
fn equal_height_reorg_cannot_publish_old_coins_or_write_history() {
    let (mut h, rt, address) = fixture();
    fund(&rt, &address);
    set_tip(&rt, [2; 32]);
    let mut worker = WalletRefresh::default();
    worker.start(&mut h.state, &rt);
    // Wait for the worker to release its store reference before swapping the tip.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !worker.finished() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    set_tip(&rt, [3; 32]);
    finish(&mut worker, &mut h, &rt);
    assert!(h.state.wallet_force_refresh);
    assert!(h.state.wallet_utxos.is_empty());
    assert_eq!(rt.wallet.lock().unwrap().tx_count(), 0);
}

#[test]
fn switching_away_does_not_publish_or_launch_hidden_wallet_scans() {
    let (mut h, rt, address) = fixture();
    fund(&rt, &address);
    let mut worker = WalletRefresh::default();
    worker.start(&mut h.state, &rt);
    h.state.set_screen(Screen::Monitor);
    finish(&mut worker, &mut h, &rt);
    assert!(h.state.wallet_transparent.is_none());
    assert_eq!(rt.wallet.lock().unwrap().tx_count(), 0);
    h.state.set_screen(Screen::Wallet);
    for mode in [
        WalletMode::FluxNodes,
        WalletMode::PqVault,
        WalletMode::SspMultisig,
    ] {
        h.state.wallet_force_refresh = false;
        h.state.set_wallet_mode(mode);
        assert!(h.state.wallet_force_refresh);
        worker.start(&mut h.state, &rt);
        assert!(!worker.pending());
    }
    assert!(h
        .state
        .fusion_addresses
        .rows
        .iter()
        .any(|row| row.address == address));
}

#[test]
fn failed_balance_scan_leaves_receive_address_but_no_spendable_total() {
    let (mut h, rt, address) = fixture();
    rt.store
        .put(fluxd_storage::Column::Utxo, &[7; 36], &[])
        .unwrap();
    let mut worker = WalletRefresh::default();
    worker.start(&mut h.state, &rt);
    finish(&mut worker, &mut h, &rt);
    assert!(h.state.wallet_detail_error.is_some());
    assert!(h.state.wallet_transparent.is_none());
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, address);
    assert!(!h.render(152, 40).contains("0.00000000"));
}

#[test]
fn reordering_wallet_rows_keeps_the_selected_receive_address() {
    let (mut h, rt, address) = fixture();
    let other = rt
        .wallet
        .lock()
        .unwrap()
        .generate_new_address(true)
        .unwrap();
    h.state.wallet_select_after_refresh = Some(address.clone());
    let mut worker = WalletRefresh::default();
    worker.start(&mut h.state, &rt);
    let mut updated = h.state.wallet_addresses.clone();
    updated.reverse();
    h.state.update_wallet_addresses(updated);
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, address);
    h.state.wallet_select_after_refresh = Some(other.clone());
    worker.start(&mut h.state, &rt);
    assert_eq!(h.state.active_wallet_qr_payload().unwrap().1, other);
    finish(&mut worker, &mut h, &rt);
}
