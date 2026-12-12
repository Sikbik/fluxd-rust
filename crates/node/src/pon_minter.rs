//! Proof of Node (PON) block production loop (`PONMinter`) and CPFP block transaction selector.
//!
//! Mirrors C++ `fluxd` `src/pon/pon-minter.cpp`, `src/pon/pon.cpp` (`GetEligibleNodes`, `GetNodeRank`),
//! and `src/miner.cpp` (`CreateNewBlock` for PON blocks):
//! - Computes deterministic slot eligibility across all `Confirmed` FluxNodes.
//! - Orders eligible nodes by ascending `pon_hash` (`memcmp` byte order, matching C++ `uint256::operator<`).
//! - Waits `rank * 4s` (interruptible immediately when a peer delivers a block or on shutdown) to avoid
//!   unnecessary orphans when multiple nodes win the same 30-second slot.
//! - Assembles PON blocks with CPFP ancestor-package transaction selection, exact dev-fund + deterministic
//!   FluxNode coinbase payouts, Sapling root update, and low-S DER operator block signature.
//! - Connects locally under the chainstate `write_lock` and broadcasts the minted block immediately to peers.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::{ChainState, ChainStateError};
use fluxd_chainstate::validation::{validate_block_with_txids, ValidationFlags};
use fluxd_consensus::constants::{MAX_BLOCK_SIGOPS, MAX_BLOCK_SIZE};
use fluxd_consensus::money::CENT;
use fluxd_consensus::params::{ChainParams, ConsensusParams, Network};
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::{
    block_subsidy, exchange_fund_amount, foundation_fund_amount, swap_pool_amount, Hash256,
};
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_pon::slot::{get_slot_number, pon_hash};
use fluxd_pon::validation::check_proof_of_node;
use fluxd_primitives::address::address_to_script_pubkey;
use fluxd_primitives::block::{Block, BlockHeader, PON_VERSION};
use fluxd_primitives::hash::sha256d;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{Transaction, TxIn, TxOut, SAPLING_VERSION_GROUP_ID};
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, Notify};

use crate::active_fluxnode::ActiveFluxnodeIdentity;
use crate::fee_estimator::FeeEstimator;
use crate::mempool::{
    fluxnode_tx_collateral, revalidate_mempool_tx_for_block, Mempool, MempoolPolicy, MempoolPrevout,
};
use crate::p2p::PeerRegistry;
use crate::stats::hash256_to_hex;

/// Persisted last attempted/minted PON slot filename stored in `data_dir` (atomic 0600 JSON).
pub const PON_LAST_SLOT_FILE_NAME: &str = "pon_last_slot.json";
const PON_LAST_SLOT_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct PersistedPonSlotState {
    version: u32,
    collateral_txid: String,
    collateral_index: u32,
    last_attempted_slot: u32,
    #[serde(default)]
    last_minted_slot: Option<u32>,
    #[serde(default)]
    last_minted_hash: Option<String>,
}

fn parse_display_hash256(hex_str: &str) -> Option<Hash256> {
    let trimmed = hex_str.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = trimmed.as_bytes();
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[31 - i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

type SlotGuard = (Option<u32>, Option<(u32, Hash256)>);

fn load_persisted_pon_slot(path: &Path, collateral: &OutPoint) -> Result<SlotGuard, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(err) => return Err(format!("cannot inspect slot state: {err}")),
    };
    if !meta.is_file() || meta.len() > 4096 {
        return Err("expected a regular slot file no larger than 4096 bytes".into());
    }
    let bytes = std::fs::read(path).map_err(|err| format!("cannot read slot state: {err}"))?;
    let state: PersistedPonSlotState =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid slot state: {err}"))?;
    if state.version != PON_LAST_SLOT_VERSION {
        return Err("unsupported slot state version".into());
    }
    if !state
        .collateral_txid
        .eq_ignore_ascii_case(&hash256_to_hex(&collateral.hash))
        || state.collateral_index != collateral.index
    {
        return Err("slot state belongs to a different collateral. Confirm the configured collateral before archiving its old slot record".into());
    }
    let minted = match (state.last_minted_slot, state.last_minted_hash.as_deref()) {
        (None, None) => None,
        (Some(slot), Some(value)) if slot == state.last_attempted_slot => {
            let hash = parse_display_hash256(value)
                .filter(|h| *h != [0; 32])
                .ok_or("invalid minted block hash")?;
            Some((slot, hash))
        }
        _ => return Err("inconsistent minted slot and hash".into()),
    };
    Ok((Some(state.last_attempted_slot), minted))
}

fn halt_minter(identity: &ActiveFluxnodeIdentity, path: &Path, reason: &'static str, err: &str) {
    identity.halt_pon_minter(reason);
    log_error!(
        "PONMinter halted ({reason}): {}: {err}. Check slot state and storage, then restart. P2P and RPC remain available.",
        path.display()
    );
}

fn save_persisted_pon_slot(
    path: &Path,
    collateral: &OutPoint,
    last_attempted_slot: u32,
    last_minted_block: Option<(u32, Hash256)>,
) -> Result<(), String> {
    let state = PersistedPonSlotState {
        version: PON_LAST_SLOT_VERSION,
        collateral_txid: hash256_to_hex(&collateral.hash),
        collateral_index: collateral.index,
        last_attempted_slot,
        last_minted_slot: last_minted_block.map(|(slot, _)| slot),
        last_minted_hash: last_minted_block.map(|(_, hash)| hash256_to_hex(&hash)),
    };
    let json = serde_json::to_vec_pretty(&state).map_err(|err| err.to_string())?;
    crate::private_file::write_private_file_atomic(path, &json).map_err(|err| err.to_string())
}

/// Delay multiplier per 1-based eligibility rank, matching C++ `PONMinter` (`rank * 4` seconds).
const RANK_DELAY_SECS: u64 = 4;
/// Minimum seconds since the previous block's timestamp before attempting to mint (`now - prev_time < 5`).
const MIN_BLOCK_GAP_SECS: i64 = 5;
/// Polling interval for the PON minter loop when idle or waiting for the next slot.
const MINTER_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Coinbase headroom reserved when budgeting block bytes for mempool transactions.
const COINBASE_SIZE_OVERHEAD: usize = 1024;
/// Conservative sigop budget reserved for the coinbase transaction.
const COINBASE_SIGOP_RESERVE: u32 = 100;
/// Maximum number of package selection passes (bounds worst-case work on huge mempools).
const MAX_CPFP_ITERATIONS: usize = 50_000;

/// Eligible FluxNode for a specific PON slot, mirroring C++ `EligibleNodeInfo`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EligibleNodeInfo {
    pub collateral: OutPoint,
    pub pon_hash: Hash256,
}

impl Ord for EligibleNodeInfo {
    fn cmp(&self, other: &Self) -> Ordering {
        // Mirror C++ `base_blob::operator<` (`memcmp(a.data, b.data, 32) < 0`) used by
        // `EligibleNodeInfo::operator<` in `src/pon/pon.h:60-62`.
        match self.pon_hash.cmp(&other.pon_hash) {
            Ordering::Equal => match self.collateral.hash.cmp(&other.collateral.hash) {
                Ordering::Equal => self.collateral.index.cmp(&other.collateral.index),
                ord => ord,
            },
            ord => ord,
        }
    }
}

impl PartialOrd for EligibleNodeInfo {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Computes all confirmed FluxNodes eligible to produce a PON block at `slot`, sorted ascending
/// by `pon_hash` (rank 1 = lowest hash = highest priority).
pub fn eligible_nodes_for_slot(
    records: &[FluxnodeRecord],
    prev_hash: &Hash256,
    slot: u32,
    bits: u32,
    next_height: i32,
    consensus: &ConsensusParams,
) -> Vec<EligibleNodeInfo> {
    let mut eligible = Vec::new();
    for record in records {
        if record.status != FluxnodeStatus::Confirmed {
            continue;
        }
        let hash = pon_hash(&record.collateral, prev_hash, slot);
        if check_proof_of_node(&hash, bits, next_height, consensus).is_ok() {
            eligible.push(EligibleNodeInfo {
                collateral: record.collateral.clone(),
                pon_hash: hash,
            });
        }
    }
    eligible.sort();
    eligible
}

/// Returns the 1-based rank of `collateral` in `eligible`, or `None` if not eligible.
pub fn node_rank(eligible: &[EligibleNodeInfo], collateral: &OutPoint) -> Option<usize> {
    eligible
        .iter()
        .position(|info| &info.collateral == collateral)
        .map(|idx| idx + 1)
}

/// A selected transaction ready for inclusion in a block template or minted PON block.
#[derive(Clone, Debug)]
pub struct SelectedTemplateTx {
    pub txid: Hash256,
    pub tx: Transaction,
    #[cfg(feature = "operator")]
    pub raw: Vec<u8>,
    #[cfg(feature = "operator")]
    pub fee: i64,
    #[cfg(any(feature = "operator", test))]
    pub sigops: u32,
    #[cfg(feature = "operator")]
    pub parents: Vec<Hash256>,
}

/// Result of CPFP ancestor-package transaction selection from the mempool.
#[derive(Clone, Debug)]
pub struct CpfpSelection {
    #[cfg(feature = "operator")]
    pub mempool_revision: u64,
    pub transactions: Vec<SelectedTemplateTx>,
    pub total_fees: i64,
}

#[derive(Clone)]
struct CandidateNode {
    fee: i64,
    modified_fee: i64,
    size: usize,
    sigops: u32,
    priority: f64,
    fee_delta: i64,
    priority_delta: f64,
    in_mempool_parents: Vec<Hash256>,
}

/// Selects transactions from `mempool` in topological order using **CPFP ancestor-package fee rate**
/// (each candidate is scored by the aggregate `(fee, size)` of itself plus all of its unselected
/// in-mempool ancestors). FluxNode transactions retain the C++ `CENT` minimum effective fee bump.
///
/// When `priority_bytes_budget > 0` (used by `getblocktemplate`), high-priority coin-age
/// transactions can claim up to `priority_bytes_budget` before fee-rate selection takes over,
/// preserving C++ `CreateNewBlock` free-priority & `prioritisetransaction` behavior.
pub fn select_mempool_txs_cpfp(
    mempool: &Mempool,
    policy: &MempoolPolicy,
    next_height: i32,
    block_time: i64,
    max_block_bytes: usize,
    max_block_sigops: u32,
    priority_bytes_budget: usize,
) -> Result<CpfpSelection, String> {
    const ALLOW_FREE_THRESHOLD: f64 = (fluxd_consensus::money::COIN * 144 / 250) as f64;
    #[cfg(feature = "operator")]
    let mempool_revision = mempool.revision();

    // Step 1: Collect candidate transactions that are final and unexpired for `next_height`.
    let mut raw_nodes: HashMap<Hash256, CandidateNode> = HashMap::new();
    for entry in mempool.entries() {
        if !tx_is_final(&entry.tx, next_height, block_time) || tx_is_expired(&entry.tx, next_height)
        {
            continue;
        }
        let mut modified_fee = entry.modified_fee();
        if entry.tx.fluxnode.is_some() {
            modified_fee = modified_fee.max(CENT);
        }
        let sigops = entry.sigops;
        raw_nodes.insert(
            entry.txid,
            CandidateNode {
                fee: entry.fee,
                modified_fee,
                size: entry.size().max(1),
                sigops,
                priority: entry.modified_current_priority(next_height),
                fee_delta: entry.fee_delta,
                priority_delta: entry.priority_delta,
                in_mempool_parents: entry.parents.clone(),
            },
        );
    }

    // Prune candidates whose in-mempool parent was filtered out (e.g. parent expired/non-final).
    loop {
        let mut removed = Vec::new();
        for (txid, node) in &raw_nodes {
            for parent in &node.in_mempool_parents {
                if mempool.contains(parent) && !raw_nodes.contains_key(parent) {
                    removed.push(*txid);
                    break;
                }
            }
        }
        if removed.is_empty() {
            break;
        }
        for txid in removed {
            raw_nodes.remove(&txid);
        }
    }

    // Keep only parents that are actually in `raw_nodes`.
    let valid_ids: HashSet<Hash256> = raw_nodes.keys().copied().collect();
    for node in raw_nodes.values_mut() {
        node.in_mempool_parents
            .retain(|parent| valid_ids.contains(parent));
    }

    // Step 2: Precompute transitive ancestor set for each candidate (DAG walk with cycle guard).
    let mut ancestors_map: HashMap<Hash256, Vec<Hash256>> = HashMap::with_capacity(raw_nodes.len());
    for &txid in &valid_ids {
        let mut visited: HashSet<Hash256> = HashSet::new();
        let mut ordered: Vec<Hash256> = Vec::new();
        collect_ancestors_topo(txid, &raw_nodes, &mut visited, &mut ordered);
        ancestors_map.insert(txid, ordered);
    }

    // Step 3: Optional priority phase (mirrors C++ `CreateNewBlock` coin-age priority headroom).
    let mut selected_ids: Vec<Hash256> = Vec::new();
    let mut selected_set: HashSet<Hash256> = HashSet::new();
    let mut rejected_set: HashSet<Hash256> = HashSet::new();
    let mut remaining_ids: Vec<Hash256> = valid_ids.into_iter().collect();
    let mut total_fees: i64 = 0;
    let mut total_bytes: usize = 0;
    let mut total_sigops: u32 = 0;

    if priority_bytes_budget > 0 {
        let mut prio_candidates: Vec<(f64, i64, usize, Hash256)> = remaining_ids
            .iter()
            .filter_map(|&txid| {
                let node = raw_nodes.get(&txid)?;
                if node.in_mempool_parents.is_empty() && node.priority > 0.0 {
                    Some((node.priority, node.modified_fee, node.size, txid))
                } else {
                    None
                }
            })
            .collect();
        prio_candidates.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| {
                    let lhs = i128::from(b.1).saturating_mul(i128::try_from(a.2).unwrap_or(1));
                    let rhs = i128::from(a.1).saturating_mul(i128::try_from(b.2).unwrap_or(1));
                    lhs.cmp(&rhs)
                })
                .then_with(|| b.3.cmp(&a.3))
        });
        for (priority, _fee, _size, txid) in prio_candidates {
            let Some(node) = raw_nodes.get(&txid) else {
                continue;
            };
            if total_bytes.saturating_add(node.size) > max_block_bytes
                || total_sigops.saturating_add(node.sigops) > max_block_sigops
            {
                continue;
            }
            if selected_set.insert(txid) {
                total_fees = total_fees
                    .checked_add(node.fee)
                    .ok_or_else(|| "block template fee overflow".to_string())?;
                total_bytes = total_bytes.saturating_add(node.size);
                total_sigops = total_sigops.saturating_add(node.sigops);
                selected_ids.push(txid);
            }
            if total_bytes >= priority_bytes_budget || priority <= ALLOW_FREE_THRESHOLD {
                break;
            }
        }
    }

    // Step 4: Iteratively pick the unselected candidate with the highest unselected-package fee rate
    // that fits within the remaining block byte and sigop budgets.
    for _ in 0..MAX_CPFP_ITERATIONS {
        let mut best: Option<(Hash256, i128, i128)> = None; // (txid, pkg_fee, pkg_size)

        for &txid in &remaining_ids {
            if selected_set.contains(&txid) || rejected_set.contains(&txid) {
                continue;
            }
            let Some(pkg) = ancestors_map.get(&txid) else {
                continue;
            };

            let mut pkg_mod_fee: i64 = 0;
            let mut pkg_size: usize = 0;
            let mut pkg_sigops: u32 = 0;
            let mut has_positive_delta = false;
            let mut valid_pkg = true;

            for anc_id in pkg {
                if selected_set.contains(anc_id) {
                    continue;
                }
                let Some(node) = raw_nodes.get(anc_id) else {
                    valid_pkg = false;
                    break;
                };
                pkg_mod_fee = pkg_mod_fee.saturating_add(node.modified_fee);
                pkg_size = pkg_size.saturating_add(node.size);
                pkg_sigops = pkg_sigops.saturating_add(node.sigops);
                if node.fee_delta > 0 || node.priority_delta > 0.0 {
                    has_positive_delta = true;
                }
            }
            if !valid_pkg || pkg_size == 0 {
                rejected_set.insert(txid);
                continue;
            }
            if total_bytes.saturating_add(pkg_size) > max_block_bytes
                || total_sigops.saturating_add(pkg_sigops) > max_block_sigops
            {
                continue;
            }
            if !has_positive_delta && pkg_mod_fee < policy.min_relay_fee_for_size(pkg_size) {
                continue;
            }

            let cand_fee = i128::from(pkg_mod_fee);
            let cand_size = i128::try_from(pkg_size).unwrap_or(i128::MAX);
            let is_better = match best {
                None => true,
                Some((best_txid, best_fee, best_size)) => {
                    let lhs = cand_fee.saturating_mul(best_size);
                    let rhs = best_fee.saturating_mul(cand_size);
                    match lhs.cmp(&rhs) {
                        Ordering::Greater => true,
                        Ordering::Less => false,
                        Ordering::Equal => txid > best_txid,
                    }
                }
            };
            if is_better {
                best = Some((txid, cand_fee, cand_size));
            }
        }

        let Some((chosen_txid, _, _)) = best else {
            break;
        };

        let Some(pkg) = ancestors_map.get(&chosen_txid) else {
            break;
        };
        for &anc_id in pkg {
            if !selected_set.insert(anc_id) {
                continue;
            }
            let Some(node) = raw_nodes.get(&anc_id) else {
                continue;
            };
            total_fees = total_fees
                .checked_add(node.fee)
                .ok_or_else(|| "block template fee overflow".to_string())?;
            total_bytes = total_bytes.saturating_add(node.size);
            total_sigops = total_sigops.saturating_add(node.sigops);
            selected_ids.push(anc_id);
        }

        // Compact `remaining_ids` periodically so large mempools stay fast.
        if selected_set.len().is_multiple_of(64) {
            remaining_ids.retain(|id| !selected_set.contains(id) && !rejected_set.contains(id));
        }
    }

    let mut transactions = Vec::with_capacity(selected_ids.len());
    for txid in selected_ids {
        if let Some(entry) = mempool.get(&txid) {
            #[cfg(any(feature = "operator", test))]
            let sigops = raw_nodes.get(&txid).map(|n| n.sigops).unwrap_or(0);
            transactions.push(SelectedTemplateTx {
                txid,
                tx: entry.tx.clone(),
                #[cfg(feature = "operator")]
                raw: entry.raw.clone(),
                #[cfg(feature = "operator")]
                fee: entry.fee,
                #[cfg(any(feature = "operator", test))]
                sigops,
                #[cfg(feature = "operator")]
                parents: entry.parents.clone(),
            });
        }
    }

    Ok(CpfpSelection {
        #[cfg(feature = "operator")]
        mempool_revision,
        transactions,
        total_fees,
    })
}

