//! Shared bookkeeping for single-use hash and timelock vaults. A signature
//! can leave the wallet before its transaction is mined, or never be mined.
use super::*;
use crate::pq_timelock::{
    PqTimelockVaultKind as Kind, PqTimelockVaultStore, TimelockSpendBranch as Branch,
};
use crate::pq_vault::{PqVaultStore, VaultInput, VaultSpend, VaultSpendHint};
use fluxd_storage::KeyValueStore;

mod evidence;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
enum Sidecar {
    Hash,
    Timelock,
}

/// The public fields a scan depends on. Do not hold wallet locks or copies
/// of the key material across mempool, UTXO or block reads.
#[derive(Clone, Eq, PartialEq)]
struct Record {
    address: String,
    redeem_hex: String,
    kind: Option<Kind>,
    archived: bool,
    pending: Option<String>,
    pending_branch: Option<Branch>,
    spent: Option<String>,
    spent_branch: Option<Branch>,
    tracking: VaultSpend,
}

fn visit(
    wallet: &Mutex<Wallet>,
    sidecar: Sidecar,
    mut edit: impl FnMut(&mut Record) -> Result<bool, String>,
) -> Result<bool, String> {
    let _pq = crate::pq_vault::pq_vault_lock()
        .lock()
        .map_err(|_| "pq vault lock poisoned".to_string())?;
    let _ssp = crate::ssp::ssp_vault_lock()
        .lock()
        .map_err(|_| "ssp vault lock poisoned".to_string())?;
    let mut guard = wallet
        .lock()
        .map_err(|_| "wallet lock poisoned".to_string())?;
    let dir = guard.data_dir();
    // Sealed sidecars must retain their exact ciphertext and original MAC
    // even when locked. Only migrate plaintext for an unlocked legacy wallet.
    let migrate =
        guard.is_encrypted() && !guard.sidecars_sealed() && guard.require_unlocked_ref().is_ok();
    let mut changed = false;
    match sidecar {
        Sidecar::Hash => {
            let Some(mut store) = PqVaultStore::load(&dir)? else {
                return Ok(false);
            };
            verify_pq_vault_bookkeeping_write(&mut guard, &store)?;
            for v in &mut store.vaults {
                let mut r = Record {
                    address: v.address.clone(),
                    redeem_hex: v.redeem_script_hex.clone(),
                    kind: None,
                    archived: v.archived,
                    pending: v.pending_spend_txid.clone(),
                    pending_branch: None,
                    spent: v.spent_txid.clone(),
                    spent_branch: None,
                    tracking: store.spends.get(&v.address).cloned().unwrap_or_default(),
                };
                if edit(&mut r)? {
                    v.archived = r.archived;
                    v.spent_txid = r.spent;
                    v.pending_spend_txid = r.pending;
                    store.spends.insert(r.address, r.tracking);
                    changed = true;
                }
            }
            if changed {
                if migrate && store.has_unsealed_secrets() {
                    store.save_with_wallet(&dir, &guard)?;
                } else {
                    store.save(&dir)?;
                }
            }
        }
        Sidecar::Timelock => {
            let Some(mut store) = PqTimelockVaultStore::load(&dir)? else {
                return Ok(false);
            };
            verify_pq_timelock_bookkeeping_write(&mut guard, &store)?;
            for v in &mut store.vaults {
                let mut r = Record {
                    address: v.address.clone(),
                    redeem_hex: v.redeem_script_hex.clone(),
                    kind: Some(v.kind),
                    archived: v.archived,
                    pending: v.pending_spend_txid.clone(),
                    pending_branch: v.pending_spend_branch,
                    spent: v.spent_txid.clone(),
                    spent_branch: v.spent_branch,
                    tracking: store.spends.get(&v.address).cloned().unwrap_or_default(),
                };
                if edit(&mut r)? {
                    v.archived = r.archived;
                    v.spent_txid = r.spent;
                    v.spent_branch = r.spent_branch;
                    v.pending_spend_txid = r.pending;
                    v.pending_spend_branch = r.pending_branch;
                    store.spends.insert(r.address, r.tracking);
                    changed = true;
                }
            }
            if changed {
                if migrate && store.has_unsealed_secrets() {
                    store.save_with_wallet(&dir, &guard)?;
                } else {
                    store.save(&dir)?;
                }
            }
        }
    }
    Ok(changed)
}

pub(super) fn input(op: &OutPoint, height: Option<u32>) -> VaultInput {
    VaultInput {
        txid: hash256_to_hex(&op.hash),
        index: op.index,
        height,
    }
}

