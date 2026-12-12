//! Built-in local "Mini Mempool.space" web UI (Flux PoN Edition) and JSON API builders.
//!
//! Serves a 100% self-contained, zero-CDN, zero-external-request local explorer dashboard at
//! `GET /` alongside bounded local JSON APIs under `/api/...`:
//! - `GET /api/blocks/recent` (`?limit=20`, capped at 50)
//! - `GET /api/pon/status`
//! - `GET /api/mempool/histogram`
//! - `GET /api/search?q=<query>` (capped at 128 bytes)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::utxo::UtxoEntry;
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_pon::slot::get_slot_number;
use fluxd_pon::validation::is_emergency_block;
use fluxd_primitives::address::{address_to_script_pubkey, script_pubkey_to_address};
use fluxd_primitives::block::{Block, BlockHeader};
use fluxd_primitives::encoding::Decoder;
use fluxd_primitives::hash::sha256;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::electrum::parse_strict_hash256;
use crate::mempool::Mempool;
use crate::rpc;
use crate::stats::hash256_to_hex;

/// Strict Content-Security-Policy for the built-in local explorer UI.
/// Blocks all external scripts, stylesheets, fonts, frames, form submissions, and outbound fetches,
/// allowing only the single hashed inline script block verified by unit tests.
pub const EXPLORER_CSP_HEADER: &str = "default-src 'self'; script-src 'sha256-JwwSiPf2YjgQW9Ju7evBh1GT7MXNUFWBNH5pn+7y2kw='; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub const DEFAULT_RECENT_BLOCKS_LIMIT: usize = 20;
pub const MAX_RECENT_BLOCKS_LIMIT: usize = 50;
pub const MAX_MEMPOOL_RECENT_TXS: usize = 50;
pub const MAX_SEARCH_QUERY_BYTES: usize = 128;
pub const MAX_BLOCK_DETAIL_TXS: usize = 50;
pub const MAX_TX_DETAIL_IO: usize = 100;
pub const MAX_TX_PREVOUT_LOOKUPS: usize = 64;
pub const MAX_TX_SEARCH_BLOCK_READS: usize = 16;
pub const MAX_SEARCH_ADDRESS_UTXOS: usize = 50;
pub const MAX_SEARCH_ADDRESS_TXS: usize = 25;

pub const CUMULUS_COLLATERAL_FLUX: u64 = 1_000;
pub const NIMBUS_COLLATERAL_FLUX: u64 = 12_500;
pub const STRATUS_COLLATERAL_FLUX: u64 = 40_000;

/// Escapes special HTML characters (`&`, `<`, `>`, `"`, `'`) to prevent HTML/XSS injection.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Extracts and percent-decodes a single query parameter from a URL query string.
///
/// Caps raw encoded value length before decoding to avoid unbounded allocations.
pub fn parse_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if k == key {
            // Bound raw percent-encoded length before decoding (3x max decoded size + margin),
            // staying on a valid UTF-8 char boundary so multi-byte input can never panic.
            let max_raw_bytes = MAX_SEARCH_QUERY_BYTES * 4;
            if v.len() > max_raw_bytes {
                return Some(truncate_utf8_bytes(v, max_raw_bytes).to_string());
            }
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Parses optional `?limit=N` for `/api/blocks/recent`, defaulting to 20 and capping at 50.
pub fn parse_recent_blocks_limit(query: Option<&str>) -> Result<usize, String> {
    let Some(raw) = parse_query_param(query, "limit") else {
        return Ok(DEFAULT_RECENT_BLOCKS_LIMIT);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_RECENT_BLOCKS_LIMIT);
    }
    let parsed = trimmed
        .parse::<usize>()
        .map_err(|_| "invalid limit parameter; expected non-negative integer".to_string())?;
    Ok(parsed.min(MAX_RECENT_BLOCKS_LIMIT))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecentBlockView {
    pub height: i32,
    pub hash: String,
    pub prev_hash: Option<String>,
    pub timestamp: u32,
    pub interval_secs: Option<i64>,
    pub tx_count: usize,
    pub size_bytes: usize,
    pub is_pon: bool,
    pub version: i32,
    pub bits: u32,
    pub difficulty: f64,
    pub merkle_root: String,
    pub slot: Option<u32>,
    pub producer_collateral: Option<String>,
    pub producer_tier: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PonSlotTiming {
    pub current_slot: u64,
    pub seconds_into_slot: u64,
    pub seconds_until_next_slot: u64,
}

/// Computes deterministic PoN/PoW slot number and intra-slot countdown timing.
///
/// Guarantees `seconds_into_slot + seconds_until_next_slot == slot_duration_secs.max(1)`.
pub fn compute_pon_slot_timing(
    now_secs: u64,
    genesis_time: u32,
    slot_duration_secs: i64,
) -> PonSlotTiming {
    let duration = slot_duration_secs.max(1) as u64;
    let genesis = u64::from(genesis_time);
    if now_secs <= genesis {
        return PonSlotTiming {
            current_slot: 0,
            seconds_into_slot: 0,
            seconds_until_next_slot: duration,
        };
    }
    let elapsed = now_secs - genesis;
    let current_slot = elapsed / duration;
    let seconds_into_slot = elapsed % duration;
    let seconds_until_next_slot = duration - seconds_into_slot;
    PonSlotTiming {
        current_slot,
        seconds_into_slot,
        seconds_until_next_slot,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FluxnodeNetworkSummary {
    pub cumulus_count: u64,
    pub nimbus_count: u64,
    pub stratus_count: u64,
    pub total_confirmed: u64,
    pub dos_count: u64,
    pub started_count: u64,
    pub total_collateral_flux: u64,
}

/// Summarizes confirmed tier counts, DOS/started counts, and total locked collateral (in FLUX).
pub fn summarize_fluxnode_records(records: &[FluxnodeRecord]) -> FluxnodeNetworkSummary {
    let mut cumulus_count = 0u64;
    let mut nimbus_count = 0u64;
    let mut stratus_count = 0u64;
    let mut dos_count = 0u64;
    let mut started_count = 0u64;

    for record in records {
        match record.status {
            FluxnodeStatus::Confirmed => match record.tier {
                1 => cumulus_count = cumulus_count.saturating_add(1),
                2 => nimbus_count = nimbus_count.saturating_add(1),
                3 => stratus_count = stratus_count.saturating_add(1),
                _ => {}
            },
            FluxnodeStatus::DosProtection => {
                dos_count = dos_count.saturating_add(1);
            }
            FluxnodeStatus::Started => {
                started_count = started_count.saturating_add(1);
            }
        }
    }

    let total_confirmed = cumulus_count
        .saturating_add(nimbus_count)
        .saturating_add(stratus_count);
    let total_collateral_flux = cumulus_count
        .saturating_mul(CUMULUS_COLLATERAL_FLUX)
        .saturating_add(nimbus_count.saturating_mul(NIMBUS_COLLATERAL_FLUX))
        .saturating_add(stratus_count.saturating_mul(STRATUS_COLLATERAL_FLUX));

    FluxnodeNetworkSummary {
        cumulus_count,
        nimbus_count,
        stratus_count,
        total_confirmed,
        dos_count,
        started_count,
        total_collateral_flux,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PonStatusView {
    pub network: String,
    pub tip_height: i32,
    pub tip_hash: Option<String>,
    pub tip_time: u32,
    pub pon_active: bool,
    pub pon_activation_height: i32,
    pub slot_duration_secs: i64,
    pub current_slot: u64,
    pub seconds_into_slot: u64,
    pub seconds_until_next_slot: u64,
    pub genesis_time: u32,
    pub server_time_secs: u64,
    pub cumulus_count: u64,
    pub nimbus_count: u64,
    pub stratus_count: u64,
    pub total_confirmed: u64,
    pub dos_count: u64,
    pub started_count: u64,
    pub total_collateral_flux: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MempoolFeeBucket {
    pub min_sat_vb: f64,
    pub max_sat_vb: f64,
    pub tx_count: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MempoolRecentTxView {
    pub txid: String,
    pub size_bytes: usize,
    pub fee_zat: i64,
    pub fee_rate_sat_vb: f64,
    pub inputs: usize,
    pub outputs: usize,
    pub time: u64,
    pub is_fluxnode: bool,
    pub is_shielded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MempoolHistogramView {
    pub tx_count: usize,
    pub total_bytes: usize,
    pub total_fee_zat: i64,
    pub min_fee_rate: f64,
    pub max_fee_rate: f64,
    pub buckets: Vec<MempoolFeeBucket>,
    pub recent_txs: Vec<MempoolRecentTxView>,
}

fn fluxnode_tier_name(tier: u8) -> Option<&'static str> {
    match tier {
        1 => Some("Cumulus"),
        2 => Some("Nimbus"),
        3 => Some("Stratus"),
        _ => None,
    }
}

fn load_block_header_and_stats<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    hash: &Hash256,
) -> Result<(Option<BlockHeader>, usize, usize), String> {
    let header_from_index = match chainstate
        .block_header_bytes(hash)
        .map_err(|err| err.to_string())?
    {
        Some(bytes) => BlockHeader::consensus_decode(&bytes).ok(),
        None => None,
    };

    if let Some(loc) = chainstate
        .block_location(hash)
        .map_err(|err| err.to_string())?
    {
        if let Ok(bytes) = chainstate.read_block(loc) {
            let size_bytes = bytes.len();
            let mut decoder = Decoder::new(&bytes);
            if let Ok(decoded_header) = BlockHeader::consensus_decode_from(&mut decoder, true) {
                let tx_count = decoder
                    .read_varint()
                    .ok()
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0);
                return Ok((
                    Some(header_from_index.unwrap_or(decoded_header)),
                    tx_count,
                    size_bytes,
                ));
            }
            return Ok((header_from_index, 0, size_bytes));
        }
    }

    let size_bytes = header_from_index
        .as_ref()
        .map(|h| h.consensus_encode().len())
        .unwrap_or(0);
    Ok((header_from_index, 0, size_bytes))
}

fn resolve_pon_producer<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    header: &BlockHeader,
    params: &ChainParams,
) -> (Option<u32>, Option<String>, Option<String>) {
    if !header.is_pon() {
        return (None, None, None);
    }
    let slot = Some(get_slot_number(
        i64::from(header.time),
        params.consensus.genesis_time,
        &params.consensus,
    ));
    let collateral = if header.nodes_collateral == OutPoint::null() {
        None
    } else {
        Some(format!(
            "{}:{}",
            hash256_to_hex(&header.nodes_collateral.hash),
            header.nodes_collateral.index
        ))
    };
    let tier = if is_emergency_block(header, &params.consensus) {
        Some("Emergency".to_string())
    } else if header.nodes_collateral != OutPoint::null() {
        chainstate
            .fluxnode_record(&header.nodes_collateral)
            .ok()
            .flatten()
            .and_then(|rec| fluxnode_tier_name(rec.tier))
            .map(ToString::to_string)
    } else {
        None
    };
    (slot, collateral, tier)
}

/// Builds the recent confirmed blocks list (newest first, bounded to `MAX_RECENT_BLOCKS_LIMIT`).
pub fn build_recent_blocks<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    limit: usize,
) -> Result<Vec<RecentBlockView>, String> {
    let capped = limit.min(MAX_RECENT_BLOCKS_LIMIT);
    if capped == 0 {
        return Ok(Vec::new());
    }
    let Some(tip) = chainstate.best_block().map_err(|err| err.to_string())? else {
        return Ok(Vec::new());
    };
    if tip.height < 0 {
        return Ok(Vec::new());
    }

    let count = capped.min((tip.height as usize).saturating_add(1));
    let mut blocks = Vec::with_capacity(count);

    for offset in 0..count {
        let height = tip.height - offset as i32;
        let Some(hash) = chainstate
            .height_hash(height)
            .map_err(|err| err.to_string())?
        else {
            break;
        };
        let Some(entry) = chainstate
            .header_entry(&hash)
            .map_err(|err| err.to_string())?
        else {
            break;
        };

        let prev_hash = if height > 0 {
            Some(hash256_to_hex(&entry.prev_hash))
        } else {
            None
        };
        let prev_time = if height > 0 {
            chainstate
                .header_entry(&entry.prev_hash)
                .ok()
                .flatten()
                .map(|prev| prev.time)
        } else {
            None
        };
        let interval_secs = prev_time.map(|pt| i64::from(entry.time) - i64::from(pt));

        let (header_opt, tx_count, size_bytes) = load_block_header_and_stats(chainstate, &hash)?;
        let (is_pon, version, merkle_root, slot, producer_collateral, producer_tier) =
            match header_opt {
                Some(ref header) => {
                    let (slot, collateral, tier) = resolve_pon_producer(chainstate, header, params);
                    (
                        header.is_pon(),
                        header.version,
                        hash256_to_hex(&header.merkle_root),
                        slot,
                        collateral,
                        tier,
                    )
                }
                None => (
                    network_upgrade_active(height, &params.consensus.upgrades, UpgradeIndex::Pon),
                    0,
                    String::new(),
                    None,
                    None,
                    None,
                ),
            };

        let difficulty = rpc::difficulty_from_bits(entry.bits, params).unwrap_or(0.0);

        blocks.push(RecentBlockView {
            height,
            hash: hash256_to_hex(&hash),
            prev_hash,
            timestamp: entry.time,
            interval_secs,
            tx_count,
            size_bytes,
            is_pon,
            version,
            bits: entry.bits,
            difficulty,
            merkle_root,
            slot,
            producer_collateral,
            producer_tier,
        });
    }

    Ok(blocks)
}

/// Builds the live PoN consensus & FluxNode network overview for `/api/pon/status`.
pub fn build_pon_status<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    now_secs: u64,
) -> Result<PonStatusView, String> {
    let tip = chainstate.best_block().map_err(|err| err.to_string())?;
    let (tip_height, tip_hash, tip_time) = match tip {
        Some(t) => {
            let time = chainstate
                .header_entry(&t.hash)
                .map_err(|err| err.to_string())?
                .map(|e| e.time)
                .unwrap_or(0);
            (t.height, Some(hash256_to_hex(&t.hash)), time)
        }
        None => (-1, None, 0),
    };

    let pon_activation_height =
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
    let pon_active = tip_height >= 0
        && network_upgrade_active(tip_height, &params.consensus.upgrades, UpgradeIndex::Pon);
    let slot_duration_secs = if pon_active {
        params.consensus.pon_target_spacing
    } else {
        params.consensus.pow_target_spacing
    };

    let timing =
        compute_pon_slot_timing(now_secs, params.consensus.genesis_time, slot_duration_secs);
    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    let summary = summarize_fluxnode_records(&records);

    Ok(PonStatusView {
        network: format!("{:?}", params.network),
        tip_height,
        tip_hash,
        tip_time,
        pon_active,
        pon_activation_height,
        slot_duration_secs,
        current_slot: timing.current_slot,
        seconds_into_slot: timing.seconds_into_slot,
        seconds_until_next_slot: timing.seconds_until_next_slot,
        genesis_time: params.consensus.genesis_time,
        server_time_secs: now_secs,
        cumulus_count: summary.cumulus_count,
        nimbus_count: summary.nimbus_count,
        stratus_count: summary.stratus_count,
        total_confirmed: summary.total_confirmed,
        dos_count: summary.dos_count,
        started_count: summary.started_count,
        total_collateral_flux: summary.total_collateral_flux,
    })
}

/// Builds the live PoN status using current wall-clock Unix time.
pub fn build_pon_status_now<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
) -> Result<PonStatusView, String> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    build_pon_status(chainstate, params, now_secs)
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

fn is_tx_shielded(tx: &Transaction) -> bool {
    !tx.shielded_spends.is_empty() || !tx.shielded_outputs.is_empty() || !tx.join_splits.is_empty()
}

fn is_tx_coinbase(tx: &Transaction) -> bool {
    tx.vin.len() == 1 && tx.vin[0].prevout.hash == [0u8; 32] && tx.vin[0].prevout.index == u32::MAX
}

/// Builds the mempool fee-rate histogram and bounded recent transaction feed.
pub fn build_mempool_histogram(mempool: &Mempool) -> MempoolHistogramView {
    // 9 standard mempool.space-style sat/vB bands.
    const BUCKET_BOUNDS: &[(f64, f64)] = &[
        (0.0, 1.0),
        (1.0, 2.0),
        (2.0, 5.0),
        (5.0, 10.0),
        (10.0, 25.0),
        (25.0, 50.0),
        (50.0, 100.0),
        (100.0, 500.0),
        (500.0, 1000.0),
    ];

    let mut buckets: Vec<MempoolFeeBucket> = BUCKET_BOUNDS
        .iter()
        .map(|&(min_sat_vb, max_sat_vb)| MempoolFeeBucket {
            min_sat_vb,
            max_sat_vb,
            tx_count: 0,
            total_bytes: 0,
        })
        .collect();

    let mut total_fee_zat = 0i64;
    let mut min_rate: Option<f64> = None;
    let mut max_rate: f64 = 0.0;

    #[derive(Clone, Copy)]
    struct RecentCandidate {
        time: u64,
        fee_rate_sat_vb: f64,
        txid: Hash256,
        size_bytes: usize,
        fee_zat: i64,
        inputs: usize,
        outputs: usize,
        is_fluxnode: bool,
        is_shielded: bool,
    }

    fn compare_recent_desc(a: &RecentCandidate, b: &RecentCandidate) -> std::cmp::Ordering {
        b.time
            .cmp(&a.time)
            .then_with(|| b.fee_rate_sat_vb.total_cmp(&a.fee_rate_sat_vb))
            .then_with(|| a.txid.iter().rev().cmp(b.txid.iter().rev()))
    }

    // Keep only the top MAX_MEMPOOL_RECENT_TXS rows in sorted order (bounded O(K) memory and work)
    // instead of materializing and sorting hex strings for the entire mempool.
    let mut top_candidates: Vec<RecentCandidate> = Vec::with_capacity(MAX_MEMPOOL_RECENT_TXS + 1);

    for entry in mempool.entries() {
        let size_bytes = entry.size();
        let fee_zat = entry.modified_fee().max(0);
        let rate = (fee_zat as f64) / (size_bytes.max(1) as f64);

        total_fee_zat = total_fee_zat.saturating_add(fee_zat);
        min_rate = Some(match min_rate {
            Some(cur) => cur.min(rate),
            None => rate,
        });
        if rate > max_rate {
            max_rate = rate;
        }

        let bucket_idx = if rate < 1.0 {
            0
        } else if rate < 2.0 {
            1
        } else if rate < 5.0 {
            2
        } else if rate < 10.0 {
            3
        } else if rate < 25.0 {
            4
        } else if rate < 50.0 {
            5
        } else if rate < 100.0 {
            6
        } else if rate < 500.0 {
            7
        } else {
            8
        };
        buckets[bucket_idx].tx_count = buckets[bucket_idx].tx_count.saturating_add(1);
        buckets[bucket_idx].total_bytes = buckets[bucket_idx]
            .total_bytes
            .saturating_add(size_bytes as u64);

        let candidate = RecentCandidate {
            time: entry.time,
            fee_rate_sat_vb: round2(rate),
            txid: entry.txid,
            size_bytes,
            fee_zat,
            inputs: entry.tx.vin.len(),
            outputs: entry.tx.vout.len(),
            is_fluxnode: entry.tx.fluxnode.is_some(),
            is_shielded: is_tx_shielded(&entry.tx),
        };
        if top_candidates.len() < MAX_MEMPOOL_RECENT_TXS
            || top_candidates
                .last()
                .is_some_and(|worst| compare_recent_desc(&candidate, worst).is_lt())
        {
            let pos = top_candidates
                .binary_search_by(|existing| compare_recent_desc(existing, &candidate))
                .unwrap_or_else(|idx| idx);
            top_candidates.insert(pos, candidate);
            if top_candidates.len() > MAX_MEMPOOL_RECENT_TXS {
                top_candidates.pop();
            }
        }
    }

    if let Some(last) = buckets.last_mut() {
        if max_rate > last.max_sat_vb {
            last.max_sat_vb = max_rate.ceil();
        }
    }

    let rows: Vec<MempoolRecentTxView> = top_candidates
        .into_iter()
        .map(|cand| MempoolRecentTxView {
            txid: hash256_to_hex(&cand.txid),
            size_bytes: cand.size_bytes,
            fee_zat: cand.fee_zat,
            fee_rate_sat_vb: cand.fee_rate_sat_vb,
            inputs: cand.inputs,
            outputs: cand.outputs,
            time: cand.time,
            is_fluxnode: cand.is_fluxnode,
            is_shielded: cand.is_shielded,
        })
        .collect();

    MempoolHistogramView {
        tx_count: mempool.size(),
        total_bytes: mempool.bytes(),
        total_fee_zat,
        min_fee_rate: round2(min_rate.unwrap_or(0.0)),
        max_fee_rate: round2(max_rate),
        buckets,
        recent_txs: rows,
    }
}

fn json_error(status: &'static str, msg: impl Into<String>) -> (&'static str, String) {
    let body = serde_json::to_string(&json!({ "error": msg.into() }))
        .unwrap_or_else(|_| "{\"error\":\"internal error\"}".to_string());
    (status, body)
}

fn script_type_label(script: &[u8]) -> &'static str {
    if script.first().copied() == Some(0x6a) {
        return "op_return";
    }
    match classify_script_pubkey(script) {
        ScriptType::P2Pkh => "p2pkh",
        ScriptType::P2Sh => "p2sh",
        ScriptType::P2Pk => "p2pk",
        ScriptType::P2Wpkh => "p2wpkh",
        ScriptType::P2Wsh => "p2wsh",
        ScriptType::Unknown => "nonstandard",
    }
}

fn build_block_search_json<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    hash: &Hash256,
) -> Result<Option<Value>, String> {
    let Some(entry) = chainstate
        .header_entry(hash)
        .map_err(|err| err.to_string())?
    else {
        return Ok(None);
    };
    let tip_height = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|t| t.height)
        .unwrap_or(-1);
    let confirmations = if tip_height >= entry.height {
        tip_height.saturating_sub(entry.height).saturating_add(1)
    } else {
        0
    };
    let prev_hash = if entry.height > 0 {
        Some(hash256_to_hex(&entry.prev_hash))
    } else {
        None
    };
    let next_hash = if entry.height < tip_height {
        chainstate
            .height_hash(entry.height.saturating_add(1))
            .ok()
            .flatten()
            .map(|h| hash256_to_hex(&h))
    } else {
        None
    };
    let prev_time = if entry.height > 0 {
        chainstate
            .header_entry(&entry.prev_hash)
            .ok()
            .flatten()
            .map(|prev| prev.time)
    } else {
        None
    };
    let interval_secs = prev_time.map(|pt| i64::from(entry.time) - i64::from(pt));

    let mut header_opt = chainstate
        .block_header_bytes(hash)
        .map_err(|err| err.to_string())?
        .and_then(|bytes| BlockHeader::consensus_decode(&bytes).ok());

    let mut tx_count = 0usize;
    let mut size_bytes = header_opt
        .as_ref()
        .map(|h| h.consensus_encode().len())
        .unwrap_or(0);
    let mut txs_json: Vec<Value> = Vec::new();
    let mut txs_truncated = false;

    if let Some(loc) = chainstate
        .block_location(hash)
        .map_err(|err| err.to_string())?
    {
        if let Ok(bytes) = chainstate.read_block(loc) {
            size_bytes = bytes.len();
            if let Ok(block) = Block::consensus_decode(&bytes) {
                tx_count = block.transactions.len();
                txs_truncated = tx_count > MAX_BLOCK_DETAIL_TXS;
                if header_opt.is_none() {
                    header_opt = Some(block.header);
                }
                for tx in block.transactions.iter().take(MAX_BLOCK_DETAIL_TXS) {
                    let txid = tx.txid().map(|h| hash256_to_hex(&h)).unwrap_or_default();
                    let tx_size = tx.consensus_encode().map(|b| b.len()).unwrap_or(0);
                    let total_out_zat: i64 = tx
                        .vout
                        .iter()
                        .fold(0i64, |acc, out| acc.saturating_add(out.value));
                    txs_json.push(json!({
                        "txid": txid,
                        "size_bytes": tx_size,
                        "inputs": tx.vin.len(),
                        "outputs": tx.vout.len(),
                        "total_out_zat": total_out_zat,
                        "is_coinbase": is_tx_coinbase(tx),
                        "is_fluxnode": tx.fluxnode.is_some(),
                        "is_shielded": is_tx_shielded(tx),
                    }));
                }
            }
        }
    }

    let (is_pon, version, merkle_root, slot, producer_collateral, producer_tier) = match header_opt
    {
        Some(ref header) => {
            let (slot, collateral, tier) = resolve_pon_producer(chainstate, header, params);
            (
                header.is_pon(),
                header.version,
                hash256_to_hex(&header.merkle_root),
                slot,
                collateral,
                tier,
            )
        }
        None => (
            network_upgrade_active(entry.height, &params.consensus.upgrades, UpgradeIndex::Pon),
            0,
            String::new(),
            None,
            None,
            None,
        ),
    };
    let difficulty = rpc::difficulty_from_bits(entry.bits, params).unwrap_or(0.0);

    Ok(Some(json!({
        "type": "block",
        "height": entry.height,
        "hash": hash256_to_hex(hash),
        "prev_hash": prev_hash,
        "next_hash": next_hash,
        "timestamp": entry.time,
        "interval_secs": interval_secs,
        "version": version,
        "bits": entry.bits,
        "difficulty": difficulty,
        "merkle_root": merkle_root,
        "size_bytes": size_bytes,
        "tx_count": tx_count,
        "confirmations": confirmations,
        "is_pon": is_pon,
        "slot": slot,
        "producer_collateral": producer_collateral,
        "producer_tier": producer_tier,
        "txs": txs_json,
        "txs_truncated": txs_truncated,
    })))
}

