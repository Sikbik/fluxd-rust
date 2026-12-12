//! Show local wallet information on entry. Only a single read-only balance
//! job may run at a time, even when switching tabs or changing addresses.
use super::*;
use crate::coin_control::CoinControlStore;
use std::thread::{self, JoinHandle};

/// Keep wallet keys and history writes on the UI side of the lookup. The
/// worker only needs read-only inputs and never holds the wallet mutex.
struct BalanceRequest {
    revision: u64,
    scripts: Vec<Vec<u8>>,
    watch_script_set: HashSet<Vec<u8>>,
    wallet_network: Network,
    sapling_notes: Vec<SaplingNoteSummary>,
    coin_control: CoinControlStore,
}

struct WalletDetails {
    revision: u64,
    tip: Option<Hash256>,
    transparent_owned: WalletBalanceBucket,
    transparent_watchonly: WalletBalanceBucket,
    sapling_spendable: i64,
    sapling_watchonly: i64,
    balances_by_script: BTreeMap<Vec<u8>, WalletBalanceBucket>,
    utxos: Vec<WalletUtxoDisplayRow>,
    auto_lock_collaterals: bool,
    utxo_health: UtxoHealthReport,
}

#[derive(Default)]
pub(super) struct WalletRefresh {
    preview_revision: Option<u64>,
    pending: Option<JoinHandle<Result<WalletDetails, String>>>,
    // In basic mode a change/watch row may be hidden until it has funds.
    // Remember the fallback row too, so we never override a user's later move.
    deferred_selection: Option<(String, Option<String>)>,
}

impl Drop for WalletRefresh {
    fn drop(&mut self) {
        // Release the chainstate before the TUI shuts down. No lock or
        // response channel is held while waiting for the last read to finish.
        if let Some(job) = self.pending.take() {
            let _ = job.join();
        }
    }
}