pub(super) fn sweep_inputs(coins: &[WalletUtxoRow], full: bool) -> Vec<VaultInput> {
    if !full {
        return Vec::new();
    }
    coins
        .iter()
        .map(|c| input(&c.outpoint, Some(c.height)))
        .collect()
}

/// Persist possible disclosure *before* releasing signed bytes, even for
/// partial sweeps and offline exports. Only a successful full submission
/// sets the pending flag. Recovery kits can be spent without a local record.
pub(super) fn record(
    wallet: &Mutex<Wallet>,
    address: &str,
    txid: &str,
    inputs: &[VaultInput],
    branch: Option<Branch>,
    tip_height: i32,
    pending: bool,
) -> Result<(), String> {
    let sidecar = if branch.is_some() {
        Sidecar::Timelock
    } else {
        Sidecar::Hash
    };
    visit(wallet, sidecar, |r| {
        if r.address != address {
            return Ok(false);
        }
        let before = r.clone();
        r.remember_disclosure();
        r.tracking.expose(branch);
        if !pending && inputs.is_empty() {
            return Ok(*r != before);
        }
        if (pending && r.spent.is_none()) || (!pending && r.spent.as_deref() != Some(txid)) {
            r.tracking.attempted_txid = Some(txid.to_string());
            r.tracking.attempt_height = u32::try_from(tip_height).ok();
            r.tracking.scan_deferred = false;
            r.tracking.inputs = inputs.to_vec();
            r.clear_confirmation(false);
            if pending {
                r.pending = Some(txid.to_string());
                r.pending_branch = branch;
            }
        }
        Ok(*r != before)
    })?;
    Ok(())
}

impl Record {
    // Legacy bookkeeping may be the only trace of a disclosure. Retain
    // it conservatively even when the claimed confirmation is disproved.
    fn remember_disclosure(&mut self) {
        if self.tracking.attempted_txid.is_some() || self.tracking.verification_hint.is_some() {
            self.tracking.expose(None);
        }
        if self.pending.is_some() {
            self.tracking.expose(self.pending_branch);
        }
        if self.spent.is_some() {
            self.tracking.expose(self.spent_branch);
        }
        if self.tracking.attempted_txid.is_none() {
            self.tracking.attempted_txid = self.pending.clone().or_else(|| self.spent.clone());
        }
    }

    fn clear_confirmation(&mut self, keep_hint: bool) {
        // A manually archived record with no spend is independent of mining.
        if let Some(txid) = self.spent.take() {
            if let (Some(height), Some(block_hash)) = (
                self.tracking.confirmed_height,
                self.tracking.confirmed_block_hash.take(),
            ) {
                self.tracking.verification_hint = Some(VaultSpendHint {
                    height,
                    block_hash,
                    txid,
                    archived: self.archived,
                });
            }
            self.archived = false;
        }
        if !keep_hint {
            self.tracking.verification_hint = None;
        }
        self.spent_branch = None;
        self.tracking.confirmed_height = None;
        self.tracking.confirmed_block_hash = None;
    }

    fn confirm(&mut self, hit: &evidence::Hit) {
        let id = hash256_to_hex(&hit.txid);
        // Respect a manual unarchive, including across a temporary loss of
        // proof. A different, newly proved spend always archives the vault.
        if self.spent.as_ref() != Some(&id) {
            self.archived |= self
                .tracking
                .verification_hint
                .as_ref()
                .is_none_or(|hint| hint.txid != id || hint.archived);
        }
        self.spent = Some(id);
        self.spent_branch = hit.branch;
        self.tracking.verification_hint = None;
        self.tracking.confirmed_height = Some(hit.height);
        self.tracking.confirmed_block_hash = Some(hash256_to_hex(&hit.block_hash));
    }

    fn tracked(&self) -> bool {
        self.pending.is_some()
            || self.spent.is_some()
            || self.tracking.attempted_txid.is_some()
            || self.spent_branch.is_some()
            || self.tracking.confirmed_height.is_some()
            || self.tracking.confirmed_block_hash.is_some()
            || self.tracking.verification_hint.is_some()
    }