fn resolve_prevout_for_search<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    outpoint: &OutPoint,
    block_cache: &mut HashMap<[u8; 16], Block>,
) -> Option<(Vec<u8>, i64)> {
    if let Ok(Some(entry)) = chainstate.utxo_entry(outpoint) {
        return Some((entry.script_pubkey, entry.value));
    }
    if let Ok(guard) = mempool.lock() {
        if let Some(prev) = guard.prevout(outpoint) {
            return Some((prev.script_pubkey, prev.value));
        }
    }
    if !chainstate.index_ready(SecondaryIndex::Tx) {
        return None;
    }
    let loc = chainstate.tx_location(&outpoint.hash).ok()??;
    let key = loc.block.encode();
    if !block_cache.contains_key(&key) {
        if block_cache.len() >= MAX_TX_SEARCH_BLOCK_READS {
            return None;
        }
        let bytes = chainstate.read_block(loc.block).ok()?;
        let block = Block::consensus_decode(&bytes).ok()?;
        block_cache.insert(key, block);
    }
    let block = block_cache.get(&key)?;
    let prev_tx = block.transactions.get(loc.index as usize)?;
    let out = prev_tx.vout.get(outpoint.index as usize)?;
    Some((out.script_pubkey.clone(), out.value))
}

#[allow(clippy::too_many_arguments)]
fn build_tx_search_json<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    params: &ChainParams,
    txid: &Hash256,
    tx: &Transaction,
    size_bytes: usize,
    confirmed: bool,
    block_height: Option<i32>,
    block_hash: Option<Hash256>,
    block_time: Option<u32>,
    mempool_fee: Option<i64>,
) -> Value {
    let tip_height = chainstate
        .best_block()
        .ok()
        .flatten()
        .map(|t| t.height)
        .unwrap_or(-1);
    let confirmations = match block_height {
        Some(h) if confirmed && tip_height >= h => tip_height.saturating_sub(h).saturating_add(1),
        _ => 0,
    };

    let coinbase = is_tx_coinbase(tx);
    let mut block_cache: HashMap<[u8; 16], Block> = HashMap::new();
    let mut total_in = 0i64;
    let mut all_prevouts_resolved = !coinbase && tx.vin.len() <= MAX_TX_PREVOUT_LOOKUPS;
    let mut vin_json = Vec::with_capacity(tx.vin.len().min(MAX_TX_DETAIL_IO));

    for (idx, input) in tx.vin.iter().enumerate() {
        let input_coinbase = input.prevout.hash == [0u8; 32] && input.prevout.index == u32::MAX;
        let prev = if !input_coinbase && idx < MAX_TX_PREVOUT_LOOKUPS {
            resolve_prevout_for_search(chainstate, mempool, &input.prevout, &mut block_cache)
        } else {
            None
        };
        if !input_coinbase {
            match &prev {
                Some((_, val)) => total_in = total_in.saturating_add(*val),
                None => all_prevouts_resolved = false,
            }
        }
        if idx < MAX_TX_DETAIL_IO {
            let (address, value_zat) = match prev {
                Some((script, val)) => {
                    (script_pubkey_to_address(&script, params.network), Some(val))
                }
                None => (None, None),
            };
            vin_json.push(json!({
                "txid": hash256_to_hex(&input.prevout.hash),
                "vout": input.prevout.index,
                "is_coinbase": input_coinbase,
                "address": address,
                "value_zat": value_zat,
            }));
        }
    }

    let mut total_out_zat = 0i64;
    let mut vout_json = Vec::with_capacity(tx.vout.len().min(MAX_TX_DETAIL_IO));
    for (idx, output) in tx.vout.iter().enumerate() {
        total_out_zat = total_out_zat.saturating_add(output.value);
        if idx < MAX_TX_DETAIL_IO {
            vout_json.push(json!({
                "n": idx,
                "value_zat": output.value,
                "address": script_pubkey_to_address(&output.script_pubkey, params.network),
                "script_type": script_type_label(&output.script_pubkey),
            }));
        }
    }

    let fee_zat: Option<i64> = if coinbase {
        Some(0)
    } else if let Some(fee) = mempool_fee {
        Some(fee.max(0))
    } else if all_prevouts_resolved {
        let mut t_in = total_in;
        let mut t_out = total_out_zat;
        if tx.value_balance >= 0 {
            t_in = t_in.saturating_add(tx.value_balance);
        } else {
            t_out = t_out.saturating_add(tx.value_balance.saturating_abs());
        }
        for js in &tx.join_splits {
            t_in = t_in.saturating_add(js.vpub_new);
            t_out = t_out.saturating_add(js.vpub_old);
        }
        Some(t_in.saturating_sub(t_out).max(0))
    } else {
        None
    };

    let fee_rate_sat_vb = fee_zat.map(|f| round2((f as f64) / (size_bytes.max(1) as f64)));

    json!({
        "type": "tx",
        "txid": hash256_to_hex(txid),
        "confirmed": confirmed,
        "confirmations": confirmations,
        "block_height": block_height,
        "block_hash": block_hash.map(|h| hash256_to_hex(&h)),
        "block_time": block_time,
        "version": tx.version,
        "lock_time": tx.lock_time,
        "expiry_height": tx.expiry_height,
        "size_bytes": size_bytes,
        "fee_zat": fee_zat,
        "fee_rate_sat_vb": fee_rate_sat_vb,
        "total_out_zat": total_out_zat,
        "is_coinbase": coinbase,
        "is_fluxnode": tx.fluxnode.is_some(),
        "is_shielded": is_tx_shielded(tx),
        "vin_count": tx.vin.len(),
        "vout_count": tx.vout.len(),
        "vin": vin_json,
        "vout": vout_json,
    })
}