fn collect_ancestors_topo(
    txid: Hash256,
    nodes: &HashMap<Hash256, CandidateNode>,
    visited: &mut HashSet<Hash256>,
    ordered: &mut Vec<Hash256>,
) {
    if !visited.insert(txid) {
        return;
    }
    if let Some(node) = nodes.get(&txid) {
        for &parent in &node.in_mempool_parents {
            collect_ancestors_topo(parent, nodes, visited, ordered);
        }
        ordered.push(txid);
    }
}

/// Builds an unsigned PON block extending `prev_hash` at `next_height`.
///
/// Mirrors C++ `CreateNewBlock` + `PONMinter` coinbase layout:
/// - `vout[0]` = `dev_fund_address` receiving `(block_subsidy - sum(fluxnode_payouts)) + total_fees`
/// - `vout[1..]` = deterministic FluxNode tier payouts (Cumulus, Nimbus, Stratus), followed by
///   exchange / foundation / swap-pool outputs if active at `next_height`.
#[allow(clippy::too_many_arguments)]
fn build_unsigned_pon_block<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    chain_params: &ChainParams,
    identity: &ActiveFluxnodeIdentity,
    prev_hash: Hash256,
    next_height: i32,
    block_time: u32,
    bits: u32,
    include_mempool: bool,
) -> Result<(Block, Vec<Hash256>, i64), String> {
    let sapling_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Acadia,
    );

    let payouts = chainstate
        .deterministic_fluxnode_payouts(next_height, chain_params)
        .map_err(|err| format!("deterministic payouts failed: {err}"))?;

    let subsidy = block_subsidy(next_height, &chain_params.consensus);
    let payout_sum = payouts
        .iter()
        .try_fold(0i64, |acc, (_, _, _, amount)| acc.checked_add(*amount))
        .ok_or_else(|| "fluxnode payout sum overflow".to_string())?;
    let remainder = subsidy
        .checked_sub(payout_sum)
        .ok_or_else(|| "fluxnode payout remainder underflow".to_string())?;

    let dev_script =
        address_to_script_pubkey(chain_params.funding.dev_fund_address, chain_params.network)
            .map_err(|_| "invalid dev fund address in chain params".to_string())?;

    let exchange_fund = exchange_fund_amount(next_height, &chain_params.funding);
    let foundation_fund = foundation_fund_amount(next_height, &chain_params.funding);
    let swap_pool = swap_pool_amount(next_height as i64, &chain_params.swap_pool);

    let build_coinbase = |fees: i64| -> Result<Transaction, String> {
        let dev_value = remainder
            .checked_add(fees)
            .ok_or_else(|| "coinbase dev+fees overflow".to_string())?;
        let mut outputs = Vec::with_capacity(1 + payouts.len() + 3);
        outputs.push(TxOut {
            value: dev_value,
            script_pubkey: dev_script.clone(),
        });
        for (_, _, script_pubkey, amount) in &payouts {
            outputs.push(TxOut {
                value: *amount,
                script_pubkey: script_pubkey.clone(),
            });
        }
        if exchange_fund > 0 {
            let script = address_to_script_pubkey(
                chain_params.funding.exchange_address,
                chain_params.network,
            )
            .map_err(|_| "invalid exchange fund address".to_string())?;
            outputs.push(TxOut {
                value: exchange_fund,
                script_pubkey: script,
            });
        }
        if foundation_fund > 0 {
            let script = address_to_script_pubkey(
                chain_params.funding.foundation_address,
                chain_params.network,
            )
            .map_err(|_| "invalid foundation fund address".to_string())?;
            outputs.push(TxOut {
                value: foundation_fund,
                script_pubkey: script,
            });
        }
        if swap_pool > 0 {
            let script =
                address_to_script_pubkey(chain_params.swap_pool.address, chain_params.network)
                    .map_err(|_| "invalid swap pool address".to_string())?;
            outputs.push(TxOut {
                value: swap_pool,
                script_pubkey: script,
            });
        }

        // Mirror C++ `miner.cpp:533`: `CScript() << nHeight << OP_0`
        let mut script_sig = script_push_int(next_height as i64);
        script_sig.push(0x00); // OP_0

        Ok(Transaction {
            f_overwintered: sapling_active,
            version: if sapling_active { 4 } else { 1 },
            version_group_id: if sapling_active {
                SAPLING_VERSION_GROUP_ID
            } else {
                0
            },
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig,
                sequence: u32::MAX,
            }],
            vout: outputs,
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        })
    };

    let dummy_coinbase = build_coinbase(0)?;
    let coinbase_size = dummy_coinbase
        .consensus_encode()
        .map_err(|err| format!("coinbase encode failed: {err}"))?
        .len();
    let max_tx_bytes = usize::try_from(MAX_BLOCK_SIZE)
        .unwrap_or(0)
        .saturating_sub(coinbase_size)
        .saturating_sub(COINBASE_SIZE_OVERHEAD);
    let max_tx_sigops = MAX_BLOCK_SIGOPS.saturating_sub(COINBASE_SIGOP_RESERVE);

    let selection = if include_mempool {
        let guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        select_mempool_txs_cpfp(
            &guard,
            mempool_policy,
            next_height,
            block_time as i64,
            max_tx_bytes,
            max_tx_sigops,
            0,
        )?
    } else {
        CpfpSelection {
            #[cfg(feature = "operator")]
            mempool_revision: 0,
            transactions: Vec::new(),
            total_fees: 0,
        }
    };

    let coinbase = build_coinbase(selection.total_fees)?;
    let coinbase_txid = coinbase
        .txid()
        .map_err(|err| format!("coinbase txid failed: {err}"))?;

    let mut sapling_commitments = Vec::new();
    let mut transactions = Vec::with_capacity(1 + selection.transactions.len());
    let mut txids = Vec::with_capacity(1 + selection.transactions.len());
    transactions.push(coinbase);
    txids.push(coinbase_txid);
    for selected in selection.transactions {
        for output in &selected.tx.shielded_outputs {
            sapling_commitments.push(output.cm);
        }
        txids.push(selected.txid);
        transactions.push(selected.tx);
    }

    let final_sapling_root = chainstate
        .sapling_root_after_commitments(&sapling_commitments)
        .map_err(|err| format!("sapling root computation failed: {err}"))?;
    let merkle_root = compute_merkle_root(&txids);

    let header = BlockHeader {
        version: PON_VERSION,
        prev_block: prev_hash,
        merkle_root,
        final_sapling_root,
        time: block_time,
        bits,
        nonce: [0u8; 32],
        solution: Vec::new(),
        nodes_collateral: identity.collateral.clone(),
        block_sig: Vec::new(),
    };

    let block = Block {
        header,
        transactions,
    };
    Ok((block, txids, selection.total_fees))
}