    fn target(&self, network: Network) -> Result<evidence::Target, String> {
        let mut target =
            evidence::Target::new(&self.address, &self.redeem_hex, self.kind, network)?;
        let hint = self.tracking.verification_hint.as_ref();
        target.txid = self
            .pending
            .as_ref()
            .or(self.spent.as_ref())
            .or_else(|| hint.map(|h| &h.txid))
            .or(self.tracking.attempted_txid.as_ref())
            .and_then(|s| hash256_from_hex(s).ok());
        target.attempt_height = self.tracking.attempt_height;
        target.anchor = self
            .tracking
            .confirmed_height
            .zip(self.tracking.confirmed_block_hash.as_ref())
            .or_else(|| hint.map(|h| (h.height, &h.block_hash)))
            .and_then(|(height, hash)| Some((height, hash256_from_hex(hash).ok()?)));
        if self.tracking.inputs.len() > MAX_SWEEP_INPUTS {
            return Err("Invalid vault sweep input count".into());
        }
        for coin in &self.tracking.inputs {
            let hash = hash256_from_hex(&coin.txid).map_err(|_| "Invalid vault sweep outpoint")?;
            if target
                .inputs
                .insert(
                    OutPoint {
                        hash,
                        index: coin.index,
                    },
                    coin.height,
                )
                .is_some()
            {
                return Err("Duplicate vault sweep outpoint".into());
            }
        }
        Ok(target)
    }
}

pub(super) const MAX_SWEEP_INPUTS: usize = 64;

/// Only retained derivation indices get a persistent warning. A live coin
/// scan cannot rule out earlier reuse or disclosure, even for a funded vault.
pub(super) fn recovered_disclosure<'a>(
    store: &'a mut PqVaultStore,
    address: &str,
    indexed: bool,
) -> Option<&'a VaultSpend> {
    if indexed {
        return store.spends.get(address);
    }
    let spend = store.spends.entry(address.to_owned()).or_default();
    spend.exposure_unknown = !spend.preimage_exposed;
    Some(spend)
}

/// A single sweep can have at most one funding delta and one spending
/// delta per input. More history still consumes the derivation index but
/// cannot establish a single sweep from a seed alone.
pub(super) fn recover_usage<S: KeyValueStore>(
    chain: &ChainState<S>,
    script: &[u8],
    address: &str,
    store: &mut PqVaultStore,
) -> Result<bool, String> {
    let mut count = 0;
    let mut spend = None;
    let mut stopped = false;
    let result = chain.for_each_address_delta(script, &mut |delta| {
        count += 1;
        let multiple = delta.spending && spend.is_some_and(|id| id != delta.txid);
        if delta.spending {
            spend = Some(delta.txid);
        }
        // The sweep bound limits inference about a single txid. Continue
        // looking for disclosure independently, even after many deposits.
        if multiple
            || (count > 2 * MAX_SWEEP_INPUTS && spend.is_some())
            || count == evidence::MAX_DELTAS
        {
            stopped = true;
            return Err(fluxd_storage::StoreError::Backend(
                "vault history scan complete".into(),
            ));
        }
        Ok(())
    });
    if !stopped {
        result.map_err(|e| e.to_string())?;
    }
    if let Some(id) = spend {
        let tracking = store.spends.entry(address.to_string()).or_default();
        tracking.expose(None);
        if !stopped {
            tracking
                .attempted_txid
                .get_or_insert_with(|| hash256_to_hex(&id));
        }
    } else if stopped {
        let tracking = store.spends.entry(address.to_string()).or_default();
        tracking.exposure_unknown = !tracking.preimage_exposed;
    }
    Ok(count != 0)
}

pub(crate) fn reconcile_pq_vault_pending_spends<S: KeyValueStore>(
    chain: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    network: Network,
) -> Result<bool, String> {
    reconcile(chain, mempool, wallet, network, Sidecar::Hash)
}

pub(crate) fn reconcile_pq_timelock_pending_spends<S: KeyValueStore>(
    chain: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    network: Network,
) -> Result<bool, String> {
    reconcile(chain, mempool, wallet, network, Sidecar::Timelock)
}

fn tip<S: KeyValueStore>(chain: &ChainState<S>) -> Result<Option<(i32, Hash256)>, String> {
    Ok(chain
        .best_block()
        .map_err(|e| e.to_string())?
        .map(|t| (t.height, t.hash)))
}