fn build_address_search_json<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    address: &str,
    script_pubkey: &[u8],
) -> Result<Value, String> {
    if !chainstate.index_ready(SecondaryIndex::Address) {
        return Ok(json!({
            "type": "address",
            "address": address,
            "index_required": true,
            "hint": "Enable --addressindex and rebuild missing history with --reindex-txindex --reindex-addressindex.",
        }));
    }

    let script_hash = sha256(script_pubkey);
    let mut confirmed_utxos: HashMap<OutPoint, UtxoEntry> = HashMap::new();
    let mut confirmed_balance_zat = 0i64;
    let mut truncated = false;
    let mut utxo_lookup_err: Option<String> = None;
    let mut outpoint_visitor = |outpoint: OutPoint| {
        if confirmed_utxos.len() >= crate::electrum::MAX_SCRIPTHASH_UTXOS {
            truncated = true;
            return Err(fluxd_storage::StoreError::Backend(String::new()));
        }
        match chainstate.utxo_entry(&outpoint) {
            Ok(Some(entry)) => {
                confirmed_balance_zat = confirmed_balance_zat.saturating_add(entry.value);
                confirmed_utxos.insert(outpoint, entry);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                utxo_lookup_err = Some(err.to_string());
                Err(fluxd_storage::StoreError::Backend(String::new()))
            }
        }
    };
    let outpoint_scan =
        chainstate.for_each_address_outpoint_by_script_hash(&script_hash, &mut outpoint_visitor);
    if let Some(msg) = utxo_lookup_err {
        return Err(msg);
    }
    if !truncated {
        outpoint_scan.map_err(|err| err.to_string())?;
    }

    let mut total_received_zat = 0i64;
    let mut total_sent_zat = 0i64;
    let mut confirmed_tx_count = 0u64;
    let mut last_seen_tx: Option<(u32, u32, Hash256)> = None;
    let mut recent_confirmed: BTreeSet<(u32, u32, Hash256)> = BTreeSet::new();
    let mut scanned_deltas: usize = 0;
    let mut delta_truncated = false;

    let mut visitor = |delta: fluxd_chainstate::address_deltas::AddressDeltaEntry| {
        scanned_deltas = scanned_deltas.saturating_add(1);
        if scanned_deltas > crate::electrum::MAX_SCRIPTHASH_DELTA_SCAN {
            delta_truncated = true;
            return Err(fluxd_storage::StoreError::Backend(String::new()));
        }
        if delta.spending {
            total_sent_zat = total_sent_zat.saturating_add(delta.satoshis.saturating_abs());
        } else {
            total_received_zat = total_received_zat.saturating_add(delta.satoshis.max(0));
        }
        let key = (delta.height, delta.tx_index, delta.txid);
        if last_seen_tx != Some(key) {
            confirmed_tx_count = confirmed_tx_count.saturating_add(1);
            last_seen_tx = Some(key);
            recent_confirmed.insert(key);
            if recent_confirmed.len() > MAX_SEARCH_ADDRESS_TXS {
                let _ = recent_confirmed.pop_first();
            }
        }
        Ok(())
    };
    let delta_scan = chainstate.for_each_address_delta_by_script_hash(&script_hash, &mut visitor);
    if delta_truncated {
        truncated = true;
    } else {
        delta_scan.map_err(|err| err.to_string())?;
    }

    let mut unconfirmed_balance_zat = 0i64;
    let mut mempool_spent: HashSet<OutPoint> = HashSet::new();
    let mut mempool_utxos: Vec<Value> = Vec::new();
    let mut mempool_txids: Vec<(u64, Hash256)> = Vec::new();

    {
        let scripthash = crate::electrum::scripthash_from_script_pubkey(script_pubkey);
        let guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        let mut candidate_txids: HashSet<Hash256> = HashSet::new();
        if let Some(txids) = guard.txids_for_scripthash(&scripthash) {
            candidate_txids.extend(txids.iter().copied());
        }
        for outpoint in confirmed_utxos.keys() {
            if let Some(spender) = guard.spender(outpoint) {
                mempool_spent.insert(outpoint.clone());
                candidate_txids.insert(spender);
            }
        }
        for txid in candidate_txids {
            let Some(entry) = guard.get(&txid) else {
                continue;
            };
            let mut touches = false;
            for (vout_idx, output) in entry.tx.vout.iter().enumerate() {
                if output.script_pubkey.as_slice() == script_pubkey {
                    touches = true;
                    unconfirmed_balance_zat = unconfirmed_balance_zat.saturating_add(output.value);
                    let op = OutPoint {
                        hash: entry.txid,
                        index: vout_idx as u32,
                    };
                    if !guard.is_spent(&op) && mempool_utxos.len() < MAX_SEARCH_ADDRESS_UTXOS {
                        mempool_utxos.push(json!({
                            "txid": hash256_to_hex(&entry.txid),
                            "vout": vout_idx,
                            "height": 0,
                            "value_zat": output.value,
                            "confirmed": false,
                        }));
                    }
                }
            }
            for input in &entry.tx.vin {
                if let Some(prev) = confirmed_utxos.get(&input.prevout) {
                    touches = true;
                    unconfirmed_balance_zat = unconfirmed_balance_zat.saturating_sub(prev.value);
                } else if let Some(prev) = guard.prevout(&input.prevout) {
                    if prev.script_pubkey.as_slice() == script_pubkey {
                        touches = true;
                        unconfirmed_balance_zat =
                            unconfirmed_balance_zat.saturating_sub(prev.value);
                    }
                }
            }
            if touches {
                mempool_txids.push((entry.time, entry.txid));
            }
        }
    }

    mempool_txids.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut utxo_rows: Vec<(u32, String, u32, i64)> = confirmed_utxos
        .iter()
        .filter(|(op, _)| !mempool_spent.contains(*op))
        .map(|(op, entry)| {
            (
                entry.height,
                hash256_to_hex(&op.hash),
                op.index,
                entry.value,
            )
        })
        .collect();
    let active_utxo_count = utxo_rows.len().saturating_add(mempool_utxos.len());
    utxo_rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut utxos_json: Vec<Value> = mempool_utxos;
    let remaining_utxo_slots = MAX_SEARCH_ADDRESS_UTXOS.saturating_sub(utxos_json.len());
    for (height, txid, vout, value_zat) in utxo_rows.into_iter().take(remaining_utxo_slots) {
        utxos_json.push(json!({
            "txid": txid,
            "vout": vout,
            "height": height,
            "value_zat": value_zat,
            "confirmed": true,
        }));
    }

    let mut recent_txs_json: Vec<Value> = Vec::with_capacity(MAX_SEARCH_ADDRESS_TXS);
    for (_, txid) in mempool_txids.iter().take(MAX_SEARCH_ADDRESS_TXS) {
        recent_txs_json.push(json!({
            "txid": hash256_to_hex(txid),
            "height": Value::Null,
            "confirmed": false,
        }));
    }
    let remaining_tx_slots = MAX_SEARCH_ADDRESS_TXS.saturating_sub(recent_txs_json.len());
    for (height, _tx_idx, txid) in recent_confirmed.into_iter().rev().take(remaining_tx_slots) {
        recent_txs_json.push(json!({
            "txid": hash256_to_hex(&txid),
            "height": height,
            "confirmed": true,
        }));
    }

    let total_tx_count = confirmed_tx_count.saturating_add(mempool_txids.len() as u64);

    Ok(json!({
        "type": "address",
        "address": address,
        "index_required": false,
        "confirmed_balance_zat": confirmed_balance_zat,
        "unconfirmed_balance_zat": unconfirmed_balance_zat,
        "total_received_zat": total_received_zat,
        "total_sent_zat": total_sent_zat,
        "tx_count": total_tx_count,
        "utxo_count": active_utxo_count,
        "truncated": truncated,
        "utxos": utxos_json,
        "recent_txids": recent_txs_json,
    }))
}

/// Handles `GET /api/search?q=<query>` with strict 128-byte bounds and zero external lookups.
pub fn handle_search_query<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    params: &ChainParams,
    query: Option<&str>,
) -> (&'static str, String) {
    let Some(raw_q) = parse_query_param(query, "q") else {
        return json_error("400 Bad Request", "missing search query parameter 'q'");
    };
    if raw_q.len() > MAX_SEARCH_QUERY_BYTES {
        return json_error(
            "400 Bad Request",
            format!("search query exceeds {MAX_SEARCH_QUERY_BYTES}-byte limit"),
        );
    }
    let q = raw_q.trim();
    if q.is_empty() {
        return json_error("400 Bad Request", "search query must not be empty");
    }
    if q.chars().any(char::is_control) {
        return json_error(
            "400 Bad Request",
            "search query contains invalid control characters",
        );
    }

    // 1. Numeric block height (0..=tip_height)
    if q.bytes().all(|b| b.is_ascii_digit()) {
        let Ok(height) = q.parse::<i32>() else {
            return json_error("404 Not Found", "block height out of range");
        };
        let tip_height = match chainstate.best_block() {
            Ok(Some(tip)) => tip.height,
            Ok(None) => return json_error("404 Not Found", "chainstate has no blocks yet"),
            Err(err) => return json_error("500 Internal Server Error", err.to_string()),
        };
        if height > tip_height {
            return json_error(
                "404 Not Found",
                format!("block height {height} exceeds current tip {tip_height}"),
            );
        }
        let hash = match chainstate.height_hash(height) {
            Ok(Some(h)) => h,
            Ok(None) => return json_error("404 Not Found", format!("block {height} not found")),
            Err(err) => return json_error("500 Internal Server Error", err.to_string()),
        };
        return match build_block_search_json(chainstate, params, &hash) {
            Ok(Some(val)) => (
                "200 OK",
                serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string()),
            ),
            Ok(None) => json_error("404 Not Found", format!("block {height} not found")),
            Err(err) => json_error("500 Internal Server Error", err),
        };
    }

    // 2. 64-hex hash -> block hash first, then mempool tx, then confirmed txindex
    if q.len() == 64 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
        let Ok(hash) = parse_strict_hash256(q) else {
            return json_error("400 Bad Request", "invalid 64-hex hash");
        };

        // 2a. Check block hash
        match build_block_search_json(chainstate, params, &hash) {
            Ok(Some(val)) => {
                return (
                    "200 OK",
                    serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string()),
                );
            }
            Ok(None) => {}
            Err(err) => return json_error("500 Internal Server Error", err),
        }

        // 2b. Check mempool transaction
        let mempool_hit = match mempool.lock() {
            Ok(guard) => guard
                .get(&hash)
                .map(|entry| (entry.tx.clone(), entry.size(), entry.modified_fee())),
            Err(_) => return json_error("500 Internal Server Error", "mempool lock poisoned"),
        };
        if let Some((tx, size_bytes, fee)) = mempool_hit {
            let val = build_tx_search_json(
                chainstate,
                mempool,
                params,
                &hash,
                &tx,
                size_bytes,
                false,
                None,
                None,
                None,
                Some(fee),
            );
            return (
                "200 OK",
                serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string()),
            );
        }

        // 2c. Check confirmed txindex
        match chainstate.tx_location(&hash) {
            Ok(Some(loc)) => {
                let bytes = match chainstate.read_block(loc.block) {
                    Ok(b) => b,
                    Err(err) => return json_error("500 Internal Server Error", err.to_string()),
                };
                let block = match Block::consensus_decode(&bytes) {
                    Ok(b) => b,
                    Err(err) => {
                        return json_error(
                            "500 Internal Server Error",
                            format!("block decode failed: {err}"),
                        );
                    }
                };
                let Some(tx) = block.transactions.get(loc.index as usize) else {
                    return json_error("500 Internal Server Error", "tx index out of bounds");
                };
                let size_bytes = tx.consensus_encode().map(|b| b.len()).unwrap_or(0);
                let block_hash = block.header.hash();
                let block_height = chainstate
                    .header_entry(&block_hash)
                    .ok()
                    .flatten()
                    .map(|e| e.height);
                let val = build_tx_search_json(
                    chainstate,
                    mempool,
                    params,
                    &hash,
                    tx,
                    size_bytes,
                    true,
                    block_height,
                    Some(block_hash),
                    Some(block.header.time),
                    None,
                );
                return (
                    "200 OK",
                    serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string()),
                );
            }
            Ok(None) => {
                if !chainstate.index_ready(SecondaryIndex::Tx) {
                    let body = serde_json::to_string(&json!({
                        "error": "hash not found in local blocks or mempool",
                        "index_required": true,
                        "hint": "Enable --txindex and rebuild missing history with --reindex-txindex.",
                    }))
                    .unwrap_or_else(|_| "{\"error\":\"not found\"}".to_string());
                    return ("404 Not Found", body);
                }
                return json_error(
                    "404 Not Found",
                    "hash not found in local blocks, mempool, or txindex",
                );
            }
            Err(err) => return json_error("500 Internal Server Error", err.to_string()),
        }
    }

    // 3. Flux transparent address (t1/t3 on Mainnet, tm/t2 on Testnet/Regtest)
    if let Ok(script_pubkey) = address_to_script_pubkey(q, params.network) {
        return match build_address_search_json(chainstate, mempool, q, &script_pubkey) {
            Ok(val) => (
                "200 OK",
                serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string()),
            ),
            Err(err) => json_error("500 Internal Server Error", err),
        };
    }

    json_error(
        "404 Not Found",
        "unrecognized query; enter a block height, 64-hex block/tx hash, or transparent address",
    )
}

/// Renders the complete self-contained Cyber-Obsidian "Mini Mempool.space (Flux PoN Edition)" UI.
pub fn render_explorer_html() -> String {
    EXPLORER_HTML.to_string()
}