/// Revalidates every non-coinbase transaction from a failed PoN candidate block against the
/// current `chainstate` in block order, evicting every failing transaction (and its mempool
/// descendants) from `mempool` and `fee_estimator`. Returns the total number of evicted entries.
#[allow(clippy::too_many_arguments)]
fn evict_invalid_template_txs<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    fee_estimator: &Mutex<FeeEstimator>,
    chain_params: &ChainParams,
    flags: &ValidationFlags,
    block: &Block,
    txids: &[Hash256],
    next_height: i32,
    block_time: u32,
) -> usize {
    let mut in_block_prevouts: HashMap<OutPoint, MempoolPrevout> = HashMap::new();
    let mut in_block_spent: HashSet<OutPoint> = HashSet::new();
    let mut in_block_sprout_nullifiers: HashSet<Hash256> = HashSet::new();
    let mut in_block_sapling_nullifiers: HashSet<Hash256> = HashSet::new();
    let mut in_block_fluxnode_collaterals: HashSet<OutPoint> = HashSet::new();
    let mut cumulative_sigops: u32 = COINBASE_SIGOP_RESERVE;
    let mut bad_txids: Vec<Hash256> = Vec::new();

    for (tx, &txid) in block.transactions.iter().skip(1).zip(txids.iter().skip(1)) {
        match revalidate_mempool_tx_for_block(
            chainstate,
            &in_block_prevouts,
            &in_block_spent,
            &in_block_sprout_nullifiers,
            &in_block_sapling_nullifiers,
            &in_block_fluxnode_collaterals,
            chain_params,
            flags,
            tx,
            &txid,
            next_height,
            block_time as i64,
        ) {
            Ok(tx_sigops) if cumulative_sigops.saturating_add(tx_sigops) <= MAX_BLOCK_SIGOPS => {
                cumulative_sigops = cumulative_sigops.saturating_add(tx_sigops);
                for input in &tx.vin {
                    in_block_spent.insert(input.prevout.clone());
                }
                for joinsplit in &tx.join_splits {
                    for nullifier in &joinsplit.nullifiers {
                        in_block_sprout_nullifiers.insert(*nullifier);
                    }
                }
                for spend in &tx.shielded_spends {
                    in_block_sapling_nullifiers.insert(spend.nullifier);
                }
                if let Some(collateral) = fluxnode_tx_collateral(tx) {
                    in_block_fluxnode_collaterals.insert(collateral.clone());
                }
                for (vout_idx, output) in tx.vout.iter().enumerate() {
                    if let Ok(index) = u32::try_from(vout_idx) {
                        in_block_prevouts.insert(
                            OutPoint { hash: txid, index },
                            MempoolPrevout {
                                value: output.value,
                                script_pubkey: output.script_pubkey.clone(),
                            },
                        );
                    }
                }
            }
            Ok(_) | Err(_) => {
                bad_txids.push(txid);
            }
        }
    }

    if bad_txids.is_empty() {
        return 0;
    }

    let mut evicted_txids: Vec<Hash256> = Vec::new();
    if let Ok(mut guard) = mempool.lock() {
        for bad_txid in &bad_txids {
            let removed = guard.remove_with_descendants(bad_txid);
            evicted_txids.extend(removed.into_iter().map(|entry| entry.txid));
        }
    }
    if !evicted_txids.is_empty() {
        if let Ok(mut estimator) = fee_estimator.lock() {
            for txid in &evicted_txids {
                estimator.remove_transaction(txid);
            }
        }
    }
    evicted_txids.len()
}

// The writer keeps the marker and tip stable while checking and signing, and
// again while committing. Template assembly and proof checks stay off the lock.
fn verify_mint_tip<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    _writer: &std::sync::MutexGuard<'_, ()>,
    expected: &Hash256,
    next_height: i32,
) -> Result<(), String> {
    if chainstate
        .reorg_fallback()
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Err("reorganization recovery is pending".into());
    }
    match chainstate
        .best_block()
        .map_err(|err| format!("best_block read failed: {err}"))?
    {
        Some(tip) if tip.hash != *expected || tip.height.checked_add(1) != Some(next_height) => {
            Err(format!(
                "tip moved before minting (expected {}, now {})",
                hash256_to_hex(expected),
                hash256_to_hex(&tip.hash)
            ))
        }
        None if next_height != 0 => Err("missing best block tip for non-genesis PON block".into()),
        _ => Ok(()),
    }
}

/// Validates, connects, commits, purges mempool, updates fee estimator, emits ZMQ, and announces
/// a newly minted PON block to connected P2P peers.
///
/// If connecting a mempool-backed candidate block fails due to a stale or invalid mempool
/// transaction, invalid template transactions are evicted from the mempool and block assembly is
/// retried — falling back to a coinbase-only block if necessary so the validator never loses its
/// minting slot to a broken mempool transaction.
#[allow(clippy::too_many_arguments)]
pub fn mint_and_connect_pon_block<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    fee_estimator: &Mutex<FeeEstimator>,
    chain_params: &ChainParams,
    flags: &ValidationFlags,
    identity: &ActiveFluxnodeIdentity,
    block_announce: &broadcast::Sender<Hash256>,
    prev_hash: Hash256,
    next_height: i32,
    block_time: u32,
    bits: u32,
) -> Result<Hash256, String> {
    const MAX_MEMPOOL_TEMPLATE_ATTEMPTS: usize = 2;

    let mut include_mempool = true;
    let mut mempool_attempts = 0usize;

    let (block, txids, block_hash, block_bytes, total_fees) = loop {
        let (mut block, txids, total_fees) = build_unsigned_pon_block(
            chainstate,
            mempool,
            mempool_policy,
            chain_params,
            identity,
            prev_hash,
            next_height,
            block_time,
            bits,
            include_mempool,
        )?;

        // C++ excludes the signature from the PoN header hash.
        let block_hash = block.header.hash();
        {
            let writer = write_lock
                .lock()
                .map_err(|_| "chainstate write lock poisoned".to_string())?;
            verify_mint_tip(chainstate, &writer, &prev_hash, next_height)?;
            block.header.block_sig = identity.sign_pon_block_hash(&block_hash)?;
        }
        let block_bytes = block
            .consensus_encode()
            .map_err(|err| format!("pon block encode failed: {err}"))?;

        // Full structural validation before taking write lock.
        let validated_txids = match validate_block_with_txids(
            &block,
            next_height,
            &chain_params.consensus,
            flags,
        ) {
            Ok(ids) => ids,
            Err(err) => {
                if include_mempool && block.transactions.len() > 1 {
                    mempool_attempts += 1;
                    let evicted = evict_invalid_template_txs(
                        chainstate,
                        mempool,
                        fee_estimator,
                        chain_params,
                        flags,
                        &block,
                        txids.as_slice(),
                        next_height,
                        block_time,
                    );
                    log_warn!(
                            "PONMinter: candidate block self-validation failed at height {} ({err}); evicted {} bad mempool tx(s)",
                            next_height,
                            evicted
                        );
                    if evicted == 0 || mempool_attempts >= MAX_MEMPOOL_TEMPLATE_ATTEMPTS {
                        log_warn!(
                            "PONMinter: falling back to coinbase-only block at height {}",
                            next_height
                        );
                        include_mempool = false;
                    }
                    continue;
                }
                return Err(format!("pon block self-validation failed: {err}"));
            }
        };

        // Hold write_lock across connect + tip re-check + commit so sync_chain and PONMinter never race.
        enum ConnectAttempt {
            Committed,
            RetryableTxFailure(String),
            Fatal(String),
        }

        let attempt = {
            let writer = write_lock
                .lock()
                .map_err(|_| "chainstate write lock poisoned".to_string())?;
            verify_mint_tip(chainstate, &writer, &prev_hash, next_height)?;

            match chainstate.connect_block(
                &block,
                next_height,
                chain_params,
                flags,
                true,
                Some(validated_txids.as_slice()),
                None,
                Some(block_bytes.as_slice()),
                None,
            ) {
                Ok(mut batch) => {
                    chainstate.delete_unconnected_block(&mut batch, &block_hash);
                    match chainstate.commit_batch(batch) {
                        Ok(()) => {
                            // A competing writer can disconnect this block and replay its
                            // transactions as soon as we release the chain writer lock.
                            // Purge mined, conflicting and expired entries exactly once.
                            let purge = crate::purge_mempool_for_connected_block(
                                mempool,
                                next_height,
                                &block,
                                txids.as_slice(),
                            )?;
                            if !purge.removed_txids.is_empty() || !purge.mined_entries.is_empty() {
                                let current_estimate = crate::current_fee_estimate(chainstate);
                                if let Ok(mut estimator) = fee_estimator.lock() {
                                    for txid in &purge.removed_txids {
                                        estimator.remove_transaction(txid);
                                    }
                                    estimator.process_block(
                                        u32::try_from(next_height.max(0)).unwrap_or(0),
                                        purge.mined_entries.as_slice(),
                                        current_estimate,
                                    );
                                }
                            }
                            ConnectAttempt::Committed
                        }
                        Err(err) => {
                            ConnectAttempt::Fatal(format!("pon commit_batch failed: {err}"))
                        }
                    }
                }
                Err(
                    err @ (ChainStateError::Store(_)
                    | ChainStateError::FlatFile(_)
                    | ChainStateError::CorruptIndex(_)),
                ) => ConnectAttempt::Fatal(format!("pon connect_block failed: {err}")),
                Err(err) if include_mempool && block.transactions.len() > 1 => {
                    ConnectAttempt::RetryableTxFailure(err.to_string())
                }
                Err(err) => ConnectAttempt::Fatal(format!("pon connect_block failed: {err}")),
            }
        };

        match attempt {
            ConnectAttempt::Committed => {
                break (block, txids, block_hash, block_bytes, total_fees);
            }
            ConnectAttempt::Fatal(msg) => return Err(msg),
            ConnectAttempt::RetryableTxFailure(err_msg) => {
                mempool_attempts += 1;
                let evicted = evict_invalid_template_txs(
                    chainstate,
                    mempool,
                    fee_estimator,
                    chain_params,
                    flags,
                    &block,
                    txids.as_slice(),
                    next_height,
                    block_time,
                );
                log_warn!(
                    "PONMinter: candidate block connect_block failed at height {} ({err_msg}); evicted {} bad mempool tx(s)",
                    next_height,
                    evicted
                );
                if evicted == 0 || mempool_attempts >= MAX_MEMPOOL_TEMPLATE_ATTEMPTS {
                    log_warn!(
                        "PONMinter: falling back to coinbase-only block at height {}",
                        next_height
                    );
                    include_mempool = false;
                }
            }
        }
    };

    // Emit ZMQ notifications, wake ActiveFluxnode/sync loops, and push to all P2P peers immediately.
    if let Some(zmq_pub) = crate::zmq_publisher() {
        zmq_pub.notify_block_committed(&block_hash, next_height, Some(&block_bytes));
        if zmq_pub.has_topic(crate::zmq::ZmqTopic::HashTx)
            || zmq_pub.has_topic(crate::zmq::ZmqTopic::RawTx)
        {
            for (tx, txid) in block.transactions.iter().zip(txids.iter()) {
                let raw = if zmq_pub.has_topic(crate::zmq::ZmqTopic::RawTx) {
                    tx.consensus_encode().ok()
                } else {
                    None
                };
                zmq_pub.notify_tx(txid, raw.as_deref());
            }
        }
    }
    identity.record_pon_block_minted();
    crate::notify_new_block();
    let _ = block_announce.send(block_hash);

    log_info!(
        "PONMinter: minted block {} at height {} (txs={}, fees={} zat, total_minted={})",
        hash256_to_hex(&block_hash),
        next_height,
        block.transactions.len(),
        total_fees,
        identity.pon_blocks_minted()
    );
    Ok(block_hash)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EligibilityCheck {
    /// Wait and retry without marking `last_attempted_slot` (transient DB error, IBD, burst guard,
    /// or `slot <= last_attempted_slot` without an orphaned minted block).
    RetryAfter(Duration),
    /// Deterministically confirmed not eligible for `slot`.
    NotEligible { slot: u32 },
    /// Eligible at 1-based `rank` for `(tip_hash, slot)`.
    Eligible {
        tip_hash: Hash256,
        next_height: i32,
        prev_time: u32,
        slot: u32,
        rank: usize,
    },
}

enum MintAttemptOutcome {
    PersistenceFailure(String),
    /// Tip moved to an earlier-slot block or wall-clock slot advanced during rank coordination wait.
    Skipped,
    /// Clamped `block_time` exceeded `current_slot`, or a peer's block already claimed `current_slot`.
    SlotExhausted,
    /// Transient chainstate read error occurred before block assembly/signing (do not consume slot).
    TransientError(String),
    /// Proceeded to block assembly, signing, and connect (mark `slot` attempted).
    Attempted(Result<Hash256, String>),
}

enum RankWaitTipCheck {
    Unchanged,
    NewTipInCurrentOrLaterSlot,
    NewTipFromEarlierSlot,
    TransientError,
}

/// Checks whether `block_hash` is still on the active main chain ending at `(tip_hash, tip_height)`.
fn is_block_on_active_chain<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    tip_hash: &Hash256,
    tip_height: i32,
    block_hash: &Hash256,
) -> Result<bool, fluxd_chainstate::state::ChainStateError> {
    if block_hash == tip_hash {
        return Ok(true);
    }
    let Some(entry) = chainstate.header_entry(block_hash)? else {
        return Ok(false);
    };
    if entry.height > tip_height {
        return Ok(false);
    }
    Ok(chainstate.height_hash(entry.height)? == Some(*block_hash))
}

