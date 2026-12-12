use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::metrics::ConnectMetrics;
use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationMetrics;
use fluxd_consensus::params::Network;
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};

use crate::mempool::Mempool;
use crate::Backend;
use crate::Store;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeNotice {
    NewerPeers,
    NewerBlock,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct StatsSnapshot {
    pub network: String,
    pub backend: String,
    pub best_header_height: i32,
    pub best_block_height: i32,
    pub best_header_hash: Option<String>,
    pub best_block_hash: Option<String>,
    pub header_count: u64,
    pub block_count: u64,
    pub header_gap: i64,
    pub uptime_secs: u64,
    pub unix_time_secs: u64,
    pub sync_state: String,
    /// A stable reason only. Never expose a local path or raw OS error.
    #[serde(default)]
    pub ponminter_halt_reason: Option<String>,
    pub mempool_size: u64,
    pub mempool_bytes: u64,
    pub mempool_max_bytes: u64,
    pub mempool_rpc_accept: u64,
    pub mempool_rpc_reject: u64,
    pub mempool_relay_accept: u64,
    pub mempool_relay_reject: u64,
    pub mempool_evicted: u64,
    pub mempool_evicted_bytes: u64,
    pub mempool_loaded: u64,
    pub mempool_load_reject: u64,
    pub mempool_persisted_writes: u64,
    pub mempool_persisted_bytes: u64,
    pub supply_transparent_zat: Option<i64>,
    pub supply_sprout_zat: Option<i64>,
    pub supply_sapling_zat: Option<i64>,
    pub supply_shielded_zat: Option<i64>,
    pub supply_total_zat: Option<i64>,
    pub download_us: u64,
    pub download_blocks: u64,
    pub verify_us: u64,
    pub verify_blocks: u64,
    pub commit_us: u64,
    pub commit_blocks: u64,
    pub header_request_us: u64,
    pub header_request_batches: u64,
    pub header_validate_us: u64,
    pub header_validate_headers: u64,
    pub header_commit_us: u64,
    pub header_commit_headers: u64,
    pub header_pow_us: u64,
    pub header_pow_headers: u64,
    pub validate_us: u64,
    pub validate_blocks: u64,
    pub script_us: u64,
    pub script_blocks: u64,
    pub shielded_us: u64,
    pub shielded_txs: u64,
    pub utxo_us: u64,
    pub utxo_blocks: u64,
    pub index_us: u64,
    pub index_blocks: u64,
    pub anchor_us: u64,
    pub anchor_blocks: u64,
    pub flatfile_us: u64,
    pub flatfile_blocks: u64,
    pub utxo_get_us: u64,
    pub utxo_get_ops: u64,
    pub utxo_cache_hits: u64,
    pub utxo_cache_misses: u64,
    pub utxo_put_us: u64,
    pub utxo_put_ops: u64,
    pub utxo_delete_us: u64,
    pub utxo_delete_ops: u64,
    pub spent_index_ops: u64,
    pub address_index_inserts: u64,
    pub address_index_deletes: u64,
    pub address_delta_inserts: u64,
    pub tx_index_ops: u64,
    pub header_index_ops: u64,
    pub timestamp_index_ops: u64,
    pub undo_encode_us: u64,
    pub undo_bytes: u64,
    pub undo_append_us: u64,
    pub fluxnode_tx_us: u64,
    pub fluxnode_tx_count: u64,
    pub fluxnode_sig_us: u64,
    pub fluxnode_sig_checks: u64,
    pub pon_sig_us: u64,
    pub pon_sig_blocks: u64,
    pub payout_us: u64,
    pub payout_blocks: u64,
    pub db_block_cache_bytes: Option<u64>,
    pub db_block_cache_capacity_bytes: Option<u64>,
    pub db_pinned_index_bytes: Option<u64>,
    pub db_pinned_filter_bytes: Option<u64>,
    pub db_write_buffer_bytes: Option<u64>,
    pub db_max_write_buffer_bytes: Option<u64>,
    pub db_journal_count: Option<u64>,
    pub db_journal_disk_space_bytes: Option<u64>,
    pub db_max_journal_bytes: Option<u64>,
    pub db_flushes_completed: Option<u64>,
    pub db_active_compactions: Option<u64>,
    pub db_compactions_completed: Option<u64>,
    pub db_time_compacting_us: Option<u64>,
    pub db_utxo_segments: Option<u64>,
    pub db_utxo_sealed_memtables: Option<u64>,
    pub db_tx_index_segments: Option<u64>,
    pub db_tx_index_sealed_memtables: Option<u64>,
    pub db_spent_index_segments: Option<u64>,
    pub db_spent_index_sealed_memtables: Option<u64>,
    pub db_address_outpoint_segments: Option<u64>,
    pub db_address_outpoint_sealed_memtables: Option<u64>,
    pub db_address_delta_segments: Option<u64>,
    pub db_address_delta_sealed_memtables: Option<u64>,
    pub db_header_index_segments: Option<u64>,
    pub db_height_index_segments: Option<u64>,
    pub db_header_index_sealed_memtables: Option<u64>,
    pub db_height_index_sealed_memtables: Option<u64>,
    pub process_rss_bytes: Option<u64>,
    pub ibd_overlay_active: bool,
    pub ibd_overlay_dirty_bytes: u64,
    pub ibd_overlay_flushes: u64,
    pub ibd_overlay_coalesced_ops: u64,
    pub ibd_overlay_absorbed_ops: u64,
    /// Active outbound P2P SOCKS5/Tor proxy endpoint (`None` on clearnet). Kept in-process only
    /// (omitted from unauthenticated `/stats` HTTP JSON so local proxy topology is not leaked);
    /// `serde(default)` retains deserialization compatibility with older daemons.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Non-sensitive boolean indicating whether outbound Tor/SOCKS5 privacy routing is active.
    /// Exposed on `/stats` JSON so `--tui-attach` can render the privacy badge without leaking the
    /// underlying proxy IP or port.
    #[serde(default)]
    pub tor_active: bool,
    /// Active Tor v3 hidden service endpoint (`<56-char>.onion:<port>`) when `--tor-listen` is
    /// enabled; kept in-process only so unauthenticated `/stats` HTTP responses cannot leak or
    /// spoof hidden service addresses.
    #[serde(skip_deserializing)]
    pub local_onion: Option<String>,
    /// Background AssumeUTXO validation progress in `[0.0, 1.0]` when an AssumeUTXO snapshot is
    /// active; `serde(default)` keeps `--tui-attach` compatible with older daemons.
    #[serde(default)]
    pub assumeutxo_progress: Option<f64>,
    /// Whether an active AssumeUTXO snapshot has passed full genesis-to-snapshot background
    /// validation; `serde(default)` keeps `--tui-attach` compatible with older daemons.
    #[serde(default)]
    pub assumeutxo_verified: Option<bool>,
    /// True when AssumeUTXO background validation detected a state mismatch and entered fail-closed
    /// shutdown.
    #[serde(default)]
    pub assumeutxo_mismatch: bool,
    /// A local advisory code, never an endpoint, peer address or remote message.
    #[serde(default)]
    pub upgrade_notice: Option<UpgradeNotice>,
    /// Whether BIP 157/158 compact block filter indexing (`--blockfilterindex`) is enabled.
    #[serde(default)]
    pub block_filter_index_enabled: bool,
    /// Tip height covered by the compact block filter index when enabled and indexed.
    #[serde(default)]
    pub block_filter_index_height: Option<i32>,
    /// Whether the built-in Electrum 1.4 TCP server is enabled.
    #[serde(default)]
    pub electrum_enabled: bool,
    /// Whether the opt-in Esplora REST API is enabled (`--esplora` or `--esplora-addr`).
    #[serde(default)]
    pub esplora_enabled: bool,
    /// In-process local explorer/dashboard bind address (intentionally omitted from public `/stats` JSON).
    #[serde(skip_deserializing)]
    pub dashboard_addr: Option<String>,
    /// In-process Electrum bind address (intentionally omitted from public `/stats` JSON).
    #[serde(skip_deserializing)]
    pub electrum_addr: Option<String>,
    /// In-process Esplora standalone bind address (intentionally omitted from public `/stats` JSON).
    #[serde(skip_deserializing)]
    pub esplora_addr: Option<String>,
}

#[cfg(any(feature = "operator", test))]
impl StatsSnapshot {
    pub fn to_json(&self) -> String {
        let best_header_hash = match &self.best_header_hash {
            Some(value) => json_string(value),
            None => "null".to_string(),
        };
        let best_block_hash = match &self.best_block_hash {
            Some(value) => json_string(value),
            None => "null".to_string(),
        };

        let mut json = String::with_capacity(1024);
        json.push('{');
        json.push_str("\"network\":");
        json.push_str(&json_string(&self.network));
        json.push_str(",\"backend\":");
        json.push_str(&json_string(&self.backend));
        json.push_str(",\"best_header_height\":");
        json.push_str(&self.best_header_height.to_string());
        json.push_str(",\"best_block_height\":");
        json.push_str(&self.best_block_height.to_string());
        json.push_str(",\"best_header_hash\":");
        json.push_str(&best_header_hash);
        json.push_str(",\"best_block_hash\":");
        json.push_str(&best_block_hash);
        json.push_str(",\"header_count\":");
        json.push_str(&self.header_count.to_string());
        json.push_str(",\"block_count\":");
        json.push_str(&self.block_count.to_string());
        json.push_str(",\"header_gap\":");
        json.push_str(&self.header_gap.to_string());
        json.push_str(",\"uptime_secs\":");
        json.push_str(&self.uptime_secs.to_string());
        json.push_str(",\"unix_time_secs\":");
        json.push_str(&self.unix_time_secs.to_string());
        json.push_str(",\"sync_state\":");
        json.push_str(&json_string(&self.sync_state));
        json.push_str(",\"ponminter_halt_reason\":");
        match &self.ponminter_halt_reason {
            Some(reason) => json.push_str(&json_string(reason)),
            None => json.push_str("null"),
        }
        json.push_str(",\"mempool_size\":");
        json.push_str(&self.mempool_size.to_string());
        json.push_str(",\"mempool_bytes\":");
        json.push_str(&self.mempool_bytes.to_string());
        json.push_str(",\"mempool_max_bytes\":");
        json.push_str(&self.mempool_max_bytes.to_string());
        json.push_str(",\"mempool_rpc_accept\":");
        json.push_str(&self.mempool_rpc_accept.to_string());
        json.push_str(",\"mempool_rpc_reject\":");
        json.push_str(&self.mempool_rpc_reject.to_string());
        json.push_str(",\"mempool_relay_accept\":");
        json.push_str(&self.mempool_relay_accept.to_string());
        json.push_str(",\"mempool_relay_reject\":");
        json.push_str(&self.mempool_relay_reject.to_string());
        json.push_str(",\"mempool_evicted\":");
        json.push_str(&self.mempool_evicted.to_string());
        json.push_str(",\"mempool_evicted_bytes\":");
        json.push_str(&self.mempool_evicted_bytes.to_string());
        json.push_str(",\"mempool_loaded\":");
        json.push_str(&self.mempool_loaded.to_string());
        json.push_str(",\"mempool_load_reject\":");
        json.push_str(&self.mempool_load_reject.to_string());
        json.push_str(",\"mempool_persisted_writes\":");
        json.push_str(&self.mempool_persisted_writes.to_string());
        json.push_str(",\"mempool_persisted_bytes\":");
        json.push_str(&self.mempool_persisted_bytes.to_string());
        json.push_str(",\"supply_transparent_zat\":");
        json.push_str(&json_i64_opt(self.supply_transparent_zat));
        json.push_str(",\"supply_sprout_zat\":");
        json.push_str(&json_i64_opt(self.supply_sprout_zat));
        json.push_str(",\"supply_sapling_zat\":");
        json.push_str(&json_i64_opt(self.supply_sapling_zat));
        json.push_str(",\"supply_shielded_zat\":");
        json.push_str(&json_i64_opt(self.supply_shielded_zat));
        json.push_str(",\"supply_total_zat\":");
        json.push_str(&json_i64_opt(self.supply_total_zat));
        json.push_str(",\"download_us\":");
        json.push_str(&self.download_us.to_string());
        json.push_str(",\"download_blocks\":");
        json.push_str(&self.download_blocks.to_string());
        json.push_str(",\"verify_us\":");
        json.push_str(&self.verify_us.to_string());
        json.push_str(",\"verify_blocks\":");
        json.push_str(&self.verify_blocks.to_string());
        json.push_str(",\"commit_us\":");
        json.push_str(&self.commit_us.to_string());
        json.push_str(",\"commit_blocks\":");
        json.push_str(&self.commit_blocks.to_string());
        json.push_str(",\"header_request_us\":");
        json.push_str(&self.header_request_us.to_string());
        json.push_str(",\"header_request_batches\":");
        json.push_str(&self.header_request_batches.to_string());
        json.push_str(",\"header_validate_us\":");
        json.push_str(&self.header_validate_us.to_string());
        json.push_str(",\"header_validate_headers\":");
        json.push_str(&self.header_validate_headers.to_string());
        json.push_str(",\"header_commit_us\":");
        json.push_str(&self.header_commit_us.to_string());
        json.push_str(",\"header_commit_headers\":");
        json.push_str(&self.header_commit_headers.to_string());
        json.push_str(",\"header_pow_us\":");
        json.push_str(&self.header_pow_us.to_string());
        json.push_str(",\"header_pow_headers\":");
        json.push_str(&self.header_pow_headers.to_string());
        json.push_str(",\"validate_us\":");
        json.push_str(&self.validate_us.to_string());
        json.push_str(",\"validate_blocks\":");
        json.push_str(&self.validate_blocks.to_string());
        json.push_str(",\"script_us\":");
        json.push_str(&self.script_us.to_string());
        json.push_str(",\"script_blocks\":");
        json.push_str(&self.script_blocks.to_string());
        json.push_str(",\"shielded_us\":");
        json.push_str(&self.shielded_us.to_string());
        json.push_str(",\"shielded_txs\":");
        json.push_str(&self.shielded_txs.to_string());
        json.push_str(",\"utxo_us\":");
        json.push_str(&self.utxo_us.to_string());
        json.push_str(",\"utxo_blocks\":");
        json.push_str(&self.utxo_blocks.to_string());
        json.push_str(",\"index_us\":");
        json.push_str(&self.index_us.to_string());
        json.push_str(",\"index_blocks\":");
        json.push_str(&self.index_blocks.to_string());
        json.push_str(",\"anchor_us\":");
        json.push_str(&self.anchor_us.to_string());
        json.push_str(",\"anchor_blocks\":");
        json.push_str(&self.anchor_blocks.to_string());
        json.push_str(",\"flatfile_us\":");
        json.push_str(&self.flatfile_us.to_string());
        json.push_str(",\"flatfile_blocks\":");
        json.push_str(&self.flatfile_blocks.to_string());
        json.push_str(",\"utxo_get_us\":");
        json.push_str(&self.utxo_get_us.to_string());
        json.push_str(",\"utxo_get_ops\":");
        json.push_str(&self.utxo_get_ops.to_string());
        json.push_str(",\"utxo_cache_hits\":");
        json.push_str(&self.utxo_cache_hits.to_string());
        json.push_str(",\"utxo_cache_misses\":");
        json.push_str(&self.utxo_cache_misses.to_string());
        json.push_str(",\"utxo_put_us\":");
        json.push_str(&self.utxo_put_us.to_string());
        json.push_str(",\"utxo_put_ops\":");
        json.push_str(&self.utxo_put_ops.to_string());
        json.push_str(",\"utxo_delete_us\":");
        json.push_str(&self.utxo_delete_us.to_string());
        json.push_str(",\"utxo_delete_ops\":");
        json.push_str(&self.utxo_delete_ops.to_string());
        json.push_str(",\"spent_index_ops\":");
        json.push_str(&self.spent_index_ops.to_string());
        json.push_str(",\"address_index_inserts\":");
        json.push_str(&self.address_index_inserts.to_string());
        json.push_str(",\"address_index_deletes\":");
        json.push_str(&self.address_index_deletes.to_string());
        json.push_str(",\"address_delta_inserts\":");
        json.push_str(&self.address_delta_inserts.to_string());
        json.push_str(",\"tx_index_ops\":");
        json.push_str(&self.tx_index_ops.to_string());
        json.push_str(",\"header_index_ops\":");
        json.push_str(&self.header_index_ops.to_string());
        json.push_str(",\"timestamp_index_ops\":");
        json.push_str(&self.timestamp_index_ops.to_string());
        json.push_str(",\"undo_encode_us\":");
        json.push_str(&self.undo_encode_us.to_string());
        json.push_str(",\"undo_bytes\":");
        json.push_str(&self.undo_bytes.to_string());
        json.push_str(",\"undo_append_us\":");
        json.push_str(&self.undo_append_us.to_string());
        json.push_str(",\"fluxnode_tx_us\":");
        json.push_str(&self.fluxnode_tx_us.to_string());
        json.push_str(",\"fluxnode_tx_count\":");
        json.push_str(&self.fluxnode_tx_count.to_string());
        json.push_str(",\"fluxnode_sig_us\":");
        json.push_str(&self.fluxnode_sig_us.to_string());
        json.push_str(",\"fluxnode_sig_checks\":");
        json.push_str(&self.fluxnode_sig_checks.to_string());
        json.push_str(",\"pon_sig_us\":");
        json.push_str(&self.pon_sig_us.to_string());
        json.push_str(",\"pon_sig_blocks\":");
        json.push_str(&self.pon_sig_blocks.to_string());
        json.push_str(",\"payout_us\":");
        json.push_str(&self.payout_us.to_string());
        json.push_str(",\"payout_blocks\":");
        json.push_str(&self.payout_blocks.to_string());

        json.push_str(",\"db_block_cache_bytes\":");
        push_json_u64_opt(&mut json, self.db_block_cache_bytes);
        json.push_str(",\"db_block_cache_capacity_bytes\":");
        push_json_u64_opt(&mut json, self.db_block_cache_capacity_bytes);
        json.push_str(",\"db_pinned_index_bytes\":");
        push_json_u64_opt(&mut json, self.db_pinned_index_bytes);
        json.push_str(",\"db_pinned_filter_bytes\":");
        push_json_u64_opt(&mut json, self.db_pinned_filter_bytes);
        json.push_str(",\"db_write_buffer_bytes\":");
        push_json_u64_opt(&mut json, self.db_write_buffer_bytes);
        json.push_str(",\"db_max_write_buffer_bytes\":");
        push_json_u64_opt(&mut json, self.db_max_write_buffer_bytes);
        json.push_str(",\"db_journal_count\":");
        push_json_u64_opt(&mut json, self.db_journal_count);
        json.push_str(",\"db_journal_disk_space_bytes\":");
        push_json_u64_opt(&mut json, self.db_journal_disk_space_bytes);
        json.push_str(",\"db_max_journal_bytes\":");
        push_json_u64_opt(&mut json, self.db_max_journal_bytes);
        json.push_str(",\"db_flushes_completed\":");
        push_json_u64_opt(&mut json, self.db_flushes_completed);
        json.push_str(",\"db_active_compactions\":");
        push_json_u64_opt(&mut json, self.db_active_compactions);
        json.push_str(",\"db_compactions_completed\":");
        push_json_u64_opt(&mut json, self.db_compactions_completed);
        json.push_str(",\"db_time_compacting_us\":");
        push_json_u64_opt(&mut json, self.db_time_compacting_us);
        json.push_str(",\"db_utxo_segments\":");
        push_json_u64_opt(&mut json, self.db_utxo_segments);
        json.push_str(",\"db_utxo_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_utxo_sealed_memtables);
        json.push_str(",\"db_tx_index_segments\":");
        push_json_u64_opt(&mut json, self.db_tx_index_segments);
        json.push_str(",\"db_tx_index_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_tx_index_sealed_memtables);
        json.push_str(",\"db_spent_index_segments\":");
        push_json_u64_opt(&mut json, self.db_spent_index_segments);
        json.push_str(",\"db_spent_index_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_spent_index_sealed_memtables);
        json.push_str(",\"db_address_outpoint_segments\":");
        push_json_u64_opt(&mut json, self.db_address_outpoint_segments);
        json.push_str(",\"db_address_outpoint_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_address_outpoint_sealed_memtables);
        json.push_str(",\"db_address_delta_segments\":");
        push_json_u64_opt(&mut json, self.db_address_delta_segments);
        json.push_str(",\"db_address_delta_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_address_delta_sealed_memtables);
        json.push_str(",\"db_header_index_segments\":");
        push_json_u64_opt(&mut json, self.db_header_index_segments);
        json.push_str(",\"db_height_index_segments\":");
        push_json_u64_opt(&mut json, self.db_height_index_segments);
        json.push_str(",\"db_header_index_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_header_index_sealed_memtables);
        json.push_str(",\"db_height_index_sealed_memtables\":");
        push_json_u64_opt(&mut json, self.db_height_index_sealed_memtables);
        json.push_str(",\"process_rss_bytes\":");
        push_json_u64_opt(&mut json, self.process_rss_bytes);
        json.push_str(",\"ibd_overlay_active\":");
        json.push_str(if self.ibd_overlay_active {
            "true"
        } else {
            "false"
        });
        json.push_str(",\"ibd_overlay_dirty_bytes\":");
        json.push_str(&self.ibd_overlay_dirty_bytes.to_string());
        json.push_str(",\"ibd_overlay_flushes\":");
        json.push_str(&self.ibd_overlay_flushes.to_string());
        json.push_str(",\"ibd_overlay_coalesced_ops\":");
        json.push_str(&self.ibd_overlay_coalesced_ops.to_string());
        json.push_str(",\"ibd_overlay_absorbed_ops\":");
        json.push_str(&self.ibd_overlay_absorbed_ops.to_string());
        // Intentionally omit `proxy` and `local_onion` from unauthenticated `/stats` HTTP JSON so
        // an exposed dashboard endpoint cannot reveal internal SOCKS5/Tor proxy addresses or link
        // a clearnet host IP to the node's `.onion` hidden service. Expose only the non-sensitive
        // `tor_active` indicator so remote TUI attach still shows privacy mode state.
        let tor_active = self.tor_active || self.proxy.is_some();
        json.push_str(",\"tor_active\":");
        json.push_str(if tor_active { "true" } else { "false" });
        json.push_str(",\"assumeutxo_progress\":");
        match self.assumeutxo_progress {
            Some(value) if value.is_finite() => json.push_str(&value.to_string()),
            _ => json.push_str("null"),
        }
        json.push_str(",\"assumeutxo_verified\":");
        match self.assumeutxo_verified {
            Some(true) => json.push_str("true"),
            Some(false) => json.push_str("false"),
            None => json.push_str("null"),
        }
        json.push_str(",\"assumeutxo_mismatch\":");
        json.push_str(if self.assumeutxo_mismatch {
            "true"
        } else {
            "false"
        });
        json.push_str(",\"upgrade_notice\":");
        json.push_str(match self.upgrade_notice {
            Some(UpgradeNotice::NewerPeers) => "\"newer_peers\"",
            Some(UpgradeNotice::NewerBlock) => "\"newer_block\"",
            None => "null",
        });
        json.push_str(",\"block_filter_index_enabled\":");
        json.push_str(if self.block_filter_index_enabled {
            "true"
        } else {
            "false"
        });
        json.push_str(",\"block_filter_index_height\":");
        match self.block_filter_index_height {
            Some(h) => json.push_str(&h.to_string()),
            None => json.push_str("null"),
        }
        json.push_str(",\"electrum_enabled\":");
        json.push_str(if self.electrum_enabled {
            "true"
        } else {
            "false"
        });
        json.push_str(",\"esplora_enabled\":");
        json.push_str(if self.esplora_enabled {
            "true"
        } else {
            "false"
        });
        // Keep `dashboard_addr`, `electrum_addr`, and `esplora_addr` in-process only alongside
        // `local_onion` so unauthenticated `/stats` HTTP endpoints do not leak local bind topology.
        json.push('}');
        json
    }

    pub fn to_prometheus(&self) -> String {
        use std::fmt::Write;

        let mut out = String::with_capacity(4096);
        let labels = format!("network=\"{}\",backend=\"{}\"", self.network, self.backend);

        let _ = writeln!(
            &mut out,
            "# HELP fluxd_info Build and network metadata\n# TYPE fluxd_info gauge\nfluxd_info{{{labels},version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        );

        macro_rules! gauge {
            ($name:expr, $value:expr) => {
                let _ = writeln!(&mut out, "{}{{{}}} {}", $name, labels, $value);
            };
        }

        gauge!("fluxd_best_header_height", self.best_header_height);
        gauge!("fluxd_best_block_height", self.best_block_height);
        gauge!("fluxd_header_count", self.header_count);
        gauge!("fluxd_block_count", self.block_count);
        gauge!("fluxd_header_gap", self.header_gap);
        gauge!("fluxd_uptime_secs", self.uptime_secs);
        gauge!("fluxd_unix_time_secs", self.unix_time_secs);

        gauge!(
            "fluxd_ponminter_halted",
            u8::from(self.ponminter_halt_reason.is_some())
        );
        gauge!("fluxd_mempool_size", self.mempool_size);
        gauge!("fluxd_mempool_bytes", self.mempool_bytes);
        gauge!("fluxd_mempool_max_bytes", self.mempool_max_bytes);

        gauge!("fluxd_mempool_rpc_accept_total", self.mempool_rpc_accept);
        gauge!("fluxd_mempool_rpc_reject_total", self.mempool_rpc_reject);
        gauge!(
            "fluxd_mempool_relay_accept_total",
            self.mempool_relay_accept
        );
        gauge!(
            "fluxd_mempool_relay_reject_total",
            self.mempool_relay_reject
        );
        gauge!("fluxd_mempool_evicted_total", self.mempool_evicted);
        gauge!(
            "fluxd_mempool_evicted_bytes_total",
            self.mempool_evicted_bytes
        );
        gauge!("fluxd_mempool_loaded_total", self.mempool_loaded);
        gauge!("fluxd_mempool_load_reject_total", self.mempool_load_reject);
        gauge!(
            "fluxd_mempool_persisted_writes_total",
            self.mempool_persisted_writes
        );
        gauge!(
            "fluxd_mempool_persisted_bytes_total",
            self.mempool_persisted_bytes
        );

        gauge!("fluxd_download_us_total", self.download_us);
        gauge!("fluxd_download_blocks_total", self.download_blocks);
        gauge!("fluxd_verify_us_total", self.verify_us);
        gauge!("fluxd_verify_blocks_total", self.verify_blocks);
        gauge!("fluxd_commit_us_total", self.commit_us);
        gauge!("fluxd_commit_blocks_total", self.commit_blocks);

        gauge!("fluxd_header_request_us_total", self.header_request_us);
        gauge!(
            "fluxd_header_request_batches_total",
            self.header_request_batches
        );
        gauge!("fluxd_header_validate_us_total", self.header_validate_us);
        gauge!(
            "fluxd_header_validate_headers_total",
            self.header_validate_headers
        );
        gauge!("fluxd_header_commit_us_total", self.header_commit_us);
        gauge!(
            "fluxd_header_commit_headers_total",
            self.header_commit_headers
        );
        gauge!("fluxd_header_pow_us_total", self.header_pow_us);
        gauge!("fluxd_header_pow_headers_total", self.header_pow_headers);

        gauge!("fluxd_validate_us_total", self.validate_us);
        gauge!("fluxd_validate_blocks_total", self.validate_blocks);
        gauge!("fluxd_script_us_total", self.script_us);
        gauge!("fluxd_script_blocks_total", self.script_blocks);
        gauge!("fluxd_shielded_us_total", self.shielded_us);
        gauge!("fluxd_shielded_txs_total", self.shielded_txs);

        gauge!("fluxd_utxo_us_total", self.utxo_us);
        gauge!("fluxd_utxo_blocks_total", self.utxo_blocks);
        gauge!("fluxd_index_us_total", self.index_us);
        gauge!("fluxd_index_blocks_total", self.index_blocks);
        gauge!("fluxd_anchor_us_total", self.anchor_us);
        gauge!("fluxd_anchor_blocks_total", self.anchor_blocks);
        gauge!("fluxd_flatfile_us_total", self.flatfile_us);
        gauge!("fluxd_flatfile_blocks_total", self.flatfile_blocks);

        gauge!("fluxd_utxo_get_us_total", self.utxo_get_us);
        gauge!("fluxd_utxo_get_ops_total", self.utxo_get_ops);
        gauge!("fluxd_utxo_cache_hits_total", self.utxo_cache_hits);
        gauge!("fluxd_utxo_cache_misses_total", self.utxo_cache_misses);
        gauge!("fluxd_utxo_put_us_total", self.utxo_put_us);
        gauge!("fluxd_utxo_put_ops_total", self.utxo_put_ops);
        gauge!("fluxd_utxo_delete_us_total", self.utxo_delete_us);
        gauge!("fluxd_utxo_delete_ops_total", self.utxo_delete_ops);
        gauge!("fluxd_spent_index_ops_total", self.spent_index_ops);
        gauge!(
            "fluxd_address_index_inserts_total",
            self.address_index_inserts
        );
        gauge!(
            "fluxd_address_index_deletes_total",
            self.address_index_deletes
        );
        gauge!(
            "fluxd_address_delta_inserts_total",
            self.address_delta_inserts
        );
        gauge!("fluxd_tx_index_ops_total", self.tx_index_ops);
        gauge!("fluxd_header_index_ops_total", self.header_index_ops);
        gauge!("fluxd_timestamp_index_ops_total", self.timestamp_index_ops);

        gauge!("fluxd_undo_encode_us_total", self.undo_encode_us);
        gauge!("fluxd_undo_bytes_total", self.undo_bytes);
        gauge!("fluxd_undo_append_us_total", self.undo_append_us);
        gauge!("fluxd_fluxnode_tx_us_total", self.fluxnode_tx_us);
        gauge!("fluxd_fluxnode_tx_count_total", self.fluxnode_tx_count);
        gauge!("fluxd_fluxnode_sig_us_total", self.fluxnode_sig_us);
        gauge!("fluxd_fluxnode_sig_checks_total", self.fluxnode_sig_checks);
        gauge!("fluxd_pon_sig_us_total", self.pon_sig_us);
        gauge!("fluxd_pon_sig_blocks_total", self.pon_sig_blocks);
        gauge!("fluxd_payout_us_total", self.payout_us);
        gauge!("fluxd_payout_blocks_total", self.payout_blocks);

        if let Some(value) = self.db_block_cache_bytes {
            gauge!("fluxd_db_block_cache_bytes", value);
        }
        if let Some(value) = self.db_block_cache_capacity_bytes {
            gauge!("fluxd_db_block_cache_capacity_bytes", value);
        }
        if let Some(value) = self.db_pinned_index_bytes {
            gauge!("fluxd_db_pinned_index_bytes", value);
        }
        if let Some(value) = self.db_pinned_filter_bytes {
            gauge!("fluxd_db_pinned_filter_bytes", value);
        }
        if let Some(value) = self.db_write_buffer_bytes {
            gauge!("fluxd_db_write_buffer_bytes", value);
        }
        if let Some(value) = self.db_max_write_buffer_bytes {
            gauge!("fluxd_db_max_write_buffer_bytes", value);
        }
        if let Some(value) = self.db_journal_count {
            gauge!("fluxd_db_journal_count", value);
        }
        if let Some(value) = self.db_journal_disk_space_bytes {
            gauge!("fluxd_db_journal_disk_space_bytes", value);
        }
        if let Some(value) = self.db_max_journal_bytes {
            gauge!("fluxd_db_max_journal_bytes", value);
        }
        if let Some(value) = self.db_flushes_completed {
            gauge!("fluxd_db_flushes_completed_total", value);
        }
        if let Some(value) = self.db_active_compactions {
            gauge!("fluxd_db_active_compactions", value);
        }
        if let Some(value) = self.db_compactions_completed {
            gauge!("fluxd_db_compactions_completed_total", value);
        }
        if let Some(value) = self.db_time_compacting_us {
            gauge!("fluxd_db_time_compacting_us_total", value);
        }

        if let Some(value) = self.db_utxo_segments {
            gauge!("fluxd_db_utxo_segments", value);
        }
        if let Some(value) = self.db_utxo_sealed_memtables {
            gauge!("fluxd_db_utxo_sealed_memtables", value);
        }
        if let Some(value) = self.db_tx_index_segments {
            gauge!("fluxd_db_tx_index_segments", value);
        }
        if let Some(value) = self.db_tx_index_sealed_memtables {
            gauge!("fluxd_db_tx_index_sealed_memtables", value);
        }
        if let Some(value) = self.db_spent_index_segments {
            gauge!("fluxd_db_spent_index_segments", value);
        }
        if let Some(value) = self.db_spent_index_sealed_memtables {
            gauge!("fluxd_db_spent_index_sealed_memtables", value);
        }
        if let Some(value) = self.db_address_outpoint_segments {
            gauge!("fluxd_db_address_outpoint_segments", value);
        }
        if let Some(value) = self.db_address_outpoint_sealed_memtables {
            gauge!("fluxd_db_address_outpoint_sealed_memtables", value);
        }
        if let Some(value) = self.db_address_delta_segments {
            gauge!("fluxd_db_address_delta_segments", value);
        }
        if let Some(value) = self.db_address_delta_sealed_memtables {
            gauge!("fluxd_db_address_delta_sealed_memtables", value);
        }
        if let Some(value) = self.db_header_index_segments {
            gauge!("fluxd_db_header_index_segments", value);
        }
        if let Some(value) = self.db_height_index_segments {
            gauge!("fluxd_db_height_index_segments", value);
        }
        if let Some(value) = self.db_header_index_sealed_memtables {
            gauge!("fluxd_db_header_index_sealed_memtables", value);
        }
        if let Some(value) = self.db_height_index_sealed_memtables {
            gauge!("fluxd_db_height_index_sealed_memtables", value);
        }
        if let Some(value) = self.process_rss_bytes {
            gauge!("fluxd_process_rss_bytes", value);
        }
        gauge!(
            "fluxd_ibd_overlay_active",
            if self.ibd_overlay_active { 1 } else { 0 }
        );
        gauge!(
            "fluxd_ibd_overlay_dirty_bytes",
            self.ibd_overlay_dirty_bytes
        );
        gauge!("fluxd_ibd_overlay_flushes_total", self.ibd_overlay_flushes);
        gauge!(
            "fluxd_ibd_overlay_coalesced_ops_total",
            self.ibd_overlay_coalesced_ops
        );
        gauge!(
            "fluxd_ibd_overlay_absorbed_ops_total",
            self.ibd_overlay_absorbed_ops
        );
        if let Some(progress) = self.assumeutxo_progress.filter(|v| v.is_finite()) {
            gauge!("fluxd_assumeutxo_progress", progress);
        }
        if let Some(verified) = self.assumeutxo_verified {
            gauge!("fluxd_assumeutxo_verified", if verified { 1 } else { 0 });
        }

        out
    }
}

#[cfg(any(feature = "operator", test))]
fn push_json_u64_opt(json: &mut String, value: Option<u64>) {
    match value {
        Some(value) => json.push_str(&value.to_string()),
        None => json.push_str("null"),
    }
}

#[derive(Debug, Default)]
pub struct SyncMetrics {
    pub(crate) upgrade_notice: Mutex<Option<UpgradeNotice>>,
    download_us: AtomicU64,
    download_blocks: AtomicU64,
    verify_us: AtomicU64,
    verify_blocks: AtomicU64,
    commit_us: AtomicU64,
    commit_blocks: AtomicU64,
}

impl SyncMetrics {
    pub fn record_download(&self, blocks: u64, elapsed: Duration) {
        self.download_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.download_blocks.fetch_add(blocks, Ordering::Relaxed);
    }

    pub fn record_verify(&self, blocks: u64, elapsed: Duration) {
        self.verify_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.verify_blocks.fetch_add(blocks, Ordering::Relaxed);
    }

    pub fn record_commit(&self, blocks: u64, elapsed: Duration) {
        self.commit_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.commit_blocks.fetch_add(blocks, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            download_us: self.download_us.load(Ordering::Relaxed),
            download_blocks: self.download_blocks.load(Ordering::Relaxed),
            verify_us: self.verify_us.load(Ordering::Relaxed),
            verify_blocks: self.verify_blocks.load(Ordering::Relaxed),
            commit_us: self.commit_us.load(Ordering::Relaxed),
            commit_blocks: self.commit_blocks.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MetricsSnapshot {
    pub download_us: u64,
    pub download_blocks: u64,
    pub verify_us: u64,
    pub verify_blocks: u64,
    pub commit_us: u64,
    pub commit_blocks: u64,
}

#[derive(Debug, Default)]
pub struct HeaderMetrics {
    request_us: AtomicU64,
    request_batches: AtomicU64,
    validate_us: AtomicU64,
    validate_headers: AtomicU64,
    commit_us: AtomicU64,
    commit_headers: AtomicU64,
    pow_us: AtomicU64,
    pow_headers: AtomicU64,
}

impl HeaderMetrics {
    pub fn record_request(&self, batches: u64, elapsed: Duration) {
        self.request_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.request_batches.fetch_add(batches, Ordering::Relaxed);
    }

    pub fn record_validate(&self, headers: u64, elapsed: Duration) {
        self.validate_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.validate_headers.fetch_add(headers, Ordering::Relaxed);
    }

    pub fn record_commit(&self, headers: u64, elapsed: Duration) {
        self.commit_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.commit_headers.fetch_add(headers, Ordering::Relaxed);
    }

    pub fn record_pow(&self, headers: u64, elapsed: Duration) {
        self.pow_us
            .fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
        self.pow_headers.fetch_add(headers, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HeaderMetricsSnapshot {
        HeaderMetricsSnapshot {
            request_us: self.request_us.load(Ordering::Relaxed),
            request_batches: self.request_batches.load(Ordering::Relaxed),
            validate_us: self.validate_us.load(Ordering::Relaxed),
            validate_headers: self.validate_headers.load(Ordering::Relaxed),
            commit_us: self.commit_us.load(Ordering::Relaxed),
            commit_headers: self.commit_headers.load(Ordering::Relaxed),
            pow_us: self.pow_us.load(Ordering::Relaxed),
            pow_headers: self.pow_headers.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HeaderMetricsSnapshot {
    pub request_us: u64,
    pub request_batches: u64,
    pub validate_us: u64,
    pub validate_headers: u64,
    pub commit_us: u64,
    pub commit_headers: u64,
    pub pow_us: u64,
    pub pow_headers: u64,
}

#[derive(Debug, Default)]
pub struct MempoolMetrics {
    rpc_accept: AtomicU64,
    rpc_reject: AtomicU64,
    relay_accept: AtomicU64,
    relay_reject: AtomicU64,
    evicted: AtomicU64,
    evicted_bytes: AtomicU64,
    loaded: AtomicU64,
    load_reject: AtomicU64,
    persisted_writes: AtomicU64,
    persisted_bytes: AtomicU64,
}

impl MempoolMetrics {
    #[cfg(feature = "operator")]
    pub fn note_rpc_accept(&self) {
        self.rpc_accept.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(feature = "operator")]
    pub fn note_rpc_reject(&self) {
        self.rpc_reject.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_relay_accept(&self) {
        self.relay_accept.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_relay_reject(&self) {
        self.relay_reject.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_evicted(&self, count: u64, bytes: u64) {
        self.evicted.fetch_add(count, Ordering::Relaxed);
        self.evicted_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn note_loaded(&self, count: u64) {
        self.loaded.fetch_add(count, Ordering::Relaxed);
    }

    pub fn note_load_reject(&self, count: u64) {
        self.load_reject.fetch_add(count, Ordering::Relaxed);
    }

    pub fn note_persisted(&self, bytes: u64) {
        self.persisted_writes.fetch_add(1, Ordering::Relaxed);
        self.persisted_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MempoolMetricsSnapshot {
        MempoolMetricsSnapshot {
            rpc_accept: self.rpc_accept.load(Ordering::Relaxed),
            rpc_reject: self.rpc_reject.load(Ordering::Relaxed),
            relay_accept: self.relay_accept.load(Ordering::Relaxed),
            relay_reject: self.relay_reject.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            evicted_bytes: self.evicted_bytes.load(Ordering::Relaxed),
            loaded: self.loaded.load(Ordering::Relaxed),
            load_reject: self.load_reject.load(Ordering::Relaxed),
            persisted_writes: self.persisted_writes.load(Ordering::Relaxed),
            persisted_bytes: self.persisted_bytes.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MempoolMetricsSnapshot {
    pub rpc_accept: u64,
    pub rpc_reject: u64,
    pub relay_accept: u64,
    pub relay_reject: u64,
    pub evicted: u64,
    pub evicted_bytes: u64,
    pub loaded: u64,
    pub load_reject: u64,
    pub persisted_writes: u64,
    pub persisted_bytes: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn snapshot_stats<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    store: Option<&Store>,
    network: Network,
    backend: Backend,
    start_time: Instant,
    sync_metrics: Option<&SyncMetrics>,
    header_metrics: Option<&HeaderMetrics>,
    validation_metrics: Option<&ValidationMetrics>,
    connect_metrics: Option<&ConnectMetrics>,
    mempool: Option<&Mutex<Mempool>>,
    mempool_metrics: Option<&MempoolMetrics>,
) -> Result<StatsSnapshot, String> {
    let best_header = chainstate.best_header().map_err(|err| err.to_string())?;
    let best_block = chainstate.best_block().map_err(|err| err.to_string())?;

    let best_header_height = best_header.as_ref().map(|tip| tip.height).unwrap_or(-1);
    let best_block_height = best_block.as_ref().map(|tip| tip.height).unwrap_or(-1);

    let best_header_hash = best_header.as_ref().map(|tip| hash256_to_hex(&tip.hash));
    let best_block_hash = best_block.as_ref().map(|tip| hash256_to_hex(&tip.hash));

    let header_count = if best_header_height >= 0 {
        best_header_height as u64 + 1
    } else {
        0
    };
    let block_count = if best_block_height >= 0 {
        best_block_height as u64 + 1
    } else {
        0
    };

    let header_gap = best_header_height as i64 - best_block_height as i64;
    let waiting = crate::sync_gate::Activity::Status.waiting(
        &fluxd_consensus::consensus_params(network),
        best_block.as_ref(),
        best_header_height,
    );
    let sync_state = if waiting { "syncing" } else { "synced" };

    let uptime_secs = start_time.elapsed().as_secs();
    let unix_time_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let metrics = sync_metrics.map(SyncMetrics::snapshot).unwrap_or_default();
    let header_metrics = header_metrics
        .map(HeaderMetrics::snapshot)
        .unwrap_or_default();
    let validation = validation_metrics
        .map(ValidationMetrics::snapshot)
        .unwrap_or_default();
    let connect = connect_metrics
        .map(ConnectMetrics::snapshot)
        .unwrap_or_default();
    let db = store.and_then(|store| store.fjall_telemetry_snapshot());
    let overlay = store.map(Store::ibd_overlay_metrics).unwrap_or_default();
    let process_rss_bytes = process_rss_bytes();
    let (mempool_size, mempool_bytes, mempool_max_bytes) = match mempool {
        Some(mempool) => match mempool.lock() {
            Ok(guard) => (
                guard.size() as u64,
                guard.bytes() as u64,
                guard.max_bytes() as u64,
            ),
            Err(_) => (0, 0, 0),
        },
        None => (0, 0, 0),
    };
    let mempool_metrics_snapshot = mempool_metrics
        .map(MempoolMetrics::snapshot)
        .unwrap_or_default();

    let (
        supply_transparent_zat,
        supply_sprout_zat,
        supply_sapling_zat,
        supply_shielded_zat,
        supply_total_zat,
    ) = match (
        chainstate.utxo_stats().ok().flatten(),
        chainstate.value_pools().ok().flatten(),
    ) {
        (Some(utxo_stats), Some(value_pools)) => {
            let shielded_total = value_pools.sprout.checked_add(value_pools.sapling);
            let total =
                shielded_total.and_then(|shielded| utxo_stats.total_amount.checked_add(shielded));
            (
                Some(utxo_stats.total_amount),
                Some(value_pools.sprout),
                Some(value_pools.sapling),
                shielded_total,
                total,
            )
        }
        _ => (None, None, None, None, None),
    };

    let (assumeutxo_progress, assumeutxo_verified, assumeutxo_mismatch) =
        match chainstate.assumeutxo_state().ok().flatten() {
            Some(state) => (
                Some(state.progress()),
                Some(state.status.is_verified()),
                state.status.mismatch_reason().is_some(),
            ),
            None => (None, None, false),
        };
    let block_filter_index_enabled = chainstate.options().block_filter_index;
    let block_filter_index_height = best_block
        .filter(|_| chainstate.index_ready(SecondaryIndex::BlockFilter))
        .map(|tip| tip.height);
    let electrum_addr = crate::configured_electrum_addr();
    let esplora_addr = crate::configured_esplora_addr();
    let dashboard_addr = crate::configured_dashboard_addr();
    let electrum_enabled = electrum_addr.is_some();
    let esplora_enabled = crate::configured_esplora_enabled() || esplora_addr.is_some();

    Ok(StatsSnapshot {
        network: format!("{network:?}"),
        backend: format!("{backend:?}"),
        best_header_height,
        best_block_height,
        best_header_hash,
        best_block_hash,
        header_count,
        block_count,
        header_gap,
        uptime_secs,
        unix_time_secs,
        sync_state: sync_state.to_string(),
        ponminter_halt_reason: crate::active_fluxnode()
            .and_then(|id| id.pon_minter_halt_reason())
            .map(str::to_owned),
        mempool_size,
        mempool_bytes,
        mempool_max_bytes,
        mempool_rpc_accept: mempool_metrics_snapshot.rpc_accept,
        mempool_rpc_reject: mempool_metrics_snapshot.rpc_reject,
        mempool_relay_accept: mempool_metrics_snapshot.relay_accept,
        mempool_relay_reject: mempool_metrics_snapshot.relay_reject,
        mempool_evicted: mempool_metrics_snapshot.evicted,
        mempool_evicted_bytes: mempool_metrics_snapshot.evicted_bytes,
        mempool_loaded: mempool_metrics_snapshot.loaded,
        mempool_load_reject: mempool_metrics_snapshot.load_reject,
        mempool_persisted_writes: mempool_metrics_snapshot.persisted_writes,
        mempool_persisted_bytes: mempool_metrics_snapshot.persisted_bytes,
        supply_transparent_zat,
        supply_sprout_zat,
        supply_sapling_zat,
        supply_shielded_zat,
        supply_total_zat,
        download_us: metrics.download_us,
        download_blocks: metrics.download_blocks,
        verify_us: metrics.verify_us,
        verify_blocks: metrics.verify_blocks,
        commit_us: metrics.commit_us,
        commit_blocks: metrics.commit_blocks,
        header_request_us: header_metrics.request_us,
        header_request_batches: header_metrics.request_batches,
        header_validate_us: header_metrics.validate_us,
        header_validate_headers: header_metrics.validate_headers,
        header_commit_us: header_metrics.commit_us,
        header_commit_headers: header_metrics.commit_headers,
        header_pow_us: header_metrics.pow_us,
        header_pow_headers: header_metrics.pow_headers,
        validate_us: validation.validate_us,
        validate_blocks: validation.validate_blocks,
        script_us: validation.script_us,
        script_blocks: validation.script_blocks,
        shielded_us: validation.shielded_us,
        shielded_txs: validation.shielded_txs,
        utxo_us: connect.utxo_us,
        utxo_blocks: connect.utxo_blocks,
        index_us: connect.index_us,
        index_blocks: connect.index_blocks,
        anchor_us: connect.anchor_us,
        anchor_blocks: connect.anchor_blocks,
        flatfile_us: connect.flatfile_us,
        flatfile_blocks: connect.flatfile_blocks,
        utxo_get_us: connect.utxo_get_us,
        utxo_get_ops: connect.utxo_get_ops,
        utxo_cache_hits: connect.utxo_cache_hits,
        utxo_cache_misses: connect.utxo_cache_misses,
        utxo_put_us: connect.utxo_put_us,
        utxo_put_ops: connect.utxo_put_ops,
        utxo_delete_us: connect.utxo_delete_us,
        utxo_delete_ops: connect.utxo_delete_ops,
        spent_index_ops: connect.spent_index_ops,
        address_index_inserts: connect.address_index_inserts,
        address_index_deletes: connect.address_index_deletes,
        address_delta_inserts: connect.address_delta_inserts,
        tx_index_ops: connect.tx_index_ops,
        header_index_ops: connect.header_index_ops,
        timestamp_index_ops: connect.timestamp_index_ops,
        undo_encode_us: connect.undo_encode_us,
        undo_bytes: connect.undo_bytes,
        undo_append_us: connect.undo_append_us,
        fluxnode_tx_us: connect.fluxnode_tx_us,
        fluxnode_tx_count: connect.fluxnode_tx_count,
        fluxnode_sig_us: connect.fluxnode_sig_us,
        fluxnode_sig_checks: connect.fluxnode_sig_checks,
        pon_sig_us: connect.pon_sig_us,
        pon_sig_blocks: connect.pon_sig_blocks,
        payout_us: connect.payout_us,
        payout_blocks: connect.payout_blocks,
        db_block_cache_bytes: db.as_ref().map(|db| db.block_cache_bytes),
        db_block_cache_capacity_bytes: db.as_ref().map(|db| db.block_cache_capacity_bytes),
        db_pinned_index_bytes: db.as_ref().map(|db| db.pinned_index_bytes),
        db_pinned_filter_bytes: db.as_ref().map(|db| db.pinned_filter_bytes),
        db_write_buffer_bytes: db.as_ref().map(|db| db.write_buffer_bytes),
        db_max_write_buffer_bytes: db.as_ref().and_then(|db| db.max_write_buffer_bytes),
        db_journal_count: db.as_ref().map(|db| db.journal_count),
        db_journal_disk_space_bytes: db.as_ref().map(|db| db.journal_disk_space_bytes),
        db_max_journal_bytes: db.as_ref().and_then(|db| db.max_journal_bytes),
        db_flushes_completed: db.as_ref().map(|db| db.flushes_completed),
        db_active_compactions: db.as_ref().map(|db| db.active_compactions),
        db_compactions_completed: db.as_ref().map(|db| db.compactions_completed),
        db_time_compacting_us: db.as_ref().map(|db| db.time_compacting_us),
        db_utxo_segments: db.as_ref().map(|db| db.utxo_segments),
        db_utxo_sealed_memtables: db.as_ref().map(|db| db.utxo_sealed_memtables),
        db_tx_index_segments: db.as_ref().map(|db| db.tx_index_segments),
        db_tx_index_sealed_memtables: db.as_ref().map(|db| db.tx_index_sealed_memtables),
        db_spent_index_segments: db.as_ref().map(|db| db.spent_index_segments),
        db_spent_index_sealed_memtables: db.as_ref().map(|db| db.spent_index_sealed_memtables),
        db_address_outpoint_segments: db.as_ref().map(|db| db.address_outpoint_segments),
        db_address_outpoint_sealed_memtables: db
            .as_ref()
            .map(|db| db.address_outpoint_sealed_memtables),
        db_address_delta_segments: db.as_ref().map(|db| db.address_delta_segments),
        db_address_delta_sealed_memtables: db.as_ref().map(|db| db.address_delta_sealed_memtables),
        db_header_index_segments: db.as_ref().map(|db| db.header_index_segments),
        db_height_index_segments: db.as_ref().map(|db| db.height_index_segments),
        db_header_index_sealed_memtables: db.as_ref().map(|db| db.header_index_sealed_memtables),
        db_height_index_sealed_memtables: db.as_ref().map(|db| db.height_index_sealed_memtables),
        process_rss_bytes,
        ibd_overlay_active: overlay.active,
        ibd_overlay_dirty_bytes: overlay.dirty_bytes as u64,
        ibd_overlay_flushes: overlay.flush_count,
        ibd_overlay_coalesced_ops: overlay.total_coalesced_ops,
        ibd_overlay_absorbed_ops: overlay.total_absorbed_ops,
        proxy: crate::configured_p2p_proxy().map(|addr| addr.to_string()),
        tor_active: crate::configured_p2p_proxy().is_some(),
        local_onion: crate::configured_local_onion(),
        assumeutxo_progress,
        assumeutxo_verified,
        assumeutxo_mismatch,
        upgrade_notice: sync_metrics
            .and_then(|metrics| metrics.upgrade_notice.lock().ok())
            .and_then(|notice| *notice),
        block_filter_index_enabled,
        block_filter_index_height,
        electrum_enabled,
        esplora_enabled,
        dashboard_addr: dashboard_addr.map(|addr| addr.to_string()),
        electrum_addr: electrum_addr.map(|addr| addr.to_string()),
        esplora_addr: esplora_addr.map(|addr| addr.to_string()),
    })
}

/// Returns current process resident set size (RSS) in bytes on Linux via `/proc/self/status`.
pub fn process_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

pub use fluxd_primitives::hash::hash256_to_hex;

#[cfg(any(feature = "operator", test))]
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(any(feature = "operator", test))]
fn json_i64_opt(value: Option<i64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_cache_usage_and_capacity_round_trip_independently_of_write_buffer() {
        let snap = StatsSnapshot {
            db_block_cache_bytes: Some(131072),
            db_block_cache_capacity_bytes: Some(1048576),
            db_height_index_sealed_memtables: Some(3),
            db_height_index_segments: Some(77),
            db_pinned_index_bytes: Some(7413),
            db_pinned_filter_bytes: Some(2719),
            db_write_buffer_bytes: Some(0),
            ..Default::default()
        };
        let restored: StatsSnapshot = serde_json::from_str(&snap.to_json()).unwrap();
        assert_eq!(restored.db_block_cache_bytes, Some(131072));
        assert_eq!(restored.db_block_cache_capacity_bytes, Some(1048576));
        assert_eq!(restored.db_height_index_sealed_memtables, Some(3));
        assert_eq!(restored.db_height_index_segments, Some(77));
        assert_eq!(restored.db_pinned_index_bytes, Some(7413));
        assert_eq!(restored.db_pinned_filter_bytes, Some(2719));
        assert_eq!(restored.db_write_buffer_bytes, Some(0));
        let metrics = restored.to_prometheus();
        for (key, value) in [
            ("fluxd_db_block_cache_bytes{", "} 131072"),
            ("fluxd_db_block_cache_capacity_bytes{", "} 1048576"),
            ("fluxd_db_height_index_sealed_memtables{", "} 3"),
            ("fluxd_db_height_index_segments{", "} 77"),
            ("fluxd_db_pinned_index_bytes{", "} 7413"),
            ("fluxd_db_pinned_filter_bytes{", "} 2719"),
            ("fluxd_db_write_buffer_bytes{", "} 0"),
        ] {
            assert!(metrics
                .lines()
                .any(|row| row.starts_with(key) && row.ends_with(value)));
        }
        let mut old: serde_json::Value = serde_json::from_str(&snap.to_json()).unwrap();
        let fields = old.as_object_mut().unwrap();
        fields.remove("db_block_cache_bytes");
        fields.remove("db_block_cache_capacity_bytes");
        fields.remove("db_height_index_sealed_memtables");
        fields.remove("db_height_index_segments");
        fields.remove("db_pinned_index_bytes");
        fields.remove("db_pinned_filter_bytes");
        let old: StatsSnapshot = serde_json::from_value(old).unwrap();
        let legacy = old.to_prometheus();
        for key in [
            "fluxd_db_block_cache_",
            "fluxd_db_height_index_",
            "fluxd_db_pinned_",
        ] {
            assert!(!legacy.contains(key));
        }
    }

    #[test]
    fn halted_minter_is_visible_in_json_and_metrics() {
        let snap = StatsSnapshot {
            ponminter_halt_reason: Some("slot reservation failed".into()),
            ..Default::default()
        };
        let json = snap.to_json();
        let restored: StatsSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.ponminter_halt_reason, snap.ponminter_halt_reason);
        assert!(restored
            .to_prometheus()
            .lines()
            .any(|row| row.starts_with("fluxd_ponminter_halted{") && row.ends_with("} 1")));
        let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("ponminter_halt_reason");
        let restored: StatsSnapshot = serde_json::from_value(legacy).unwrap();
        assert!(restored
            .to_prometheus()
            .lines()
            .any(|row| row.starts_with("fluxd_ponminter_halted{") && row.ends_with("} 0")));
    }

    #[test]
    fn stats_snapshot_omits_local_onion_from_public_json_and_preserves_serde_default() {
        let onion = format!(
            "{}:16125",
            crate::tor_control::tor_v3_pubkey_to_onion(&[0x2au8; 32])
        );
        let snap = StatsSnapshot {
            proxy: Some("127.0.0.1:9050".to_string()),
            local_onion: Some(onion.clone()),
            ..StatsSnapshot::default()
        };
        // In-process snapshot still holds `local_onion` for local TUI inspection.
        assert_eq!(snap.local_onion.as_deref(), Some(onion.as_str()));

        // Unauthenticated `/stats` JSON output must omit `local_onion` and `proxy` to prevent
        // clearnet/onion correlation and internal proxy endpoint disclosure.
        let json = snap.to_json();
        assert!(
            !json.contains("local_onion"),
            "/stats JSON must omit local_onion key: {json}"
        );
        assert!(
            !json.contains(&onion),
            "/stats JSON must not leak .onion hostname: {json}"
        );
        assert!(
            !json.contains("\"proxy\""),
            "/stats JSON must omit proxy key: {json}"
        );
        assert!(
            !json.contains("127.0.0.1:9050"),
            "/stats JSON must not leak proxy endpoint: {json}"
        );
        let decoded: StatsSnapshot = serde_json::from_str(&json).expect("decode snapshot json");
        assert_eq!(decoded.proxy, None);
        assert!(decoded.tor_active);
        assert_eq!(decoded.local_onion, None);
    }

    #[test]
    fn stats_snapshot_assumeutxo_fields_json_prometheus_and_serde_default() {
        let snap = StatsSnapshot {
            network: "Mainnet".to_string(),
            backend: "Fjall".to_string(),
            assumeutxo_progress: Some(0.625),
            assumeutxo_verified: Some(false),
            ..StatsSnapshot::default()
        };
        let json = snap.to_json();
        let decoded: StatsSnapshot = serde_json::from_str(&json).expect("decode assumeutxo json");
        assert_eq!(decoded.assumeutxo_progress, Some(0.625));
        assert_eq!(decoded.assumeutxo_verified, Some(false));

        let prom = snap.to_prometheus();
        assert!(prom.contains("fluxd_assumeutxo_progress{"));
        assert!(prom.contains("0.625"));
        assert!(prom.contains("fluxd_assumeutxo_verified{"));

        // Legacy JSON without AssumeUTXO keys must deserialize with None defaults.
        let legacy = json
            .replace(",\"assumeutxo_progress\":0.625", "")
            .replace(",\"assumeutxo_verified\":false", "");
        let decoded_legacy: StatsSnapshot =
            serde_json::from_str(&legacy).expect("decode legacy json");
        assert_eq!(decoded_legacy.assumeutxo_progress, None);
        assert_eq!(decoded_legacy.assumeutxo_verified, None);
    }

    #[test]
    fn stats_snapshot_omits_local_service_binds_and_roundtrips_feature_flags() {
        let snap = StatsSnapshot {
            assumeutxo_mismatch: true,
            upgrade_notice: Some(UpgradeNotice::NewerBlock),
            block_filter_index_enabled: true,
            block_filter_index_height: Some(2_020_500),
            electrum_enabled: true,
            esplora_enabled: true,
            dashboard_addr: Some("127.0.0.1:18080".to_string()),
            electrum_addr: Some("127.0.0.1:50001".to_string()),
            esplora_addr: Some("127.0.0.1:3000".to_string()),
            ..StatsSnapshot::default()
        };
        let json = snap.to_json();
        for forbidden in [
            "dashboard_addr",
            "electrum_addr",
            "esplora_addr",
            "127.0.0.1:18080",
            "127.0.0.1:50001",
            "127.0.0.1:3000",
        ] {
            assert!(
                !json.contains(forbidden),
                "/stats JSON must omit local bind topology '{forbidden}': {json}"
            );
        }

        let decoded: StatsSnapshot = serde_json::from_str(&json).expect("decode snapshot json");
        assert!(decoded.assumeutxo_mismatch);
        assert_eq!(decoded.upgrade_notice, Some(UpgradeNotice::NewerBlock));
        assert!(decoded.block_filter_index_enabled);
        assert_eq!(decoded.block_filter_index_height, Some(2_020_500));
        assert!(decoded.electrum_enabled);
        assert!(decoded.esplora_enabled);
        assert_eq!(decoded.dashboard_addr, None);
        assert_eq!(decoded.electrum_addr, None);
        assert_eq!(decoded.esplora_addr, None);

        // Even a crafted remote `/stats` payload injecting bind addresses must be ignored.
        let crafted = json.replacen(
            "{",
            "{\"dashboard_addr\":\"127.0.0.1:9999\",\"electrum_addr\":\"127.0.0.1:8888\",\"esplora_addr\":\"127.0.0.1:7777\",",
            1,
        );
        let decoded_crafted: StatsSnapshot =
            serde_json::from_str(&crafted).expect("decode crafted snapshot json");
        assert_eq!(decoded_crafted.dashboard_addr, None);
        assert_eq!(decoded_crafted.electrum_addr, None);
        assert_eq!(decoded_crafted.esplora_addr, None);
    }
}