impl WalletRefresh {
    fn preview(&mut self, state: &mut TuiState, mut rows: Vec<WalletAddressRow>) {
        let selected = |state: &TuiState| {
            state
                .wallet_addresses
                .get(state.wallet_selected_address)
                .map(|row| row.address.clone())
        };
        let previous = selected(state);
        let requested = state
            .wallet_select_after_refresh
            .clone()
            .or_else(|| {
                self.deferred_selection
                    .take()
                    .filter(|(_, fallback)| *fallback == previous)
                    .map(|(target, _)| target)
            })
            .or(previous);
        // Preserve the last checked view across label changes, lock updates
        // and scan-height changes. Never reuse it for a different address set.
        if rows.len() == state.wallet_addresses.len()
            && rows
                .iter()
                .zip(&state.wallet_addresses)
                .all(|(a, b)| a.address == b.address && a.kind == b.kind)
        {
            for (new, old) in rows.iter_mut().zip(&state.wallet_addresses) {
                new.transparent_balance = old.transparent_balance.clone();
            }
            state.wallet_balances_stale = state.wallet_transparent.is_some();
        } else {
            state.clear_wallet_balances();
        }
        state.update_wallet_addresses(rows);
        let fallback = selected(state);
        self.deferred_selection = requested
            .filter(|target| Some(target) != fallback.as_ref())
            .map(|target| (target, fallback));
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn finished(&self) -> bool {
        self.pending.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub(super) fn start(&mut self, state: &mut TuiState, runtime: &TuiInit) {
        if let Err(err) = self.prepare(state, &runtime.wallet).and_then(|request| {
            if let Some(request) = request {
                state.wallet_pending_ops = crate::rpc::tui_async_ops_snapshot(WALLET_PENDING_OPS);
                let chainstate = Arc::clone(&runtime.chainstate);
                let mempool = Arc::clone(&runtime.mempool);
                self.pending = Some(
                    thread::Builder::new()
                        .name("wallet-balances".into())
                        .spawn(move || scan(&chainstate, &mempool, request))
                        .map_err(|err| format!("Could not check wallet balances. {err}"))?,
                );
            }
            Ok(())
        }) {
            state.clear_wallet_balances();
            state.wallet_detail_error = Some(err);
        }
    }

    fn prepare(
        &mut self,
        state: &mut TuiState,
        wallet: &Mutex<Wallet>,
    ) -> Result<Option<BalanceRequest>, String> {
        let guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        let revision = guard.revision();
        let changed =
            self.preview_revision != Some(revision) || state.wallet_select_after_refresh.is_some();
        let scan_needed = state.wallet_mode == WalletMode::Standard && !self.pending();
        if !changed && !scan_needed {
            return Ok(None);
        }
        let scripts = guard
            .all_script_pubkeys_including_watchonly()
            .map_err(|err| err.to_string())?;
        let mut watch_scripts = HashSet::new();
        for script in &scripts {
            if guard.script_pubkey_is_watchonly(script) {
                watch_scripts.insert(script.clone());
            }
        }

        let wallet_network = guard.network();
        if changed {
            let rows = address_rows(&guard, &watch_scripts)?;
            self.preview(state, rows);
            state.wallet_sapling_scan_height = Some(guard.sapling_scan_height());
            state.wallet_sapling_note_count = Some(guard.sapling_note_count());
            update_history(state, &guard);
            self.preview_revision = Some(revision);
        }
        // Address creation/import can finish before the original scan. Show
        // the change right away, then let poll discard the old result.
        if !scan_needed {
            return Ok(None);
        }
        let mut sapling_notes = Vec::new();
        if guard.has_sapling_keys() {
            for note in guard.sapling_note_map().values() {
                let is_mine = guard
                    .sapling_address_is_mine(&note.address)
                    .map_err(|err| err.to_string())?;
                let ownership = if is_mine {
                    Some(SaplingNoteOwnership::Spendable)
                } else if guard
                    .sapling_address_is_watchonly(&note.address)
                    .map_err(|err| err.to_string())?
                {
                    Some(SaplingNoteOwnership::WatchOnly)
                } else {
                    None
                };
                let Some(ownership) = ownership else {
                    continue;
                };
                sapling_notes.push(SaplingNoteSummary {
                    ownership,
                    value: note.value,
                    height: note.height,
                    nullifier: note.nullifier,
                });
            }
        }

        Ok(Some(BalanceRequest {
            revision,
            scripts,
            watch_script_set: watch_scripts,
            wallet_network,
            sapling_notes,
            coin_control: guard.coin_control().clone(),
        }))
    }

    pub(super) fn poll(
        &mut self,
        state: &mut TuiState,
        chainstate: &ChainState<Store>,
        wallet: &Mutex<Wallet>,
    ) -> bool {
        if !self.finished() {
            return false;
        }
        let job = self.pending.take().expect("finished job");
        let result = job
            .join()
            .unwrap_or_else(|_| Err("Wallet balance check stopped".into()));
        if state.screen != Screen::Wallet || state.wallet_mode != WalletMode::Standard {
            return false;
        }
        if let Err(err) =
            result.and_then(|details| self.publish(state, chainstate, wallet, details))
        {
            state.clear_wallet_balances();
            state.wallet_detail_error = Some(err);
        }
        true
    }

    fn publish(
        &mut self,
        state: &mut TuiState,
        chainstate: &ChainState<Store>,
        wallet: &Mutex<Wallet>,
        details: WalletDetails,
    ) -> Result<(), String> {
        let tip = chainstate
            .best_block()
            .map_err(|e| e.to_string())?
            .map(|t| t.hash);
        let mut guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        if details.revision != guard.revision() || details.tip != tip {
            // Never record transactions from a superseded wallet or branch.
            // Refresh local edits promptly. A moving chain can change on
            // every read during sync, so pace tip retries on the usual timer.
            state.wallet_balances_stale = state.wallet_transparent.is_some();
            state.wallet_force_refresh |= details.tip == tip;
            return Ok(());
        }
        let mut history_warning = None;
        if !details.utxos.is_empty() {
            let txids = details
                .utxos
                .iter()
                .map(|u| u.outpoint.hash)
                .collect::<HashSet<_>>();
            match guard.record_txids(txids) {
                Ok(0) => {}
                Ok(_) => {
                    update_history(state, &guard);
                    self.preview_revision = Some(guard.revision());
                }
                Err(_) => {
                    history_warning =
                        Some("Could not save transaction history. Will retry on refresh.".into())
                }
            }
        }
        drop(guard);
        for row in &mut state.wallet_addresses {
            if row.kind.is_transparent() {
                row.transparent_balance = address_to_script_pubkey(&row.address, state.network)
                    .ok()
                    .and_then(|script| details.balances_by_script.get(&script).cloned());
            }
        }
        if let Some((target, fallback)) = self.deferred_selection.take() {
            let current = state.wallet_addresses.get(state.wallet_selected_address);
            if current.map(|r| &r.address) == fallback.as_ref() {
                if let Some(index) = state
                    .wallet_addresses
                    .iter()
                    .position(|r| r.address == target)
                {
                    state.wallet_selected_address = index;
                }
            }
        }
        state.wallet_clamp_selection();
        state.wallet_transparent = Some(details.transparent_owned);
        state.wallet_transparent_watchonly = Some(details.transparent_watchonly);
        state.wallet_sapling_spendable = Some(details.sapling_spendable);
        state.wallet_sapling_watchonly = Some(details.sapling_watchonly);
        state.wallet_utxos = details.utxos;
        state.wallet_auto_lock_collaterals = details.auto_lock_collaterals;
        state.wallet_utxo_health = details.utxo_health;
        state.wallet_utxo_move_selection(0);
        let valid_keys: BTreeSet<OutPointKey> = state
            .wallet_utxos
            .iter()
            .filter(|row| {
                row.lock_reason.is_none()
                    && row.spendable_keys
                    && (!row.is_coinbase || row.confirmations >= COINBASE_MATURITY)
            })
            .map(|row| OutPointKey::from_outpoint(&row.outpoint))
            .collect();
        state
            .wallet_selected_inputs
            .retain(|key| valid_keys.contains(key));

        state.wallet_detail_error = history_warning;
        state.wallet_balances_stale = false;
        Ok(())
    }
}

impl TuiState {
    fn clear_wallet_balances(&mut self) {
        self.wallet_balances_stale = false;
        self.wallet_transparent = None;
        self.wallet_transparent_watchonly = None;
        self.wallet_sapling_spendable = None;
        self.wallet_sapling_watchonly = None;
        for row in &mut self.wallet_addresses {
            row.transparent_balance = None;
        }
        self.wallet_utxos.clear();
        self.wallet_utxo_health = UtxoHealthReport::default();
    }
}

fn update_history(state: &mut TuiState, guard: &Wallet) {
    state.wallet_recent_txs = guard
        .recent_transactions(WALLET_RECENT_TXS)
        .into_iter()
        .map(|(txid, received_at)| WalletTxRow { txid, received_at })
        .collect();
    state.wallet_tx_move_selection(0);
}

fn address_rows(
    guard: &Wallet,
    watch_scripts: &HashSet<Vec<u8>>,
) -> Result<Vec<WalletAddressRow>, String> {
    let wallet_network = guard.network();
    let mut addresses = Vec::new();
    let transparent = guard
        .transparent_address_infos()
        .map_err(|err| err.to_string())?;
    for TransparentAddressInfo {
        address,
        label,
        is_change,
        is_imported,
    } in transparent
    {
        addresses.push(WalletAddressRow {
            kind: if is_change {
                WalletAddressKind::TransparentChange
            } else if is_imported {
                WalletAddressKind::TransparentImported
            } else {
                WalletAddressKind::TransparentReceive
            },
            address,
            label,
            transparent_balance: None,
        });
    }
    for script_pubkey in watch_scripts {
        let Some(address) = script_pubkey_to_address(script_pubkey, wallet_network) else {
            continue;
        };
        let label = guard
            .label_for_script_pubkey(script_pubkey)
            .map(str::to_owned)
            .filter(|value| !value.is_empty());
        addresses.push(WalletAddressRow {
            kind: WalletAddressKind::TransparentWatch,
            address,
            label,
            transparent_balance: None,
        });
    }
    let sapling = guard
        .sapling_address_infos()
        .map_err(|err| err.to_string())?;
    for SaplingAddressInfo {
        address,
        is_watchonly,
        is_imported,
    } in sapling
    {
        addresses.push(WalletAddressRow {
            kind: if is_watchonly {
                WalletAddressKind::SaplingWatch
            } else if is_imported {
                WalletAddressKind::SaplingImported
            } else {
                WalletAddressKind::Sapling
            },
            address,
            label: None,
            transparent_balance: None,
        });
    }
    addresses.sort_by(|a, b| {
        wallet_address_kind_sort_key(a.kind)
            .cmp(&wallet_address_kind_sort_key(b.kind))
            .then_with(|| a.address.cmp(&b.address))
    });

    Ok(addresses)
}

fn scan(
    chainstate: &ChainState<Store>,
    mempool: &Mutex<Mempool>,
    request: BalanceRequest,
) -> Result<WalletDetails, String> {
    let BalanceRequest {
        revision,
        scripts,
        watch_script_set,
        wallet_network,
        sapling_notes,
        coin_control,
    } = request;
    let tip = chainstate.best_block().map_err(|err| err.to_string())?;
    let best_height = tip.as_ref().map_or(0, |t| t.height);
    let utxos = if scripts.is_empty() {
        Vec::new()
    } else {
        crate::rpc::collect_wallet_utxos(chainstate, mempool, &scripts, true)
            .map_err(|e| e.message().to_string())?
    };
    let mut owned = WalletBalanceBucket::default();
    let mut watch = WalletBalanceBucket::default();
    let mut balances_by_script: BTreeMap<Vec<u8>, WalletBalanceBucket> = BTreeMap::new();
    for utxo in &utxos {
        let bucket = if watch_script_set.contains(&utxo.script_pubkey) {
            &mut watch
        } else {
            &mut owned
        };
        let per_script_bucket = balances_by_script
            .entry(utxo.script_pubkey.clone())
            .or_default();

        if utxo.confirmations == 0 {
            bucket.unconfirmed = bucket
                .unconfirmed
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            per_script_bucket.unconfirmed = per_script_bucket
                .unconfirmed
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            continue;
        }
        if utxo.is_coinbase && utxo.confirmations < COINBASE_MATURITY {
            bucket.immature = bucket
                .immature
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            per_script_bucket.immature = per_script_bucket
                .immature
                .checked_add(utxo.value)
                .ok_or_else(|| "wallet balance overflow".to_string())?;
            continue;
        }
        bucket.confirmed = bucket
            .confirmed
            .checked_add(utxo.value)
            .ok_or_else(|| "wallet balance overflow".to_string())?;
        per_script_bucket.confirmed = per_script_bucket
            .confirmed
            .checked_add(utxo.value)
            .ok_or_else(|| "wallet balance overflow".to_string())?;
    }

    let mut sapling_spendable = 0i64;
    let mut sapling_watchonly = 0i64;
    let mut chain_spend_status: Vec<(SaplingNoteSummary, bool)> =
        Vec::with_capacity(sapling_notes.len());
    for note in sapling_notes {
        let confirmations = best_height.saturating_sub(note.height).saturating_add(1);
        if confirmations < 1 {
            continue;
        }
        let spent = chainstate
            .sapling_nullifier_spent(&note.nullifier)
            .map_err(|err| err.to_string())?;
        chain_spend_status.push((note, spent));
    }
    let mempool_guard = mempool
        .lock()
        .map_err(|_| "mempool lock poisoned".to_string())?;
    for (note, spent_in_chain) in chain_spend_status {
        if spent_in_chain {
            continue;
        }
        if mempool_guard
            .sapling_nullifier_spender(&note.nullifier)
            .is_some()
        {
            continue;
        }
        match note.ownership {
            SaplingNoteOwnership::Spendable => {
                sapling_spendable = sapling_spendable
                    .checked_add(note.value)
                    .ok_or_else(|| "wallet balance overflow".to_string())?;
            }
            SaplingNoteOwnership::WatchOnly => {
                sapling_watchonly = sapling_watchonly
                    .checked_add(note.value)
                    .ok_or_else(|| "wallet balance overflow".to_string())?;
            }
        }
    }

    drop(mempool_guard);

    let mut cc_utxos = Vec::with_capacity(utxos.len());
    let mut display_utxos = Vec::with_capacity(utxos.len());
    for utxo in &utxos {
        let spendable_keys = !watch_script_set.contains(&utxo.script_pubkey);
        let active_fluxnode: Option<ActiveFluxNodeInfo> =
            lookup_active_fluxnode(chainstate, &utxo.outpoint).map_err(|err| err.to_string())?;
        let collateral_kind = classify_collateral(utxo.value, active_fluxnode);
        let lock_reason =
            coin_control.is_locked_with_info(&utxo.outpoint, utxo.value, |_| active_fluxnode);
        let address = script_pubkey_to_address(&utxo.script_pubkey, wallet_network)
            .unwrap_or_else(|| "unknown".to_string());
        cc_utxos.push(CoinControlUtxo {
            outpoint: utxo.outpoint.clone(),
            value: utxo.value,
            confirmations: utxo.confirmations,
            is_coinbase: utxo.is_coinbase,
            address: Some(address.clone()),
            spendable_keys,
            active_fluxnode,
        });
        display_utxos.push(WalletUtxoDisplayRow {
            outpoint: utxo.outpoint.clone(),
            address,
            value_zat: utxo.value,
            confirmations: utxo.confirmations,
            is_coinbase: utxo.is_coinbase,
            spendable_keys,
            collateral_kind,
            lock_reason,
        });
    }
    display_utxos.sort_by(|a, b| {
        b.collateral_kind
            .is_some()
            .cmp(&a.collateral_kind.is_some())
            .then_with(|| b.lock_reason.is_some().cmp(&a.lock_reason.is_some()))
            .then_with(|| b.value_zat.cmp(&a.value_zat))
            .then_with(|| a.outpoint.hash.cmp(&b.outpoint.hash))
            .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
    });
    let utxo_health = coin_control.analyze_fragmentation(&cc_utxos);

    Ok(WalletDetails {
        revision,
        tip: tip.map(|t| t.hash),
        transparent_owned: owned,
        transparent_watchonly: watch,
        sapling_spendable,
        sapling_watchonly,
        balances_by_script,
        utxos: display_utxos,
        auto_lock_collaterals: coin_control.auto_lock_collaterals,
        utxo_health,
    })
}