/// Updates the monotonic `last_attempted_slot` guard and tracks our last minted `(slot, hash)`.
fn mark_slot_attempted(
    last_attempted_slot: &mut Option<u32>,
    last_minted_block: &mut Option<(u32, Hash256)>,
    slot: u32,
    minted_hash: Option<Hash256>,
) {
    *last_attempted_slot = Some(last_attempted_slot.map_or(slot, |prev| prev.max(slot)));
    match minted_hash {
        Some(hash) => *last_minted_block = Some((slot, hash)),
        None => {
            if last_minted_block.is_some_and(|(minted_slot, _)| minted_slot <= slot) {
                *last_minted_block = None;
            }
        }
    }
}

/// Evaluates current tip sync status and deterministic PON slot eligibility off the async runtime.
/// Never classifies transient chainstate read errors as `NotEligible` so `last_attempted_slot`
/// is not consumed when storage reads fail transiently.
///
/// Enforces a monotonic `slot <= last_attempted_slot` guard matching C++ `pon-minter.cpp` so we
/// never double-mint or extend our own block in the same slot; the same slot may be retried ONLY
/// if a transient error prevented attempting it OR our previously minted block for that slot was
/// orphaned off the active chain.
fn evaluate_slot_eligibility<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    identity: &ActiveFluxnodeIdentity,
    params: &ChainParams,
    is_regtest: bool,
    last_attempted_slot: Option<u32>,
    last_minted_block: Option<(u32, Hash256)>,
    now: i64,
) -> EligibilityCheck {
    let tip = match chainstate.best_block() {
        Ok(Some(tip)) => tip,
        Ok(None) => return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL),
        Err(err) => {
            log_warn!("PONMinter: best_block read failed: {err}");
            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
        }
    };

    let next_height = tip.height.saturating_add(1);
    if !params.consensus.pon_blocks_active(next_height) {
        return EligibilityCheck::RetryAfter(Duration::from_secs(5));
    }

    let prev_entry = match chainstate.header_entry(&tip.hash) {
        Ok(Some(entry)) => entry,
        Ok(None) => return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL),
        Err(err) => {
            log_warn!("PONMinter: header_entry read failed: {err}");
            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
        }
    };

    // IBD check: skip minting if best block lags behind best header or tip is stale (>24h).
    let header_height = if is_regtest {
        tip.height
    } else {
        match chainstate.best_header() {
            Ok(Some(h)) => h.height,
            Ok(None) => tip.height,
            Err(err) => {
                log_warn!("PONMinter: best_header read failed: {err}");
                return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
            }
        }
    };
    let activity = crate::sync_gate::Activity::Mint {
        tip_age: now.saturating_sub(i64::from(prev_entry.time)),
    };
    if activity.waiting(&params.consensus, Some(&tip), header_height) {
        return EligibilityCheck::RetryAfter(Duration::from_secs(2));
    }

    if !matches!(chainstate.reorg_fallback(), Ok(None)) {
        return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
    }

    // 5-second burst guard matching C++ `pon-minter.cpp:178`.
    if now.saturating_sub(prev_entry.time as i64) < MIN_BLOCK_GAP_SECS {
        return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
    }

    let current_slot = get_slot_number(now, params.consensus.genesis_time, &params.consensus);
    if let Some(last_slot) = last_attempted_slot {
        if current_slot < last_slot {
            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
        }
        if current_slot == last_slot {
            let allow_orphan_retry = match last_minted_block {
                Some((minted_slot, minted_hash)) if minted_slot == current_slot => {
                    match is_block_on_active_chain(chainstate, &tip.hash, tip.height, &minted_hash)
                    {
                        Ok(on_active) => !on_active,
                        Err(err) => {
                            log_warn!(
                                "PONMinter: failed to check active-chain status of minted block {}: {err}",
                                hash256_to_hex(&minted_hash)
                            );
                            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
                        }
                    }
                }
                _ => false,
            };
            if !allow_orphan_retry {
                return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
            }
        }
    }

    // Verify our node is confirmed in the deterministic list (required on mainnet).
    let is_confirmed = match chainstate.fluxnode_record(&identity.collateral) {
        Ok(Some(rec)) => rec.status == FluxnodeStatus::Confirmed,
        Ok(None) => false,
        Err(err) => {
            log_warn!("PONMinter: failed to read active fluxnode record: {err}");
            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
        }
    };
    if !is_confirmed && params.network == Network::Mainnet {
        identity.update_slot_status(current_slot, None);
        return EligibilityCheck::RetryAfter(Duration::from_secs(5));
    }

    // Compute difficulty bits and evaluate rank across all confirmed FluxNodes.
    let bits =
        match chainstate.next_work_required_bits(&tip.hash, next_height, now, &params.consensus) {
            Ok(b) => b,
            Err(err) => {
                log_warn!("PONMinter: next_work_required_bits failed: {err}");
                return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
            }
        };

    let records = match chainstate.fluxnode_records() {
        Ok(records) => records,
        Err(err) => {
            log_warn!("PONMinter: failed to read fluxnode records: {err}");
            return EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL);
        }
    };

    let eligible = eligible_nodes_for_slot(
        &records,
        &tip.hash,
        current_slot,
        bits,
        next_height,
        &params.consensus,
    );
    let rank = node_rank(&eligible, &identity.collateral);
    identity.update_slot_status(current_slot, rank);
    match rank {
        Some(my_rank) => EligibilityCheck::Eligible {
            tip_hash: tip.hash,
            next_height,
            prev_time: prev_entry.time,
            slot: current_slot,
            rank: my_rank,
        },
        None => EligibilityCheck::NotEligible { slot: current_slot },
    }
}

#[allow(clippy::too_many_arguments)]
fn reverify_and_mint_pon_block<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    fee_estimator: &Mutex<FeeEstimator>,
    chain_params: &ChainParams,
    flags: &ValidationFlags,
    identity: &ActiveFluxnodeIdentity,
    block_announce: &broadcast::Sender<Hash256>,
    slot_state_path: &Path,
    tip_hash: Hash256,
    next_height: i32,
    prev_time: u32,
    current_slot: u32,
    my_rank: usize,
) -> MintAttemptOutcome {
    // Post-wait re-verification: slot must still match and tip must still be `tip_hash`.
    let now_after_wait = unix_now_secs();
    let slot_after_wait = get_slot_number(
        now_after_wait,
        chain_params.consensus.genesis_time,
        &chain_params.consensus,
    );
    if slot_after_wait != current_slot {
        log_debug!(
            "PONMinter: slot advanced during rank-{} wait ({} -> {}), skipping",
            my_rank,
            current_slot,
            slot_after_wait
        );
        return MintAttemptOutcome::Skipped;
    }

    // A rank wait can straddle a cancelled trial. Do not reserve a slot
    // against its temporary tip. Signing and publication recheck under lock.
    match chainstate.reorg_fallback() {
        Ok(None) => {}
        Ok(Some(_)) => return MintAttemptOutcome::Skipped,
        Err(err) => return MintAttemptOutcome::TransientError(err.to_string()),
    }
    let current_tip = match chainstate.best_block() {
        Ok(Some(t)) => t,
        Ok(None) => return MintAttemptOutcome::Skipped,
        Err(err) => {
            return MintAttemptOutcome::TransientError(format!(
                "best_block re-check failed before minting: {err}"
            ));
        }
    };
    if current_tip.hash != tip_hash {
        return match chainstate.header_entry(&current_tip.hash) {
            Ok(Some(entry)) => {
                let new_tip_slot = get_slot_number(
                    entry.time as i64,
                    chain_params.consensus.genesis_time,
                    &chain_params.consensus,
                );
                if new_tip_slot >= current_slot {
                    MintAttemptOutcome::SlotExhausted
                } else {
                    MintAttemptOutcome::Skipped
                }
            }
            Ok(None) => MintAttemptOutcome::Skipped,
            Err(err) => MintAttemptOutcome::TransientError(format!(
                "header_entry re-check failed before minting: {err}"
            )),
        };
    }

    let block_time = u32::try_from(now_after_wait.max(prev_time as i64 + 1)).unwrap_or(u32::MAX);
    // Re-check slot if clamped block_time crossed a slot boundary.
    if get_slot_number(
        block_time as i64,
        chain_params.consensus.genesis_time,
        &chain_params.consensus,
    ) != current_slot
    {
        return MintAttemptOutcome::SlotExhausted;
    }

    let mint_bits = match chainstate.next_work_required_bits(
        &tip_hash,
        next_height,
        block_time as i64,
        &chain_params.consensus,
    ) {
        Ok(b) => b,
        Err(err) => {
            return MintAttemptOutcome::TransientError(format!(
                "next_work_required_bits re-check failed: {err}"
            ));
        }
    };

    with_reserved_slot(slot_state_path, &identity.collateral, current_slot, || {
        mint_and_connect_pon_block(
            chainstate,
            write_lock,
            mempool,
            mempool_policy,
            fee_estimator,
            chain_params,
            flags,
            identity,
            block_announce,
            tip_hash,
            next_height,
            block_time,
            mint_bits,
        )
    })
}

// The caller already checked orphan eligibility under the data directory lock. Replace
// even an orphan retry with a durable attempted-only record before invoking the signer.
fn with_reserved_slot(
    path: &Path,
    collateral: &OutPoint,
    slot: u32,
    mint: impl FnOnce() -> Result<Hash256, String>,
) -> MintAttemptOutcome {
    match load_persisted_pon_slot(path, collateral) {
        Err(err) => return MintAttemptOutcome::PersistenceFailure(err),
        Ok((Some(previous), minted))
            if previous > slot || (previous == slot && minted.is_none()) =>
        {
            return MintAttemptOutcome::PersistenceFailure(
                "slot already reserved or regressed".into(),
            );
        }
        _ => {}
    }
    if let Err(err) = save_persisted_pon_slot(path, collateral, slot, None) {
        return MintAttemptOutcome::PersistenceFailure(format!(
            "cannot reserve slot {slot}: {err}"
        ));
    }
    MintAttemptOutcome::Attempted(mint())
}

/// A failed task may have signed. Retain the durable attempt and stop even
/// if saving the final record works. A failed final save also halts minting.
fn finish_slot_attempt(
    identity: &ActiveFluxnodeIdentity,
    path: &Path,
    slot: u32,
    minted: Option<(u32, Hash256)>,
    uncertain: Option<String>,
) -> bool {
    if let Err(err) = save_persisted_pon_slot(path, &identity.collateral, slot, minted) {
        halt_minter(identity, path, "slot record update failed", &err);
        return false;
    }
    if let Some(err) = uncertain {
        halt_minter(identity, path, "mint task outcome unknown", &err);
        return false;
    }
    true
}