fn reconcile<S: KeyValueStore>(
    chain: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    network: Network,
    sidecar: Sidecar,
) -> Result<bool, String> {
    let mut records = HashMap::new();
    visit(wallet, sidecar, |r| {
        if r.tracked() {
            records.insert(r.address.clone(), r.clone());
        }
        Ok(false)
    })?;
    if records.is_empty() {
        return Ok(false);
    }
    let start = tip(chain)?;
    let mut targets = HashMap::new();
    let mut unspent = Vec::new();
    let mut live = HashSet::new();
    let mut replaced = HashSet::new();
    for r in records.values() {
        let mut target = r.target(network)?;
        if let Some((height, hash)) = target.anchor {
            let h = i32::try_from(height).map_err(|_| "Invalid vault spend height")?;
            if start.is_some_and(|(tip, _)| h <= tip)
                && chain
                    .height_hash(h)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|active| active != hash)
            {
                replaced.insert(r.address.clone());
                target.anchor = None;
            }
        }
        // An original coin that is still live precludes a complete sweep.
        // This point lookup also avoids re-scanning history after eviction.
        let mut live_inputs = 0;
        for op in target.inputs.keys() {
            if let Some(coin) = chain.utxo_entry(op).map_err(|e| e.to_string())? {
                if coin.script_pubkey != target.script {
                    return Err("Vault sweep input disagrees with the UTXO set".into());
                }
                live_inputs += 1;
            }
        }
        if live_inputs > 0 {
            live.insert(r.address.clone());
        }
        if live_inputs != 0 && live_inputs == target.inputs.len() {
            unspent.push(target);
        } else {
            targets.insert(target.script.clone(), target);
        }
    }
    let scan = evidence::find(chain, start.map(|t| t.0), &targets, false)?;
    let hits = &scan.hits;
    // Check for remaining, immature or newly deposited coins independently
    // of the mempool. At most one batched UTXO pass without addressindex.
    let scripts: Vec<_> = targets
        .values()
        .filter(|t| {
            hits.get(&t.address)
                .is_some_and(|v| v.iter().all(|s| s.value.is_some()))
                || t.inputs.is_empty()
        })
        .map(|t| t.script.clone())
        .collect();
    if !chain.index_ready(SecondaryIndex::Address)
        && scripts.iter().all(|s| {
            let t = &targets[s];
            records[&t.address].spent.is_some()
                && hits
                    .get(&t.address)
                    .and_then(|v| v.first())
                    .is_some_and(|hit| {
                        t.anchor == Some((hit.height, hit.block_hash)) && t.txid == Some(hit.txid)
                    })
        })
    {
        // Once verified, reuse the wallet's tip-bound coin scan to check for
        // new deposits. A reorg invalidates that scan. New confirmations
        // still require a fresh authoritative check, as do rotation guards.
        let best = chain.best_block().map_err(|e| e.to_string())?;
        for (_, coin) in confirmed_utxos_without_address_index(chain, &scripts, best)? {
            live.insert(targets[&coin.script_pubkey].address.clone());
        }
    } else {
        for (script, (count, _)) in confirmed_chainstate_utxos_for_scripts(chain, &scripts)? {
            if count > 0 {
                live.insert(targets[&script].address.clone());
            }
        }
    }
    let in_pool = {
        let mp = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        let mut pending = HashMap::new();
        for t in &unspent {
            if let Some(spend) = t.in_pool(&mp) {
                pending.insert(t.address.clone(), spend);
            }
        }
        for t in targets.values().filter(|t| t.inputs.is_empty()) {
            if let Some(id) = t.txid.filter(|id| mp.contains(id)) {
                pending.insert(
                    t.address.clone(),
                    (hash256_to_hex(&id), records[&t.address].pending_branch),
                );
            }
        }
        pending
    };
    let mut changes = HashMap::new();
    for r in records.values() {
        let mut next = r.clone();
        next.remember_disclosure();
        let funded = live.contains(&r.address);
        if funded {
            next.pending = None;
            next.pending_branch = None;
            if let Some((txid, branch)) = in_pool.get(&r.address) {
                next.tracking.expose(*branch);
                next.pending = Some(txid.clone());
                next.pending_branch = *branch;
            }
        }
        let spends = hits.get(&r.address).map(Vec::as_slice).unwrap_or_default();
        for hit in spends {
            next.tracking.expose(hit.branch);
        }
        let verified = !spends.is_empty() && spends.iter().all(|s| s.value.is_some());
        if verified {
            next.pending = None;
            next.pending_branch = None;
        }
        // Split spends and mixed branches cannot represent one complete sweep.
        let sweep = spends.first().filter(|first| {
            let target = &targets[&first.script];
            verified
                && (target.inputs.is_empty() || target.inputs.len() == spends.len())
                && spends
                    .iter()
                    .all(|s| s.txid == first.txid && s.branch == first.branch)
        });
        if sweep.is_some() && spends.len() <= MAX_SWEEP_INPUTS {
            next.tracking.inputs = spends
                .iter()
                .map(|s| input(&s.prevout, s.origin_height))
                .collect();
        }
        next.tracking.scan_deferred = scan.limited && !funded && sweep.is_none();
        if let Some(hit) = sweep.filter(|_| !funded) {
            next.confirm(hit);
        } else {
            // A missing body or prevout, or a chain below the last proof,
            // leaves a private retry locator. A disproved anchor does not.
            let anchor = r.tracking.confirmed_height.or_else(|| {
                r.tracking
                    .verification_hint
                    .as_ref()
                    .map(|hint| hint.height)
            });
            let absent = anchor.is_some_and(|height| {
                scan.examined.contains(&height) && !spends.iter().any(|s| s.height == height)
            });
            next.clear_confirmation(!replaced.contains(&r.address) && !absent);
        }
        if next != *r {
            changes.insert(r.address.clone(), next);
        }
    }
    if tip(chain)? != start {
        return Err("Active chain changed during vault reconciliation. Retry.".into());
    }
    if changes.is_empty() {
        return Ok(false);
    }
    visit(wallet, sidecar, |r| {
        let Some(next) = changes.remove(&r.address) else {
            return Ok(false);
        };
        if let Some(height) = next.tracking.confirmed_height {
            let active = chain
                .height_hash(height as i32)
                .map_err(|e| e.to_string())?;
            if active.as_ref().map(hash256_to_hex) != next.tracking.confirmed_block_hash {
                return Err("Vault spend block changed during reconciliation. Retry.".into());
            }
        }
        if records.get(&r.address) != Some(r) || tip(chain)? != start {
            return Err("Vault or active chain changed during reconciliation. Retry.".into());
        }
        *r = next;
        Ok(true)
    })
}