const EXPLORER_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Fluxd Local Explorer · PoN &amp; Mempool Visualizer</title>
<style>
  :root {
    --bg: #060a12;
    --bg-grid: rgba(30, 58, 95, 0.16);
    --card: #0d1526;
    --card-2: #111d35;
    --border: #1e3a5f;
    --border-dim: #152842;
    --text: #e2e8f0;
    --muted: #8aa0bd;
    --dim: #5d7492;
    --cyan: #38bdf8;
    --emerald: #22c55e;
    --violet: #a855f7;
    --amber: #f59e0b;
    --rose: #f43f5e;
    --mono: ui-monospace, "SFMono-Regular", Menlo, Monaco, Consolas, "Liberation Mono", monospace;
    --sans: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  }

  * { box-sizing: border-box; }

  html, body {
    margin: 0;
    padding: 0;
    background-color: var(--bg);
    color: var(--text);
    font-family: var(--sans);
    min-height: 100vh;
    -webkit-font-smoothing: antialiased;
  }

  body {
    background-image:
      radial-gradient(ellipse 80% 45% at 50% -10%, rgba(56, 189, 248, 0.12), transparent 65%),
      radial-gradient(ellipse 55% 35% at 12% 0%, rgba(34, 197, 94, 0.09), transparent 60%),
      linear-gradient(var(--bg-grid) 1px, transparent 1px),
      linear-gradient(90deg, var(--bg-grid) 1px, transparent 1px);
    background-size: 100% 100%, 100% 100%, 40px 40px, 40px 40px;
    background-attachment: fixed;
  }

  .mono, .num {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
  }

  /* Top Command Bar */
  .topbar {
    position: sticky;
    top: 0;
    z-index: 40;
    background: rgba(6, 10, 18, 0.90);
    backdrop-filter: blur(12px);
    border-bottom: 1px solid var(--border);
  }

  .topbar-inner {
    max-width: 1460px;
    margin: 0 auto;
    padding: 12px 20px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 14px;
    justify-content: space-between;
  }

  .brand-group {
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
  }

  .brand-mark {
    width: 38px;
    height: 38px;
    flex-shrink: 0;
    filter: drop-shadow(0 0 10px rgba(34, 197, 94, 0.45));
  }

  .brand-title {
    display: flex;
    flex-direction: column;
    line-height: 1.15;
  }

  .brand-title h1 {
    margin: 0;
    font-size: 17px;
    font-weight: 800;
    letter-spacing: 0.04em;
    color: #f8fafc;
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .brand-sub {
    font-size: 11px;
    font-weight: 600;
    color: var(--cyan);
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .pills {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 7px;
  }

  .pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 4px 10px;
    border-radius: 999px;
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.05em;
    text-transform: uppercase;
    border: 1px solid var(--border);
    background: rgba(13, 21, 38, 0.85);
    color: var(--muted);
    white-space: nowrap;
  }

  .pill.emerald {
    color: var(--emerald);
    border-color: rgba(34, 197, 94, 0.45);
    background: rgba(34, 197, 94, 0.12);
  }
  .pill.cyan {
    color: var(--cyan);
    border-color: rgba(56, 189, 248, 0.45);
    background: rgba(56, 189, 248, 0.12);
  }
  .pill.violet {
    color: #c084fc;
    border-color: rgba(168, 85, 247, 0.48);
    background: rgba(168, 85, 247, 0.14);
  }
  .pill.amber {
    color: var(--amber);
    border-color: rgba(245, 158, 11, 0.45);
    background: rgba(245, 158, 11, 0.12);
  }
  .pill.rose {
    color: var(--rose);
    border-color: rgba(244, 63, 94, 0.45);
    background: rgba(244, 63, 94, 0.12);
  }

  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
    box-shadow: 0 0 8px currentColor;
    animation: pulse 2s ease-in-out infinite;
  }

  .header-kpis {
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 4px 12px;
    border-radius: 10px;
    background: rgba(13, 21, 38, 0.72);
    border: 1px solid var(--border-dim);
  }

  .hkpi {
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .hkpi-label {
    font-size: 9px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.08em;
    color: var(--dim);
  }

  .hkpi-val {
    font-size: 13px;
    font-weight: 700;
    color: #f8fafc;
  }

  .search-form {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 1 1 280px;
    max-width: 410px;
    position: relative;
  }

  .search-input {
    width: 100%;
    background: #080f1d;
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 8px 66px 8px 12px;
    color: var(--text);
    font-family: var(--mono);
    font-size: 12px;
    outline: none;
    transition: border-color 0.18s, box-shadow 0.18s;
  }

  .search-input::placeholder {
    color: var(--dim);
    font-family: var(--sans);
  }

  .search-input:focus {
    border-color: var(--cyan);
    box-shadow: 0 0 0 2px rgba(56, 189, 248, 0.2);
  }

  .search-btn {
    position: absolute;
    right: 5px;
    top: 50%;
    transform: translateY(-50%);
    background: linear-gradient(135deg, rgba(56, 189, 248, 0.22), rgba(168, 85, 247, 0.22));
    border: 1px solid rgba(56, 189, 248, 0.45);
    color: var(--cyan);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.05em;
    padding: 4px 10px;
    border-radius: 7px;
    cursor: pointer;
    text-transform: uppercase;
  }

  .search-btn:hover {
    background: rgba(56, 189, 248, 0.30);
    color: #fff;
  }

  /* Main Shell */
  .shell {
    max-width: 1460px;
    margin: 0 auto;
    padding: 18px 20px 36px;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }

  .card {
    background: linear-gradient(180deg, rgba(17, 29, 53, 0.72) 0%, rgba(13, 21, 38, 0.94) 100%);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 16px 18px;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.35);
  }

  .card-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 14px;
  }

  .card-title {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 12px;
    font-weight: 800;
    text-transform: uppercase;
    letter-spacing: 0.09em;
    color: #f1f5f9;
  }

  .card-title-bar {
    width: 3px;
    height: 14px;
    border-radius: 2px;
    background: var(--cyan);
    box-shadow: 0 0 8px var(--cyan);
  }
  .card-title-bar.emerald { background: var(--emerald); box-shadow: 0 0 8px var(--emerald); }
  .card-title-bar.violet { background: var(--violet); box-shadow: 0 0 8px var(--violet); }
  .card-title-bar.amber { background: var(--amber); box-shadow: 0 0 8px var(--amber); }

  .card-meta {
    font-size: 11px;
    color: var(--muted);
  }

  /* Inspector Drawer */
  .inspector {
    display: none;
    border-color: rgba(56, 189, 248, 0.65);
    box-shadow: 0 0 0 1px rgba(56, 189, 248, 0.25), 0 18px 42px rgba(0, 0, 0, 0.55);
  }

  .inspector.open {
    display: block;
  }

  .inspector-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .btn-ghost {
    background: rgba(15, 23, 42, 0.7);
    border: 1px solid var(--border);
    color: var(--text);
    font-size: 11px;
    font-weight: 700;
    padding: 5px 10px;
    border-radius: 7px;
    cursor: pointer;
  }

  .btn-ghost:hover {
    border-color: var(--cyan);
    color: var(--cyan);
  }

  .inspector-kv-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(210px, 1fr));
    gap: 10px;
    margin-bottom: 14px;
  }

  .kv-box {
    background: rgba(6, 10, 18, 0.62);
    border: 1px solid var(--border-dim);
    border-radius: 9px;
    padding: 9px 11px;
    min-width: 0;
  }

  .kv-box.wide {
    grid-column: span 2;
  }

  .kv-label {
    font-size: 10px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.07em;
    color: var(--dim);
    margin-bottom: 4px;
  }

  .kv-val {
    font-size: 13px;
    font-weight: 600;
    color: #f8fafc;
    word-break: break-all;
  }

  .link-btn {
    background: none;
    border: none;
    padding: 0;
    color: var(--cyan);
    font-family: var(--mono);
    font-size: inherit;
    cursor: pointer;
    text-align: left;
    text-decoration: underline;
    text-decoration-color: rgba(56, 189, 248, 0.35);
    text-underline-offset: 2px;
  }

  .link-btn:hover {
    color: #7dd3fc;
    text-decoration-color: var(--cyan);
  }

  .hint-banner {
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px solid rgba(245, 158, 11, 0.45);
    background: rgba(245, 158, 11, 0.09);
    color: #fcd34d;
    font-size: 13px;
    line-height: 1.45;
  }

  .error-banner {
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px solid rgba(244, 63, 94, 0.45);
    background: rgba(244, 63, 94, 0.10);
    color: #fda4af;
    font-size: 13px;
  }

  /* Block Train Hero */
  .train-wrap {
    display: grid;
    grid-template-columns: auto auto 1fr;
    align-items: stretch;
    gap: 16px;
    overflow: hidden;
  }

  .pending-strip {
    display: flex;
    align-items: stretch;
    gap: 10px;
  }

  .cube {
    width: 144px;
    min-height: 134px;
    border-radius: 12px;
    padding: 11px 12px;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    position: relative;
    flex-shrink: 0;
    cursor: pointer;
    transition: transform 0.16s ease, border-color 0.16s ease, box-shadow 0.16s ease;
  }

  .cube:hover {
    transform: translateY(-3px);
  }

  .cube-pending {
    background: linear-gradient(155deg, rgba(56, 189, 248, 0.13) 0%, rgba(168, 85, 247, 0.14) 100%);
    border: 2px dashed rgba(56, 189, 248, 0.68);
    box-shadow: inset 0 0 22px rgba(56, 189, 248, 0.08);
  }

  .cube-pending:hover {
    border-color: var(--cyan);
    box-shadow: 0 8px 24px rgba(56, 189, 248, 0.22);
  }

  .cube-confirmed {
    background: linear-gradient(160deg, rgba(17, 29, 53, 0.96) 0%, rgba(9, 16, 30, 0.98) 100%);
    border: 1px solid var(--border);
    box-shadow: inset 0 2px 0 rgba(56, 189, 248, 0.18);
  }

  .cube-confirmed.pon {
    border-top: 3px solid var(--emerald);
  }

  .cube-confirmed.pow {
    border-top: 3px solid var(--amber);
  }

  .cube-confirmed.selected {
    border-color: var(--cyan);
    box-shadow: 0 0 0 1px var(--cyan), 0 8px 24px rgba(56, 189, 248, 0.26);
  }

  .cube-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
  }

  .cube-height {
    font-size: 14px;
    font-weight: 800;
    color: var(--cyan);
  }

  .badge-mini {
    font-size: 9px;
    font-weight: 800;
    letter-spacing: 0.06em;
    padding: 2px 6px;
    border-radius: 5px;
    text-transform: uppercase;
    border: 1px solid transparent;
  }

  .badge-pon {
    background: rgba(34, 197, 94, 0.16);
    color: var(--emerald);
    border-color: rgba(34, 197, 94, 0.4);
  }

  .badge-pow {
    background: rgba(245, 158, 11, 0.16);
    color: var(--amber);
    border-color: rgba(245, 158, 11, 0.4);
  }

  .badge-mempool {
    background: rgba(168, 85, 247, 0.18);
    color: #d8b4fe;
    border-color: rgba(168, 85, 247, 0.45);
  }

  .badge-cumulus {
    background: rgba(56, 189, 248, 0.15);
    color: var(--cyan);
    border-color: rgba(56, 189, 248, 0.4);
  }
  .badge-nimbus {
    background: rgba(34, 197, 94, 0.15);
    color: var(--emerald);
    border-color: rgba(34, 197, 94, 0.4);
  }
  .badge-stratus {
    background: rgba(168, 85, 247, 0.18);
    color: #c084fc;
    border-color: rgba(168, 85, 247, 0.45);
  }
  .badge-emergency {
    background: rgba(244, 63, 94, 0.18);
    color: #fda4af;
    border-color: rgba(244, 63, 94, 0.45);
  }

  .cube-mid {
    display: flex;
    flex-direction: column;
    gap: 3px;
    margin: 7px 0;
  }

  .cube-primary {
    font-size: 13px;
    font-weight: 700;
    color: #f8fafc;
  }

  .cube-sub {
    font-size: 11px;
    color: var(--muted);
  }

  .cube-bar {
    height: 4px;
    border-radius: 99px;
    background: rgba(30, 58, 95, 0.55);
    overflow: hidden;
    margin-top: 3px;
  }

  .cube-bar-fill {
    height: 100%;
    border-radius: 99px;
    background: linear-gradient(90deg, var(--cyan), var(--violet));
    transition: width 0.35s ease;
  }

  .cube-foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 10px;
    color: var(--dim);
    border-top: 1px solid rgba(30, 58, 95, 0.45);
    padding-top: 6px;
  }

  /* PoN Countdown Divider */
  .pon-divider {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    padding: 4px 14px;
    border-left: 1px dashed var(--border);
    border-right: 1px dashed var(--border);
    min-width: 136px;
    gap: 4px;
  }

  .ring-wrap {
    position: relative;
    width: 96px;
    height: 96px;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .ring-svg {
    width: 96px;
    height: 96px;
    transform: rotate(-90deg);
  }

  .ring-track {
    fill: none;
    stroke: rgba(30, 58, 95, 0.55);
    stroke-width: 7;
  }

  .ring-progress {
    fill: none;
    stroke: var(--cyan);
    stroke-width: 7;
    stroke-linecap: round;
    transition: stroke-dashoffset 0.22s linear, stroke 0.25s ease;
    filter: drop-shadow(0 0 6px rgba(56, 189, 248, 0.6));
  }

  .ring-center {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    text-align: center;
  }

  .ring-secs {
    font-size: 22px;
    font-weight: 800;
    color: #f8fafc;
    line-height: 1;
  }

  .ring-tag {
    font-size: 9px;
    font-weight: 800;
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: var(--cyan);
    margin-top: 3px;
  }

  .slot-caption {
    font-size: 11px;
    color: var(--muted);
    text-align: center;
  }

  .confirmed-rail {
    display: flex;
    align-items: stretch;
    gap: 10px;
    overflow-x: auto;
    padding-bottom: 6px;
    scrollbar-width: thin;
    scrollbar-color: var(--border) transparent;
  }

  /* Two-Column Analytical Row */
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 18px;
  }

  /* FluxNode Collateral Section */
  .collateral-hero {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 12px;
  }

  .collateral-big {
    font-size: 28px;
    font-weight: 800;
    color: #f8fafc;
    letter-spacing: -0.02em;
  }

  .collateral-unit {
    font-size: 13px;
    font-weight: 700;
    color: var(--emerald);
    margin-left: 6px;
  }

  .fn-counters {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
  }

  .stacked-svg {
    width: 100%;
    height: 30px;
    display: block;
    margin-bottom: 14px;
  }

  .stacked-seg {
    transition: width 0.45s ease, x 0.45s ease;
  }

  .tier-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 10px;
  }

  .tier-card {
    background: rgba(6, 10, 18, 0.58);
    border: 1px solid var(--border-dim);
    border-radius: 10px;
    padding: 11px 12px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .tier-card.cumulus { border-top: 2px solid var(--cyan); }
  .tier-card.nimbus { border-top: 2px solid var(--emerald); }
  .tier-card.stratus { border-top: 2px solid var(--violet); }

  .tier-name {
    font-size: 11px;
    font-weight: 800;
    text-transform: uppercase;
    letter-spacing: 0.08em;
    display: flex;
    justify-content: space-between;
    align-items: center;
  }

  .tier-count {
    font-size: 22px;
    font-weight: 800;
    color: #f8fafc;
  }

  .tier-sub {
    font-size: 11px;
    color: var(--muted);
  }

  /* Mempool Histogram + Tx Table */
  .mp-summary {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 8px;
    margin-bottom: 12px;
  }

  .mini-stat {
    background: rgba(6, 10, 18, 0.55);
    border: 1px solid var(--border-dim);
    border-radius: 9px;
    padding: 8px 10px;
  }

  .mini-stat-label {
    font-size: 10px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--dim);
  }

  .mini-stat-val {
    font-size: 14px;
    font-weight: 800;
    color: #f8fafc;
    margin-top: 2px;
  }

  .hist-svg {
    width: 100%;
    height: 158px;
    display: block;
    background: rgba(6, 10, 18, 0.45);
    border: 1px solid var(--border-dim);
    border-radius: 10px;
    margin-bottom: 12px;
  }

  .hist-bar {
    transition: height 0.35s ease, y 0.35s ease;
  }

  /* Tables */
  .table-wrap {
    overflow-x: auto;
    max-height: 245px;
    overflow-y: auto;
    border: 1px solid var(--border-dim);
    border-radius: 10px;
    background: rgba(6, 10, 18, 0.5);
    scrollbar-width: thin;
    scrollbar-color: var(--border) transparent;
  }

  table {
    width: 100%;
    border-collapse: collapse;
    font-size: 12px;
  }

  thead th {
    position: sticky;
    top: 0;
    background: #0a1222;
    color: var(--dim);
    font-size: 10px;
    font-weight: 800;
    text-transform: uppercase;
    letter-spacing: 0.07em;
    text-align: left;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border-dim);
    z-index: 2;
  }

  tbody td {
    padding: 7px 10px;
    border-bottom: 1px solid rgba(21, 40, 66, 0.55);
    color: var(--text);
    white-space: nowrap;
  }

  tbody tr:last-child td { border-bottom: none; }
  tbody tr:hover td { background: rgba(56, 189, 248, 0.06); }

  .td-right { text-align: right; }

  .empty-row {
    text-align: center;
    color: var(--dim);
    padding: 18px 10px;
    font-style: italic;
  }

  /* Telemetry & Progress */
  .sync-bar-outer {
    height: 9px;
    border-radius: 99px;
    background: rgba(6, 10, 18, 0.85);
    border: 1px solid var(--border-dim);
    overflow: hidden;
    margin: 6px 0 12px;
  }

  .sync-bar-inner {
    height: 100%;
    width: 0%;
    border-radius: 99px;
    background: linear-gradient(90deg, var(--emerald), var(--cyan));
    box-shadow: 0 0 12px rgba(56, 189, 248, 0.5);
    transition: width 0.45s ease;
  }

  .telemetry-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
    gap: 8px;
  }

  .transport-bar {
    height: 7px;
    border-radius: 99px;
    background: rgba(148, 163, 184, 0.22);
    overflow: hidden;
    margin-top: 6px;
  }

  .transport-v2 {
    height: 100%;
    width: 0%;
    background: linear-gradient(90deg, var(--violet), var(--cyan));
    transition: width 0.4s ease;
  }

  /* Footer */
  .footer {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding-top: 12px;
    border-top: 1px solid var(--border-dim);
    font-size: 11px;
    color: var(--dim);
  }

  .footer-links {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    align-items: center;
  }

  .footer a {
    color: var(--muted);
    text-decoration: none;
    font-family: var(--mono);
  }

  .footer a:hover {
    color: var(--cyan);
  }

  @keyframes pulse {
    0%, 100% { opacity: 1; transform: scale(1); }
    50% { opacity: 0.45; transform: scale(0.84); }
  }

  @media (max-width: 1120px) {
    .grid-2 { grid-template-columns: 1fr; }
    .train-wrap { grid-template-columns: 1fr; }
    .pon-divider {
      flex-direction: row;
      border-left: none;
      border-right: none;
      border-top: 1px dashed var(--border);
      border-bottom: 1px dashed var(--border);
      padding: 10px 4px;
      justify-content: space-around;
    }
  }

  @media (max-width: 680px) {
    .tier-grid { grid-template-columns: 1fr; }
    .mp-summary { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .kv-box.wide { grid-column: span 1; }
    .header-kpis { width: 100%; justify-content: space-between; }
  }
</style>
</head>
<body>
  <header class="topbar">
    <div class="topbar-inner">
      <div class="brand-group">
        <svg class="brand-mark" viewBox="0 0 30.71 30.71" role="img" aria-label="Flux Emerald Emblem">
          <defs>
            <radialGradient id="fluxEmblemGrad" cx="35%" cy="28%" r="72%">
              <stop offset="0%" stop-color="#34d399"/>
              <stop offset="52%" stop-color="#10b981"/>
              <stop offset="100%" stop-color="#064e3b"/>
            </radialGradient>
          </defs>
          <circle cx="15.355" cy="15.355" r="14.5" fill="url(#fluxEmblemGrad)" stroke="#6ee7b7" stroke-width="0.9"/>
          <polygon fill="#f8fafc" points="24.05,10.53 24.05,12.58 20.33,10.43 19.33,9.85 18.33,10.43 13.59,13.17 12.59,13.75 12.59,15.00 10.74,13.90 9.74,13.32 8.74,13.90 7.00,14.89 7.00,10.53 15.52,5.62"/>
          <polygon fill="#f8fafc" points="24.05,14.91 24.05,20.38 19.32,23.11 14.59,20.38 14.59,14.91 19.33,12.18"/>
          <polygon fill="#d1fae5" points="12.46,17.22 12.46,20.37 9.73,21.94 7.00,20.37 7.00,17.22 9.72,15.65"/>
        </svg>
        <div class="brand-title">
          <h1>FLUXD</h1>
          <span class="brand-sub">PoN Local Explorer</span>
        </div>
        <div class="pills">
          <span class="pill cyan" id="netPill">--</span>
          <span class="pill amber" id="syncPill"><span class="dot"></span><span id="syncPillText">CONNECTING</span></span>
          <span class="pill" id="torPill">CLEARNET</span>
          <span class="pill violet" id="bip324Pill">BIP324 0/0</span>
        </div>
      </div>

      <div class="header-kpis">
        <div class="hkpi">
          <span class="hkpi-label">Height</span>
          <span class="hkpi-val num" id="hdrHeight">-</span>
        </div>
        <div class="hkpi">
          <span class="hkpi-label">RAM</span>
          <span class="hkpi-val num" id="hdrRam">-</span>
        </div>
        <div class="hkpi">
          <span class="hkpi-label">Peers</span>
          <span class="hkpi-val num" id="hdrPeers">0</span>
        </div>
        <div class="hkpi">
          <span class="hkpi-label">Mempool</span>
          <span class="hkpi-val num" id="hdrMempool">0</span>
        </div>
      </div>

      <form class="search-form" id="searchForm" autocomplete="off">
        <input class="search-input" id="searchInput" type="text" maxlength="128"
               placeholder="Search height, block hash, txid, or t-address  ( / )"
               aria-label="Local blockchain search">
        <button class="search-btn" type="submit">Go</button>
      </form>
    </div>
  </header>

  <main class="shell">
    <!-- Interactive Search / Block / Tx / Address Inspector Drawer -->
    <section class="card inspector" id="inspectorDrawer" aria-live="polite">
      <div class="card-head">
        <div class="card-title">
          <span class="card-title-bar"></span>
          <span id="inspectorTitle">Inspector</span>
        </div>
        <div class="inspector-actions">
          <span class="card-meta mono" id="inspectorSubtitle"></span>
          <button class="btn-ghost" type="button" id="inspectorClose">Close (Esc)</button>
        </div>
      </div>
      <div id="inspectorBody"></div>
    </section>

    <!-- Hero: Mempool.space-style Block Train + Live 30s PoN Slot Countdown Ring -->
    <section class="card">
      <div class="card-head">
        <div class="card-title">
          <span class="card-title-bar emerald"></span>
          <span>Live Block Train &amp; PoN Slot Cadence</span>
        </div>
        <div class="card-meta mono" id="trainMeta">Polling local node every 3s · Click any block to inspect</div>
      </div>

      <div class="train-wrap">
        <div class="pending-strip" id="pendingStrip">
          <div class="cube cube-pending" id="pendingCubePlaceholder">
            <div class="cube-top">
              <span class="cube-height mono">NEXT</span>
              <span class="badge-mini badge-mempool">MEMPOOL</span>
            </div>
            <div class="cube-mid">
              <div class="cube-primary num">0 txs</div>
              <div class="cube-sub num">0 B · 0.00 sat/vB</div>
              <div class="cube-bar"><div class="cube-bar-fill" style="width: 0%"></div></div>
            </div>
            <div class="cube-foot num">
              <span>Projected</span>
              <span>0 FLUX fee</span>
            </div>
          </div>
        </div>

        <div class="pon-divider">
          <div class="ring-wrap">
            <svg class="ring-svg" viewBox="0 0 112 112" aria-label="PoN Slot Countdown">
              <circle class="ring-track" cx="56" cy="56" r="46"/>
              <circle class="ring-progress" id="ponRingArc" cx="56" cy="56" r="46"
                      stroke-dasharray="289.03" stroke-dashoffset="0"/>
            </svg>
            <div class="ring-center">
              <div class="ring-secs num" id="ponCountdown">--s</div>
              <div class="ring-tag" id="ponModeTag">PoN SLOT</div>
            </div>
          </div>
          <div class="slot-caption mono" id="ponSlotNum">Slot #--</div>
          <span class="pill cyan" id="ponCadencePill">30s CADENCE</span>
        </div>

        <div class="confirmed-rail" id="confirmedRail"></div>
      </div>
    </section>

    <!-- Row 2: FluxNode Network Collateral + Mempool Fee-Rate Histogram -->
    <section class="grid-2">
      <!-- FluxNode Network & Collateral Panel -->
      <div class="card">
        <div class="card-head">
          <div class="card-title">
            <span class="card-title-bar violet"></span>
            <span>FluxNode Network &amp; Locked Collateral</span>
          </div>
          <span class="card-meta mono" id="fnMeta">Deterministic local list</span>
        </div>

        <div class="collateral-hero">
          <div>
            <span class="collateral-big num" id="fnTotalCollateral">0</span>
            <span class="collateral-unit">FLUX LOCKED</span>
          </div>
          <div class="fn-counters">
            <span class="pill emerald" id="fnConfirmedPill">0 CONFIRMED</span>
            <span class="pill amber" id="fnDosPill">0 DOS</span>
            <span class="pill" id="fnStartedPill">0 STARTED</span>
          </div>
        </div>

        <svg class="stacked-svg" viewBox="0 0 600 30" preserveAspectRatio="none" aria-label="FluxNode Tier Share">
          <rect x="0" y="3" width="600" height="24" rx="6" fill="#080f1d" stroke="#152842" stroke-width="1"/>
          <rect class="stacked-seg" id="segCumulus" x="0" y="3" width="0" height="24" rx="4" fill="#38bdf8"/>
          <rect class="stacked-seg" id="segNimbus" x="0" y="3" width="0" height="24" fill="#22c55e"/>
          <rect class="stacked-seg" id="segStratus" x="0" y="3" width="0" height="24" rx="4" fill="#a855f7"/>
        </svg>

        <div class="tier-grid">
          <div class="tier-card cumulus">
            <div class="tier-name" style="color: var(--cyan)">
              <span>Cumulus</span>
              <span class="mono">1k FLUX</span>
            </div>
            <div class="tier-count num" id="fnCumulusCount">0</div>
            <div class="tier-sub num" id="fnCumulusMeta">0.0% · 0 FLUX</div>
          </div>

          <div class="tier-card nimbus">
            <div class="tier-name" style="color: var(--emerald)">
              <span>Nimbus</span>
              <span class="mono">12.5k FLUX</span>
            </div>
            <div class="tier-count num" id="fnNimbusCount">0</div>
            <div class="tier-sub num" id="fnNimbusMeta">0.0% · 0 FLUX</div>
          </div>

          <div class="tier-card stratus">
            <div class="tier-name" style="color: #c084fc">
              <span>Stratus</span>
              <span class="mono">40k FLUX</span>
            </div>
            <div class="tier-count num" id="fnStratusCount">0</div>
            <div class="tier-sub num" id="fnStratusMeta">0.0% · 0 FLUX</div>
          </div>
        </div>
      </div>

      <!-- Mempool Fee-Rate Histogram & Live Tx Table -->
      <div class="card" id="mempoolSection">
        <div class="card-head">
          <div class="card-title">
            <span class="card-title-bar"></span>
            <span>Mempool Fee-Rate Histogram (sat/vB)</span>
          </div>
          <span class="card-meta mono" id="mpRangeMeta">0.00 - 0.00 sat/vB</span>
        </div>

        <div class="mp-summary">
          <div class="mini-stat">
            <div class="mini-stat-label">Pending Txs</div>
            <div class="mini-stat-val num" id="mpCount">0</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Mempool Size</div>
            <div class="mini-stat-val num" id="mpSize">0 B</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Total Fees</div>
            <div class="mini-stat-val num" id="mpFees">0 FLUX</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Peak Rate</div>
            <div class="mini-stat-val num" id="mpPeak">0.00 sat/vB</div>
          </div>
        </div>

        <svg class="hist-svg" viewBox="0 0 560 158" aria-label="Mempool Fee Rate Histogram">
          <defs>
            <linearGradient id="barGradLow" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stop-color="#38bdf8"/>
              <stop offset="100%" stop-color="#0284c7"/>
            </linearGradient>
            <linearGradient id="barGradMid" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stop-color="#a855f7"/>
              <stop offset="100%" stop-color="#6d28d9"/>
            </linearGradient>
            <linearGradient id="barGradHigh" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stop-color="#f59e0b"/>
              <stop offset="100%" stop-color="#b45309"/>
            </linearGradient>
          </defs>
          <line x1="20" y1="26" x2="544" y2="26" stroke="#152842" stroke-dasharray="3 3"/>
          <line x1="20" y1="62" x2="544" y2="62" stroke="#152842" stroke-dasharray="3 3"/>
          <line x1="20" y1="98" x2="544" y2="98" stroke="#152842" stroke-dasharray="3 3"/>
          <line x1="20" y1="132" x2="544" y2="132" stroke="#1e3a5f"/>

          <rect class="hist-bar" id="hb0" x="26" y="132" width="44" height="0" rx="4" fill="url(#barGradLow)"/>
          <rect class="hist-bar" id="hb1" x="84" y="132" width="44" height="0" rx="4" fill="url(#barGradLow)"/>
          <rect class="hist-bar" id="hb2" x="142" y="132" width="44" height="0" rx="4" fill="url(#barGradLow)"/>
          <rect class="hist-bar" id="hb3" x="200" y="132" width="44" height="0" rx="4" fill="url(#barGradMid)"/>
          <rect class="hist-bar" id="hb4" x="258" y="132" width="44" height="0" rx="4" fill="url(#barGradMid)"/>
          <rect class="hist-bar" id="hb5" x="316" y="132" width="44" height="0" rx="4" fill="url(#barGradMid)"/>
          <rect class="hist-bar" id="hb6" x="374" y="132" width="44" height="0" rx="4" fill="url(#barGradHigh)"/>
          <rect class="hist-bar" id="hb7" x="432" y="132" width="44" height="0" rx="4" fill="url(#barGradHigh)"/>
          <rect class="hist-bar" id="hb8" x="490" y="132" width="44" height="0" rx="4" fill="url(#barGradHigh)"/>

          <text id="hc0" x="48" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc1" x="106" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc2" x="164" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc3" x="222" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc4" x="280" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc5" x="338" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc6" x="396" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc7" x="454" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>
          <text id="hc8" x="512" y="126" text-anchor="middle" fill="#cbd5e1" font-size="10" font-family="monospace"></text>

          <text x="48" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">0-1</text>
          <text x="106" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">1-2</text>
          <text x="164" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">2-5</text>
          <text x="222" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">5-10</text>
          <text x="280" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">10-25</text>
          <text x="338" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">25-50</text>
          <text x="396" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">50-100</text>
          <text x="454" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">100-500</text>
          <text x="512" y="148" text-anchor="middle" fill="#8aa0bd" font-size="10" font-family="monospace">500+</text>
        </svg>

        <div class="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Txid</th>
                <th class="td-right">Rate</th>
                <th class="td-right">Fee (FLUX)</th>
                <th class="td-right">Size</th>
                <th class="td-right">In / Out</th>
                <th>Flags</th>
              </tr>
            </thead>
            <tbody id="mempoolTxBody">
              <tr><td class="empty-row" colspan="6">Mempool clear · waiting for unconfirmed transactions</td></tr>
            </tbody>
          </table>
        </div>
      </div>
    </section>

    <!-- Row 3: Node Telemetry & Connected Peers Strip -->
    <section class="grid-2">
      <!-- Node Telemetry & Storage -->
      <div class="card">
        <div class="card-head">
          <div class="card-title">
            <span class="card-title-bar amber"></span>
            <span>Node Telemetry &amp; Fjall Storage</span>
          </div>
          <span class="card-meta mono" id="telBackend">--</span>
        </div>

        <div style="display:flex; justify-content:space-between; align-items:center; font-size:12px;">
          <span class="mono" id="syncProgressLabel">Blocks 0 / 0 headers</span>
          <span class="mono" style="color: var(--cyan)" id="syncPct">0.00%</span>
        </div>
        <div class="sync-bar-outer"><div class="sync-bar-inner" id="syncBarFill"></div></div>

        <div class="telemetry-grid">
          <div class="mini-stat">
            <div class="mini-stat-label">UTXO Cache Hit</div>
            <div class="mini-stat-val num" id="telCacheHit">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Fjall Write Buf</div>
            <div class="mini-stat-val num" id="telDbBuf">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">WAL Journal</div>
            <div class="mini-stat-val num" id="telDbJournal">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">UTXO Segments</div>
            <div class="mini-stat-val num" id="telDbSegs">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">P2P RX / TX</div>
            <div class="mini-stat-val num" id="telBandwidth">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Blocks / Sec</div>
            <div class="mini-stat-val num" id="telBps">0.0</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Verify / Commit</div>
            <div class="mini-stat-val num" id="telVerifyCommit">-</div>
          </div>
          <div class="mini-stat">
            <div class="mini-stat-label">Uptime</div>
            <div class="mini-stat-val num" id="telUptime">-</div>
          </div>
        </div>

        <div style="margin-top: 12px;">
          <div style="display:flex; justify-content:space-between; font-size:11px; color:var(--muted);">
            <span>P2P Transport Encryption (BIP 324 v2 vs v1)</span>
            <span class="mono" id="transportSummary">0 v2 · 0 v1</span>
          </div>
          <div class="transport-bar"><div class="transport-v2" id="transportV2Bar"></div></div>
        </div>
      </div>

      <!-- Connected Peers Table -->
      <div class="card">
        <div class="card-head">
          <div class="card-title">
            <span class="card-title-bar emerald"></span>
            <span>Connected Peers</span>
          </div>
          <div class="pills">
            <span class="pill cyan" id="peerTotalPill">0 TOTAL</span>
            <span class="pill violet" id="peerV2Pill">0 V2</span>
            <span class="pill" id="peerV1Pill">0 V1</span>
          </div>
        </div>

        <div class="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Address</th>
                <th>Dir</th>
                <th>Role</th>
                <th>Proto</th>
                <th class="td-right">Height</th>
                <th>User Agent</th>
                <th class="td-right">RX / TX</th>
              </tr>
            </thead>
            <tbody id="peersBody">
              <tr><td class="empty-row" colspan="7">No peers connected yet</td></tr>
            </tbody>
          </table>
        </div>
      </div>
    </section>

    <footer class="footer">
      <div>100% Local Self-Contained Explorer · Zero External Requests · Tor-Safe</div>
      <div class="footer-links">
        <a href="/stats">/stats</a>
        <a href="/metrics">/metrics</a>
        <a href="/api/pon/status">/api/pon/status</a>
        <a href="/api/blocks/recent">/api/blocks/recent</a>
        <a href="/api/mempool/histogram">/api/mempool/histogram</a>
        <a href="/esplora/blocks/tip/height">/esplora</a>
        <button class="btn-ghost" type="button" id="pauseBtn">Pause</button>
        <span class="mono" id="lastUpdate">Connecting...</span>
      </div>
    </footer>
  </main>

<script>
(function() {
  "use strict";

  const $ = (id) => document.getElementById(id);
  const RING_CIRCUMFERENCE = 2 * Math.PI * 46;
  const MAX_BLOCK_BYTES = 2000000;

  let paused = false;
  let lastStatsSample = null;
  let selectedBlockHeight = null;
  let ponClockState = {
    slotDuration: 30,
    genesisTime: 0,
    serverOffsetMs: 0,
    ponActive: true,
    ready: false
  };

  function clearNode(el) {
    while (el.firstChild) {
      el.removeChild(el.firstChild);
    }
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function formatInt(n) {
    if (n === null || n === undefined || Number.isNaN(Number(n))) return "-";
    return Number(n).toLocaleString("en-US");
  }

  function formatBytes(bytes) {
    if (bytes === null || bytes === undefined) return "-";
    const n = Number(bytes);
    if (!Number.isFinite(n) || n < 0) return "-";
    if (n < 1024) return n + " B";
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KiB";
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + " MiB";
    return (n / (1024 * 1024 * 1024)).toFixed(2) + " GiB";
  }

  function formatFlux(zat) {
    if (zat === null || zat === undefined) return "-";
    const val = Number(zat) / 1e8;
    if (!Number.isFinite(val)) return "-";
    if (Math.abs(val) >= 1000) return val.toLocaleString("en-US", { maximumFractionDigits: 2 });
    return val.toFixed(4).replace(/\.?0+$/, (m) => (m === "." ? "" : m)) || "0";
  }

  function formatUptime(secs) {
    if (!secs && secs !== 0) return "-";
    const s = Math.max(0, Math.floor(Number(secs)));
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (d > 0) return d + "d " + h + "h " + m + "m";
    if (h > 0) return h + "h " + m + "m";
    return m + "m " + (s % 60) + "s";
  }

  function formatAge(unixSecs) {
    if (!unixSecs) return "-";
    const now = Math.floor(Date.now() / 1000);
    const diff = Math.max(0, now - Number(unixSecs));
    if (diff < 60) return diff + "s ago";
    if (diff < 3600) return Math.floor(diff / 60) + "m ago";
    if (diff < 86400) return Math.floor(diff / 3600) + "h ago";
    return Math.floor(diff / 86400) + "d ago";
  }

  function shortHash(h, head, tail) {
    if (!h) return "-";
    const s = String(h);
    const a = head || 10;
    const b = tail || 8;
    if (s.length <= a + b + 3) return s;
    return s.slice(0, a) + "..." + s.slice(-b);
  }

  function tierBadgeClass(tier) {
    if (!tier) return "badge-mini";
    const t = String(tier).toLowerCase();
    if (t === "cumulus") return "badge-mini badge-cumulus";
    if (t === "nimbus") return "badge-mini badge-nimbus";
    if (t === "stratus") return "badge-mini badge-stratus";
    if (t === "emergency") return "badge-mini badge-emergency";
    return "badge-mini";
  }

  function makeLinkBtn(label, query) {
    const btn = el("button", "link-btn", label);
    btn.type = "button";
    btn.addEventListener("click", () => runSearch(String(query)));
    return btn;
  }

  /* Smooth local PoN slot countdown ring synced to server /api/pon/status */
  function tickPonRing() {
    if (!ponClockState.ready) return;
    const nowSec = Math.floor((Date.now() + ponClockState.serverOffsetMs) / 1000);
    const dur = Math.max(1, ponClockState.slotDuration);
    const elapsed = Math.max(0, nowSec - ponClockState.genesisTime);
    const slot = Math.floor(elapsed / dur);
    const into = elapsed % dur;
    const remain = dur - into;
    const frac = into / dur;

    $("ponCountdown").textContent = remain + "s";
    $("ponSlotNum").textContent = "Slot #" + formatInt(slot);
    $("ponModeTag").textContent = ponClockState.ponActive ? "PoN SLOT" : "PoW TARGET";

    const arc = $("ponRingArc");
    const offset = RING_CIRCUMFERENCE * (1 - frac);
    arc.setAttribute("stroke-dasharray", RING_CIRCUMFERENCE.toFixed(2));
    arc.setAttribute("stroke-dashoffset", offset.toFixed(2));
    arc.style.stroke = remain <= 5 ? "#22c55e" : (ponClockState.ponActive ? "#38bdf8" : "#f59e0b");
  }

  function updateStatsUI(stats) {
    $("netPill").textContent = String(stats.network || "--").toUpperCase();
    $("hdrHeight").textContent = stats.best_block_height >= 0 ? formatInt(stats.best_block_height) : "0";
    $("hdrRam").textContent = stats.process_rss_bytes ? formatBytes(stats.process_rss_bytes) : "-";
    $("hdrMempool").textContent = formatInt(stats.mempool_size || 0);

    const synced = stats.sync_state === "synced";
    const syncPill = $("syncPill");
    syncPill.className = synced ? "pill emerald" : "pill amber";
    $("syncPillText").textContent = String(stats.sync_state || "SYNCING").toUpperCase();

    const torPill = $("torPill");
    if (stats.local_onion) {
      torPill.className = "pill emerald";
      torPill.textContent = "TOR ONION";
      torPill.title = "Onion service: " + stats.local_onion;
    } else if (stats.proxy) {
      torPill.className = "pill emerald";
      torPill.textContent = "TOR PROXY";
      torPill.title = "Outbound proxy: " + stats.proxy;
    } else {
      torPill.className = "pill";
      torPill.textContent = "CLEARNET";
      torPill.title = "Direct clearnet P2P";
    }

    $("telBackend").textContent = "Backend: " + (stats.backend || "-") + (stats.ibd_overlay_active ? " · IBD Overlay" : "");
    const bh = Math.max(0, Number(stats.best_block_height || 0));
    const hh = Math.max(bh, Number(stats.best_header_height || 0));
    const pct = hh > 0 ? Math.min(100, (bh / hh) * 100) : (synced ? 100 : 0);
    $("syncProgressLabel").textContent =
      "Blocks " + formatInt(bh) + " / " + formatInt(hh) + " headers (gap " + formatInt(stats.header_gap || 0) + ")";
    $("syncPct").textContent = pct.toFixed(2) + "%";
    $("syncBarFill").style.width = pct.toFixed(2) + "%";

    const hits = Number(stats.utxo_cache_hits || 0);
    const misses = Number(stats.utxo_cache_misses || 0);
    const totalCache = hits + misses;
    $("telCacheHit").textContent = totalCache > 0 ? ((hits / totalCache) * 100).toFixed(1) + "%" : "-";

    $("telDbBuf").textContent = stats.db_write_buffer_bytes !== null && stats.db_write_buffer_bytes !== undefined
      ? formatBytes(stats.db_write_buffer_bytes) : "-";
    $("telDbJournal").textContent = stats.db_journal_disk_space_bytes !== null && stats.db_journal_disk_space_bytes !== undefined
      ? formatBytes(stats.db_journal_disk_space_bytes) : "-";
    $("telDbSegs").textContent = stats.db_utxo_segments !== null && stats.db_utxo_segments !== undefined
      ? formatInt(stats.db_utxo_segments) + (stats.db_active_compactions ? " (" + stats.db_active_compactions + " cmp)" : "")
      : "-";
    $("telUptime").textContent = formatUptime(stats.uptime_secs);

    if (lastStatsSample && stats.unix_time_secs > lastStatsSample.unix_time_secs) {
      const dt = stats.unix_time_secs - lastStatsSample.unix_time_secs;
      const bps = ((stats.block_count - lastStatsSample.block_count) / dt).toFixed(2);
      $("telBps").textContent = bps;

      const dVerUs = stats.verify_us - lastStatsSample.verify_us;
      const dVerBlk = stats.verify_blocks - lastStatsSample.verify_blocks;
      const dComUs = stats.commit_us - lastStatsSample.commit_us;
      const dComBlk = stats.commit_blocks - lastStatsSample.commit_blocks;
      const verMs = dVerBlk > 0 ? (dVerUs / 1000 / dVerBlk).toFixed(1) + "ms" : "-";
      const comMs = dComBlk > 0 ? (dComUs / 1000 / dComBlk).toFixed(1) + "ms" : "-";
      if (dVerBlk > 0 || dComBlk > 0) {
        $("telVerifyCommit").textContent = verMs + " / " + comMs;
      }
    }
    lastStatsSample = stats;
  }

  function updatePonStatusUI(pon) {
    ponClockState.slotDuration = Number(pon.slot_duration_secs || 30);
    ponClockState.genesisTime = Number(pon.genesis_time || 0);
    ponClockState.ponActive = Boolean(pon.pon_active);
    if (pon.server_time_secs) {
      ponClockState.serverOffsetMs = (Number(pon.server_time_secs) * 1000) - Date.now();
    }
    ponClockState.ready = true;
    $("ponCadencePill").textContent = ponClockState.slotDuration + "s CADENCE";
    $("ponCadencePill").className = pon.pon_active ? "pill emerald" : "pill amber";
    tickPonRing();

    const cum = Number(pon.cumulus_count || 0);
    const nim = Number(pon.nimbus_count || 0);
    const str = Number(pon.stratus_count || 0);
    const total = Number(pon.total_confirmed || 0);
    const dos = Number(pon.dos_count || 0);
    const started = Number(pon.started_count || 0);
    const collateral = Number(pon.total_collateral_flux || 0);

    $("fnTotalCollateral").textContent = formatInt(collateral);
    $("fnConfirmedPill").textContent = formatInt(total) + " CONFIRMED";
    $("fnDosPill").textContent = formatInt(dos) + " DOS";
    $("fnStartedPill").textContent = formatInt(started) + " STARTED";
    $("fnMeta").textContent = pon.pon_active
      ? "PoN active since #" + formatInt(pon.pon_activation_height)
      : "PoN activates at #" + formatInt(pon.pon_activation_height);

    const cumPct = total > 0 ? (cum / total) * 100 : 0;
    const nimPct = total > 0 ? (nim / total) * 100 : 0;
    const strPct = total > 0 ? (str / total) * 100 : 0;

    const wCum = (cumPct / 100) * 600;
    const wNim = (nimPct / 100) * 600;
    const wStr = Math.max(0, 600 - wCum - wNim);

    $("segCumulus").setAttribute("x", "0");
    $("segCumulus").setAttribute("width", total > 0 ? wCum.toFixed(1) : "0");
    $("segNimbus").setAttribute("x", wCum.toFixed(1));
    $("segNimbus").setAttribute("width", total > 0 ? wNim.toFixed(1) : "0");
    $("segStratus").setAttribute("x", (wCum + wNim).toFixed(1));
    $("segStratus").setAttribute("width", total > 0 ? wStr.toFixed(1) : "0");

    $("fnCumulusCount").textContent = formatInt(cum);
    $("fnCumulusMeta").textContent = cumPct.toFixed(1) + "% · " + formatInt(cum * 1000) + " FLUX";
    $("fnNimbusCount").textContent = formatInt(nim);
    $("fnNimbusMeta").textContent = nimPct.toFixed(1) + "% · " + formatInt(nim * 12500) + " FLUX";
    $("fnStratusCount").textContent = formatInt(str);
    $("fnStratusMeta").textContent = strPct.toFixed(1) + "% · " + formatInt(str * 40000) + " FLUX";
  }

  function updateBlocksUI(blocks) {
    const rail = $("confirmedRail");
    clearNode(rail);
    if (!Array.isArray(blocks) || blocks.length === 0) {
      const empty = el("div", "card-meta mono", "Waiting for confirmed blocks...");
      empty.style.padding = "24px";
      rail.appendChild(empty);
      return;
    }

    for (const blk of blocks) {
      const cls = "cube cube-confirmed " + (blk.is_pon ? "pon" : "pow") +
        (selectedBlockHeight === blk.height ? " selected" : "");
      const cube = el("div", cls);
      cube.tabIndex = 0;
      cube.setAttribute("role", "button");
      cube.setAttribute("aria-label", "Inspect block " + blk.height);
      cube.addEventListener("click", () => {
        selectedBlockHeight = blk.height;
        runSearch(String(blk.height));
      });
      cube.addEventListener("keydown", (ev) => {
        if (ev.key === "Enter" || ev.key === " ") {
          ev.preventDefault();
          selectedBlockHeight = blk.height;
          runSearch(String(blk.height));
        }
      });

      const top = el("div", "cube-top");
      top.appendChild(el("span", "cube-height num", "#" + formatInt(blk.height)));
      top.appendChild(el("span", blk.is_pon ? "badge-mini badge-pon" : "badge-mini badge-pow", blk.is_pon ? "PoN" : "PoW"));
      cube.appendChild(top);

      const mid = el("div", "cube-mid");
      mid.appendChild(el("div", "cube-primary num", formatInt(blk.tx_count) + (blk.tx_count === 1 ? " tx" : " txs")));
      mid.appendChild(el("div", "cube-sub num", formatBytes(blk.size_bytes)));
      if (blk.producer_tier) {
        const tierRow = el("div");
        tierRow.style.marginTop = "3px";
        tierRow.appendChild(el("span", tierBadgeClass(blk.producer_tier), blk.producer_tier));
        mid.appendChild(tierRow);
      }
      cube.appendChild(mid);

      const foot = el("div", "cube-foot num");
      const intervalLabel = blk.interval_secs !== null && blk.interval_secs !== undefined
        ? (blk.interval_secs >= 0 ? "+" + blk.interval_secs + "s" : blk.interval_secs + "s")
        : "genesis";
      foot.appendChild(el("span", null, intervalLabel));
      foot.appendChild(el("span", null, formatAge(blk.timestamp)));
      cube.appendChild(foot);

      rail.appendChild(cube);
    }
  }

  function updateMempoolUI(mp) {
    const txCount = Number(mp.tx_count || 0);
    const totalBytes = Number(mp.total_bytes || 0);
    const totalFee = Number(mp.total_fee_zat || 0);
    const minRate = Number(mp.min_fee_rate || 0);
    const maxRate = Number(mp.max_fee_rate || 0);

    $("mpCount").textContent = formatInt(txCount);
    $("mpSize").textContent = formatBytes(totalBytes);
    $("mpFees").textContent = formatFlux(totalFee) + " FLUX";
    $("mpPeak").textContent = maxRate.toFixed(2) + " sat/vB";
    $("mpRangeMeta").textContent = minRate.toFixed(2) + " - " + maxRate.toFixed(2) + " sat/vB";

    /* Update projected mempool block cube(s) in the hero train */
    const pendingStrip = $("pendingStrip");
    clearNode(pendingStrip);
    const projectedCount = Math.max(1, Math.min(3, Math.ceil(totalBytes / MAX_BLOCK_BYTES)));
    for (let i = 0; i < projectedCount; i++) {
      const sliceBytes = i === projectedCount - 1
        ? Math.max(0, totalBytes - i * MAX_BLOCK_BYTES)
        : MAX_BLOCK_BYTES;
      const fillPct = Math.min(100, (sliceBytes / MAX_BLOCK_BYTES) * 100);
      const cube = el("div", "cube cube-pending");
      cube.addEventListener("click", () => {
        $("mempoolSection").scrollIntoView({ behavior: "smooth", block: "start" });
      });

      const top = el("div", "cube-top");
      top.appendChild(el("span", "cube-height mono", i === 0 ? "NEXT" : ("+" + (i + 1))));
      top.appendChild(el("span", "badge-mini badge-mempool", "MEMPOOL"));
      cube.appendChild(top);

      const mid = el("div", "cube-mid");
      const labelTx = i === 0
        ? (formatInt(txCount) + (txCount === 1 ? " tx" : " txs"))
        : ("Queue #" + (i + 1));
      mid.appendChild(el("div", "cube-primary num", labelTx));
      mid.appendChild(el("div", "cube-sub num",
        formatBytes(sliceBytes) + " · " + minRate.toFixed(1) + "-" + maxRate.toFixed(1) + " sat/vB"));
      const bar = el("div", "cube-bar");
      const fill = el("div", "cube-bar-fill");
      fill.style.width = fillPct.toFixed(1) + "%";
      bar.appendChild(fill);
      mid.appendChild(bar);
      cube.appendChild(mid);

      const foot = el("div", "cube-foot num");
      foot.appendChild(el("span", null, fillPct.toFixed(0) + "% full"));
      foot.appendChild(el("span", null, formatFlux(totalFee) + " FLUX"));
      cube.appendChild(foot);
      pendingStrip.appendChild(cube);
    }

    /* Update 9-bucket inline SVG histogram */
    const buckets = Array.isArray(mp.buckets) ? mp.buckets : [];
    let maxBucketVal = 1;
    for (const b of buckets) {
      if (Number(b.tx_count || 0) > maxBucketVal) {
        maxBucketVal = Number(b.tx_count);
      }
    }
    const maxBarHeight = 104;
    const baseY = 132;
    for (let i = 0; i < 9; i++) {
      const b = buckets[i] || { tx_count: 0, total_bytes: 0 };
      const cnt = Number(b.tx_count || 0);
      const h = cnt > 0 ? Math.max(6, Math.round((cnt / maxBucketVal) * maxBarHeight)) : 0;
      const y = baseY - h;
      const rect = $("hb" + i);
      const label = $("hc" + i);
      if (rect) {
        rect.setAttribute("y", String(y));
        rect.setAttribute("height", String(h));
      }
      if (label) {
        label.setAttribute("y", String(Math.max(14, y - 5)));
        label.textContent = cnt > 0 ? String(cnt) : "";
      }
    }

    /* Update live unconfirmed transaction table */
    const tbody = $("mempoolTxBody");
    clearNode(tbody);
    const txs = Array.isArray(mp.recent_txs) ? mp.recent_txs : [];
    if (txs.length === 0) {
      const tr = el("tr");
      const td = el("td", "empty-row", "Mempool clear · waiting for unconfirmed transactions");
      td.colSpan = 6;
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const tx of txs) {
      const tr = el("tr");
      const tdHash = el("td", "mono");
      tdHash.appendChild(makeLinkBtn(shortHash(tx.txid, 12, 8), tx.txid));
      tr.appendChild(tdHash);

      const tdRate = el("td", "td-right num", Number(tx.fee_rate_sat_vb || 0).toFixed(2) + " s/vB");
      tdRate.style.color = Number(tx.fee_rate_sat_vb) >= 10 ? "var(--amber)" : "var(--cyan)";
      tr.appendChild(tdRate);

      tr.appendChild(el("td", "td-right num", formatFlux(tx.fee_zat)));
      tr.appendChild(el("td", "td-right num", formatBytes(tx.size_bytes)));
      tr.appendChild(el("td", "td-right num", tx.inputs + " / " + tx.outputs));

      const tdFlags = el("td");
      if (tx.is_fluxnode) tdFlags.appendChild(el("span", "badge-mini badge-pon", "FN"));
      if (tx.is_shielded) {
        const sp = el("span", "badge-mini badge-stratus", "Z");
        sp.style.marginLeft = tx.is_fluxnode ? "4px" : "0";
        tdFlags.appendChild(sp);
      }
      if (!tx.is_fluxnode && !tx.is_shielded) {
        tdFlags.appendChild(el("span", "card-meta mono", "std"));
      }
      tr.appendChild(tdFlags);
      tbody.appendChild(tr);
    }
  }

  function updatePeersUI(peers, netTotals) {
    const list = Array.isArray(peers) ? peers : [];
    let v2Count = 0;
    let v1Count = 0;
    let sumRx = 0;
    let sumTx = 0;

    for (const p of list) {
      if (p.transport_protocol_type === "v2") v2Count++;
      else v1Count++;
      sumRx += Number(p.bytes_recv || 0);
      sumTx += Number(p.bytes_sent || 0);
    }

    const total = list.length;
    $("hdrPeers").textContent = formatInt(total);
    $("peerTotalPill").textContent = formatInt(total) + " TOTAL";
    $("peerV2Pill").textContent = formatInt(v2Count) + " V2";
    $("peerV1Pill").textContent = formatInt(v1Count) + " V1";
    $("bip324Pill").textContent = "BIP324 " + v2Count + "/" + total;
    $("bip324Pill").className = v2Count > 0 ? "pill violet" : "pill";

    const v2Pct = total > 0 ? (v2Count / total) * 100 : 0;
    $("transportSummary").textContent = v2Count + " v2 (" + v2Pct.toFixed(0) + "%) · " + v1Count + " v1";
    $("transportV2Bar").style.width = v2Pct.toFixed(1) + "%";

    const rxTotal = netTotals && netTotals.bytes_recv !== undefined ? netTotals.bytes_recv : sumRx;
    const txTotal = netTotals && netTotals.bytes_sent !== undefined ? netTotals.bytes_sent : sumTx;
    $("telBandwidth").textContent = formatBytes(rxTotal) + " / " + formatBytes(txTotal);

    const tbody = $("peersBody");
    clearNode(tbody);
    if (list.length === 0) {
      const tr = el("tr");
      const td = el("td", "empty-row", "No peers connected yet");
      td.colSpan = 7;
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    for (const p of list) {
      const tr = el("tr");
      const addrStr = String(p.addr || "-");
      const tdAddr = el("td", "mono", addrStr);
      if (addrStr.includes(".onion")) {
        tdAddr.style.color = "#c084fc";
      }
      tr.appendChild(tdAddr);

      tr.appendChild(el("td", "mono", p.inbound ? "IN" : "OUT"));
      tr.appendChild(el("td", "mono", String(p.kind || "-")));

      const tdProto = el("td");
      const isV2 = p.transport_protocol_type === "v2";
      tdProto.appendChild(el("span", isV2 ? "badge-mini badge-stratus" : "badge-mini", isV2 ? "v2" : "v1"));
      tr.appendChild(tdProto);

      tr.appendChild(el("td", "td-right num", formatInt(p.start_height)));

      const ua = String(p.user_agent || "-");
      const tdUa = el("td", "mono", ua.length > 34 ? ua.slice(0, 34) + "..." : ua);
      tdUa.title = ua;
      tr.appendChild(tdUa);

      tr.appendChild(el("td", "td-right num", formatBytes(p.bytes_recv) + " / " + formatBytes(p.bytes_sent)));
      tbody.appendChild(tr);
    }
  }

  function addKv(grid, label, valueNodeOrText, wide) {
    const box = el("div", wide ? "kv-box wide" : "kv-box");
    box.appendChild(el("div", "kv-label", label));
    const valEl = el("div", "kv-val mono");
    if (valueNodeOrText instanceof Node) {
      valEl.appendChild(valueNodeOrText);
    } else {
      valEl.textContent = String(valueNodeOrText);
    }
    box.appendChild(valEl);
    grid.appendChild(box);
  }

  function renderBlockInspector(data) {
    $("inspectorTitle").textContent = "Block #" + formatInt(data.height) + (data.is_pon ? " (PoN)" : " (PoW)");
    $("inspectorSubtitle").textContent = shortHash(data.hash, 14, 12);

    const body = $("inspectorBody");
    clearNode(body);

    const nav = el("div");
    nav.style.display = "flex";
    nav.style.gap = "8px";
    nav.style.marginBottom = "12px";
    if (data.height > 0) {
      const prevBtn = el("button", "btn-ghost", "Prev #" + formatInt(data.height - 1));
      prevBtn.type = "button";
      prevBtn.addEventListener("click", () => runSearch(String(data.height - 1)));
      nav.appendChild(prevBtn);
    }
    if (data.next_hash) {
      const nextBtn = el("button", "btn-ghost", "Next #" + formatInt(data.height + 1));
      nextBtn.type = "button";
      nextBtn.addEventListener("click", () => runSearch(String(data.height + 1)));
      nav.appendChild(nextBtn);
    }
    body.appendChild(nav);

    const grid = el("div", "inspector-kv-grid");
    addKv(grid, "Block Hash", data.hash || "-", true);
    addKv(grid, "Merkle Root", data.merkle_root || "-", true);
    addKv(grid, "Consensus", data.is_pon ? "Proof-of-Nodes (v" + data.version + ")" : "Proof-of-Work (v" + data.version + ")");
    addKv(grid, "Confirmations", formatInt(data.confirmations));
    addKv(grid, "Timestamp", data.timestamp ? new Date(data.timestamp * 1000).toISOString().replace("T", " ").slice(0, 19) + " UTC" : "-");
    addKv(grid, "Interval", data.interval_secs !== null && data.interval_secs !== undefined ? data.interval_secs + "s" : "genesis");
    addKv(grid, "Transactions", formatInt(data.tx_count));
    addKv(grid, "Block Size", formatBytes(data.size_bytes));
    addKv(grid, "Difficulty", Number(data.difficulty || 0).toFixed(4));
    if (data.is_pon) {
      addKv(grid, "PoN Slot", data.slot !== null && data.slot !== undefined ? "#" + formatInt(data.slot) : "-");
      addKv(grid, "Producer Tier", data.producer_tier || "Unknown");
      addKv(grid, "Producer Collateral", data.producer_collateral || "-", true);
    }
    body.appendChild(grid);

    if (Array.isArray(data.txs) && data.txs.length > 0) {
      const wrap = el("div", "table-wrap");
      const tbl = el("table");
      const thead = el("thead");
      const htr = el("tr");
      for (const h of ["Txid", "Size", "In / Out", "Total Output (FLUX)", "Type"]) {
        htr.appendChild(el("th", null, h));
      }
      thead.appendChild(htr);
      tbl.appendChild(thead);
      const tb = el("tbody");
      for (const tx of data.txs) {
        const tr = el("tr");
        const tdId = el("td", "mono");
        tdId.appendChild(makeLinkBtn(shortHash(tx.txid, 14, 10), tx.txid));
        tr.appendChild(tdId);
        tr.appendChild(el("td", "num", formatBytes(tx.size_bytes)));
        tr.appendChild(el("td", "num", tx.inputs + " / " + tx.outputs));
        tr.appendChild(el("td", "num", formatFlux(tx.total_out_zat)));
        const tags = [];
        if (tx.is_coinbase) tags.push("coinbase");
        if (tx.is_fluxnode) tags.push("fluxnode");
        if (tx.is_shielded) tags.push("shielded");
        tr.appendChild(el("td", "mono", tags.length ? tags.join(", ") : "standard"));
        tb.appendChild(tr);
      }
      tbl.appendChild(tb);
      wrap.appendChild(tbl);
      body.appendChild(wrap);
      if (data.txs_truncated) {
        const note = el("div", "card-meta mono", "Showing first " + data.txs.length + " of " + formatInt(data.tx_count) + " transactions.");
        note.style.marginTop = "8px";
        body.appendChild(note);
      }
    }
  }

  function renderTxInspector(data) {
    $("inspectorTitle").textContent = data.confirmed ? "Confirmed Transaction" : "Unconfirmed Mempool Transaction";
    $("inspectorSubtitle").textContent = shortHash(data.txid, 14, 12);

    const body = $("inspectorBody");
    clearNode(body);

    const grid = el("div", "inspector-kv-grid");
    addKv(grid, "Txid", data.txid || "-", true);
    if (data.confirmed && data.block_height !== null && data.block_height !== undefined) {
      addKv(grid, "Included In Block", makeLinkBtn("#" + formatInt(data.block_height), data.block_height));
    } else {
      addKv(grid, "Status", "Unconfirmed (In Mempool)");
    }
    addKv(grid, "Confirmations", formatInt(data.confirmations));
    addKv(grid, "Size", formatBytes(data.size_bytes));
    addKv(grid, "Fee", data.fee_zat !== null && data.fee_zat !== undefined ? formatFlux(data.fee_zat) + " FLUX" : "-");
    addKv(grid, "Fee Rate", data.fee_rate_sat_vb !== null && data.fee_rate_sat_vb !== undefined ? data.fee_rate_sat_vb + " sat/vB" : "-");
    addKv(grid, "Total Output", formatFlux(data.total_out_zat) + " FLUX");
    addKv(grid, "Version / Locktime", "v" + data.version + " / " + data.lock_time);
    body.appendChild(grid);

    const ioGrid = el("div", "grid-2");

    /* Inputs */
    const inWrap = el("div", "table-wrap");
    const inTbl = el("table");
    const inHead = el("thead");
    const inHtr = el("tr");
    inHtr.appendChild(el("th", null, "Inputs (" + formatInt(data.vin_count) + ")"));
    inHtr.appendChild(el("th", "td-right", "Amount"));
    inHead.appendChild(inHtr);
    inTbl.appendChild(inHead);
    const inBody = el("tbody");
    for (const inp of (data.vin || [])) {
      const tr = el("tr");
      const td = el("td", "mono");
      if (inp.is_coinbase) {
        td.textContent = "Coinbase (Newly Generated Coins)";
      } else if (inp.address) {
        td.appendChild(makeLinkBtn(inp.address, inp.address));
      } else {
        td.appendChild(makeLinkBtn(shortHash(inp.txid, 10, 8) + ":" + inp.vout, inp.txid));
      }
      tr.appendChild(td);
      tr.appendChild(el("td", "td-right num", inp.value_zat !== null && inp.value_zat !== undefined ? formatFlux(inp.value_zat) + " FLUX" : "-"));
      inBody.appendChild(tr);
    }
    inTbl.appendChild(inBody);
    inWrap.appendChild(inTbl);
    ioGrid.appendChild(inWrap);

    /* Outputs */
    const outWrap = el("div", "table-wrap");
    const outTbl = el("table");
    const outHead = el("thead");
    const outHtr = el("tr");
    outHtr.appendChild(el("th", null, "Outputs (" + formatInt(data.vout_count) + ")"));
    outHtr.appendChild(el("th", "td-right", "Amount"));
    outHead.appendChild(outHtr);
    outTbl.appendChild(outHead);
    const outBody = el("tbody");
    for (const out of (data.vout || [])) {
      const tr = el("tr");
      const td = el("td", "mono");
      if (out.address) {
        td.appendChild(makeLinkBtn(out.address, out.address));
      } else {
        td.textContent = "#" + out.n + " (" + out.script_type + ")";
      }
      tr.appendChild(td);
      tr.appendChild(el("td", "td-right num", formatFlux(out.value_zat) + " FLUX"));
      outBody.appendChild(tr);
    }
    outTbl.appendChild(outBody);
    outWrap.appendChild(outTbl);
    ioGrid.appendChild(outWrap);

    body.appendChild(ioGrid);
  }

  function renderAddressInspector(data) {
    $("inspectorTitle").textContent = "Transparent Address";
    $("inspectorSubtitle").textContent = data.address || "";

    const body = $("inspectorBody");
    clearNode(body);

    if (data.index_required) {
      body.appendChild(el("div", "hint-banner", data.hint || "Enable --addressindex or --explorer to query transparent addresses locally."));
      return;
    }

    const grid = el("div", "inspector-kv-grid");
    addKv(grid, "Address", data.address || "-", true);
    addKv(grid, "Confirmed Balance", formatFlux(data.confirmed_balance_zat) + " FLUX");
    addKv(grid, "Unconfirmed Delta", formatFlux(data.unconfirmed_balance_zat) + " FLUX");
    addKv(grid, "Total Received", formatFlux(data.total_received_zat) + " FLUX");
    addKv(grid, "Total Sent", formatFlux(data.total_sent_zat) + " FLUX");
    addKv(grid, "Transactions", formatInt(data.tx_count));
    addKv(grid, "Active UTXOs", formatInt(data.utxo_count));
    body.appendChild(grid);

    if (Array.isArray(data.recent_txids) && data.recent_txids.length > 0) {
      const wrap = el("div", "table-wrap");
      const tbl = el("table");
      const thead = el("thead");
      const htr = el("tr");
      htr.appendChild(el("th", null, "Recent Transaction"));
      htr.appendChild(el("th", "td-right", "Height"));
      htr.appendChild(el("th", "td-right", "Status"));
      thead.appendChild(htr);
      tbl.appendChild(thead);
      const tb = el("tbody");
      for (const item of data.recent_txids) {
        const tr = el("tr");
        const tdId = el("td", "mono");
        tdId.appendChild(makeLinkBtn(shortHash(item.txid, 16, 12), item.txid));
        tr.appendChild(tdId);
        const tdH = el("td", "td-right num");
        if (item.confirmed && item.height !== null && item.height !== undefined) {
          tdH.appendChild(makeLinkBtn("#" + formatInt(item.height), item.height));
        } else {
          tdH.textContent = "-";
        }
        tr.appendChild(tdH);
        tr.appendChild(el("td", "td-right mono", item.confirmed ? "confirmed" : "mempool"));
        tb.appendChild(tr);
      }
      tbl.appendChild(tb);
      wrap.appendChild(tbl);
      body.appendChild(wrap);
    }
  }

  async function runSearch(query) {
    const q = String(query || "").trim();
    if (!q) return;
    const drawer = $("inspectorDrawer");
    drawer.classList.add("open");
    $("inspectorTitle").textContent = "Searching Local Node...";
    $("inspectorSubtitle").textContent = q.length > 36 ? q.slice(0, 36) + "..." : q;
    const body = $("inspectorBody");
    clearNode(body);
    body.appendChild(el("div", "card-meta mono", "Querying local chainstate & mempool..."));

    try {
      const res = await fetch("/api/search?q=" + encodeURIComponent(q), { cache: "no-store" });
      const data = await res.json();
      if (!res.ok) {
        $("inspectorTitle").textContent = "Lookup Result";
        clearNode(body);
        body.appendChild(el("div", "error-banner", data.error || ("HTTP " + res.status)));
        if (data.hint) {
          const hint = el("div", "hint-banner", data.hint);
          hint.style.marginTop = "10px";
          body.appendChild(hint);
        }
        return;
      }
      if (data.type === "block") {
        selectedBlockHeight = data.height;
        renderBlockInspector(data);
      } else if (data.type === "tx") {
        renderTxInspector(data);
      } else if (data.type === "address") {
        renderAddressInspector(data);
      } else {
        clearNode(body);
        body.appendChild(el("div", "error-banner", "Unsupported search result type"));
      }
    } catch (err) {
      $("inspectorTitle").textContent = "Search Failed";
      clearNode(body);
      body.appendChild(el("div", "error-banner", "Could not reach local dashboard API"));
    }
  }

  async function pollAll() {
    if (paused) return;
    try {
      const [statsRes, ponRes, blocksRes, mpRes, peersRes, netRes] = await Promise.all([
        fetch("/stats", { cache: "no-store" }),
        fetch("/api/pon/status", { cache: "no-store" }),
        fetch("/api/blocks/recent?limit=20", { cache: "no-store" }),
        fetch("/api/mempool/histogram", { cache: "no-store" }),
        fetch("/peers", { cache: "no-store" }),
        fetch("/nettotals", { cache: "no-store" })
      ]);

      if (statsRes.ok) updateStatsUI(await statsRes.json());
      if (ponRes.ok) updatePonStatusUI(await ponRes.json());
      if (blocksRes.ok) updateBlocksUI(await blocksRes.json());
      if (mpRes.ok) updateMempoolUI(await mpRes.json());
      const peersData = peersRes.ok ? await peersRes.json() : [];
      const netData = netRes.ok ? await netRes.json() : null;
      updatePeersUI(peersData, netData);

      $("lastUpdate").textContent = "Updated " + new Date().toLocaleTimeString();
    } catch (err) {
      $("syncPill").className = "pill rose";
      $("syncPillText").textContent = "DISCONNECTED";
      $("lastUpdate").textContent = "Connection lost";
    }
  }

  $("searchForm").addEventListener("submit", (ev) => {
    ev.preventDefault();
    runSearch($("searchInput").value);
  });

  $("inspectorClose").addEventListener("click", () => {
    $("inspectorDrawer").classList.remove("open");
    selectedBlockHeight = null;
  });

  $("pauseBtn").addEventListener("click", () => {
    paused = !paused;
    $("pauseBtn").textContent = paused ? "Resume" : "Pause";
    if (!paused) pollAll();
  });

  document.addEventListener("keydown", (ev) => {
    if (ev.key === "/" && document.activeElement !== $("searchInput")) {
      ev.preventDefault();
      $("searchInput").focus();
      $("searchInput").select();
    } else if (ev.key === "Escape") {
      $("inspectorDrawer").classList.remove("open");
      selectedBlockHeight = null;
    }
  });

  pollAll();
  setInterval(pollAll, 3000);
  setInterval(tickPonRing, 250);
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_fluxnode::storage::KeyId;
    use fluxd_primitives::outpoint::OutPoint;

    #[test]
    fn explorer_html_is_100_percent_offline_and_free_of_unsafe_dom_sinks() {
        let html = render_explorer_html();
        let lower = html.to_ascii_lowercase();

        // Zero external URLs, CDNs, or Google Fonts anywhere in the rendered HTML.
        assert!(
            !lower.contains("http://"),
            "HTML must not contain http:// URLs"
        );
        assert!(
            !lower.contains("https://"),
            "HTML must not contain https:// URLs"
        );
        assert!(!lower.contains("fonts.googleapis.com"));
        assert!(!lower.contains("<script src"));
        assert!(!lower.contains("<link "));
        assert!(!lower.contains("cdn."));

        // Zero unsafe DOM sinks: all dynamic content must use createElement + textContent.
        assert!(!html.contains("innerHTML"), "JS must never use innerHTML");
        assert!(!html.contains("outerHTML"), "JS must never use outerHTML");
        assert!(!html.contains("insertAdjacentHTML"));
        assert!(!html.contains("document.write"));
        assert!(!html.contains("eval("));

        // Verify key UI panels and APIs are wired.
        assert!(html.contains("/api/pon/status"));
        assert!(html.contains("/api/blocks/recent"));
        assert!(html.contains("/api/mempool/histogram"));
        assert!(html.contains("/api/search"));
        assert!(html.contains("/stats"));
        assert!(html.contains("/peers"));
        assert!(html.contains("PoN Local Explorer"));
        assert!(html.contains("#060a12"));
        assert!(html.contains("#38bdf8"));
        assert!(html.contains("#22c55e"));
        assert!(html.contains("#a855f7"));
    }

    #[test]
    fn escape_html_neutralizes_special_characters() {
        let raw = r#"<script>alert("xss" & 'evil')</script>"#;
        assert_eq!(
            escape_html(raw),
            "&lt;script&gt;alert(&quot;xss&quot; &amp; &#x27;evil&#x27;)&lt;/script&gt;"
        );
        assert_eq!(escape_html("safe-text_123"), "safe-text_123");
    }

    #[test]
    fn query_param_parser_decodes_and_caps_limits() {
        assert_eq!(
            parse_query_param(Some("a=1&q=t1abc%20def+ghi&z=9"), "q").as_deref(),
            Some("t1abc def ghi")
        );
        assert_eq!(parse_query_param(Some("limit=20"), "q"), None);
        assert_eq!(parse_recent_blocks_limit(None).unwrap(), 20);
        assert_eq!(parse_recent_blocks_limit(Some("limit=12")).unwrap(), 12);
        assert_eq!(parse_recent_blocks_limit(Some("limit=999")).unwrap(), 50);
        assert_eq!(parse_recent_blocks_limit(Some("limit=0")).unwrap(), 0);
        assert!(parse_recent_blocks_limit(Some("limit=abc")).is_err());
    }

    #[test]
    fn query_param_parser_never_panics_on_multibyte_utf8_boundaries() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_consensus::params::{chain_params, Network};
        use fluxd_storage::memory::MemoryStore;

        // 1. Multi-byte 3-byte char ('€'), lossy replacement ('\u{FFFD}'), and 4-byte emoji ('🚀')
        //    straddling the exact MAX_SEARCH_QUERY_BYTES * 4 (= 512) byte truncation boundary.
        let max_raw = MAX_SEARCH_QUERY_BYTES * 4;
        for ch in ['€', '\u{FFFD}', '🚀'] {
            let mut val = "a".repeat(max_raw - 1);
            val.push(ch);
            val.push_str("tail");
            let query = format!("q={val}");
            let parsed = parse_query_param(Some(&query), "q").expect("parsed query param");
            assert!(parsed.len() <= max_raw);
            assert!(parsed.len() > MAX_SEARCH_QUERY_BYTES);
            assert_eq!(parsed, "a".repeat(max_raw - 1));

            let limit_query = format!("limit={val}");
            assert!(parse_recent_blocks_limit(Some(&limit_query)).is_err());
        }

        // 2. Repeating 3-byte UTF-8 sequence exceeding 512 bytes truncates cleanly on char boundary.
        let repeated_3b = format!("q={}", "€".repeat(200));
        let parsed_3b = parse_query_param(Some(&repeated_3b), "q").expect("parsed 3-byte repeat");
        assert_eq!(parsed_3b.len(), 510);
        assert!(parsed_3b.chars().all(|c| c == '€'));

        // 3. 127 ASCII bytes + 3-byte / 4-byte UTF-8 char straddling MAX_SEARCH_QUERY_BYTES (128).
        let dir =
            std::env::temp_dir().join(format!("fluxd-explorer-utf8-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blocks_dir = dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).unwrap();
        let store = std::sync::Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024).unwrap();
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            store,
            blocks,
            undo,
            100,
            ChainStateOptions::standard(),
        );
        let mempool = Mutex::new(Mempool::new(1024 * 1024));
        let params = chain_params(Network::Regtest);

        for ch in ['€', '🚀'] {
            let mut near_cap = "a".repeat(MAX_SEARCH_QUERY_BYTES - 1);
            near_cap.push(ch);
            let q = format!("q={near_cap}");
            let (status, body) = handle_search_query(&chainstate, &mempool, &params, Some(&q));
            assert_eq!(status, "400 Bad Request");
            assert!(body.contains("exceeds"));
        }

        // Oversized multi-byte query > 512 bytes also returns 400 Bad Request with zero panic.
        let (status, body) =
            handle_search_query(&chainstate, &mempool, &params, Some(&repeated_3b));
        assert_eq!(status, "400 Bad Request");
        assert!(body.contains("exceeds"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pon_slot_timing_math_is_exact_across_boundaries() {
        let genesis = 1_516_980_000u32;

        // Before/at genesis
        let t0 = compute_pon_slot_timing(u64::from(genesis), genesis, 30);
        assert_eq!(t0.current_slot, 0);
        assert_eq!(t0.seconds_into_slot, 0);
        assert_eq!(t0.seconds_until_next_slot, 30);

        // Exact slot boundary (+30s => slot 1, 0s into slot, 30s until slot 2)
        let t1 = compute_pon_slot_timing(u64::from(genesis) + 30, genesis, 30);
        assert_eq!(t1.current_slot, 1);
        assert_eq!(t1.seconds_into_slot, 0);
        assert_eq!(t1.seconds_until_next_slot, 30);

        // Mid-slot (+47s => slot 1, 17s into slot, 13s remaining)
        let t2 = compute_pon_slot_timing(u64::from(genesis) + 47, genesis, 30);
        assert_eq!(t2.current_slot, 1);
        assert_eq!(t2.seconds_into_slot, 17);
        assert_eq!(t2.seconds_until_next_slot, 13);
        assert_eq!(t2.seconds_into_slot + t2.seconds_until_next_slot, 30);

        // Pre-PoN 120s spacing
        let t_pow = compute_pon_slot_timing(u64::from(genesis) + 255, genesis, 120);
        assert_eq!(t_pow.current_slot, 2);
        assert_eq!(t_pow.seconds_into_slot, 15);
        assert_eq!(t_pow.seconds_until_next_slot, 105);
        assert_eq!(t_pow.seconds_into_slot + t_pow.seconds_until_next_slot, 120);
    }

    #[test]
    fn fluxnode_summary_computes_tier_counts_and_locked_collateral() {
        let make_rec = |id: u8, tier: u8, status: FluxnodeStatus| FluxnodeRecord {
            collateral: OutPoint {
                hash: [id; 32],
                index: 0,
            },
            status,
            tier,
            start_height: 100,
            confirmed_height: if status == FluxnodeStatus::Confirmed {
                105
            } else {
                0
            },
            last_confirmed_height: 105,
            last_paid_height: 0,
            collateral_value: 0,
            operator_pubkey: KeyId([id; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1:16125".to_string(),
            ip_raw: None,
        };

        let records = vec![
            make_rec(1, 1, FluxnodeStatus::Confirmed), // Cumulus 1,000
            make_rec(2, 1, FluxnodeStatus::Confirmed), // Cumulus 1,000
            make_rec(3, 1, FluxnodeStatus::Confirmed), // Cumulus 1,000
            make_rec(4, 2, FluxnodeStatus::Confirmed), // Nimbus 12,500
            make_rec(5, 2, FluxnodeStatus::Confirmed), // Nimbus 12,500
            make_rec(6, 3, FluxnodeStatus::Confirmed), // Stratus 40,000
            make_rec(7, 3, FluxnodeStatus::DosProtection),
            make_rec(8, 2, FluxnodeStatus::DosProtection),
            make_rec(9, 1, FluxnodeStatus::Started),
        ];

        let summary = summarize_fluxnode_records(&records);
        assert_eq!(summary.cumulus_count, 3);
        assert_eq!(summary.nimbus_count, 2);
        assert_eq!(summary.stratus_count, 1);
        assert_eq!(summary.total_confirmed, 6);
        assert_eq!(summary.dos_count, 2);
        assert_eq!(summary.started_count, 1);
        assert_eq!(
            summary.total_collateral_flux,
            3 * 1_000 + 2 * 12_500 + 40_000
        );
        assert_eq!(summary.total_collateral_flux, 68_000);
    }

    #[test]
    fn pon_block_resolves_producer_tier_and_30s_slot_status() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::index::{status_with_block, HeaderEntry};
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_consensus::params::{chain_params, Network};
        use fluxd_primitives::block::PON_VERSION;
        use fluxd_primitives::encoding::{Encodable, Encoder};
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::{Column, KeyValueStore, WriteBatch};

        let dir =
            std::env::temp_dir().join(format!("fluxd-explorer-pon-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blocks_dir = dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).unwrap();

        let store = std::sync::Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024).unwrap();
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            std::sync::Arc::clone(&store),
            blocks,
            undo,
            100,
            ChainStateOptions::standard(),
        );

        let mut params = chain_params(Network::Regtest);
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;

        let genesis = crate::build_genesis_block(&params).unwrap();
        let genesis_hash = genesis.header.hash();
        let producer_outpoint = OutPoint {
            hash: [0x99; 32],
            index: 2,
        };
        let pon_header = BlockHeader {
            version: PON_VERSION,
            prev_block: genesis_hash,
            merkle_root: [0xaa; 32],
            final_sapling_root: [0u8; 32],
            time: genesis.header.time + 30,
            bits: genesis.header.bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: producer_outpoint.clone(),
            block_sig: vec![0x30, 0x06],
        };
        let pon_hash = pon_header.hash();

        let mut batch = WriteBatch::new();
        let gen_entry = HeaderEntry {
            prev_hash: [0u8; 32],
            skip_hash: [0u8; 32],
            height: 0,
            time: genesis.header.time,
            bits: genesis.header.bits,
            chainwork: [0u8; 32],
            status: status_with_block(0),
        };
        let pon_entry = HeaderEntry {
            prev_hash: genesis_hash,
            skip_hash: genesis_hash,
            height: 1,
            time: pon_header.time,
            bits: pon_header.bits,
            chainwork: [0u8; 32],
            status: status_with_block(0),
        };
        let index = fluxd_chainstate::index::ChainIndex::new(std::sync::Arc::clone(&store));
        index.put_header(&mut batch, &genesis_hash, &gen_entry);
        index.put_header(&mut batch, &pon_hash, &pon_entry);
        index.set_height_hash(&mut batch, 0, &genesis_hash);
        index.set_height_hash(&mut batch, 1, &pon_hash);
        index.set_best_header(&mut batch, &pon_hash);
        index.set_best_block(&mut batch, &pon_hash);
        batch.put(
            Column::BlockHeader,
            genesis_hash,
            genesis.header.consensus_encode(),
        );
        batch.put(Column::BlockHeader, pon_hash, pon_header.consensus_encode());

        let producer_record = FluxnodeRecord {
            collateral: producer_outpoint.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 3, // Stratus
            start_height: 0,
            confirmed_height: 1,
            last_confirmed_height: 1,
            last_paid_height: 0,
            collateral_value: 4_000_000_000_000,
            operator_pubkey: KeyId([0x77; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1:16125".to_string(),
            ip_raw: None,
        };
        let mut enc = Encoder::new();
        producer_outpoint.consensus_encode(&mut enc);
        batch.put(Column::Fluxnode, enc.into_inner(), producer_record.encode());
        store.write_batch(&batch).unwrap();

        let recent = build_recent_blocks(&chainstate, &params, 5).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].height, 1);
        assert!(recent[0].is_pon);
        assert_eq!(recent[0].interval_secs, Some(30));
        assert_eq!(recent[0].producer_tier.as_deref(), Some("Stratus"));
        assert_eq!(
            recent[0].producer_collateral.as_deref(),
            Some(format!("{}:2", hash256_to_hex(&[0x99; 32])).as_str())
        );
        assert!(recent[0].slot.is_some());

        let status = build_pon_status(
            &chainstate,
            &params,
            u64::from(params.consensus.genesis_time) + 42,
        )
        .unwrap();
        assert!(status.pon_active);
        assert_eq!(status.slot_duration_secs, 30);
        assert_eq!(status.current_slot, 1);
        assert_eq!(status.seconds_into_slot, 12);
        assert_eq!(status.seconds_until_next_slot, 18);
        assert_eq!(status.stratus_count, 1);
        assert_eq!(status.total_collateral_flux, 40_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_csp_matches_inline_script_sha256_and_enforces_strict_directives() {
        use base64::Engine;
        use fluxd_primitives::hash::sha256;

        // Extract the single inline <script>...</script> block from EXPLORER_HTML and verify
        // EXPLORER_CSP_HEADER pins its exact SHA-256 digest instead of 'unsafe-inline' (D-L10).
        let open = EXPLORER_HTML
            .find("<script>")
            .expect("EXPLORER_HTML must contain an inline <script> block");
        let after_open = open + "<script>".len();
        let close = EXPLORER_HTML[after_open..]
            .find("</script>")
            .expect("EXPLORER_HTML must close <script>");
        assert!(
            !EXPLORER_HTML[after_open + close + "</script>".len()..].contains("<script"),
            "EXPLORER_HTML must contain only a single inline <script> block"
        );
        let script_body = &EXPLORER_HTML[after_open..after_open + close];
        let digest = sha256(script_body.as_bytes());
        let expected_hash_token = format!(
            "'sha256-{}'",
            base64::engine::general_purpose::STANDARD.encode(digest)
        );

        assert!(
            EXPLORER_CSP_HEADER.contains(&expected_hash_token),
            "EXPLORER_CSP_HEADER must contain exact inline script hash {expected_hash_token}, got: {EXPLORER_CSP_HEADER}"
        );
        assert!(
            EXPLORER_CSP_HEADER.contains("frame-ancestors 'none'"),
            "CSP must include frame-ancestors 'none'"
        );
        assert!(
            EXPLORER_CSP_HEADER.contains("base-uri 'none'"),
            "CSP must include base-uri 'none'"
        );
        assert!(
            EXPLORER_CSP_HEADER.contains("form-action 'none'"),
            "CSP must include form-action 'none'"
        );
        // Verify script-src does NOT permit 'unsafe-inline'.
        let script_src = EXPLORER_CSP_HEADER
            .split(';')
            .map(str::trim)
            .find(|part| part.starts_with("script-src "))
            .expect("CSP must declare script-src");
        assert!(
            !script_src.contains("'unsafe-inline'"),
            "script-src must not allow 'unsafe-inline': {script_src}"
        );
    }
}