/// Long-running Proof-of-Node block production task (`PONMinter`).
#[allow(clippy::too_many_arguments)]
pub async fn pon_minter_loop<S: KeyValueStore + Send + Sync + 'static>(
    identity: Arc<ActiveFluxnodeIdentity>,
    chainstate: Arc<ChainState<S>>,
    write_lock: Arc<Mutex<()>>,
    mempool: Arc<Mutex<Mempool>>,
    mempool_policy: Arc<MempoolPolicy>,
    fee_estimator: Arc<Mutex<FeeEstimator>>,
    peer_registry: Arc<PeerRegistry>,
    params: Arc<ChainParams>,
    flags: ValidationFlags,
    block_announce: broadcast::Sender<Hash256>,
    block_notify: Arc<Notify>,
    slot_state_path: PathBuf,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (mut last_attempted_slot, mut last_minted_block) =
        match load_persisted_pon_slot(&slot_state_path, &identity.collateral) {
            Ok(guard) => guard,
            Err(err) => {
                halt_minter(
                    &identity,
                    &slot_state_path,
                    "slot record unreadable or invalid",
                    &err,
                );
                return;
            }
        };
    identity.set_pon_minter_running(true);
    log_info!(
        "PONMinter started for collateral {}:{} (restored slot {:?})",
        hash256_to_hex(&identity.collateral.hash),
        identity.collateral.index,
        last_attempted_slot
    );
    let is_regtest = params.network == Network::Regtest;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        // Wait until we have peers (except regtest) and a synced tip.
        if !is_regtest && peer_registry.count() == 0 {
            if wait_interruptible(MINTER_POLL_INTERVAL, &block_notify, &mut shutdown_rx).await {
                break;
            }
            continue;
        }

        let eval_cs = Arc::clone(&chainstate);
        let eval_id = Arc::clone(&identity);
        let eval_params = Arc::clone(&params);
        let prev_attempted = last_attempted_slot;
        let prev_minted = last_minted_block;
        let eval_res = tokio::task::spawn_blocking(move || {
            evaluate_slot_eligibility(
                eval_cs.as_ref(),
                eval_id.as_ref(),
                eval_params.as_ref(),
                is_regtest,
                prev_attempted,
                prev_minted,
                unix_now_secs(),
            )
        })
        .await;

        let (tip_hash, next_height, prev_time, current_slot, my_rank) = match eval_res {
            Ok(EligibilityCheck::RetryAfter(dur)) => {
                if wait_interruptible(dur, &block_notify, &mut shutdown_rx).await {
                    break;
                }
                continue;
            }
            Ok(EligibilityCheck::NotEligible { slot }) => {
                mark_slot_attempted(&mut last_attempted_slot, &mut last_minted_block, slot, None);
                if wait_interruptible(MINTER_POLL_INTERVAL, &block_notify, &mut shutdown_rx).await {
                    break;
                }
                continue;
            }
            Ok(EligibilityCheck::Eligible {
                tip_hash,
                next_height,
                prev_time,
                slot,
                rank,
            }) => (tip_hash, next_height, prev_time, slot, rank),
            Err(err) => {
                log_warn!("PONMinter: eligibility task join error: {err}");
                if wait_interruptible(MINTER_POLL_INTERVAL, &block_notify, &mut shutdown_rx).await {
                    break;
                }
                continue;
            }
        };

        // Rank-based coordination delay: wait `my_rank * 4s` (interruptible immediately if a
        // higher-ranked producer's block arrives first!). Do not mark `last_attempted_slot`
        // until pre-mint chainstate reads succeed and block assembly/signing begins (or a peer's
        // block already claims `current_slot`).
        let delay = Duration::from_secs((my_rank as u64).saturating_mul(RANK_DELAY_SECS));
        log_debug!(
            "PONMinter: eligible at slot {} height {} with rank {} (waiting {}s)",
            current_slot,
            next_height,
            my_rank,
            delay.as_secs()
        );
        if !delay.is_zero() {
            let deadline = tokio::time::Instant::now() + delay;
            let mut aborted = false;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let interrupted =
                    wait_for_rank_delay(remaining, &block_notify, &mut shutdown_rx).await;
                if *shutdown_rx.borrow() {
                    break;
                }
                if !interrupted {
                    break;
                }
                // Re-check whether the tip actually moved off the async runtime.
                let check_cs = Arc::clone(&chainstate);
                let check_params = Arc::clone(&params);
                let tip_check = match tokio::task::spawn_blocking(move || {
                    let tip = match check_cs.best_block() {
                        Ok(Some(t)) => t,
                        Ok(None) => return RankWaitTipCheck::NewTipFromEarlierSlot,
                        Err(err) => {
                            log_warn!("PONMinter: best_block read failed during rank wait: {err}");
                            return RankWaitTipCheck::TransientError;
                        }
                    };
                    if tip.hash == tip_hash {
                        return RankWaitTipCheck::Unchanged;
                    }
                    match check_cs.header_entry(&tip.hash) {
                        Ok(Some(entry)) => {
                            let new_tip_slot = get_slot_number(
                                entry.time as i64,
                                check_params.consensus.genesis_time,
                                &check_params.consensus,
                            );
                            if new_tip_slot >= current_slot {
                                RankWaitTipCheck::NewTipInCurrentOrLaterSlot
                            } else {
                                RankWaitTipCheck::NewTipFromEarlierSlot
                            }
                        }
                        Ok(None) => RankWaitTipCheck::NewTipFromEarlierSlot,
                        Err(err) => {
                            log_warn!(
                                "PONMinter: header_entry read failed during rank wait: {err}"
                            );
                            RankWaitTipCheck::TransientError
                        }
                    }
                })
                .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        log_warn!("PONMinter: best_block task join error during rank wait: {err}");
                        RankWaitTipCheck::TransientError
                    }
                };
                match tip_check {
                    RankWaitTipCheck::Unchanged => {}
                    RankWaitTipCheck::NewTipInCurrentOrLaterSlot => {
                        log_debug!(
                            "PONMinter: higher-ranked block arrived during rank-{} wait for slot {}",
                            my_rank,
                            current_slot
                        );
                        mark_slot_attempted(
                            &mut last_attempted_slot,
                            &mut last_minted_block,
                            current_slot,
                            None,
                        );
                        aborted = true;
                        break;
                    }
                    RankWaitTipCheck::NewTipFromEarlierSlot => {
                        log_debug!(
                            "PONMinter: earlier-slot tip update arrived during rank-{} wait for slot {}",
                            my_rank,
                            current_slot
                        );
                        aborted = true;
                        break;
                    }
                    RankWaitTipCheck::TransientError => {
                        aborted = true;
                        break;
                    }
                }
            }
            if *shutdown_rx.borrow() {
                break;
            }
            if aborted {
                continue;
            }
        }

        let cs = Arc::clone(&chainstate);
        let wl = Arc::clone(&write_lock);
        let mp = Arc::clone(&mempool);
        let policy = Arc::clone(&mempool_policy);
        let fe = Arc::clone(&fee_estimator);
        let cp = Arc::clone(&params);
        let fl = flags.clone();
        let id = Arc::clone(&identity);
        let ba = block_announce.clone();
        let slot_path = slot_state_path.clone();

        let res = tokio::task::spawn_blocking(move || {
            reverify_and_mint_pon_block(
                cs.as_ref(),
                wl.as_ref(),
                mp.as_ref(),
                policy.as_ref(),
                fe.as_ref(),
                cp.as_ref(),
                &fl,
                id.as_ref(),
                &ba,
                &slot_path,
                tip_hash,
                next_height,
                prev_time,
                current_slot,
                my_rank,
            )
        })
        .await;

        let (minted, halt_after_attempt) = match res {
            Ok(MintAttemptOutcome::PersistenceFailure(err)) => {
                halt_minter(&identity, &slot_state_path, "slot reservation failed", &err);
                break;
            }
            Ok(MintAttemptOutcome::Skipped) => continue,
            Ok(MintAttemptOutcome::TransientError(err)) => {
                log_warn!("PONMinter: {err}");
                if wait_interruptible(MINTER_POLL_INTERVAL, &block_notify, &mut shutdown_rx).await {
                    break;
                }
                continue;
            }
            Ok(MintAttemptOutcome::Attempted(Ok(hash))) => (Some(hash), None),
            Ok(MintAttemptOutcome::Attempted(Err(err))) => {
                log_warn!("PONMinter: failed to mint block at height {next_height}: {err}");
                (None, None)
            }
            Ok(MintAttemptOutcome::SlotExhausted) => (None, None),
            // A failed task may already have signed. Keep the durable reservation and halt.
            Err(err) => (None, Some(format!("uncertain mint task outcome: {err}"))),
        };
        mark_slot_attempted(
            &mut last_attempted_slot,
            &mut last_minted_block,
            current_slot,
            minted,
        );
        if !finish_slot_attempt(
            &identity,
            &slot_state_path,
            current_slot,
            last_minted_block,
            halt_after_attempt,
        ) {
            break;
        }
    }

    identity.set_pon_minter_running(false);
    log_info!("PONMinter stopped");
}

/// Waits for `duration`, returning `true` if shutdown was signaled.
async fn wait_interruptible(
    duration: Duration,
    block_notify: &Notify,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = block_notify.notified() => false,
        _ = shutdown_rx.changed() => *shutdown_rx.borrow(),
    }
}