pub(super) fn submitted(
    wallet: &Mutex<Wallet>,
    address: &str,
    txid: &str,
    inputs: &[VaultInput],
    branch: Option<Branch>,
    tip_height: i32,
) {
    if let Err(err) = record(wallet, address, txid, inputs, branch, tip_height, true) {
        // A failed metadata update cannot undo a successful broadcast.
        log_warn!("Could not persist pending vault spend {txid}: {err}");
    }
}

pub(super) fn confirmed_alerts<S: KeyValueStore>(
    chain: &ChainState<S>,
    vaults: &[crate::pq_timelock::PqTimelockVaultRecord],
    network: Network,
) -> Result<(Vec<crate::pq_timelock::PqVaultSpendAlert>, usize, bool), String> {
    let mut targets = HashMap::new();
    for v in vaults {
        let t = evidence::Target::new(&v.address, &v.redeem_script_hex, Some(v.kind), network)?;
        targets.insert(t.script.clone(), t);
    }
    let start = tip(chain)?;
    let scan = evidence::find(chain, start.map(|t| t.0), &targets, true)?;
    if tip(chain)? != start {
        return Err("Active chain changed during vault scan. Retry.".into());
    }
    let mut alerts = Vec::new();
    for v in vaults {
        let Some(spends) = scan.hits.get(&v.address) else {
            continue;
        };
        for hit in spends {
            if let Some(branch) = hit.branch {
                alerts.push(crate::pq_timelock::build_confirmed_vault_spend_alert(
                    v,
                    &hit.txid,
                    hit.height,
                    hit.index,
                    &hit.prevout,
                    hit.value,
                    hit.lock_time,
                    branch,
                ));
            }
        }
    }
    Ok((alerts, scan.unreadable_heights, scan.limited))
}

/// A second wallet can broadcast either branch. Observing its opening is
/// irreversible even when the transaction later disappears from the pool.
pub(crate) fn remember_alerts(
    wallet: &Mutex<Wallet>,
    alerts: &[crate::pq_timelock::PqVaultSpendAlert],
) -> Result<(), String> {
    if alerts.is_empty() {
        return Ok(());
    }
    let mut exposures = HashMap::<_, VaultSpend>::new();
    for alert in alerts {
        exposures
            .entry(alert.vault_address.as_str())
            .or_default()
            .expose(Some(alert.branch));
    }
    visit(wallet, Sidecar::Timelock, |r| {
        let Some(seen) = exposures.get(r.address.as_str()) else {
            return Ok(false);
        };
        let before = r.tracking.clone();
        for &branch in &seen.exposed_branches {
            if r.kind.is_some_and(|kind| branch.matches_kind(kind)) {
                r.tracking.expose(Some(branch));
            }
        }
        Ok(before != r.tracking)
    })?;
    Ok(())
}