/// Waits for rank-coordination `duration`, returning `true` if interrupted early by a new block
/// or shutdown.
async fn wait_for_rank_delay(
    duration: Duration,
    block_notify: &Notify,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = block_notify.notified() => true,
        _ = shutdown_rx.changed() => true,
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn tx_is_final(tx: &Transaction, height: i32, block_time: i64) -> bool {
    const LOCKTIME_THRESHOLD: i64 = 500_000_000;
    if tx.lock_time == 0 {
        return true;
    }
    let lock_time = tx.lock_time as i64;
    let compare = if lock_time < LOCKTIME_THRESHOLD {
        height as i64
    } else {
        block_time
    };
    if lock_time < compare {
        return true;
    }
    tx.vin.iter().all(|input| input.sequence == u32::MAX)
}

fn tx_is_expired(tx: &Transaction, height: i32) -> bool {
    if tx.expiry_height == 0 || height < 0 {
        return false;
    }
    (height as u32) > tx.expiry_height
}

fn compute_merkle_root(txids: &[Hash256]) -> Hash256 {
    if txids.is_empty() {
        return [0u8; 32];
    }
    let mut layer = txids.to_vec();
    while layer.len() > 1 {
        let size = layer.len();
        let mut next = Vec::with_capacity(size.div_ceil(2));
        let mut i = 0usize;
        while i < size {
            let i2 = if i + 1 < size { i + 1 } else { i };
            let mut buf = [0u8; 64];
            buf[..32].copy_from_slice(&layer[i]);
            buf[32..].copy_from_slice(&layer[i2]);
            next.push(sha256d(&buf));
            i += 2;
        }
        layer = next;
    }
    layer[0]
}

fn script_push_int(value: i64) -> Vec<u8> {
    const OP_0: u8 = 0x00;
    const OP_1NEGATE: u8 = 0x4f;
    const OP_1: u8 = 0x51;
    if value == 0 {
        return vec![OP_0];
    }
    if value == -1 {
        return vec![OP_1NEGATE];
    }
    if (1..=16).contains(&value) {
        return vec![OP_1 + (value as u8 - 1)];
    }
    let mut abs = value.unsigned_abs();
    let mut data = Vec::new();
    while abs > 0 {
        data.push((abs & 0xff) as u8);
        abs >>= 8;
    }
    if let Some(last) = data.last_mut() {
        if (*last & 0x80) != 0 {
            data.push(if value < 0 { 0x80 } else { 0x00 });
        } else if value < 0 {
            *last |= 0x80;
        }
    }
    let mut script = Vec::with_capacity(1 + data.len());
    script.push(data.len() as u8);
    script.extend_from_slice(&data);
    script
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active_fluxnode::ActiveFluxnodeConfig;
    use crate::mempool::MempoolEntry;
    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::utxo::OutPointKey;
    use fluxd_consensus::params::chain_params;
    use fluxd_fluxnode::storage::{dedupe_key, FluxnodeRecord};
    use fluxd_pon::validation::{validate_pon_header, validate_pon_signature};
    use fluxd_primitives::secret_key_to_wif;
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::{Column, WriteBatch};

    fn make_record(collateral: OutPoint, pubkey: &[u8], status: FluxnodeStatus) -> FluxnodeRecord {
        let key_id = dedupe_key(pubkey);
        FluxnodeRecord {
            collateral,
            status,
            tier: 1,
            start_height: 1,
            confirmed_height: 1,
            last_confirmed_height: 1,
            last_paid_height: 0,
            collateral_value: 1_000 * 100_000_000,
            operator_pubkey: key_id,
            collateral_pubkey: Some(key_id),
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1:16125".to_string(),
            ip_raw: None,
        }
    }

    #[test]
    fn eligible_node_sorting_matches_cpp_uint256_memcmp() {
        // In C++, `base_blob::operator<` compares raw bytes lexicographically (`memcmp`).
        // Ensure `[0x00, ..., 0xff]` sorts BEFORE `[0x01, ..., 0x00]` (matching C++, NOT U256 LE).
        let mut h_low = [0u8; 32];
        h_low[0] = 0x00;
        h_low[31] = 0xff;
        let mut h_high = [0u8; 32];
        h_high[0] = 0x01;
        h_high[31] = 0x00;

        let a = EligibleNodeInfo {
            collateral: OutPoint {
                hash: [1u8; 32],
                index: 0,
            },
            pon_hash: h_low,
        };
        let b = EligibleNodeInfo {
            collateral: OutPoint {
                hash: [2u8; 32],
                index: 0,
            },
            pon_hash: h_high,
        };
        let mut list = vec![b.clone(), a.clone()];
        list.sort();
        assert_eq!(list[0], a);
        assert_eq!(list[1], b);
        assert_eq!(node_rank(&list, &a.collateral), Some(1));
        assert_eq!(node_rank(&list, &b.collateral), Some(2));
    }

    #[test]
    fn cpfp_selector_pulls_zero_fee_parent_with_high_fee_child() {
        let policy = MempoolPolicy::standard(1_000, false);
        let mut mempool = Mempool::new(10 * 1024 * 1024);

        // Low-fee independent tx: 500 zat / 250 bytes = 2 zat/B
        let mut low_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x11; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 100_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let low_txid = low_tx.txid().expect("txid");

        // Parent tx: 0 fee / 200 bytes (would be skipped alone by min_relay_fee!)
        let mut parent_tx = low_tx.clone();
        parent_tx.vin[0].prevout.hash = [0x22; 32];
        let parent_txid = parent_tx.txid().expect("txid");

        // High-fee CPFP child spending parent: 10_000 zat / 200 bytes -> package rate = 25 zat/B!
        let mut child_tx = low_tx.clone();
        child_tx.vin[0].prevout.hash = parent_txid;
        child_tx.vout[0].value = 90_000;
        let child_txid = child_tx.txid().expect("txid");
        let _ = (&mut low_tx, &mut parent_tx, &mut child_tx);

        mempool
            .insert(MempoolEntry {
                txid: low_txid,
                tx: low_tx,
                raw: vec![0u8; 250],
                fee: 500,
                fee_delta: 0,
                priority_delta: 0.0,
                height: 100,
                time: 1_700_000_000,
                value_in: 100_500,
                modified_size: 250,
                priority: 0.0,
                was_clear_at_entry: true,
                parents: vec![],
                spent_outpoints: vec![OutPoint {
                    hash: [0x11; 32],
                    index: 0,
                }],
                sigops: 0,
            })
            .expect("insert low");
        mempool
            .insert(MempoolEntry {
                txid: parent_txid,
                tx: parent_tx,
                raw: vec![0u8; 200],
                fee: 0,
                fee_delta: 0,
                priority_delta: 0.0,
                height: 100,
                time: 1_700_000_000,
                value_in: 100_000,
                modified_size: 200,
                priority: 0.0,
                was_clear_at_entry: true,
                parents: vec![],
                spent_outpoints: vec![OutPoint {
                    hash: [0x22; 32],
                    index: 0,
                }],
                sigops: 0,
            })
            .expect("insert parent");
        mempool
            .insert(MempoolEntry {
                txid: child_txid,
                tx: child_tx,
                raw: vec![0u8; 200],
                fee: 10_000,
                fee_delta: 0,
                priority_delta: 0.0,
                height: 100,
                time: 1_700_000_000,
                value_in: 100_000,
                modified_size: 200,
                priority: 0.0,
                was_clear_at_entry: true,
                parents: vec![parent_txid],
                spent_outpoints: vec![OutPoint {
                    hash: parent_txid,
                    index: 0,
                }],
                sigops: 0,
            })
            .expect("insert child");

        let selection = select_mempool_txs_cpfp(
            &mempool,
            &policy,
            101,
            1_700_000_100,
            1_000_000,
            MAX_BLOCK_SIGOPS,
            0,
        )
        .expect("cpfp selection");

        // Parent + child package (25 zat/B) MUST be selected BEFORE standalone low_tx (2 zat/B),
        // and parent MUST precede child in topological order!
        assert_eq!(selection.transactions.len(), 3);
        assert_eq!(selection.transactions[0].txid, parent_txid);
        assert_eq!(selection.transactions[1].txid, child_txid);
        assert_eq!(selection.transactions[2].txid, low_txid);
        assert_eq!(selection.total_fees, 10_500);
    }

    #[test]
    fn build_and_connect_signed_pon_block_on_regtest() {
        let mut params = chain_params(Network::Regtest);
        // Activate PON starting at height 1 for this unit test.
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;

        let store = Arc::new(MemoryStore::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("fluxd-pon-minter-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let blocks_store =
            FlatFileStore::new(tmp_dir.join("blocks"), 16 * 1024 * 1024).expect("blocks store");
        let undo_store =
            FlatFileStore::new(tmp_dir.join("undo"), 16 * 1024 * 1024).expect("undo store");
        let chainstate = ChainState::new(store, blocks_store, undo_store);

        // Build & connect a regtest genesis block.
        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let genesis_txid = genesis_coinbase.txid().expect("genesis txid");
        let genesis_time = params.consensus.genesis_time as u32;
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_txid,
                final_sapling_root: [0u8; 32],
                time: genesis_time,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_hash = genesis.header.hash();
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis_hash;
        params.consensus.checkpoints.clear();

        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut genesis_hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut genesis_hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(genesis_hdr_batch)
            .expect("commit genesis header");
        let batch = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(batch).expect("commit genesis");

        // Create an active FluxNode identity and register it as Confirmed in chainstate.
        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Regtest, true);
        let collateral = OutPoint {
            hash: [0x99u8; 32],
            index: 0,
        };
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(zeroize::Zeroizing::new(wif)),
            outpoint_hash: Some(hash256_to_hex(&collateral.hash)),
            outpoint_index: Some(collateral.index),
            arcane: false,
            pon_minter: true,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Regtest).expect("active identity");

        // Persist confirmed FluxNode record + operator pubkey into chainstate so validate_pon_signature finds it.
        let rec = make_record(
            collateral.clone(),
            &identity.public_key_bytes,
            FluxnodeStatus::Confirmed,
        );
        let mut fn_batch = WriteBatch::new();
        fn_batch.put(
            Column::FluxnodeKey,
            rec.operator_pubkey.0,
            identity.public_key_bytes.clone(),
        );
        fn_batch.put(
            Column::Fluxnode,
            OutPointKey::new(&collateral).as_bytes(),
            rec.encode(),
        );
        chainstate.commit_batch(fn_batch).expect("commit fluxnode");

        let block_time = genesis.header.time.saturating_add(30);
        let bits = chainstate
            .next_work_required_bits(&genesis_hash, 1, block_time as i64, &params.consensus)
            .expect("bits");

        // Verify eligibility list includes our node at rank 1.
        let records = chainstate.fluxnode_records().expect("records");
        let slot = get_slot_number(
            block_time as i64,
            params.consensus.genesis_time,
            &params.consensus,
        );
        let eligible =
            eligible_nodes_for_slot(&records, &genesis_hash, slot, bits, 1, &params.consensus);
        assert_eq!(node_rank(&eligible, &collateral), Some(1));

        // Mint and connect the PON block end-to-end!
        let write_lock = Mutex::new(());
        let policy = MempoolPolicy::standard(1_000, false);
        let mempool = Mutex::new(Mempool::new(10 * 1024 * 1024));
        let fee_estimator = Mutex::new(FeeEstimator::new(1_000));
        let (block_announce, mut rx) = broadcast::channel(8);

        let mint = || {
            mint_and_connect_pon_block(
                &chainstate,
                &write_lock,
                &mempool,
                &policy,
                &fee_estimator,
                &params,
                &flags,
                &identity,
                &block_announce,
                genesis_hash,
                1,
                block_time,
                bits,
            )
        };
        let mut trial = WriteBatch::new();
        trial.put(
            Column::Meta,
            fluxd_chainstate::state::REORG_FALLBACK,
            genesis_hash,
        );
        chainstate.commit_batch(trial).unwrap();
        assert!(mint().unwrap_err().contains("reorganization recovery"));
        assert_eq!(identity.pon_blocks_minted(), 0);
        assert!(rx.try_recv().is_err());
        assert_eq!(chainstate.best_block().unwrap().unwrap().hash, genesis_hash);
        chainstate.finish_reorg().unwrap();
        let minted_hash = mint().expect("mint and connect PON block");

        assert_eq!(identity.pon_blocks_minted(), 1);
        assert_eq!(rx.try_recv().ok(), Some(minted_hash));

        // Verify best tip advanced to height 1 with our minted PON block and passes standalone PON checks.
        let tip = chainstate.best_block().expect("best").expect("tip");
        assert_eq!(tip.height, 1);
        assert_eq!(tip.hash, minted_hash);

        let loc = chainstate
            .block_location(&minted_hash)
            .expect("loc")
            .expect("some loc");
        let raw = chainstate.read_block(loc).expect("read block");
        let decoded = Block::consensus_decode(&raw).expect("decode minted block");
        assert!(decoded.header.is_pon());
        validate_pon_header(&decoded.header, 1, &params.consensus).expect("pon header valid");
        validate_pon_signature(
            &decoded.header,
            &params.consensus,
            &identity.public_key_bytes,
        )
        .expect("pon sig valid");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    struct TransientErrorStore {
        inner: MemoryStore,
        fail_fluxnode_scan: std::sync::atomic::AtomicBool,
    }

    impl KeyValueStore for TransientErrorStore {
        fn get(
            &self,
            column: Column,
            key: &[u8],
        ) -> Result<Option<Vec<u8>>, fluxd_storage::StoreError> {
            self.inner.get(column, key)
        }

        fn put(
            &self,
            column: Column,
            key: &[u8],
            value: &[u8],
        ) -> Result<(), fluxd_storage::StoreError> {
            self.inner.put(column, key, value)
        }

        fn delete(&self, column: Column, key: &[u8]) -> Result<(), fluxd_storage::StoreError> {
            self.inner.delete(column, key)
        }

        fn scan_prefix(
            &self,
            column: Column,
            prefix: &[u8],
        ) -> Result<fluxd_storage::ScanResult, fluxd_storage::StoreError> {
            if column == Column::Fluxnode
                && self
                    .fail_fluxnode_scan
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(fluxd_storage::StoreError::Backend(
                    "simulated transient fluxnode scan failure".to_string(),
                ));
            }
            self.inner.scan_prefix(column, prefix)
        }

        fn for_each_prefix<'a>(
            &self,
            column: Column,
            prefix: &[u8],
            visitor: &mut fluxd_storage::PrefixVisitor<'a>,
        ) -> Result<(), fluxd_storage::StoreError> {
            if column == Column::Fluxnode
                && self
                    .fail_fluxnode_scan
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(fluxd_storage::StoreError::Backend(
                    "simulated transient fluxnode scan failure".to_string(),
                ));
            }
            self.inner.for_each_prefix(column, prefix, visitor)
        }

        fn snapshot(&self) -> Box<dyn fluxd_storage::ReadSnapshot> {
            self.inner.snapshot()
        }

        fn write_batch(&self, batch: &WriteBatch) -> Result<(), fluxd_storage::StoreError> {
            self.inner.write_batch(batch)
        }
    }

    #[test]
    fn eligibility_keyed_by_tip_hash_and_slot_does_not_consume_slot_on_transient_errors() {
        let mut params = chain_params(Network::Regtest);
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;
        params.consensus.checkpoints.clear();

        let store = Arc::new(TransientErrorStore {
            inner: MemoryStore::new(),
            fail_fluxnode_scan: std::sync::atomic::AtomicBool::new(false),
        });
        let tmp_dir = std::env::temp_dir().join(format!(
            "fluxd-pon-minter-eligibility-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let blocks_store =
            FlatFileStore::new(tmp_dir.join("blocks"), 16 * 1024 * 1024).expect("blocks store");
        let undo_store =
            FlatFileStore::new(tmp_dir.join("undo"), 16 * 1024 * 1024).expect("undo store");
        let chainstate = ChainState::new(Arc::clone(&store), blocks_store, undo_store);

        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let genesis_txid = genesis_coinbase.txid().expect("genesis txid");
        let genesis_time = params.consensus.genesis_time as u32;
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_txid,
                final_sapling_root: [0u8; 32],
                time: genesis_time,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_hash = genesis.header.hash();
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis_hash;

        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate.commit_batch(hdr_batch).expect("commit header");
        let conn = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(conn).expect("commit genesis");

        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Regtest, true);
        let collateral = OutPoint {
            hash: [0x99u8; 32],
            index: 0,
        };
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(zeroize::Zeroizing::new(wif)),
            outpoint_hash: Some(hash256_to_hex(&collateral.hash)),
            outpoint_index: Some(collateral.index),
            arcane: false,
            pon_minter: true,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Regtest).expect("active identity");
        let rec = make_record(
            collateral.clone(),
            &identity.public_key_bytes,
            FluxnodeStatus::Confirmed,
        );
        let mut fn_batch = WriteBatch::new();
        fn_batch.put(
            Column::FluxnodeKey,
            rec.operator_pubkey.0,
            identity.public_key_bytes.clone(),
        );
        fn_batch.put(
            Column::Fluxnode,
            OutPointKey::new(&collateral).as_bytes(),
            rec.encode(),
        );
        chainstate.commit_batch(fn_batch).expect("commit fluxnode");
        store
            .fail_fluxnode_scan
            .store(true, std::sync::atomic::Ordering::Release);

        let now = genesis_time as i64 + 30;
        let slot = get_slot_number(now, params.consensus.genesis_time, &params.consensus);

        // 1. Transient fluxnode scan failure must return RetryAfter (NOT NotEligible), so the slot is not consumed.
        let transient =
            evaluate_slot_eligibility(&chainstate, &identity, &params, true, None, None, now);
        assert_eq!(
            transient,
            EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL)
        );

        // 2. Once transient error clears, the same slot is immediately eligible!
        store
            .fail_fluxnode_scan
            .store(false, std::sync::atomic::Ordering::Release);
        let ok = evaluate_slot_eligibility(&chainstate, &identity, &params, true, None, None, now);
        assert_eq!(
            ok,
            EligibilityCheck::Eligible {
                tip_hash: genesis_hash,
                next_height: 1,
                prev_time: genesis_time,
                slot,
                rank: 1,
            }
        );

        // 3. Monotonic slot guard: `slot <= last_attempted_slot` skips when we have no orphaned
        //    minted block for that slot (both equal slot and lower slot).
        let already_tried =
            evaluate_slot_eligibility(&chainstate, &identity, &params, true, Some(slot), None, now);
        assert_eq!(
            already_tried,
            EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL)
        );
        let older_slot = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            Some(slot + 1),
            None,
            now,
        );
        assert_eq!(
            older_slot,
            EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL)
        );

        // 4. Mint our own block B1 in `slot` and record `(slot, B1)`. Even after the 5-second
        //    burst guard expires within the same 30-second slot, we MUST NOT extend our own block!
        let block1_time = genesis_time + 30;
        let bits1 = chainstate
            .next_work_required_bits(&genesis_hash, 1, block1_time as i64, &params.consensus)
            .expect("bits1");
        let write_lock = Mutex::new(());
        let policy = MempoolPolicy::standard(1_000, false);
        let mempool = Mutex::new(Mempool::new(10 * 1024 * 1024));
        let fee_estimator = Mutex::new(FeeEstimator::new(1_000));
        let (block_announce, _rx) = broadcast::channel(8);

        let minted_b1 = mint_and_connect_pon_block(
            &chainstate,
            &write_lock,
            &mempool,
            &policy,
            &fee_estimator,
            &params,
            &flags,
            &identity,
            &block_announce,
            genesis_hash,
            1,
            block1_time,
            bits1,
        )
        .expect("mint B1");

        let mut last_attempted_slot: Option<u32> = None;
        let mut last_minted_block: Option<(u32, Hash256)> = None;
        mark_slot_attempted(
            &mut last_attempted_slot,
            &mut last_minted_block,
            slot,
            Some(minted_b1),
        );

        let later_same_slot = block1_time as i64 + 10;
        assert_eq!(
            get_slot_number(
                later_same_slot,
                params.consensus.genesis_time,
                &params.consensus
            ),
            slot
        );
        let same_slot_own_tip = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            last_attempted_slot,
            last_minted_block,
            later_same_slot,
        );
        assert_eq!(
            same_slot_own_tip,
            EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL),
            "must never extend our own minted block in the same slot"
        );

        // 5. Even if another block B2 extends our B1 within the same slot, B1 is still on the
        //    active chain, so we must NOT retry in the same slot.
        let block2_time = block1_time + 1;
        let bits2 = chainstate
            .next_work_required_bits(&minted_b1, 2, block2_time as i64, &params.consensus)
            .expect("bits2");
        let minted_b2 = mint_and_connect_pon_block(
            &chainstate,
            &write_lock,
            &mempool,
            &policy,
            &fee_estimator,
            &params,
            &flags,
            &identity,
            &block_announce,
            minted_b1,
            2,
            block2_time,
            bits2,
        )
        .expect("connect B2 extending B1");
        assert_eq!(
            evaluate_slot_eligibility(
                &chainstate,
                &identity,
                &params,
                true,
                last_attempted_slot,
                last_minted_block,
                block2_time as i64 + 10,
            ),
            EligibilityCheck::RetryAfter(MINTER_POLL_INTERVAL),
            "must not retry same slot while our minted block remains an active ancestor"
        );

        // 6. Now orphan B1 (disconnect B2 and B1, then connect a competing block C1 at height 1).
        //    Because B1 is NO LONGER on the active chain, retrying the same slot IS allowed!
        let disc2 = chainstate
            .disconnect_block(&minted_b2)
            .expect("disconnect B2");
        chainstate.commit_batch(disc2).expect("commit disc B2");
        let disc1 = chainstate
            .disconnect_block(&minted_b1)
            .expect("disconnect B1");
        chainstate.commit_batch(disc1).expect("commit disc B1");

        let competing_time = genesis_time + 31;
        let competing_bits = chainstate
            .next_work_required_bits(&genesis_hash, 1, competing_time as i64, &params.consensus)
            .expect("competing bits");
        let competing_c1 = mint_and_connect_pon_block(
            &chainstate,
            &write_lock,
            &mempool,
            &policy,
            &fee_estimator,
            &params,
            &flags,
            &identity,
            &block_announce,
            genesis_hash,
            1,
            competing_time,
            competing_bits,
        )
        .expect("connect competing block C1");
        assert_ne!(competing_c1, minted_b1);

        let after_orphan_now = competing_time as i64 + 10;
        assert_eq!(
            get_slot_number(
                after_orphan_now,
                params.consensus.genesis_time,
                &params.consensus
            ),
            slot
        );
        let orphan_retry = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            last_attempted_slot,
            last_minted_block,
            after_orphan_now,
        );
        assert_eq!(
            orphan_retry,
            EligibilityCheck::Eligible {
                tip_hash: competing_c1,
                next_height: 2,
                prev_time: competing_time,
                slot,
                rank: 1,
            },
            "must allow retrying the same slot when our minted block was orphaned"
        );

        // 7. Advancing to the next slot is always evaluated normally.
        let next_slot_now = genesis_time as i64 + 60;
        let next_slot = get_slot_number(
            next_slot_now,
            params.consensus.genesis_time,
            &params.consensus,
        );
        assert_eq!(next_slot, slot + 1);
        let next_slot_eval = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            last_attempted_slot,
            last_minted_block,
            next_slot_now,
        );
        assert_eq!(
            next_slot_eval,
            EligibilityCheck::Eligible {
                tip_hash: competing_c1,
                next_height: 2,
                prev_time: competing_time,
                slot: next_slot,
                rank: 1,
            }
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cpfp_selector_caps_p2sh_sigops_at_max_block_sigops() {
        use crate::mempool::build_mempool_entry;
        use fluxd_chainstate::utxo::UtxoEntry;
        use fluxd_primitives::hash::hash160;

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let store = Arc::new(MemoryStore::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "fluxd-pon-minter-p2sh-sigops-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let blocks_store =
            FlatFileStore::new(tmp_dir.join("blocks"), 16 * 1024 * 1024).expect("blocks store");
        let undo_store =
            FlatFileStore::new(tmp_dir.join("undo"), 16 * 1024 * 1024).expect("undo store");
        let chainstate = ChainState::new(store, blocks_store, undo_store);

        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_coinbase.txid().expect("genesis txid"),
                final_sapling_root: [0u8; 32],
                time: params.consensus.genesis_time as u32,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis.header.hash();

        let flags = ValidationFlags {
            check_pow: false,
            check_script: true,
            check_shielded: false,
            ..Default::default()
        };
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate.commit_batch(hdr_batch).expect("commit header");
        let conn = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(conn).expect("commit genesis");

        // Build a valid P2SH redeem script carrying 3,000 P2SH sigops and 0 legacy sigops:
        // OP_1 OP_IF OP_1 OP_ELSE <150x OP_CHECKMULTISIG> OP_ENDIF.
        let mut redeem = vec![0x51, 0x63, 0x51, 0x67];
        redeem.extend(std::iter::repeat_n(0xaeu8, 150));
        redeem.push(0x68);
        let mut p2sh_spk = Vec::with_capacity(23);
        p2sh_spk.push(0xa9);
        p2sh_spk.push(0x14);
        p2sh_spk.extend_from_slice(&hash160(&redeem));
        p2sh_spk.push(0x87);

        let mut script_sig = Vec::with_capacity(2 + redeem.len());
        script_sig.push(0x4c); // OP_PUSHDATA1
        script_sig.push(redeem.len() as u8);
        script_sig.extend_from_slice(&redeem);

        let policy = MempoolPolicy::standard(1_000, false);
        let mut mempool = Mempool::new(10 * 1024 * 1024);

        // Insert 7 transactions, each spending 1 P2SH input = 3,000 P2SH sigops (0 legacy sigops,
        // within the unconditional 4,000 per-tx standard sigop cap).
        // Total across all 7 = 21,000 > MAX_BLOCK_SIGOPS (20,000).
        for tx_idx in 0u8..7u8 {
            let mut vin = Vec::new();
            let mut utxo_batch = WriteBatch::new();
            for inp_idx in 0u32..1u32 {
                let outpoint = OutPoint {
                    hash: [0x40 + tx_idx; 32],
                    index: inp_idx,
                };
                let utxo = UtxoEntry {
                    value: 50_000,
                    script_pubkey: p2sh_spk.clone(),
                    height: 0,
                    tx_version: None,
                    is_coinbase: false,
                };
                utxo_batch.put(
                    Column::Utxo,
                    OutPointKey::new(&outpoint).as_bytes(),
                    utxo.encode(),
                );
                vin.push(TxIn {
                    prevout: outpoint,
                    script_sig: script_sig.clone(),
                    sequence: u32::MAX,
                });
            }
            chainstate.commit_batch(utxo_batch).expect("commit utxos");

            let tx = Transaction {
                f_overwintered: false,
                version: 1,
                version_group_id: 0,
                vin,
                vout: vec![TxOut {
                    value: 40_000 - i64::from(tx_idx) * 1_000,
                    script_pubkey: vec![0x51], // 0 legacy sigops
                }],
                lock_time: 0,
                expiry_height: 0,
                value_balance: 0,
                shielded_spends: Vec::new(),
                shielded_outputs: Vec::new(),
                join_splits: Vec::new(),
                join_split_pub_key: [0u8; 32],
                join_split_sig: [0u8; 64],
                binding_sig: [0u8; 64],
                fluxnode: None,
            };
            let raw = tx.consensus_encode().expect("encode tx");
            let entry = build_mempool_entry(
                &chainstate,
                &HashMap::new(),
                &params,
                &flags,
                &policy,
                tx,
                raw,
                false,
            )
            .expect("build P2SH mempool entry");
            assert_eq!(entry.sigops, 3_000);
            mempool.insert(entry).expect("insert into mempool");
        }

        let selection = select_mempool_txs_cpfp(
            &mempool,
            &policy,
            1,
            i64::from(params.consensus.genesis_time) + 30,
            1_000_000,
            MAX_BLOCK_SIGOPS,
            0,
        )
        .expect("cpfp selection");

        // Must select at most 6 txs (18,000 <= 20,000), NEVER all 7 (21,000 > 20,000).
        assert_eq!(selection.transactions.len(), 6);
        let total_selected_sigops: u32 = selection.transactions.iter().map(|t| t.sigops).sum();
        assert_eq!(total_selected_sigops, 18_000);
        assert!(total_selected_sigops <= MAX_BLOCK_SIGOPS);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn pon_minter_evicts_bad_mempool_tx_and_falls_back_to_coinbase_only() {
        use crate::mempool::build_mempool_entry;
        use fluxd_chainstate::utxo::UtxoEntry;

        let mut params = chain_params(Network::Regtest);
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;
        params.consensus.checkpoints.clear();

        let store = Arc::new(MemoryStore::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "fluxd-pon-minter-recovery-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let blocks_store =
            FlatFileStore::new(tmp_dir.join("blocks"), 16 * 1024 * 1024).expect("blocks store");
        let undo_store =
            FlatFileStore::new(tmp_dir.join("undo"), 16 * 1024 * 1024).expect("undo store");
        let chainstate = ChainState::new(store, blocks_store, undo_store);

        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let genesis_time = params.consensus.genesis_time as u32;
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_coinbase.txid().expect("genesis txid"),
                final_sapling_root: [0u8; 32],
                time: genesis_time,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_hash = genesis.header.hash();
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis_hash;

        let flags = ValidationFlags {
            check_pow: false,
            check_script: true,
            check_shielded: false,
            ..Default::default()
        };
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate.commit_batch(hdr_batch).expect("commit header");
        let conn = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(conn).expect("commit genesis");

        // Register active confirmed FluxNode.
        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Regtest, true);
        let collateral = OutPoint {
            hash: [0x99u8; 32],
            index: 0,
        };
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(zeroize::Zeroizing::new(wif)),
            outpoint_hash: Some(hash256_to_hex(&collateral.hash)),
            outpoint_index: Some(collateral.index),
            arcane: false,
            pon_minter: true,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Regtest).expect("active identity");
        let rec = make_record(
            collateral.clone(),
            &identity.public_key_bytes,
            FluxnodeStatus::Confirmed,
        );
        let mut fn_batch = WriteBatch::new();
        fn_batch.put(
            Column::FluxnodeKey,
            rec.operator_pubkey.0,
            identity.public_key_bytes.clone(),
        );
        fn_batch.put(
            Column::Fluxnode,
            OutPointKey::new(&collateral).as_bytes(),
            rec.encode(),
        );

        // Seed a valid spendable UTXO for `good_tx`.
        let good_prevout = OutPoint {
            hash: [0x55; 32],
            index: 0,
        };
        fn_batch.put(
            Column::Utxo,
            OutPointKey::new(&good_prevout).as_bytes(),
            UtxoEntry {
                value: 100_000,
                script_pubkey: vec![0x51],
                height: 0,
                tx_version: None,
                is_coinbase: false,
            }
            .encode(),
        );
        chainstate
            .commit_batch(fn_batch)
            .expect("commit fluxnode + utxo");

        let write_lock = Mutex::new(());
        let policy = MempoolPolicy::standard(1_000, false);
        let mempool = Mutex::new(Mempool::new(10 * 1024 * 1024));
        let fee_estimator = Mutex::new(FeeEstimator::new(1_000));
        let (block_announce, _rx) = broadcast::channel(8);

        // 1. Mixed mempool: 1 valid tx + 1 stale/broken tx spending a nonexistent UTXO.
        let good_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: good_prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 95_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let good_raw = good_tx.consensus_encode().expect("encode good_tx");
        let good_entry = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            good_tx,
            good_raw,
            false,
        )
        .expect("build good_tx");
        let good_txid = good_entry.txid;

        let bad_prevout = OutPoint {
            hash: [0xde; 32],
            index: 0,
        };
        let bad_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: bad_prevout.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 90_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let bad_txid = bad_tx.txid().expect("bad txid");
        let bad_raw = bad_tx.consensus_encode().expect("bad raw");
        {
            let mut guard = mempool.lock().expect("lock mempool");
            guard.insert(good_entry).expect("insert good");
            guard
                .insert(MempoolEntry {
                    txid: bad_txid,
                    tx: bad_tx,
                    raw: bad_raw.clone(),
                    time: genesis_time as u64,
                    height: 0,
                    fee: 20_000, // high fee so CPFP definitely picks it!
                    value_in: 110_000,
                    modified_size: bad_raw.len(),
                    priority: 0.0,
                    was_clear_at_entry: true,
                    fee_delta: 0,
                    priority_delta: 0.0,
                    spent_outpoints: vec![bad_prevout],
                    parents: Vec::new(),
                    sigops: 0,
                })
                .expect("insert bad");
        }

        let b1_time = genesis_time + 30;
        let b1_bits = chainstate
            .next_work_required_bits(&genesis_hash, 1, b1_time as i64, &params.consensus)
            .expect("b1 bits");
        let minted_b1 = mint_and_connect_pon_block(
            &chainstate,
            &write_lock,
            &mempool,
            &policy,
            &fee_estimator,
            &params,
            &flags,
            &identity,
            &block_announce,
            genesis_hash,
            1,
            b1_time,
            b1_bits,
        )
        .expect("minting must recover by evicting broken tx and mining good tx");

        let loc1 = chainstate
            .block_location(&minted_b1)
            .expect("loc1")
            .expect("some loc1");
        let decoded1 = Block::consensus_decode(&chainstate.read_block(loc1).expect("read b1"))
            .expect("decode b1");
        // Block 1 contains coinbase + good_tx (bad_tx evicted!).
        assert_eq!(decoded1.transactions.len(), 2);
        assert_eq!(decoded1.transactions[1].txid().expect("txid"), good_txid);
        {
            let guard = mempool.lock().expect("lock mempool");
            assert!(!guard.contains(&bad_txid), "bad_tx must be evicted");
            assert!(
                !guard.contains(&good_txid),
                "good_tx must be purged as mined"
            );
            assert_eq!(guard.size(), 0);
        }

        // 2. Broken-only mempool tx (with zero valid txs): minter evicts it and mints a
        //    coinbase-only block at height 2 without losing the slot!
        let bad2_prevout = OutPoint {
            hash: [0xdf; 32],
            index: 0,
        };
        let bad2_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: bad2_prevout.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 80_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let bad2_txid = bad2_tx.txid().expect("bad2 txid");
        let bad2_raw = bad2_tx.consensus_encode().expect("bad2 raw");
        {
            let mut guard = mempool.lock().expect("lock mempool");
            guard
                .insert(MempoolEntry {
                    txid: bad2_txid,
                    tx: bad2_tx,
                    raw: bad2_raw.clone(),
                    time: b1_time as u64,
                    height: 1,
                    fee: 25_000,
                    value_in: 105_000,
                    modified_size: bad2_raw.len(),
                    priority: 0.0,
                    was_clear_at_entry: true,
                    fee_delta: 0,
                    priority_delta: 0.0,
                    spent_outpoints: vec![bad2_prevout],
                    parents: Vec::new(),
                    sigops: 0,
                })
                .expect("insert bad2");
        }

        let b2_time = b1_time + 30;
        let b2_bits = chainstate
            .next_work_required_bits(&minted_b1, 2, b2_time as i64, &params.consensus)
            .expect("b2 bits");
        let minted_b2 = mint_and_connect_pon_block(
            &chainstate,
            &write_lock,
            &mempool,
            &policy,
            &fee_estimator,
            &params,
            &flags,
            &identity,
            &block_announce,
            minted_b1,
            2,
            b2_time,
            b2_bits,
        )
        .expect("minting must fall back to coinbase-only block without losing slot");

        let loc2 = chainstate
            .block_location(&minted_b2)
            .expect("loc2")
            .expect("some loc2");
        let decoded2 = Block::consensus_decode(&chainstate.read_block(loc2).expect("read b2"))
            .expect("decode b2");
        assert_eq!(decoded2.transactions.len(), 1);
        assert_eq!(identity.pon_blocks_minted(), 2);
        assert!(!mempool.lock().expect("lock").contains(&bad2_txid));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn persisted_pon_slot_survives_restart_and_prevents_double_minting() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "fluxd-pon-slot-persist-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("mkdir");
        let state_path = tmp_dir.join(PON_LAST_SLOT_FILE_NAME);

        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(tmp_dir.join("blocks"), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(tmp_dir.join("blocks"), "undo", 10_000_000)
            .expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;
        params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height = 1;

        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let genesis_txid = genesis_coinbase.txid().expect("genesis txid");
        let genesis_time = params.consensus.genesis_time as u32;
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_txid,
                final_sapling_root: [0u8; 32],
                time: genesis_time,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_hash = genesis.header.hash();
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis_hash;
        params.consensus.checkpoints.clear();
        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut genesis_hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut genesis_hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(genesis_hdr_batch)
            .expect("commit genesis header");
        let batch = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(batch).expect("commit genesis");

        let secret = [0x61u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Regtest, true);
        let collateral = OutPoint {
            hash: [0x88; 32],
            index: 0,
        };
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(zeroize::Zeroizing::new(wif)),
            outpoint_hash: Some(hash256_to_hex(&collateral.hash)),
            outpoint_index: Some(collateral.index),
            arcane: false,
            pon_minter: true,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Regtest).expect("identity");

        let rec = make_record(
            collateral.clone(),
            &identity.public_key_bytes,
            FluxnodeStatus::Confirmed,
        );
        let mut fn_batch = WriteBatch::new();
        fn_batch.put(
            Column::FluxnodeKey,
            rec.operator_pubkey.0,
            identity.public_key_bytes.clone(),
        );
        fn_batch.put(
            Column::Fluxnode,
            OutPointKey::new(&collateral).as_bytes(),
            rec.encode(),
        );
        chainstate.commit_batch(fn_batch).expect("commit fluxnode");

        let block_time = genesis.header.time.saturating_add(30);
        let slot = get_slot_number(
            block_time as i64,
            params.consensus.genesis_time,
            &params.consensus,
        );

        // Before persisting slot, node is eligible to mint for `slot`.
        let before = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            None,
            None,
            block_time as i64,
        );
        assert!(
            matches!(before, EligibilityCheck::Eligible { slot: s, .. } if s == slot),
            "expected Eligible for slot {slot}, got {before:?}"
        );

        // Persist pre-mint slot state (as done before signing / on join error), then reload as after restart.
        save_persisted_pon_slot(&state_path, &collateral, slot, None).expect("save slot");
        let (reloaded_attempted, reloaded_minted) =
            load_persisted_pon_slot(&state_path, &collateral).expect("valid slot");
        assert_eq!(reloaded_attempted, Some(slot));
        assert_eq!(reloaded_minted, None);

        // After restart inside the same 30s slot, eligibility must refuse double-minting.
        let after_restart = evaluate_slot_eligibility(
            &chainstate,
            &identity,
            &params,
            true,
            reloaded_attempted,
            reloaded_minted,
            block_time as i64 + 5,
        );
        assert!(
            matches!(after_restart, EligibilityCheck::RetryAfter(_)),
            "restarting inside the same slot must wait for next slot, got {after_restart:?}"
        );

        // Saving with a minted block hash persists both slot and hash cleanly.
        let fake_hash = [0xde; 32];
        save_persisted_pon_slot(&state_path, &collateral, slot, Some((slot, fake_hash)))
            .expect("save minted");
        let (attempted2, minted2) =
            load_persisted_pon_slot(&state_path, &collateral).expect("valid slot");
        assert_eq!(attempted2, Some(slot));
        assert_eq!(minted2, Some((slot, fake_hash)));

        let other_collateral = OutPoint {
            hash: [0x99; 32],
            index: 1,
        };
        assert!(load_persisted_pon_slot(&state_path, &other_collateral).is_err());
        std::fs::write(&state_path, b"{not-valid-json").expect("write corrupt");
        assert!(load_persisted_pon_slot(&state_path, &collateral).is_err());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn test_minter() -> ActiveFluxnodeIdentity {
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(zeroize::Zeroizing::new(secret_key_to_wif(
                &[0x42; 32],
                Network::Regtest,
                true,
            ))),
            outpoint_hash: Some(hash256_to_hex(&[0x89; 32])),
            outpoint_index: Some(0),
            pon_minter: true,
            ..Default::default()
        };
        ActiveFluxnodeIdentity::from_config(&cfg, Network::Regtest).unwrap()
    }

    #[tokio::test]
    async fn corrupt_slot_halts_only_the_minter_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PON_LAST_SLOT_FILE_NAME);
        std::fs::write(&path, b"truncated").unwrap();
        let identity = Arc::new(test_minter());
        let chainstate = Arc::new(ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path().join("blocks"), 65536).unwrap(),
            FlatFileStore::new(dir.path().join("undo"), 65536).unwrap(),
        ));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (announce, _) = broadcast::channel(4);
        tokio::time::timeout(
            Duration::from_secs(5),
            pon_minter_loop(
                Arc::clone(&identity),
                chainstate,
                Arc::new(Mutex::new(())),
                Arc::new(Mutex::new(Mempool::new(1024 * 1024))),
                Arc::new(MempoolPolicy::standard(1000, false)),
                Arc::new(Mutex::new(FeeEstimator::new(1000))),
                Arc::new(PeerRegistry::default()),
                Arc::new(chain_params(Network::Regtest)),
                ValidationFlags::default(),
                announce,
                Arc::new(Notify::new()),
                path.clone(),
                shutdown_rx,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            identity.pon_minter_halt_reason(),
            Some("slot record unreadable or invalid")
        );
        assert!(!identity.is_pon_minter_running());
        assert!(!*shutdown_tx.borrow());
        assert_eq!(identity.pon_blocks_minted(), 0);
        assert_eq!(std::fs::read(&path).unwrap(), b"truncated");
    }

    #[test]
    fn final_save_or_uncertain_outcome_halts_minter_until_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PON_LAST_SLOT_FILE_NAME);
        let identity = test_minter();
        identity.set_pon_minter_running(true);
        assert!(!finish_slot_attempt(
            &identity,
            &path,
            14,
            None,
            Some("join failed".into())
        ));
        assert_eq!(
            identity.pon_minter_halt_reason(),
            Some("mint task outcome unknown")
        );
        assert!(!identity.is_pon_minter_running());
        assert_eq!(
            load_persisted_pon_slot(&path, &identity.collateral).unwrap(),
            (Some(14), None)
        );
        let restarted = test_minter();
        assert!(matches!(
            with_reserved_slot(&path, &restarted.collateral, 14, || panic!(
                "duplicated attempt"
            )),
            MintAttemptOutcome::PersistenceFailure(_)
        ));
        restarted.set_pon_minter_running(true);
        let invalid = path.join("cannot-create");
        assert!(!finish_slot_attempt(
            &restarted,
            &invalid,
            15,
            Some((15, [5; 32])),
            None
        ));
        assert_eq!(
            restarted.pon_minter_halt_reason(),
            Some("slot record update failed")
        );
        assert!(!restarted.is_pon_minter_running());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_staging_write_after_successful_slot_load_never_invokes_signer() {
        // Fits a regular file name on ext4/btrfs, while the longer unique
        // staging name cannot be created. This also works as root.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s".repeat(248));
        let id = test_minter().collateral.clone();
        assert_eq!(load_persisted_pon_slot(&path, &id).unwrap(), (None, None));
        assert!(
            matches!(with_reserved_slot(&path,&id,31,||panic!("signed without a reservation")),
            MintAttemptOutcome::PersistenceFailure(err) if err.contains("cannot reserve slot"))
        );
        assert!(!path.exists());
    }

    #[test]
    fn reservation_must_be_durable_and_monotonic_before_minting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PON_LAST_SLOT_FILE_NAME);
        let id = OutPoint {
            hash: [8; 32],
            index: 3,
        };
        assert_eq!(load_persisted_pon_slot(&path, &id).unwrap(), (None, None));
        let forbidden = || panic!("signer called without a reservation");
        let attempt = with_reserved_slot(&path, &id, 95, || {
            assert_eq!(
                load_persisted_pon_slot(&path, &id).unwrap(),
                (Some(95), None)
            );
            Ok([4; 32])
        });
        assert!(matches!(attempt, MintAttemptOutcome::Attempted(Ok(_))));
        for slot in [94, 95] {
            assert!(matches!(
                with_reserved_slot(&path, &id, slot, forbidden),
                MintAttemptOutcome::PersistenceFailure(_)
            ));
        }
        let invalid = path.join("unwritable");
        assert!(matches!(
            with_reserved_slot(&invalid, &id, 96, forbidden),
            MintAttemptOutcome::PersistenceFailure(_)
        ));
        let original: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for (key, value) in [
            ("version", serde_json::json!(99)),
            ("last_minted_slot", serde_json::json!(99)),
            ("last_minted_hash", serde_json::json!("bad")),
        ] {
            let mut data = original.clone();
            data[key] = value;
            std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
            assert!(matches!(
                with_reserved_slot(&path, &id, 96, forbidden),
                MintAttemptOutcome::PersistenceFailure(_)
            ));
        }
        #[cfg(unix)]
        {
            let dangling = dir.path().join("dangling");
            std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();
            assert!(load_persisted_pon_slot(&dangling, &id).is_err());
        }
    }
}
