use fluxd_log as logging;
#[cfg(feature = "operator")]
use fluxd_tui::{sixel, splash, tui_visuals};

macro_rules! log_at {
    ($level:expr, $($arg:tt)*) => {{
        if crate::logging::enabled($level) {
            crate::logging::log($level, module_path!(), file!(), line!(), format_args!($($arg)*));
        }
    }};
}

macro_rules! log_error {
    ($($arg:tt)*) => {{
        log_at!(crate::logging::Level::Error, $($arg)*);
    }};
}

macro_rules! log_warn {
    ($($arg:tt)*) => {{
        log_at!(crate::logging::Level::Warn, $($arg)*);
    }};
}

macro_rules! log_info {
    ($($arg:tt)*) => {{
        log_at!(crate::logging::Level::Info, $($arg)*);
    }};
}

macro_rules! log_debug {
    ($($arg:tt)*) => {{
        log_at!(crate::logging::Level::Debug, $($arg)*);
    }};
}

#[allow(unused_macros)]
macro_rules! log_trace {
    ($($arg:tt)*) => {{
        log_at!(crate::logging::Level::Trace, $($arg)*);
    }};
}

#[cfg(all(test, unix))]
mod crash_harness;
mod display_path;
mod private_file;
#[cfg(not(feature = "operator"))]
mod validator;
const RPC_COOKIE_FILE: &str = "rpc.cookie";

mod active_fluxnode;
#[cfg(feature = "operator")]
pub use fluxd_cold::airgap_qr;
mod assumeutxo_bg;
#[cfg(feature = "operator")]
mod cli;
#[cfg(feature = "operator")]
pub mod coin_control;
use fluxd_crypto as crypto;
pub use fluxd_crypto::crypto_rng;
#[cfg(feature = "operator")]
mod dashboard;
mod db_info;
#[cfg(feature = "operator")]
pub mod electrum;
#[cfg(feature = "operator")]
pub mod explorer_ui;
mod fee_estimator;
pub use fluxd_p2p::{flux_v2, flux_v2_transport};
#[cfg(feature = "operator")]
pub mod fluxnode_manager;
#[cfg(feature = "operator")]
pub mod fusion;
#[cfg(feature = "operator")]
pub mod hd_wallet;
#[cfg(test)]
mod historical_validation;
#[cfg(feature = "operator")]
use fluxd_rpc::{http_client, http_server};
mod mempool;
mod p2p;
mod p2p_server;
mod peer_book;
mod pon_minter;
#[cfg(feature = "operator")]
pub mod pq_timelock;
#[cfg(feature = "operator")]
pub mod pq_vault;
#[cfg(feature = "operator")]
mod proving;
mod regtest;
mod reorg;
#[cfg(feature = "operator")]
mod rpc;
mod secondary_indexes;
use fluxd_p2p::socks5;
#[cfg(feature = "operator")]
pub mod ssp;
#[cfg(feature = "operator")]
pub mod ssp_relay;
mod stats;
mod sync_gate;
mod sync_pacing;
mod tor_control;
#[cfg(feature = "operator")]
mod tui;
#[cfg(feature = "operator")]
mod tui_features;
mod tx_relay;
#[cfg(feature = "operator")]
pub mod tx_sim;
mod verify_chain;
#[cfg(feature = "operator")]
mod wallet;
#[cfg(feature = "operator")]
pub mod watchtower;
mod zmq;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, IsTerminal, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded};
use fluxd_chainstate::flatfiles::{FileLocation, FlatFileStore};
use fluxd_chainstate::index::HeaderEntry;
use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::metrics::ConnectMetrics;
use fluxd_chainstate::state::{
    BlockFailureClass, ChainState, ChainStateError, ChainStateOptions, HeaderValidationCache,
};
use fluxd_chainstate::validation::{
    validate_block_with_schedule, TxSchedule, ValidationError, ValidationFlags, ValidationMetrics,
};
use fluxd_consensus::money::{money_range, COIN, MAX_MONEY};
use fluxd_consensus::params::{chain_params, hash256_from_hex, ChainParams, Network};
use fluxd_consensus::upgrades::{current_epoch_branch_id, network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_consensus::{
    block_subsidy, exchange_fund_amount, foundation_fund_amount, swap_pool_amount,
};
use fluxd_fluxnode::storage::FluxnodeRecord;
use fluxd_pow::validation as pow_validation;
use fluxd_primitives::block::{Block, BlockHeader, CompactBlockHeader, CURRENT_VERSION};
use fluxd_primitives::compact_block::{
    BlockTransactionsRequest, CompactBlock, CompactBlockStatus, PartiallyDownloadedBlock,
};
use fluxd_primitives::encoding::{Decoder, Encoder};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
use fluxd_primitives::{address_to_script_pubkey, AddressError};
use fluxd_shielded::{
    default_params_dir, load_params, verify_transaction, ShieldedError, ShieldedParams,
};
use fluxd_storage::fjall::{FjallOptions, FjallStore};
use fluxd_storage::memory::MemoryStore;
use fluxd_storage::overlay::{OverlayMetrics, WriteOverlayStore};
use fluxd_storage::{Durability, KeyValueStore, StoreError, WriteBatch};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tokio::task::JoinSet;

use crate::p2p::{
    parse_addr_with_services, parse_blocktxn, parse_cmpctblock, parse_cmpheaders, parse_headers,
    parse_inv, parse_reject, NetTotals, Peer, PeerKind, PeerRegistry, TransportPreference,
    MSG_BLOCK, NODE_FLUX_V2, NODE_NETWORK, NODE_NETWORK_LIMITED,
};
use crate::peer_book::HeaderPeerBook;
use crate::stats::{hash256_to_hex, snapshot_stats, HeaderMetrics, SyncMetrics};

const DEFAULT_DATA_DIR: &str = "data";
const DATADIR_POINTER_FILE_NAME: &str = "fluxd.datadir";
const DEFAULT_MAX_FLATFILE_SIZE: u64 = 128 * 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;
const DEFAULT_HANDSHAKE_TIMEOUT_SECS: u64 = 8;
const DEFAULT_GETDATA_BATCH: usize = 128;
const DEFAULT_BLOCK_PEERS: usize = 6;
const DEFAULT_HEADER_PEERS: usize = 6;
const DEFAULT_HEADER_LEAD: i32 = 0;
const DEFAULT_INFLIGHT_PER_PEER: usize = 2;
const DEFAULT_TX_PEERS: usize = 2;
const DEFAULT_MAX_CONNECTIONS: usize = 125;
const DEFAULT_MEMPOOL_MAX_MB: u64 = 200;
const DEFAULT_MEMPOOL_PERSIST_INTERVAL_SECS: u64 = 60;
const DEFAULT_TX_CONFIRM_TARGET: u32 = 2;
const DEFAULT_UTXO_CACHE_ENTRIES: usize = 120_000;
const DEFAULT_DB_CACHE_MB: u64 = 128;
const DEFAULT_DB_WRITE_BUFFER_MB: u64 = 320;
const DEFAULT_DB_JOURNAL_MB: u64 = 640;
const DEFAULT_DB_MEMTABLE_MB: u64 = 32;
const DEFAULT_DB_FLUSH_WORKERS: usize = 2;
const DEFAULT_DB_COMPACTION_WORKERS: usize = 2;
const DEFAULT_IBD_BATCH_MB: u64 = 32;
const IBD_BATCH_MIN_BLOCKS: usize = 8;
const READ_TIMEOUT_SECS: u64 = 120;
const READ_TIMEOUT_RETRIES: usize = 3;
const BLOCK_READ_TIMEOUT_SECS: u64 = 30;
const BLOCK_READ_TIMEOUT_RETRIES: usize = 2;
const BLOCK_IDLE_SECS: u64 = 30;
const BLOCK_STRAGGLER_IDLE_SECS: u64 = 6;
const BLOCK_HEDGE_DELAY_SECS: u64 = 2;
const MIN_ADAPTIVE_CHUNK: usize = 16;
const SLOW_PEER_MIN_BPS: f64 = 128.0 * 1024.0;
const SLOW_PEER_MEDIAN_RATIO: f64 = 0.15;
const CONNECT_PIPELINE_IDLE_SECS: u64 = 120;
const HEADERS_TIMEOUT_SECS_PROBE: u64 = 12;
const HEADERS_TIMEOUT_SECS_BEHIND: u64 = 20;
const HEADERS_TIMEOUT_SECS_IDLE: u64 = 8;
const IDLE_SLEEP_SECS: u64 = 2;
const HEADER_TIMEOUT_RETRIES_BEHIND: usize = 2;
const HEADER_TIMEOUT_RETRIES_IDLE: usize = 3;
const HEADER_STALL_SECS_IDLE: u64 = 90;
const HEADER_IDLE_REPROBE_SECS: u64 = 120;
const HEADER_PUSH_WAIT_SECS: u64 = 15;
const COMPACT_BLOCK_TIMEOUT_SECS: u64 = 8;
const BLOCK_STALL_SECS: u64 = 30;
const BLOCK_PEER_REFILL_SECS: u64 = 10;
const BLOCK_PEER_BAN_SECS_TIMEOUT: u64 = 120;
const BLOCK_PEER_BAN_SECS_PROTOCOL: u64 = 900;
const MAX_CONSECUTIVE_EMPTY_BEHIND_HEADERS: usize = 3;
const MAX_UNVALIDATED_PON_HEADER_LEAD: i32 = 256;
const MAX_GOSSIP_ADDRS_PER_BATCH: usize = 64;
const HEADER_PEER_PROBE_COUNT: usize = 40;
const HEADER_BATCH_QUEUE: usize = 64;
const HEADER_BAD_CHAIN_BAN_SECS: u64 = 900;
const HEADER_BEHIND_BAN_SECS: u64 = 300;
const HEADER_BEHIND_BAN_THRESHOLD: i32 = 1000;
const TX_ANNOUNCE_QUEUE: usize = 4096;
const ADDR_BOOK_MAX: usize = 5000;
const ADDR_BOOK_SAMPLE: usize = 128;
const ADDR_BOOK_BOOTSTRAP_TARGET: usize = 256;
const ADDR_DISCOVERY_SAMPLE: usize = 64;
const ADDR_DISCOVERY_PEERS: usize = 4;
const ADDR_DISCOVERY_BOOTSTRAP_PEERS: usize = 12;
const ADDR_DISCOVERY_INTERVAL_SECS: u64 = 120;
const ADDR_DISCOVERY_BOOTSTRAP_INTERVAL_SECS: u64 = 15;
const ADDR_DISCOVERY_TIMEOUT_SECS: u64 = 6;
const ADDR_DISCOVERY_MIN_BULK_ADDRS: usize = 20;
const PEERS_FILE_NAME: &str = "peers.dat";
const ANCHORS_FILE_NAME: &str = "anchors.dat";
const MAX_ANCHOR_PEERS: usize = 2;
const BANLIST_FILE_NAME: &str = "banlist.dat";
const MEMPOOL_FILE_NAME: &str = "mempool.dat";
const FEE_ESTIMATES_FILE_NAME: &str = "fee_estimates.dat";
const REINDEX_REQUEST_FILE_NAME: &str = "reindex.flag";
pub(crate) const DATA_DIR_LOCK_FILE_NAME: &str = ".lock";
pub(crate) const DB_SCHEMA_VERSION_KEY: &[u8] = b"db_schema_version";
// V3 accepts v2 rows and undo records. Writes can include transaction version
// suffixes, which pre-upgrade binaries must never silently misinterpret.
pub(crate) const DB_SCHEMA_VERSION: u32 = 3;
const LEGACY_DB_SCHEMA_VERSION: u32 = 2;
pub(crate) const TXINDEX_VERSION_KEY: &[u8] = SecondaryIndex::Tx.version_key();
pub(crate) const TXINDEX_VERSION: u32 = SecondaryIndex::Tx.version();
pub(crate) const SPENTINDEX_VERSION_KEY: &[u8] = SecondaryIndex::Spent.version_key();
pub(crate) const SPENTINDEX_VERSION: u32 = SecondaryIndex::Spent.version();
pub(crate) const ADDRESSINDEX_VERSION_KEY: &[u8] = SecondaryIndex::Address.version_key();
pub(crate) const ADDRESSINDEX_VERSION: u32 = SecondaryIndex::Address.version();
pub(crate) const BLOCKFILTERINDEX_VERSION_KEY: &[u8] = SecondaryIndex::BlockFilter.version_key();
pub(crate) const BLOCKFILTERINDEX_VERSION: u32 = SecondaryIndex::BlockFilter.version();
const PEERS_FILE_VERSION: u32 = 2;
const PEERS_FILE_VERSION_V1: u32 = 1;
const MEMPOOL_FILE_VERSION: u32 = 1;
const PEERS_PERSIST_INTERVAL_SECS: u64 = 60;
const BANLIST_PERSIST_INTERVAL_SECS: u64 = 60;
const DEFAULT_FEE_ESTIMATES_PERSIST_INTERVAL_SECS: u64 = 300;
const GENESIS_TIMESTAMP: &str =
    "Zelcash06f40b01ab1f135bd96c5d72f8e37c7906dc216dcaaa36fcd00ebf9b8e109567";
const GENESIS_PUBKEY_HEX: &str =
    "04678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5f";
const GENESIS_MAINNET_NONCE_HEX: &str =
    "0000000000000000000000000000000000000000000000000000000000001a8c";
const GENESIS_MAINNET_SOLUTION_HEX: &str = "002794c207f5942df0da515d0f29303a67b87eef343c2df654e3e00a052915289ef3f7842e6da933b2da247cebdee4ea3aabf3bdc33f02c5082633e3bdefc1a9316df787ecaf95a2337c6648e557a73a06fc8dee01479b1b09e350f9c9e2b61bea3736febb24f9f8692552d1a23863f6af2e38926df57e442dbbb69a3719104a70ad2415066ee46355a92a4b980d729e189c1311f4dc99a8cc191f2ae5634f34bfa97a291396d6f001244b9986c92c692986453ea26763767cafbfaeb372aafed3cb5cf5c1ab3f57c4445c85ef68921d568722206b19c1e797d7ce5ba3de50246456ae03fa150b23895e750273ca81cf0754ff4d38546e243bd182f210ae50f627d671b8e46775ed405cb5f2cfa49d5bbc1ed98604c78a5a4b752b72b780434641fbca11cf89183a04a21cc779079ad6f36bae57ca21519672a89e2e335dbc8ce89e85859959f5f4d1bb734abe3aecaa005b0b01020a869d631b01abb168d1b248dfbe3b6d1ad2ffb1fbdc8044e65bf579c3d948c21480dcf3800508ead900065afedae7c072fe5ea5c0a16c7ae78d36ddee0f40b5a6c1c365f66ba0c631ee99e8b9bee301f042f77cd92d6ae3f8937e1a41a38d864fb790121ecaf2d368967a34ca9183f5e7ae193dfb11f11a7931074aefcadac01dcb50b6978dd2cac69df89a656a399bcaade7cfb184b9ca884df3d63a3b8bca1c706602eb8dd2d1432fc79ee7425e35fd8f709d55ef1bab2f2bbe516711cf031ab6f4eee543a67193c81ef2b226d8e6d0d3a222d31811a326954a0a464a2a59ed9751d6f2dcd15da8ffe35fb5b441736c49dd5d75902a067f4c789ecc6e64671da0b67e88cec07f696b1c9828f3859266ca836a76eef5169c351cf1d32d33c918092eeed5f044970171504303629aefc51e63b6d7972b27e7b659e2d7c79f1ff5a6506833e315055f80ed00b42986db8cac0ea48e92ad8d5e3bc555b077f3381bfb53bfa7356195b67baa12cb7f0b0759285f8c9419d98ed33da746c9f6b2d50e0b74ea6311819bc2791bbe3e52ec536b78b80741ec41ae259273b7d3c4050f0bef51330e2ea793210559037ed3a98687ac3c13336f49cdc4a5ea77a40214eb4febbba9fb5e71410715cdb1aa238647a5315d91e97d4bfbc722f69b17332629f7f514cb79369c6132d8aff821e2cad7fd02b002b77eba3fc90f4cf91dd5ef7478acc6f0121966d7139abb672c14313ce69032c897e829417ba8f4c01b0f197144988995fbfb3b63231657798190e57f5a8a0f8643134752c9daf50fd4ab073288817fb1ede7de14007927e61c277b75e2d47294e8e8ae952b9f7a6a3471f4ba859c93852ba3d3e6cb47384d2d613e35641a1ff4d2b916ca8badb0c1c8d8f4629676e23953693b8e9b661b534e2cd34ea832b075c1f21333d1ceda02be8598ac435924d2d2b0d1fd9972f5386d92713e45e00cdc5d321817c7f9d4d966cc1eb5994f7d555107aadbbeb4d2dd24c5965b022dde997f3c5a7f17601b25623dd80836c67c7422e1b2c7a71553fc1d12df0742d986ab085298956c80f75035515922193f5d521db8ae57c05e5b1b801f93e25f5fffad38bb10fd781ab04a6b0a29547db513f3066b55459e061df5279831d9aeaa3b138a03f2a003c92c544e8972969476820419d312028e7c55cfa173fc0bfe414d3cc6ef85dd48c292595920fda320066be5d4eb69e327e37a14d408dddd3d06117abdbcbc36804a3c1fea73a5d4d3dc5c701ed7cf6716179eb94687ec6c73ca0d2c5190a10581566d9d9111152740c46955629a6974de7d0beb05efc3ab91e4fe735081b118cdef4510486e0c370f06ebf6158163d6e1b61280d8f4658618c9e4b9757636c6cc6761a1088f71b57392e9f85e89027a779f6c";
const GENESIS_MAINNET_BITS: u32 = 0x1f07ffff;
const GENESIS_TESTNET_NONCE_HEX: &str =
    "000000000000000000000000000000000000000000000000000000000000021c";
const GENESIS_TESTNET_SOLUTION_HEX: &str = "00069ae382cf568d3f3ba00d15f9d09c8977cd37d90d2c4d612e053e4cdfd4d226db220e51495bfb00d1019180b34c25091fbee2a08e4f08c974a4356760690b00d8da0c8baa3b6902130202e60391a16a5fa1ea08d6d0b63a60ec91dd0790cb432261483fe7fbe9d80d6a07af5599cc6d0b717780184fc0523e5ada8c07134262b9676c0269709501d4403c621cb9a15f55602b400e3fc093034f84ec583f25e6f16a111372ab4f031d6d12270259d7066520f71e63893e8dcedd8db2255272add167e4cd4a0045a6815a16818f9efb075106090b8e47d089dd7d50c838ea4b22caca1fdb866e485f0248c763faada47f8555b8cdb1222e45f2f0a10e3f3dffcb9733090bf2e58eb8f11399ffd7fc58302db98d5d978dac49b88f849ad4af4972b37d3cf2ca1797c28af99b3addc356c460ba6eb161d3304eeef863237c61006b486df070bb29026895172ae79bd9f3018637fe01dbc18d3829a2ed211a7218fcd8f4def308c3a8bd60cb999565f253435f1af115d1d473750c0233fda7aaeff783b8265083a9c0369852a459fe2c093dec6929cfc31cea57a3579fed30add42cfc02260700796ea2d3054dc04020a50c5a8079863b15f68c0e0354bb0aa8f1dd48fec84923d02f1a300d3ec598071a9f0584d918e36ec892450abdfe7d41acfe870624de69f988db06f7790897459c7d9899f290b60f2102a1df05bca84a7f54e746d274625f3322ae5a3eaa02b4565a125c948cf8682396e72494995793bf9379196014fec46c4c3769861808ed6b3fd2b4e57cadb92a7c81fc7fd630c4bae2549aa6efdc02df0f5e1ff20a834d35372301334b214229e872f8ac9415d57d1a325ac539a4a62eb1c685c6478867cf3ea0f999768a0d66fc9e36a35a2f1f768481613da1a99a17739fab0dd2ffe73f58f95ef1a6c2495167b485207dabe48001a200b4a371cf1df817f0b1fb6208d0d77b38d5cf170d83a6b7633a4fb605f44665a314ab5de8dc0ace1091611148705b3fe81e945857291daeb3657c98602cda23a350ed209ba19b6312fdefe765f3de7a16031580eba06145f64bfdf284dca4713335e9735031c71cf36da5f1145c8ed6e69352a7d763be253bd5fc7e1e45660e8d4f2beb98377268bc6303f5de2dd6ce1a35652b7090a8be51d43ef5c779376de1cbabf4758b064259d545524781801e18d005dd2a1ea4d27e1eaf27578c6a5acdf4a27d226293ae7c49d645c07adc8b0dfb0c35e519a6d95e9bb3f4a8bbbc72551e5ab9191d552104620b954523376637077c2e32aa42dec58b07ad0d91e4b93651d74b220070d22171e1b116dda1428082cb54122c27276f283260e1249ed483f97d053a0ad3abc6a032d7b8a5672ad7ec2232010655136e6e1507cbd9fa4a27ec674724a8cf4bdae91e3e34080291899bbb53c209bb3936a9c2d9194de89179396803cdf6bcb5cf9bbaf95b56c613d161c21ff1defe0f056f27e953891fd310aa6760d6f5a5edef8011d8780de5c681261331aed69ee2eccd3bb413cdf55f2e500686b231cbaf451fecdc1327e14bde0973fb4cbd8835b7c31a1a1aaf47eecbb57849ad3eb960cdbd5cdb0e4c53a8d7f10459cbc572faab1ffbd8ca9d0919e0113099339910e897e21fd390f450c3b13b5d198d7306927f258a0297c50daa10a4f29aed6a184df29c0a32a666744bef2c358401350cfb54797a02a35afeba0bfefa865890dded2694d88ad86a5b327662bd7b932c6ce97a7f300bfd8b544316696a4f2e6c197ddf9d0e9b008e3f85427fd6b661970e4177c947fbb6d43324a4f47c26983b55ea90d3bffcbc87c15cab5ba2751314819e7eb21a29b9b915cce6f7cf01ff05936317161b9dae29637d89cb88b55ac74348878b017e7942";
const GENESIS_TESTNET_BITS: u32 = 0x2007ffff;
const GENESIS_REGTEST_NONCE_HEX: &str =
    "0000000000000000000000000000000000000000000000000000000000000016";
const GENESIS_REGTEST_SOLUTION_HEX: &str =
    "02853a9dd062e2356909a0d2b9f0e4873dbf092edd3f00eea317e21222d1f2c414b926ee";
const GENESIS_REGTEST_BITS: u32 = 0x200f0f0f;

fn log_block_requests() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("FLUXD_LOG_BLOCK_REQUESTS").is_some())
}

fn maybe_log_block_request(count: usize) {
    if log_block_requests() {
        log_debug!("Requesting {count} block(s)");
    }
}

#[derive(Clone, Copy, Debug)]
enum Backend {
    Memory,
    Fjall,
}

impl Backend {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "memory" => Some(Self::Memory),
            "fjall" => Some(Self::Fjall),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunProfile {
    Low,
    Default,
    High,
}

impl RunProfile {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" | "low-ram" | "lowram" | "minimal" => Some(Self::Low),
            "default" | "balanced" | "normal" => Some(Self::Default),
            "high" | "fast" | "performance" => Some(Self::High),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low-ram",
            Self::Default => "balanced",
            Self::High => "fast",
        }
    }

    pub(crate) fn select_auto(host_ram_mb: Option<u64>, node_mode: NodeMode) -> Self {
        if node_mode == NodeMode::Lite {
            return Self::Low;
        }
        match host_ram_mb {
            Some(ram) if ram <= 4_096 => Self::Low,
            Some(ram) if ram >= 16_384 => Self::High,
            _ => Self::Default,
        }
    }
}

/// Detects total system RAM in MiB from `/proc/meminfo` on Linux.
pub(crate) fn detect_host_ram_mb() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib / 1024);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NodeMode {
    Full,
    Lite,
}

impl NodeMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "lite" => Some(Self::Lite),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Lite => "lite",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SnapshotAction {
    Export(PathBuf),
    Import(PathBuf),
    Serve,
}

struct Config {
    backend: Backend,
    data_dir: PathBuf,
    #[cfg(feature = "operator")]
    conf_path: PathBuf,
    node_mode: NodeMode,
    profile: RunProfile,
    network: Network,
    regtest_pon: bool,
    params_dir: PathBuf,
    fetch_params: bool,
    no_fetch_params: bool,
    reindex: bool,
    resync: bool,
    reindex_txindex: bool,
    reindex_spentindex: bool,
    reindex_addressindex: bool,
    reindex_timestampindex: bool,
    reindex_blockfilterindex: bool,
    index_tx: bool,
    index_spent: bool,
    index_address: bool,
    index_timestamp: bool,
    block_filter_index: bool,
    db_info: bool,
    db_info_keys: bool,
    db_integrity: bool,
    snapshot_action: Option<SnapshotAction>,
    snapshot_expected_checksum: Option<String>,
    snapshot_background_verify: bool,
    snapshot_allow_unverified: bool,
    assumeutxo_checkpoints: Vec<fluxd_chainstate::assumeutxo::AssumeUtxoCheckpoint>,
    miner_address: Option<String>,
    tx_confirm_target: u32,
    scan_flatfiles: bool,
    scan_supply: bool,
    scan_fluxnodes: bool,
    debug_fluxnode_payee_script: Option<Vec<u8>>,
    debug_fluxnode_payout_height: Option<i32>,
    debug_fluxnode_payee_candidates: Option<DebugFluxnodePayeeCandidates>,
    check_script: bool,
    assume_valid_checkpoints: bool,
    log_level: logging::Level,
    log_format: logging::Format,
    log_timestamps: bool,
    p2p_listen: bool,
    p2p_addr: Option<SocketAddr>,
    v2_transport: bool,
    v2_only: bool,
    tor: bool,
    tor_listen: bool,
    tor_control: Option<SocketAddr>,
    allow_remote_tor_control: bool,
    tor_allow_null_auth: bool,
    tor_password: Option<zeroize::Zeroizing<String>>,
    tor_password_file: Option<PathBuf>,
    tor_password_from_argv: bool,
    tor_cookie: Option<PathBuf>,
    allow_non_loopback_in_tor: bool,
    proxy: Option<SocketAddr>,
    external_ip: Option<IpAddr>,
    rpc_addr: Option<SocketAddr>,
    rpc_user: Option<String>,
    rpc_pass: Option<String>,
    rpc_cookie_file: Option<PathBuf>,
    rpc_info_file: Option<PathBuf>,
    export_dir: Option<PathBuf>,
    rpc_allow_ips: Vec<String>,
    getdata_batch: usize,
    block_peers: usize,
    header_peers: usize,
    header_lead: i32,
    header_peer_addrs: Vec<String>,
    addnode_nodes: Vec<String>,
    max_connections: usize,
    tx_peers: usize,
    inflight_per_peer: usize,
    require_standard: bool,
    min_relay_fee_per_kb: i64,
    limit_free_relay_kb_per_minute: u64,
    mempool_max_bytes: usize,
    mempool_persist_interval_secs: u64,
    fee_estimates_persist_interval_secs: u64,
    status_interval_secs: u64,
    tui: bool,
    #[cfg(feature = "operator")]
    tui_auto_attach: bool,
    tui_start_in_setup: bool,
    #[cfg(feature = "operator")]
    tui_privacy: bool,
    dashboard_addr: Option<SocketAddr>,
    electrum_addr: Option<SocketAddr>,
    esplora_addr: Option<SocketAddr>,
    esplora_enabled: bool,
    db_cache_bytes: Option<u64>,
    db_write_buffer_bytes: Option<u64>,
    db_journal_bytes: Option<u64>,
    db_memtable_bytes: Option<u32>,
    db_flush_workers: Option<usize>,
    db_compaction_workers: Option<usize>,
    db_fsync_ms: Option<u16>,
    utxo_cache_entries: usize,
    header_verify_workers: usize,
    verify_workers: usize,
    verify_queue: usize,
    shielded_workers: usize,
    ibd_batch_mb: u64,
    zmq: zmq::ZmqConfig,
    active_fluxnode: active_fluxnode::ActiveFluxnodeConfig,
    #[cfg(feature = "operator")]
    watchtower_targets: Vec<watchtower::WatchTarget>,
    #[cfg(feature = "operator")]
    watchtower_webhook: Option<watchtower::WebhookConfig>,
    #[cfg(feature = "operator")]
    watchtower_confirm_warn_blocks: u32,
    #[cfg(feature = "operator")]
    ssp_relay_url: String,
    #[cfg(feature = "operator")]
    ssp_relay_server: Option<SocketAddr>,
    #[cfg(feature = "operator")]
    fusion_api_url: String,
}

static ZMQ_PUBLISHER: std::sync::OnceLock<Arc<zmq::ZmqPublisher>> = std::sync::OnceLock::new();
static ACTIVE_FLUXNODE: std::sync::OnceLock<Arc<active_fluxnode::ActiveFluxnodeIdentity>> =
    std::sync::OnceLock::new();
#[cfg(feature = "operator")]
static WATCHTOWER: std::sync::OnceLock<Arc<watchtower::WatchtowerEngine>> =
    std::sync::OnceLock::new();
#[cfg(feature = "operator")]
static SSP_RELAY_URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
#[cfg(feature = "operator")]
static SSP_RELAY_SERVER_ADDR: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
#[cfg(feature = "operator")]
static FUSION_API_URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static P2P_PROXY: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
static P2P_PROXY_IS_TOR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LOCAL_ONION: Mutex<Option<&'static tor_control::LocalOnionEndpoint>> = Mutex::new(None);
static DASHBOARD_ADDR: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
static ELECTRUM_ADDR: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
static ESPLORA_ADDR: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
static ESPLORA_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ONION_ADDR_BOOK: std::sync::OnceLock<Arc<tor_control::OnionAddrBook>> =
    std::sync::OnceLock::new();
static ONION_ADDNODES: std::sync::OnceLock<Mutex<Vec<(String, u16)>>> = std::sync::OnceLock::new();
static EXTERNAL_IP_TRACKER: std::sync::OnceLock<Mutex<ExternalIpTracker>> =
    std::sync::OnceLock::new();
static BLOCK_NOTIFY: std::sync::OnceLock<Arc<Notify>> = std::sync::OnceLock::new();
static BLOCK_ANNOUNCE: std::sync::OnceLock<broadcast::Sender<Hash256>> = std::sync::OnceLock::new();
static ASSUMEUTXO_CHECKPOINTS: std::sync::OnceLock<
    Vec<fluxd_chainstate::assumeutxo::AssumeUtxoCheckpoint>,
> = std::sync::OnceLock::new();
static ASSUMEUTXO_ACTIVATE_NOTIFY: std::sync::OnceLock<Arc<Notify>> = std::sync::OnceLock::new();

#[cfg(feature = "operator")]
pub(crate) fn configured_assumeutxo_checkpoints(
) -> &'static [fluxd_chainstate::assumeutxo::AssumeUtxoCheckpoint] {
    ASSUMEUTXO_CHECKPOINTS
        .get()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[cfg(feature = "operator")]
pub(crate) fn notify_assumeutxo_activated() {
    if let Some(notify) = ASSUMEUTXO_ACTIVATE_NOTIFY.get() {
        notify.notify_one();
    }
}

const EXTERNAL_IP_QUORUM: usize = 3;
const EXTERNAL_IP_VOTE_TTL_SECS: u64 = 24 * 60 * 60;
const MAX_EXTERNAL_IP_VOTERS: usize = 256;

fn peer_netgroup_key(ip: IpAddr) -> u64 {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            (1u64 << 32) | ((u64::from(o[0]) << 8) | u64::from(o[1]))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            (2u64 << 32) | ((u64::from(s[0]) << 16) | u64::from(s[1]))
        }
    }
}

#[derive(Debug, Default)]
struct ExternalIpTracker {
    listen_port: Option<u16>,
    explicit_ip: Option<IpAddr>,
    /// One live vote per peer IP: `peer_ip -> (observed_local_ip, observed_at)`.
    peer_votes: HashMap<IpAddr, (IpAddr, Instant)>,
    learned_ip: Option<IpAddr>,
}

impl ExternalIpTracker {
    fn new(listen_port: Option<u16>, explicit_ip: Option<IpAddr>) -> Self {
        Self {
            listen_port,
            explicit_ip: explicit_ip.filter(|ip| p2p::is_globally_routable_ip(*ip)),
            peer_votes: HashMap::new(),
            learned_ip: None,
        }
    }

    fn record_observation(&mut self, peer_ip: IpAddr, observed_local_ip: IpAddr) {
        if self.explicit_ip.is_some()
            || self.listen_port.is_none()
            || !p2p::is_globally_routable_ip(observed_local_ip)
        {
            return;
        }
        let now = Instant::now();
        let ttl = Duration::from_secs(EXTERNAL_IP_VOTE_TTL_SECS);
        self.peer_votes
            .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < ttl);
        if !self.peer_votes.contains_key(&peer_ip)
            && self.peer_votes.len() >= MAX_EXTERNAL_IP_VOTERS
        {
            if let Some(oldest_peer) = self
                .peer_votes
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(p, _)| *p)
            {
                self.peer_votes.remove(&oldest_peer);
            }
        }
        self.peer_votes.insert(peer_ip, (observed_local_ip, now));

        // Count distinct peer netgroups (/16 for IPv4, /32 for IPv6) supporting each candidate.
        let mut candidate_groups: HashMap<IpAddr, HashSet<u64>> = HashMap::new();
        for (&voter_ip, &(cand_ip, _)) in &self.peer_votes {
            candidate_groups
                .entry(cand_ip)
                .or_default()
                .insert(peer_netgroup_key(voter_ip));
        }

        // Deterministic selection: require quorum of distinct netgroups; on ties keep current IP.
        let mut best: Option<(IpAddr, usize)> = None;
        for (cand_ip, groups) in candidate_groups {
            let count = groups.len();
            if count < EXTERNAL_IP_QUORUM {
                continue;
            }
            best = match best {
                None => Some((cand_ip, count)),
                Some((cur_ip, cur_count)) => {
                    if count > cur_count {
                        Some((cand_ip, count))
                    } else if count == cur_count {
                        if self.learned_ip == Some(cand_ip) {
                            Some((cand_ip, count))
                        } else if self.learned_ip == Some(cur_ip) {
                            Some((cur_ip, cur_count))
                        } else if cand_ip < cur_ip {
                            Some((cand_ip, count))
                        } else {
                            Some((cur_ip, cur_count))
                        }
                    } else {
                        Some((cur_ip, cur_count))
                    }
                }
            };
        }
        self.learned_ip = best.map(|(ip, _)| ip);
    }

    fn advertisable_addr(&self) -> Option<SocketAddr> {
        let port = self.listen_port?;
        let ip = self.explicit_ip.or(self.learned_ip)?;
        Some(SocketAddr::new(ip, port))
    }
}

pub(crate) fn configured_p2p_proxy() -> Option<SocketAddr> {
    P2P_PROXY.get().copied()
}

pub(crate) fn configured_p2p_proxy_is_tor() -> bool {
    P2P_PROXY_IS_TOR.load(AtomicOrdering::Acquire)
}

pub(crate) fn update_configured_local_onion(endpoint: tor_control::LocalOnionEndpoint) {
    let mut guard = LOCAL_ONION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_some_and(|existing| existing == &endpoint) {
        return;
    }
    let leaked: &'static tor_control::LocalOnionEndpoint = Box::leak(Box::new(endpoint));
    *guard = Some(leaked);
}

pub(crate) fn configured_local_onion() -> Option<String> {
    configured_local_onion_endpoint().map(|ep| ep.display_addr())
}

pub(crate) fn configured_dashboard_addr() -> Option<SocketAddr> {
    DASHBOARD_ADDR.get().copied()
}

pub(crate) fn configured_electrum_addr() -> Option<SocketAddr> {
    ELECTRUM_ADDR.get().copied()
}

pub(crate) fn configured_esplora_addr() -> Option<SocketAddr> {
    ESPLORA_ADDR.get().copied()
}

pub(crate) fn configured_esplora_enabled() -> bool {
    ESPLORA_ENABLED.load(AtomicOrdering::Relaxed)
}

pub(crate) fn configured_local_onion_endpoint() -> Option<&'static tor_control::LocalOnionEndpoint>
{
    *LOCAL_ONION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn global_onion_addr_book() -> Option<&'static Arc<tor_control::OnionAddrBook>> {
    ONION_ADDR_BOOK.get()
}

pub(crate) fn register_onion_addnode(host: String, port: u16) {
    let lock = ONION_ADDNODES.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut list) = lock.lock() {
        if !list.iter().any(|(h, p)| h == &host && *p == port) {
            list.push((host, port));
        }
    }
}

#[cfg(feature = "operator")]
pub(crate) fn unregister_onion_addnode(host: &str, port: u16) {
    if let Some(lock) = ONION_ADDNODES.get() {
        if let Ok(mut list) = lock.lock() {
            list.retain(|(h, p)| !(h == host && *p == port));
        }
    }
}

fn onion_addnodes_snapshot() -> Vec<(String, u16)> {
    ONION_ADDNODES
        .get()
        .and_then(|lock| lock.lock().ok())
        .map(|list| list.clone())
        .unwrap_or_default()
}

pub(crate) fn advertised_external_addr() -> Option<SocketAddr> {
    // Hard privacy invariant: never advertise a clearnet IP when Tor/SOCKS5 proxy is active.
    if configured_p2p_proxy().is_some() {
        return None;
    }
    EXTERNAL_IP_TRACKER
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|t| t.advertisable_addr())
}

fn record_observed_external_ip(peer_ip: IpAddr, observed_local_ip: IpAddr) {
    if configured_p2p_proxy().is_some() {
        return;
    }
    if let Some(tracker) = EXTERNAL_IP_TRACKER.get() {
        if let Ok(mut guard) = tracker.lock() {
            let before = guard.advertisable_addr();
            guard.record_observation(peer_ip, observed_local_ip);
            let after = guard.advertisable_addr();
            if before != after {
                if let Some(ext) = after {
                    log_info!(
                        "Updated external P2P endpoint to {ext} via peer netgroup consensus ({} distinct netgroups); self-advertising to peers",
                        EXTERNAL_IP_QUORUM
                    );
                }
            }
        }
    }
}

#[cfg(feature = "operator")]
pub(crate) fn configured_ssp_relay_url() -> String {
    SSP_RELAY_URL
        .get()
        .cloned()
        .unwrap_or_else(|| ssp::DEFAULT_SSP_RELAY_URL.to_string())
}

#[cfg(feature = "operator")]
pub(crate) fn configured_fusion_api_url() -> String {
    FUSION_API_URL
        .get()
        .cloned()
        .unwrap_or_else(|| fusion::DEFAULT_FUSION_API_URL.to_string())
}

#[cfg(feature = "operator")]
pub(crate) fn built_in_ssp_relay_addr() -> Option<SocketAddr> {
    SSP_RELAY_SERVER_ADDR.get().copied()
}

#[cfg(feature = "operator")]
pub(crate) fn built_in_ssp_relay_client_url() -> Option<String> {
    built_in_ssp_relay_addr().map(|addr| {
        let port = addr.port();
        if addr.ip().is_unspecified() {
            match addr.ip() {
                IpAddr::V4(_) => format!("http://127.0.0.1:{port}"),
                IpAddr::V6(_) => format!("http://[::1]:{port}"),
            }
        } else {
            format!("http://{addr}")
        }
    })
}

pub(crate) fn zmq_publisher() -> Option<&'static Arc<zmq::ZmqPublisher>> {
    ZMQ_PUBLISHER.get()
}

pub(crate) fn active_fluxnode() -> Option<&'static Arc<active_fluxnode::ActiveFluxnodeIdentity>> {
    ACTIVE_FLUXNODE.get()
}

#[allow(dead_code)]
#[cfg(feature = "operator")]
pub(crate) fn watchtower_engine() -> Option<&'static Arc<watchtower::WatchtowerEngine>> {
    WATCHTOWER.get()
}

pub(crate) fn notify_new_block() {
    if let Some(notify) = BLOCK_NOTIFY.get() {
        notify.notify_waiters();
    }
}

pub(crate) fn announce_new_block(hash: Hash256) {
    if let Some(tx) = BLOCK_ANNOUNCE.get() {
        let _ = tx.send(hash);
    }
}

fn announce_near_tip<S: KeyValueStore>(chainstate: &ChainState<S>, hash: Hash256, height: i32) {
    if chainstate
        .best_header()
        .ok()
        .flatten()
        .is_some_and(|header| header.height.saturating_sub(height) <= 2)
    {
        announce_new_block(hash);
    }
}

enum CliAction {
    Run(Config),
    #[cfg(feature = "operator")]
    TuiAttach {
        endpoint: String,
        data_dir: PathBuf,
        network: Network,
        proxy: Option<SocketAddr>,
        tui_privacy: bool,
    },
    #[cfg(feature = "operator")]
    Simple(cli::SimpleCommand),
    SnapshotInspect(PathBuf),
    PrintHelp,
    PrintAdvancedHelp,
    PrintVersion,
}

#[derive(Clone, Copy, Debug)]
struct DebugFluxnodePayeeCandidates {
    tier: u8,
    height: i32,
    limit: usize,
}

#[derive(Clone)]
struct PeerContext {
    net_totals: Arc<NetTotals>,
    registry: Arc<PeerRegistry>,
    manual_loopback: Arc<[SocketAddr]>,
    kind: PeerKind,
}

#[derive(Clone, Copy, Debug)]
struct VerifySettings {
    verify_workers: usize,
    verify_queue: usize,
    shielded_workers: usize,
    ibd_batch_bytes: usize,
}

impl VerifySettings {
    fn tx_schedule(&self, batch_len: usize) -> TxSchedule {
        // Keep Rayon available to the connecting thread during bulk verification.
        // Small near-tip batches and single-worker pools can still split a block.
        if self.verify_workers > 1 && batch_len >= IBD_BATCH_MIN_BLOCKS {
            TxSchedule::Sequential
        } else {
            TxSchedule::Auto
        }
    }
}

const HEADER_DOWNLOAD_PENDING_CAP: usize = 8_192;
const HEADER_DOWNLOAD_PENDING_KEEP_MARGIN: i32 = 512;

struct HeaderDownloadState {
    rewind_generation: u64,
    tip_hash: Hash256,
    tip_height: i32,
    pending: HashMap<Hash256, HeaderEntry>,
    cache: HeaderValidationCache,
    /// Pre-checkpoint compact headers held provisionally in memory until the
    /// contiguous chain reaches and matches a hardcoded consensus checkpoint.
    provisional_compact: Vec<CompactBlockHeader>,
    /// Number of unanchored non-genesis PoW compact headers currently buffered.
    provisional_unanchored_pow: usize,
}

fn max_checkpoint_span(consensus: &fluxd_consensus::ConsensusParams) -> usize {
    let mut heights: Vec<i32> = consensus.checkpoints.iter().map(|cp| cp.height).collect();
    heights.sort_unstable();
    heights
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]).max(0) as usize)
        .max()
        .unwrap_or(0)
        .max(1)
}

impl HeaderDownloadState {
    fn new<S: KeyValueStore>(
        chainstate: &ChainState<S>,
        params: &ChainParams,
    ) -> Result<Self, String> {
        // Sample before reading the tip. A concurrent rewind must either
        // be reflected in that read or invalidate this cursor on the next turn.
        let rewind_generation = chainstate.header_rewind_generation();
        let tip = chainstate.best_header().map_err(|err| err.to_string())?;
        let (tip_hash, tip_height) = if let Some(tip) = tip {
            (tip.hash, tip.height)
        } else {
            (params.consensus.hash_genesis_block, 0)
        };
        Ok(Self {
            rewind_generation,
            tip_hash,
            tip_height,
            pending: HashMap::new(),
            cache: HeaderValidationCache::default(),
            provisional_compact: Vec::new(),
            provisional_unanchored_pow: 0,
        })
    }

    fn has_provisional_compact(&self) -> bool {
        !self.provisional_compact.is_empty()
    }

    fn reset<S: KeyValueStore>(
        &mut self,
        chainstate: &ChainState<S>,
        params: &ChainParams,
    ) -> Result<(), String> {
        let next = HeaderDownloadState::new(chainstate, params)?;
        self.rewind_generation = next.rewind_generation;
        self.tip_hash = next.tip_hash;
        self.tip_height = next.tip_height;
        self.pending.clear();
        self.cache = HeaderValidationCache::default();
        self.provisional_compact.clear();
        self.provisional_unanchored_pow = 0;
        Ok(())
    }

    fn reset_if_rewound<S: KeyValueStore>(
        &mut self,
        chainstate: &ChainState<S>,
        params: &ChainParams,
    ) -> Result<bool, String> {
        if self.rewind_generation == chainstate.header_rewind_generation() {
            return Ok(false);
        }
        self.reset(chainstate, params)?;
        Ok(true)
    }

    fn has_room<S: KeyValueStore>(
        &self,
        chainstate: &ChainState<S>,
        lead: i32,
    ) -> Result<bool, String> {
        if self.rewind_generation != chainstate.header_rewind_generation() {
            return Ok(true);
        }
        let height = chainstate
            .best_block()
            .map_err(|err| err.to_string())?
            .map_or(-1, |tip| tip.height);
        Ok(self.tip_height.saturating_sub(height) < lead)
    }

    /// Holds pre-checkpoint compact PoW headers provisionally in memory until
    /// the contiguous chain reaches and matches a hardcoded checkpoint hash.
    /// Returns a commit-ready `HeaderBatch::Compact` only for checkpoint-anchored
    /// segments (and post-anchor genesis/PoN headers).
    fn stage_compact_batch(
        &mut self,
        compact: Vec<CompactBlockHeader>,
        validated: &[(Hash256, HeaderEntry)],
        consensus: &fluxd_consensus::ConsensusParams,
    ) -> Result<Option<HeaderBatch>, &'static str> {
        if compact.len() != validated.len() {
            return Err("compact header validation length mismatch");
        }
        let max_buf = max_checkpoint_span(consensus).saturating_add(2_048);
        let mut ready: Vec<CompactBlockHeader> = Vec::new();
        for (hdr, (hash, entry)) in compact.into_iter().zip(validated.iter()) {
            let is_checkpoint = consensus
                .checkpoints
                .iter()
                .any(|cp| cp.height == entry.height && cp.hash == *hash);
            if !hdr.header.is_pon() && entry.height > 0 {
                if !consensus
                    .checkpoints
                    .iter()
                    .any(|cp| cp.height >= entry.height)
                {
                    return Err("no upcoming checkpoint for compact headers");
                }
                self.provisional_compact.push(hdr);
                self.provisional_unanchored_pow = self.provisional_unanchored_pow.saturating_add(1);
                if is_checkpoint {
                    self.provisional_unanchored_pow = 0;
                    ready.append(&mut self.provisional_compact);
                }
            } else if self.provisional_unanchored_pow > 0 {
                self.provisional_compact.push(hdr);
                if is_checkpoint {
                    self.provisional_unanchored_pow = 0;
                    ready.append(&mut self.provisional_compact);
                }
            } else {
                ready.push(hdr);
            }
            if self.provisional_compact.len() > max_buf {
                return Err("provisional compact header buffer exceeded checkpoint span");
            }
        }
        Ok((!ready.is_empty()).then_some(HeaderBatch::Compact(ready)))
    }

    /// Prunes already-committed entries from `pending` so headers-first sync over
    /// millions of headers uses <1 MiB RAM instead of growing unboundedly.
    fn prune_committed(&mut self, committed_height: i32) {
        if self.has_provisional_compact() || self.pending.len() <= HEADER_DOWNLOAD_PENDING_CAP {
            return;
        }
        let cutoff = committed_height.saturating_sub(HEADER_DOWNLOAD_PENDING_KEEP_MARGIN);
        if cutoff <= 0 {
            return;
        }
        let tip_hash = self.tip_hash;
        self.pending
            .retain(|hash, entry| *hash == tip_hash || entry.height >= cutoff);
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct AddrBookEntry {
    last_seen: u64,
    last_success: u64,
    last_failure: u64,
    last_attempt: u64,
    successes: u32,
    failures: u32,
    #[serde(default)]
    last_failure_epoch: u64,
    last_height: i32,
    last_version: i32,
    #[serde(default)]
    last_services: u64,
    #[serde(default)]
    last_rtt_ms: u32,
}

#[derive(Default)]
struct AddrBook {
    entries: Mutex<HashMap<SocketAddr, AddrBookEntry>>,
    revision: AtomicU64,
    success_epoch: AtomicU64,
}

impl AddrBook {
    fn revision(&self) -> u64 {
        self.revision.load(AtomicOrdering::Relaxed)
    }

    fn record_attempt(&self, addr: SocketAddr) {
        if addr.port() == 0 || !p2p::is_globally_routable_ip(addr.ip()) {
            return;
        }
        let now = unix_now_secs();
        if let Ok(mut book) = self.entries.lock() {
            if let Some(entry) = book.get_mut(&addr) {
                entry.last_attempt = now;
            } else if book.len() < ADDR_BOOK_MAX {
                book.insert(
                    addr,
                    AddrBookEntry {
                        last_attempt: now,
                        ..Default::default()
                    },
                );
            }
        }
    }

    fn record_success(&self, addr: SocketAddr, peer: &Peer) {
        self.record_success_with_meta(
            addr,
            peer.remote_height(),
            peer.remote_version(),
            peer.remote_services(),
            peer.handshake_rtt_ms(),
        );
    }

    #[cfg(test)]
    fn record_success_raw(&self, addr: SocketAddr, remote_height: i32, remote_version: i32) {
        self.record_success_with_meta(addr, remote_height, remote_version, NODE_NETWORK, 0);
    }

    fn record_success_with_meta(
        &self,
        addr: SocketAddr,
        remote_height: i32,
        remote_version: i32,
        remote_services: u64,
        rtt_ms: u32,
    ) {
        if addr.port() == 0 || !p2p::is_globally_routable_ip(addr.ip()) {
            return;
        }
        let now = unix_now_secs();
        let epoch = self.success_epoch.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        if let Ok(mut book) = self.entries.lock() {
            if !book.contains_key(&addr) && book.len() >= ADDR_BOOK_MAX {
                let _ = prune_addr_book_to(&mut book, now, ADDR_BOOK_MAX.saturating_sub(1), false);
            }
            let entry = book.entry(addr).or_default();
            entry.last_seen = now;
            entry.last_success = now;
            entry.successes = entry.successes.saturating_add(1);
            entry.failures = 0;
            entry.last_failure_epoch = epoch;
            entry.last_height = remote_height;
            entry.last_version = remote_version;
            if remote_services != 0 {
                entry.last_services = remote_services;
            }
            if rtt_ms > 0 {
                entry.last_rtt_ms = if entry.last_rtt_ms == 0 {
                    rtt_ms
                } else {
                    ((u64::from(entry.last_rtt_ms) * 7 + u64::from(rtt_ms) * 3) / 10) as u32
                };
            }
            self.revision.fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    fn record_failure(&self, addr: SocketAddr) {
        if addr.port() == 0 || !p2p::is_globally_routable_ip(addr.ip()) {
            return;
        }
        let now = unix_now_secs();
        let current_epoch = self.success_epoch.load(AtomicOrdering::Relaxed);
        if let Ok(mut book) = self.entries.lock() {
            // Update-only: never fabricate new address-book entries from failed dials.
            let Some(entry) = book.get_mut(&addr) else {
                return;
            };
            entry.last_seen = now;
            entry.last_failure = now;
            // Smart failure counting (Bitcoin Core PR #11560 / Flux PR #274):
            // only increment failures once per success epoch so a local network
            // blip cannot spiral penalties across all peers in the address book.
            if entry.failures == 0 || entry.last_failure_epoch < current_epoch {
                entry.failures = entry.failures.saturating_add(1);
                entry.last_failure_epoch = current_epoch;
            }
            self.revision.fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    fn insert_anchors(&self, anchors: &[SocketAddr]) -> usize {
        if anchors.is_empty() {
            return 0;
        }
        let now = unix_now_secs();
        let mut inserted = 0;
        if let Ok(mut book) = self.entries.lock() {
            for &addr in anchors {
                if addr.port() == 0 {
                    continue;
                }
                if !book.contains_key(&addr) && book.len() >= ADDR_BOOK_MAX {
                    let _ =
                        prune_addr_book_to(&mut book, now, ADDR_BOOK_MAX.saturating_sub(1), false);
                    if book.len() >= ADDR_BOOK_MAX {
                        break;
                    }
                }
                let entry = book.entry(addr).or_default();
                entry.last_seen = now;
                entry.last_success = now;
                entry.successes = entry.successes.max(1);
                entry.failures = 0;
                entry.last_attempt = 0;
                inserted += 1;
            }
        }
        if inserted > 0 {
            self.revision.fetch_add(1, AtomicOrdering::Relaxed);
        }
        inserted
    }

    fn insert_many(&self, addrs: Vec<SocketAddr>) -> usize {
        self.insert_many_with_services(addrs.into_iter().map(|addr| (addr, 0)).collect())
    }

    fn insert_many_with_services(&self, addrs: Vec<(SocketAddr, u64)>) -> usize {
        const MAX_ADDRS_PER_NETGROUP: usize = 64;
        if addrs.is_empty() {
            return 0;
        }
        let now = unix_now_secs();
        let mut inserted = 0;
        if let Ok(mut book) = self.entries.lock() {
            let mut netgroup_counts: HashMap<u64, usize> = HashMap::new();
            for existing in book.keys() {
                *netgroup_counts
                    .entry(addr_bucket_key(existing))
                    .or_insert(0) += 1;
            }
            let mut pending_new: Vec<(SocketAddr, u64, u64)> = Vec::new();
            let mut seen_new: HashSet<SocketAddr> = HashSet::new();
            for (addr, services) in addrs.into_iter().take(MAX_GOSSIP_ADDRS_PER_BATCH) {
                if addr.port() == 0 || !p2p::is_globally_routable_ip(addr.ip()) {
                    continue;
                }
                if let Some(existing) = book.get_mut(&addr) {
                    // Do not let untrusted gossip refresh `last_seen` on existing entries,
                    // but record advertised service hints if previously unknown.
                    if existing.last_services == 0 && services != 0 {
                        existing.last_services = services;
                    }
                    continue;
                }
                if !seen_new.insert(addr) {
                    continue;
                }
                let group = addr_bucket_key(&addr);
                let group_count = netgroup_counts.get(&group).copied().unwrap_or(0);
                if group_count >= MAX_ADDRS_PER_NETGROUP {
                    continue;
                }
                *netgroup_counts.entry(group).or_insert(0) += 1;
                pending_new.push((addr, services, group));
            }
            if !pending_new.is_empty() {
                if book.len().saturating_add(pending_new.len()) > ADDR_BOOK_MAX {
                    let target_len = ADDR_BOOK_MAX.saturating_sub(pending_new.len());
                    let _ = prune_addr_book_to(&mut book, now, target_len, true);
                }
                let available = ADDR_BOOK_MAX.saturating_sub(book.len());
                for (addr, services, _) in pending_new.into_iter().take(available) {
                    let entry = book.entry(addr).or_default();
                    entry.last_seen = now;
                    if services != 0 {
                        entry.last_services = services;
                    }
                    inserted += 1;
                }
            }
        }
        if inserted > 0 {
            self.revision.fetch_add(1, AtomicOrdering::Relaxed);
        }
        inserted
    }

    fn load_entries(&self, entries: Vec<(SocketAddr, AddrBookEntry)>) -> usize {
        const MAX_ADDRS_PER_NETGROUP: usize = 64;
        if entries.is_empty() {
            return 0;
        }
        let now = unix_now_secs();
        let mut inserted = 0;
        if let Ok(mut book) = self.entries.lock() {
            let mut netgroup_counts: HashMap<u64, usize> = HashMap::new();
            for existing in book.keys() {
                *netgroup_counts
                    .entry(addr_bucket_key(existing))
                    .or_insert(0) += 1;
            }
            let mut pending_new: Vec<(SocketAddr, AddrBookEntry)> = Vec::new();
            let mut seen_new: HashSet<SocketAddr> = HashSet::new();
            for (addr, mut entry) in entries {
                if addr.port() == 0 || !p2p::is_globally_routable_ip(addr.ip()) {
                    continue;
                }
                entry.last_attempt = 0;
                if let Some(existing) = book.get_mut(&addr) {
                    merge_addr_entry(existing, &entry);
                    continue;
                }
                if !seen_new.insert(addr) {
                    continue;
                }
                let group = addr_bucket_key(&addr);
                if netgroup_counts.get(&group).copied().unwrap_or(0) >= MAX_ADDRS_PER_NETGROUP {
                    continue;
                }
                *netgroup_counts.entry(group).or_insert(0) += 1;
                pending_new.push((addr, entry));
            }
            if !pending_new.is_empty() {
                if book.len().saturating_add(pending_new.len()) > ADDR_BOOK_MAX {
                    let target_len = ADDR_BOOK_MAX.saturating_sub(pending_new.len());
                    let _ = prune_addr_book_to(&mut book, now, target_len, true);
                }
                let available = ADDR_BOOK_MAX.saturating_sub(book.len());
                for (addr, entry) in pending_new.into_iter().take(available) {
                    book.insert(addr, entry);
                    inserted += 1;
                }
            }
        }
        self.revision.fetch_add(1, AtomicOrdering::Relaxed);
        inserted
    }

    fn sample(&self, limit: usize) -> Vec<SocketAddr> {
        self.sample_for_height(limit, i32::MIN)
    }

    fn sample_with_services(&self, limit: usize) -> Vec<(SocketAddr, u64)> {
        let addrs = self.sample_for_height(limit, i32::MIN);
        let Ok(book) = self.entries.lock() else {
            return addrs.into_iter().map(|a| (a, NODE_NETWORK)).collect();
        };
        addrs
            .into_iter()
            .map(|addr| {
                let services = book
                    .get(&addr)
                    .map(|e| e.last_services)
                    .filter(|&s| s != 0)
                    .unwrap_or(NODE_NETWORK);
                (addr, services)
            })
            .collect()
    }

    fn sample_for_height(&self, limit: usize, min_height: i32) -> Vec<SocketAddr> {
        if limit == 0 {
            return Vec::new();
        }
        let now = unix_now_secs();
        let book = match self.entries.lock() {
            Ok(book) => book,
            Err(_) => return Vec::new(),
        };
        let mut scored: Vec<(SocketAddr, i64, bool)> = Vec::with_capacity(book.len());
        for (addr, entry) in book.iter() {
            if !p2p::is_globally_routable_ip(addr.ip())
                || !addr_is_eligible(addr, entry, now, min_height)
            {
                continue;
            }
            let score = addr_score(entry, now, min_height);
            let tried = entry.last_success > 0;
            scored.push((*addr, score, tried));
        }

        if scored.is_empty() {
            return Vec::new();
        }

        const BUCKET_KEEP: usize = 8;
        let mut tried_buckets: HashMap<u64, Vec<(SocketAddr, i64)>> = HashMap::new();
        let mut new_buckets: HashMap<u64, Vec<(SocketAddr, i64)>> = HashMap::new();
        for (addr, score, tried) in scored {
            let key = addr_bucket_key(&addr);
            if tried {
                tried_buckets.entry(key).or_default().push((addr, score));
            } else {
                new_buckets.entry(key).or_default().push((addr, score));
            }
        }

        let to_bucket_lists = |mut buckets: HashMap<u64, Vec<(SocketAddr, i64)>>| {
            let mut out = Vec::with_capacity(buckets.len());
            for entries in buckets.values_mut() {
                entries.sort_by_key(|a| a.1);
                if entries.len() > BUCKET_KEEP {
                    let drop = entries.len() - BUCKET_KEEP;
                    entries.drain(0..drop);
                }
                out.push(entries.iter().map(|(addr, _)| *addr).collect::<Vec<_>>());
            }
            out
        };

        let mut tried_lists = to_bucket_lists(tried_buckets);
        let mut new_lists = to_bucket_lists(new_buckets);

        fn take_round_robin_diverse(
            buckets: &mut Vec<Vec<SocketAddr>>,
            count: usize,
            seen_groups: &mut HashSet<u64>,
            strict_unique: bool,
            out: &mut Vec<SocketAddr>,
        ) {
            if count == 0 || buckets.is_empty() {
                return;
            }
            buckets.shuffle(&mut rand::thread_rng());
            let target_len = out.len().saturating_add(count);
            let mut idx = 0usize;
            let mut skipped_all = 0usize;
            while out.len() < target_len && !buckets.is_empty() {
                if idx >= buckets.len() {
                    idx = 0;
                }
                if let Some(last) = buckets[idx].last().copied() {
                    let group = addr_bucket_key(&last);
                    if strict_unique && seen_groups.contains(&group) {
                        skipped_all += 1;
                        if skipped_all >= buckets.len() {
                            break;
                        }
                        idx = idx.saturating_add(1);
                        continue;
                    }
                    skipped_all = 0;
                    buckets[idx].pop();
                    seen_groups.insert(group);
                    out.push(last);
                    idx = idx.saturating_add(1);
                } else {
                    buckets.swap_remove(idx);
                }
            }
        }

        let mut addrs = Vec::with_capacity(limit);
        let mut seen_groups: HashSet<u64> = HashSet::new();
        let tried_target = limit.saturating_mul(3).saturating_div(4);
        // Pass 1: strictly distinct /16 IPv4 and /32 IPv6 netgroups across tried + new (eclipse resistance).
        take_round_robin_diverse(
            &mut tried_lists,
            tried_target,
            &mut seen_groups,
            true,
            &mut addrs,
        );
        let remaining = limit.saturating_sub(addrs.len());
        take_round_robin_diverse(
            &mut new_lists,
            remaining,
            &mut seen_groups,
            true,
            &mut addrs,
        );
        let remaining = limit.saturating_sub(addrs.len());
        take_round_robin_diverse(
            &mut tried_lists,
            remaining,
            &mut seen_groups,
            true,
            &mut addrs,
        );
        // Pass 2: if fewer unique subnets exist than requested `limit`, fill remaining slots round-robin.
        let remaining = limit.saturating_sub(addrs.len());
        take_round_robin_diverse(
            &mut tried_lists,
            remaining,
            &mut seen_groups,
            false,
            &mut addrs,
        );
        let remaining = limit.saturating_sub(addrs.len());
        take_round_robin_diverse(
            &mut new_lists,
            remaining,
            &mut seen_groups,
            false,
            &mut addrs,
        );
        addrs.truncate(limit);
        addrs
    }

    fn len(&self) -> usize {
        match self.entries.lock() {
            Ok(book) => book.len(),
            Err(_) => 0,
        }
    }

    fn has_cmpheaders_peer(&self, min_height: i32) -> bool {
        let now = unix_now_secs();
        match self.entries.lock() {
            Ok(book) => book.iter().any(|(addr, entry)| {
                entry.last_version >= fluxd_consensus::constants::PROTOCOL_VERSION
                    && addr_is_eligible(addr, entry, now, min_height)
            }),
            Err(_) => false,
        }
    }

    fn snapshot(&self) -> Vec<(SocketAddr, AddrBookEntry)> {
        let now = unix_now_secs();
        match self.entries.lock() {
            Ok(mut book) => {
                prune_addr_book(&mut book, now);
                book.iter().map(|(addr, entry)| (*addr, *entry)).collect()
            }
            Err(_) => Vec::new(),
        }
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn addr_is_eligible(addr: &SocketAddr, entry: &AddrBookEntry, now: u64, min_height: i32) -> bool {
    if addr.port() == 0 {
        return false;
    }

    if entry.last_attempt > 0 && now.saturating_sub(entry.last_attempt) < 5 {
        return false;
    }

    if min_height > 0 && entry.last_height > 0 && entry.last_height.saturating_add(100) < min_height
    {
        return false;
    }

    if entry.last_failure > entry.last_success && entry.last_failure > 0 {
        let cooldown = addr_failure_cooldown_secs(entry.failures);
        if now < entry.last_failure.saturating_add(cooldown) {
            return false;
        }
    }

    true
}

fn addr_failure_cooldown_secs(failures: u32) -> u64 {
    let failures = failures.min(10);
    let base = 5u64;
    base.saturating_mul(2u64.saturating_pow(failures)).min(3600)
}

fn addr_score(entry: &AddrBookEntry, now: u64, min_height: i32) -> i64 {
    let mut score: i64 = 0;
    if entry.last_success > 0 {
        let age = now.saturating_sub(entry.last_success);
        if age < 3600 {
            score += 2000;
        } else if age < 86_400 {
            score += 800;
        } else if age < 604_800 {
            score += 200;
        }
    }

    score += i64::from(entry.successes).saturating_mul(15);
    score -= i64::from(entry.failures).saturating_mul(25);

    // Award service/version/height/RTT score bonuses ONLY from verified handshake data
    // (`entry.last_success > 0`) so untrusted gossiped service bits cannot bias peer selection.
    if entry.last_success > 0 {
        if entry.last_height > 0 {
            score += i64::from(entry.last_height / 1000).min(2500);
        }

        if min_height > 0 && entry.last_height > 0 {
            let delta = entry.last_height.saturating_sub(min_height);
            if delta >= -10 {
                score += 300;
            } else if delta >= -100 {
                score += 100;
            } else if delta < -1000 {
                score -= 1000;
            }
        }

        if (entry.last_services & NODE_NETWORK) != 0 {
            score += 350;
        }
        if (entry.last_services & NODE_FLUX_V2) != 0 {
            score += 50;
        }
        if entry.last_version >= fluxd_consensus::constants::PROTOCOL_VERSION {
            score += 400;
        }
        if entry.last_rtt_ms > 0 {
            if entry.last_rtt_ms <= 40 {
                score += 200;
            } else if entry.last_rtt_ms <= 120 {
                score += 100;
            } else if entry.last_rtt_ms >= 400 {
                score -= 150;
            }
        }
    }

    if entry.last_failure > entry.last_success && entry.last_failure > 0 {
        let fail_age = now.saturating_sub(entry.last_failure);
        if fail_age < 600 {
            score -= 500;
        }
    }

    score
}

fn addr_bucket_key(addr: &SocketAddr) -> u64 {
    match addr.ip() {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            let group = u64::from(octets[0]) << 8 | u64::from(octets[1]);
            (1u64 << 62) | group
        }
        IpAddr::V6(ip) => {
            let octets = ip.octets();
            let group = u64::from(u32::from_be_bytes([
                octets[0], octets[1], octets[2], octets[3],
            ]));
            (2u64 << 62) | group
        }
    }
}

fn merge_addr_entry(existing: &mut AddrBookEntry, incoming: &AddrBookEntry) {
    existing.last_seen = existing.last_seen.max(incoming.last_seen);
    existing.last_success = existing.last_success.max(incoming.last_success);
    existing.last_failure = existing.last_failure.max(incoming.last_failure);
    existing.successes = existing.successes.max(incoming.successes);
    existing.failures = existing.failures.max(incoming.failures);
    if incoming.last_height > existing.last_height {
        existing.last_height = incoming.last_height;
        existing.last_version = incoming.last_version;
    } else if incoming.last_height == existing.last_height
        && incoming.last_version > existing.last_version
    {
        existing.last_version = incoming.last_version;
    }
    if incoming.last_services != 0 {
        existing.last_services = incoming.last_services;
    }
    if incoming.last_rtt_ms > 0
        && (existing.last_rtt_ms == 0 || incoming.last_rtt_ms < existing.last_rtt_ms)
    {
        existing.last_rtt_ms = incoming.last_rtt_ms;
    }
}

fn prune_addr_book(book: &mut HashMap<SocketAddr, AddrBookEntry>, now: u64) {
    let _ = prune_addr_book_to(book, now, ADDR_BOOK_MAX, false);
}

fn prune_addr_book_to(
    book: &mut HashMap<SocketAddr, AddrBookEntry>,
    now: u64,
    target_len: usize,
    untried_only: bool,
) -> Vec<SocketAddr> {
    let stale_cutoff = now.saturating_sub(14 * 86_400);
    let mut evicted = Vec::new();
    book.retain(|addr, entry| {
        let last_activity = entry
            .last_success
            .max(entry.last_failure)
            .max(entry.last_seen);
        let keep = if last_activity == 0 {
            true
        } else if entry.successes == 0 && last_activity < stale_cutoff {
            false
        } else {
            !(entry.failures >= 8
                && entry.last_success == 0
                && last_activity < now.saturating_sub(86_400))
        };
        if !keep {
            evicted.push(*addr);
        }
        keep
    });

    if book.len() <= target_len {
        return evicted;
    }

    // Prefer evicting untried entries (`successes == 0`) first so gossip spam cannot displace
    // proven peers, using O(N) partial selection instead of full O(N log N) sorting.
    let mut scored: Vec<(SocketAddr, u8, i64)> = book
        .iter()
        .filter(|(_, entry)| !untried_only || entry.successes == 0)
        .map(|(addr, entry)| {
            let untried_rank = if entry.successes == 0 { 0u8 } else { 1u8 };
            (*addr, untried_rank, addr_score(entry, now, i32::MIN))
        })
        .collect();
    let excess = book.len().saturating_sub(target_len).min(scored.len());
    if excess > 0 {
        if excess < scored.len() {
            scored.select_nth_unstable_by_key(excess, |(_, rank, score)| (*rank, *score));
        }
        for (addr, _, _) in scored.into_iter().take(excess) {
            if book.remove(&addr).is_some() {
                evicted.push(addr);
            }
        }
    }
    evicted
}

#[derive(Debug, Deserialize, Serialize)]
struct PeersFileV1 {
    version: u32,
    addrs: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct PeersFileV2 {
    version: u32,
    peers: Vec<PeersFileV2Entry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PeersFileV2Entry {
    addr: String,
    last_seen: u64,
    last_success: u64,
    last_failure: u64,
    successes: u32,
    failures: u32,
    last_height: i32,
    last_version: i32,
}

const STALLED_BRANCH_COOLDOWN_SECS: u64 = 300;
const MAX_STALLED_BRANCH_ROOTS: usize = 64;

#[derive(Clone, Debug, Default)]
struct HeaderCursor {
    tip_hash: Option<fluxd_consensus::Hash256>,
    tip_height: Option<i32>,
    generation: u64,
    stalled_roots: HashMap<fluxd_consensus::Hash256, Instant>,
}

impl HeaderCursor {
    fn record_stalled_root(&mut self, root: fluxd_consensus::Hash256) {
        let now = Instant::now();
        let ttl = Duration::from_secs(STALLED_BRANCH_COOLDOWN_SECS);
        self.stalled_roots
            .retain(|_, ts| now.saturating_duration_since(*ts) < ttl);
        if self.stalled_roots.len() >= MAX_STALLED_BRANCH_ROOTS {
            if let Some(oldest) = self
                .stalled_roots
                .iter()
                .min_by_key(|(_, ts)| *ts)
                .map(|(h, _)| *h)
            {
                self.stalled_roots.remove(&oldest);
            }
        }
        self.stalled_roots.insert(root, now);
    }

    fn is_stalled_root(&self, hash: &fluxd_consensus::Hash256) -> bool {
        let ttl = Duration::from_secs(STALLED_BRANCH_COOLDOWN_SECS);
        self.stalled_roots
            .get(hash)
            .is_some_and(|ts| ts.elapsed() < ttl)
    }
}

struct VerifyJob {
    tx_schedule: TxSchedule,
    compact_pow: bool,
    hash: fluxd_consensus::Hash256,
    height: i32,
    bytes: Arc<Vec<u8>>,
    pre_flags: Arc<ValidationFlags>,
    consensus: Arc<fluxd_consensus::params::ConsensusParams>,
    benchmarking_public_keys: &'static [fluxd_consensus::TimedPublicKey],
    shielded_enabled: bool,
    shielded_params: Option<Arc<ShieldedParams>>,
    validation_metrics: Option<Arc<fluxd_chainstate::validation::ValidationMetrics>>,
    event_tx: crossbeam_channel::Sender<PipelineEvent>,
}

struct ReceivedBlock {
    prev_block: Hash256,
    bytes: Vec<u8>,
}

struct VerifyResult {
    hash: fluxd_consensus::Hash256,
    height: i32,
    block: Option<Arc<Block>>,
    bytes: Arc<Vec<u8>>,
    txids: Vec<fluxd_consensus::Hash256>,
    preverified_fluxnode_sigs: fluxd_chainstate::state::PreverifiedFluxnodeSigs,
    checked_solution: Option<pow_validation::CheckedSolution>,
    needs_shielded: bool,
    error: Option<(String, BlockFailureClass)>,
}

struct ShieldedJob {
    hash: fluxd_consensus::Hash256,
    height: i32,
    block: Arc<Block>,
    consensus: Arc<fluxd_consensus::params::ConsensusParams>,
    params: Arc<ShieldedParams>,
    validation_metrics: Option<Arc<fluxd_chainstate::validation::ValidationMetrics>>,
    event_tx: crossbeam_channel::Sender<PipelineEvent>,
}

struct ShieldedResult {
    hash: fluxd_consensus::Hash256,
    error: Option<(String, BlockFailureClass)>,
}

struct VerifiedBlock {
    height: i32,
    block: Arc<Block>,
    bytes: Arc<Vec<u8>>,
    txids: Vec<fluxd_consensus::Hash256>,
    preverified_fluxnode_sigs: fluxd_chainstate::state::PreverifiedFluxnodeSigs,
    checked_solution: Option<pow_validation::CheckedSolution>,
}

enum PipelineEvent {
    Verify(VerifyResult),
    Shielded(ShieldedResult),
}

/// Persistent worker pool shared across IBD batches to avoid spawning and joining OS threads
/// on every block batch.
struct VerifyPool {
    verify_tx: Option<crossbeam_channel::Sender<VerifyJob>>,
    shielded_tx: Option<crossbeam_channel::Sender<ShieldedJob>>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl VerifyPool {
    fn new(settings: VerifySettings) -> Self {
        let verify_queue = settings.verify_queue.max(1);
        let (verify_tx, verify_rx) = bounded::<VerifyJob>(verify_queue);
        let (shielded_tx, shielded_rx) = unbounded::<ShieldedJob>();
        let mut handles = Vec::new();

        for idx in 0..settings.verify_workers.max(1) {
            let verify_rx = verify_rx.clone();
            let shielded_tx = shielded_tx.clone();
            let handle = thread::Builder::new()
                .name(format!("fluxd-verify-{idx}"))
                .spawn(move || {
                    while let Ok(job) = verify_rx.recv() {
                        let block = match Block::consensus_decode(job.bytes.as_slice()) {
                            Ok(block) => {
                                if block.header.hash() != job.hash {
                                    let _ =
                                        job.event_tx.send(PipelineEvent::Verify(VerifyResult {
                                            hash: job.hash,
                                            height: job.height,
                                            block: None,
                                            bytes: job.bytes,
                                            txids: Vec::new(),
                                            preverified_fluxnode_sigs: Default::default(),
                                            checked_solution: None,
                                            needs_shielded: false,
                                            error: Some((
                                                "peer invalid block decode: header hash mismatch"
                                                    .to_string(),
                                                BlockFailureClass::NonCommitted,
                                            )),
                                        }));
                                    continue;
                                }
                                Arc::new(block)
                            }
                            Err(err) => {
                                let _ = job.event_tx.send(PipelineEvent::Verify(VerifyResult {
                                    hash: job.hash,
                                    height: job.height,
                                    block: None,
                                    bytes: job.bytes,
                                    txids: Vec::new(),
                                    preverified_fluxnode_sigs: Default::default(),
                                    checked_solution: None,
                                    needs_shielded: false,
                                    error: Some((
                                        format!("peer invalid block decode: {err}"),
                                        BlockFailureClass::NonCommitted,
                                    )),
                                }));
                                continue;
                            }
                        };
                        let block_size = u32::try_from(job.bytes.len()).unwrap_or(u32::MAX);
                        // Compact headers arrive without the Equihash solution.
                        // Verify it on the existing bounded workers when the full
                        // block arrives, before any transaction-dependent checks.
                        let mut checked_solution = None;
                        let checks = (|| {
                            if job.compact_pow {
                                checked_solution = Some(
                                    pow_validation::CheckedSolution::verify(
                                        &block.header,
                                        job.height,
                                        &job.consensus,
                                    )
                                    .map_err(ValidationError::from)?,
                                );
                            }
                            validate_block_with_schedule(
                                block.as_ref(),
                                job.height,
                                &job.consensus,
                                &job.pre_flags,
                                Some(block_size),
                                job.tx_schedule,
                            )
                        })();
                        let (txids, error) = match checks {
                            Ok(txids) => (txids, None),
                            Err(err) => {
                                let msg = err.to_string();
                                let failure_class = ChainStateError::from(err).failure_class();
                                (Vec::new(), Some((msg, failure_class)))
                            }
                        };
                        let preverified_fluxnode_sigs = if error.is_none() {
                            fluxd_chainstate::state::preverify_block_fluxnode_sigs(
                                block.as_ref(),
                                &txids,
                                job.benchmarking_public_keys,
                            )
                        } else {
                            Default::default()
                        };
                        let mut needs_shielded = false;
                        if error.is_none()
                            && job.shielded_enabled
                            && block_needs_shielded(block.as_ref())
                        {
                            if let Some(params) = job.shielded_params {
                                needs_shielded = true;
                                let shielded_job = ShieldedJob {
                                    hash: job.hash,
                                    height: job.height,
                                    block: Arc::clone(&block),
                                    consensus: Arc::clone(&job.consensus),
                                    params,
                                    validation_metrics: job.validation_metrics,
                                    event_tx: job.event_tx.clone(),
                                };
                                if shielded_tx.send(shielded_job).is_err() {
                                    let _ =
                                        job.event_tx.send(PipelineEvent::Verify(VerifyResult {
                                            hash: job.hash,
                                            height: job.height,
                                            block: Some(block),
                                            bytes: job.bytes,
                                            txids,
                                            preverified_fluxnode_sigs: Default::default(),
                                            checked_solution: None,
                                            needs_shielded,
                                            error: Some((
                                                "shielded queue closed".to_string(),
                                                BlockFailureClass::LocalError,
                                            )),
                                        }));
                                    continue;
                                }
                            }
                        }
                        let _ = job.event_tx.send(PipelineEvent::Verify(VerifyResult {
                            hash: job.hash,
                            height: job.height,
                            block: Some(block),
                            bytes: job.bytes,
                            txids,
                            preverified_fluxnode_sigs,
                            checked_solution,
                            needs_shielded,
                            error,
                        }));
                    }
                })
                .expect("spawn fluxd verify worker");
            handles.push(handle);
        }

        for idx in 0..settings.shielded_workers.max(1) {
            let shielded_rx = shielded_rx.clone();
            let handle = thread::Builder::new()
                .name(format!("fluxd-shielded-{idx}"))
                .spawn(move || {
                    while let Ok(job) = shielded_rx.recv() {
                        let result = verify_shielded_block(
                            job.block.as_ref(),
                            job.height,
                            &job.consensus,
                            &job.params,
                            job.validation_metrics.as_deref(),
                        );
                        let _ = job.event_tx.send(PipelineEvent::Shielded(ShieldedResult {
                            hash: job.hash,
                            error: result.err(),
                        }));
                    }
                })
                .expect("spawn fluxd shielded worker");
            handles.push(handle);
        }

        Self {
            verify_tx: Some(verify_tx),
            shielded_tx: Some(shielded_tx),
            handles,
        }
    }

    fn submit(&self, job: VerifyJob) -> Result<(), String> {
        self.verify_tx
            .as_ref()
            .ok_or_else(|| "verify pool closed".to_string())?
            .send(job)
            .map_err(|_| "verify queue closed".to_string())
    }
}

impl Drop for VerifyPool {
    fn drop(&mut self) {
        self.verify_tx.take();
        self.shielded_tx.take();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

trait IbdBatchControl {
    fn enable_ibd_buffering(&self) -> Result<bool, StoreError> {
        Ok(false)
    }
    fn ibd_dirty_bytes(&self) -> usize {
        0
    }
    fn disable_clean_ibd_buffer(&self) -> Result<(), StoreError> {
        Ok(())
    }
    fn halt_ibd(&self, _reason: &str) {}
}

impl IbdBatchControl for MemoryStore {}

pub(crate) enum Store {
    Memory(WriteOverlayStore<MemoryStore>),
    Fjall(WriteOverlayStore<FjallStore>),
}

impl Store {
    pub fn memory() -> Self {
        Store::Memory(WriteOverlayStore::new(MemoryStore::new()))
    }

    pub fn fjall(store: FjallStore) -> Self {
        Store::Fjall(WriteOverlayStore::new(store))
    }

    fn durability(&self) -> &Arc<Durability> {
        match self {
            Store::Memory(store) => store.durability(),
            Store::Fjall(store) => store.durability(),
        }
    }

    pub fn fjall_telemetry_snapshot(&self) -> Option<fluxd_storage::fjall::FjallTelemetrySnapshot> {
        match self {
            Store::Fjall(store) => Some(store.inner().telemetry_snapshot()),
            Store::Memory(_) => None,
        }
    }

    pub fn column_disk_space(&self, column: fluxd_storage::Column) -> Option<u64> {
        match self {
            Store::Fjall(store) => Some(store.inner().column_disk_space(column)),
            Store::Memory(_) => None,
        }
    }

    pub fn ibd_overlay_metrics(&self) -> OverlayMetrics {
        match self {
            Store::Memory(store) => store.metrics(),
            Store::Fjall(store) => store.metrics(),
        }
    }
}

impl IbdBatchControl for Store {
    fn enable_ibd_buffering(&self) -> Result<bool, StoreError> {
        self.durability().check()?;
        if self.ibd_overlay_metrics().active {
            return Err(StoreError::Backend("overlapping IBD batches".into()));
        }
        match self {
            Store::Memory(store) => store.enable_buffering(),
            Store::Fjall(store) => store.enable_buffering(),
        }?;
        Ok(true)
    }

    fn ibd_dirty_bytes(&self) -> usize {
        match self {
            Store::Memory(store) => store.dirty_bytes(),
            Store::Fjall(store) => store.dirty_bytes(),
        }
    }

    fn disable_clean_ibd_buffer(&self) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.disable_if_clean(),
            Store::Fjall(store) => store.disable_if_clean(),
        }
    }

    fn halt_ibd(&self, reason: &str) {
        self.durability().fail(reason);
    }
}

fn configure_durability(chainstate: &Arc<ChainState<Store>>, shutdown: watch::Sender<bool>) {
    let weak = Arc::downgrade(chainstate);
    chainstate.store().durability().configure(
        move || {
            weak.upgrade()
                .ok_or_else(|| StoreError::Backend("chainstate closed".into()))?
                .sync_flatfiles()
                .map_err(|err| StoreError::Backend(err.to_string()))
        },
        move |err| {
            log_error!("Storage durability failure, shutting down for recovery: {err}");
            let _ = shutdown.send(true);
        },
    );
}

impl KeyValueStore for Store {
    #[inline]
    fn check_health(&self) -> Result<(), StoreError> {
        self.durability().check()
    }

    fn get(
        &self,
        column: fluxd_storage::Column,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        match self {
            Store::Memory(store) => store.get(column, key),
            Store::Fjall(store) => store.get(column, key),
        }
    }

    fn put(
        &self,
        column: fluxd_storage::Column,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.put(column, key, value),
            Store::Fjall(store) => store.put(column, key, value),
        }
    }

    fn delete(&self, column: fluxd_storage::Column, key: &[u8]) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.delete(column, key),
            Store::Fjall(store) => store.delete(column, key),
        }
    }

    fn scan_prefix(
        &self,
        column: fluxd_storage::Column,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        match self {
            Store::Memory(store) => store.scan_prefix(column, prefix),
            Store::Fjall(store) => store.scan_prefix(column, prefix),
        }
    }

    fn for_each_prefix<'a>(
        &self,
        column: fluxd_storage::Column,
        prefix: &[u8],
        visitor: &mut fluxd_storage::PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.for_each_prefix(column, prefix, visitor),
            Store::Fjall(store) => store.for_each_prefix(column, prefix, visitor),
        }
    }

    fn has_prefix(&self, column: fluxd_storage::Column, prefix: &[u8]) -> Result<bool, StoreError> {
        match self {
            Store::Memory(store) => store.has_prefix(column, prefix),
            Store::Fjall(store) => store.has_prefix(column, prefix),
        }
    }

    fn snapshot(&self) -> Box<dyn fluxd_storage::ReadSnapshot> {
        match self {
            Store::Memory(store) => store.snapshot(),
            Store::Fjall(store) => store.snapshot(),
        }
    }

    fn sync(&self) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.sync(),
            Store::Fjall(store) => store.sync(),
        }
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        match self {
            Store::Memory(store) => store.write_batch(batch),
            Store::Fjall(store) => store.write_batch(batch),
        }
    }
}

struct DataDirLock {
    _file: File,
}

#[cfg(feature = "operator")]
struct TuiThreadGuard {
    shutdown_tx: watch::Sender<bool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "operator")]
impl TuiThreadGuard {
    fn new(shutdown_tx: watch::Sender<bool>) -> Self {
        Self {
            shutdown_tx,
            handle: None,
        }
    }
}

#[cfg(feature = "operator")]
impl Drop for TuiThreadGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let _ = self.shutdown_tx.send(true);
        let _ = handle.join();
    }
}

fn lock_data_dir(data_dir: &Path) -> Result<DataDirLock, String> {
    let lock_path = data_dir.join(DATA_DIR_LOCK_FILE_NAME);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| format!("failed to open lock file {}: {err}", lock_path.display()))?;

    let mut lock_res = file.try_lock();
    for _ in 0..3 {
        if !matches!(lock_res, Err(std::fs::TryLockError::WouldBlock)) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
        lock_res = file.try_lock();
    }
    match lock_res {
        Ok(()) => {
            let pid = std::process::id();
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(file, "pid={pid}");
            let _ = file.flush();
            Ok(DataDirLock { _file: file })
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut holder = String::new();
            let _ =
                File::open(&lock_path).and_then(|mut reader| reader.read_to_string(&mut holder));
            let holder = holder.trim();
            let who = if holder.is_empty() {
                String::new()
            } else {
                format!(" ({holder})")
            };
            Err(format!(
                "A Flux node is already running on {}{who}.\n  • View live dashboard:            fluxd-rust tui\n  • Check status:                   fluxd-rust status\n  • Switch to full interactive TUI: fluxd-rust stop && fluxd-rust start",
                data_dir.display()
            ))
        }
        Err(std::fs::TryLockError::Error(err)) => Err(format!(
            "failed to lock data dir {} (lock file {}): {err}",
            data_dir.display(),
            lock_path.display()
        )),
    }
}

/// Caps glibc per-thread malloc arena bloat before multi-threaded runtimes start.
///
/// On high-core Linux systems, glibc defaults to `8 * cores` arenas, which can pin
/// several gigabytes of fragmented RSS across worker threads long after IBD completes.
pub fn configure_allocator_for_low_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
            const M_ARENA_MAX: i32 = -8;
            extern "C" {
                fn mallopt(param: i32, value: i32) -> i32;
            }
            unsafe {
                let _ = mallopt(M_ARENA_MAX, 4);
            }
        }
    }
}

/// Hints the system allocator to return freed heap pages to the OS immediately.
pub(crate) fn trim_process_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

#[cfg(unix)]
fn set_restrictive_umask() {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    type ModeT = u16;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    )))]
    type ModeT = u32;

    extern "C" {
        fn umask(mask: ModeT) -> ModeT;
    }
    unsafe {
        let _ = umask(0o077 as ModeT);
    }
}

#[cfg(feature = "operator")]
const DASHBOARD_ADDR_FILE_NAME: &str = "dashboard.addr";
#[cfg(feature = "operator")]
const DASHBOARD_TOKEN_FILE_NAME: &str = "dashboard.token";

#[cfg(feature = "operator")]
struct DashboardFilesGuard {
    addr_path: PathBuf,
    token_path: PathBuf,
}

#[cfg(feature = "operator")]
impl Drop for DashboardFilesGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.addr_path);
        let _ = fs::remove_file(&self.token_path);
    }
}

#[cfg(feature = "operator")]
fn generate_dashboard_attach_token() -> zeroize::Zeroizing<String> {
    use rand::RngCore;
    let mut raw = zeroize::Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *raw);
    let mut hex = zeroize::Zeroizing::new(String::with_capacity(64));
    for byte in raw.iter() {
        let _ = std::fmt::Write::write_fmt(&mut *hex, format_args!("{byte:02x}"));
    }
    hex
}

#[cfg(feature = "operator")]
pub(crate) fn is_data_dir_locked(data_dir: &Path) -> bool {
    let lock_path = data_dir.join(DATA_DIR_LOCK_FILE_NAME);
    let Ok(meta) = fs::symlink_metadata(&lock_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

#[cfg(feature = "operator")]
fn read_dashboard_attach_token(data_dir: &Path) -> Option<zeroize::Zeroizing<String>> {
    let token_path = data_dir.join(DASHBOARD_TOKEN_FILE_NAME);
    let meta = fs::symlink_metadata(&token_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 256 {
        return None;
    }
    let raw = zeroize::Zeroizing::new(fs::read_to_string(&token_path).ok()?);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return None;
    }
    Some(zeroize::Zeroizing::new(trimmed.to_string()))
}

#[cfg(feature = "operator")]
fn probe_fluxd_dashboard_healthz(
    addr: SocketAddr,
    attach_token: Option<&str>,
    timeout: Duration,
) -> bool {
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = match attach_token {
        Some(token) => zeroize::Zeroizing::new(format!(
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\n{}: {token}\r\nConnection: close\r\n\r\n",
            dashboard::DASHBOARD_ATTACH_TOKEN_HEADER
        )),
        None => zeroize::Zeroizing::new(format!(
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )),
    };
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 1024];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let text = String::from_utf8_lossy(&buf[..n]);
    let status_ok = text.starts_with("HTTP/1.1 200") || text.starts_with("HTTP/1.0 200");
    if !status_ok {
        return false;
    }
    let head = text.split("\r\n\r\n").next().unwrap_or(&text);
    let has_service = head.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("x-fluxd-service")
                && v.trim().eq_ignore_ascii_case("fluxd-dashboard")
        })
    });
    if !has_service {
        return false;
    }
    if attach_token.is_some() {
        head.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("x-fluxd-attach-verified") && v.trim() == "1"
            })
        })
    } else {
        true
    }
}

#[cfg(feature = "operator")]
fn normalize_local_dashboard_probe_addr(addr: SocketAddr) -> Option<SocketAddr> {
    if addr.ip().is_loopback() {
        Some(addr)
    } else if addr.ip().is_unspecified() {
        let local_ip = match addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        };
        Some(SocketAddr::new(local_ip, addr.port()))
    } else {
        None
    }
}

#[cfg(feature = "operator")]
fn resolve_tui_auto_attach(
    tui_explicit: bool,
    default_tui: bool,
    tui: bool,
    raw_args_empty: bool,
    background: bool,
    headless_set: bool,
) -> bool {
    tui_explicit || (default_tui && tui && raw_args_empty && !background && !headless_set)
}

#[cfg(feature = "operator")]
fn discover_local_dashboard_addr(
    data_dir: &Path,
    explicit: Option<SocketAddr>,
) -> Option<SocketAddr> {
    if !is_data_dir_locked(data_dir) {
        return None;
    }
    let token = read_dashboard_attach_token(data_dir)?;
    if let Some(addr) = explicit.and_then(normalize_local_dashboard_probe_addr) {
        return probe_fluxd_dashboard_healthz(
            addr,
            Some(token.as_str()),
            Duration::from_millis(200),
        )
        .then_some(addr);
    }
    let addr_file = data_dir.join(DASHBOARD_ADDR_FILE_NAME);
    if let Ok(meta) = fs::symlink_metadata(&addr_file) {
        if !meta.file_type().is_symlink() && meta.is_file() {
            if let Ok(raw) = fs::read_to_string(&addr_file) {
                if let Some(addr) = raw
                    .trim()
                    .parse::<SocketAddr>()
                    .ok()
                    .and_then(normalize_local_dashboard_probe_addr)
                {
                    if probe_fluxd_dashboard_healthz(
                        addr,
                        Some(token.as_str()),
                        Duration::from_millis(200),
                    ) {
                        return Some(addr);
                    }
                }
            }
        }
    }
    let fallback = SocketAddr::from(([127, 0, 0, 1], 18080));
    probe_fluxd_dashboard_healthz(fallback, Some(token.as_str()), Duration::from_millis(150))
        .then_some(fallback)
}

#[cfg(feature = "operator")]
fn resolve_tui_attach_proxy(
    conf_path: &Path,
    cli_proxy: Option<SocketAddr>,
    cli_tor: bool,
    cli_tor_listen: bool,
    cli_privacy_override: bool,
) -> Option<SocketAddr> {
    let mut attach_proxy = cli_proxy;
    let mut attach_tor = cli_tor || cli_tor_listen;
    if !cli_privacy_override {
        match load_flux_conf(conf_path) {
            Ok(Some(conf)) => {
                if let Some(raw) = conf.get("proxy").and_then(|v| v.last()) {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        match trimmed.parse::<SocketAddr>() {
                            Ok(parsed) => attach_proxy = Some(parsed),
                            Err(_) => {
                                // Malformed proxy= in flux.conf: fail closed as Tor/privacy active.
                                attach_tor = true;
                            }
                        }
                    }
                }
                if attach_proxy.is_none() {
                    if let Some(raw) = conf.get("tor").and_then(|v| v.last()) {
                        match parse_conf_bool(raw) {
                            Some(false) => {}
                            Some(true) | None => attach_tor = true,
                        }
                    }
                    if let Some(raw) = conf.get("torlisten").and_then(|v| v.last()) {
                        match parse_conf_bool(raw) {
                            Some(false) => {}
                            Some(true) | None => attach_tor = true,
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(_) => {
                // Reading or parsing flux.conf failed: fail closed so non-loopback attach is refused.
                attach_tor = true;
            }
        }
    }
    attach_proxy.or_else(|| {
        attach_tor.then(|| SocketAddr::from(([127, 0, 0, 1], socks5::DEFAULT_TOR_SOCKS_PORTS[0])))
    })
}

pub async fn run_entry(default_tui: bool) -> Result<(), String> {
    #[cfg(unix)]
    set_restrictive_umask();
    let cli = parse_args(default_tui)?;
    match cli {
        CliAction::PrintHelp => {
            #[cfg(feature = "operator")]
            println!("{}", cli::short_usage());
            #[cfg(not(feature = "operator"))]
            println!("{}", usage());
            Ok(())
        }
        CliAction::PrintAdvancedHelp => {
            println!("{}", usage());
            Ok(())
        }
        CliAction::PrintVersion => {
            println!("fluxd-rust {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        #[cfg(feature = "operator")]
        CliAction::Simple(cli::SimpleCommand::Wallet {
            opts,
            subcommand,
            args,
        }) if subcommand.eq_ignore_ascii_case("restore-bundle") => {
            wallet::recovery::restore_cli(&opts, &args)
        }
        #[cfg(feature = "operator")]
        CliAction::Simple(cmd) => {
            let wallet_note = match &cmd {
                cli::SimpleCommand::Wallet { subcommand, .. } => match subcommand.as_str() {
                    "help" | "-h" | "--help" => Some(wallet::recovery::HELP),
                    "backup" => Some(wallet::recovery::BACKUP_NOTE),
                    _ => None,
                },
                _ => None,
            };
            cli::run_simple_command(cmd)?;
            if let Some(note) = wallet_note {
                println!("{note}");
            }
            Ok(())
        }
        CliAction::SnapshotInspect(path) => {
            let file = fs::File::open(&path)
                .map_err(|err| format!("failed to open snapshot {}: {err}", path.display()))?;
            let (network, height, block_hash) =
                ChainState::<MemoryStore>::inspect_snapshot_header(file)
                    .map_err(|err| err.to_string())?;
            let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": path.display().to_string(),
                    "network": format!("{network:?}").to_ascii_lowercase(),
                    "height": height,
                    "block_hash": hash256_to_hex(&block_hash),
                    "size_bytes": bytes,
                }))
                .map_err(|err| err.to_string())?
            );
            Ok(())
        }
        #[cfg(feature = "operator")]
        CliAction::TuiAttach {
            endpoint,
            data_dir,
            network,
            proxy,
            tui_privacy,
        } => {
            if let Some(proxy_addr) = proxy {
                let _ = P2P_PROXY.set(proxy_addr);
                if !tui::is_loopback_endpoint(&endpoint) {
                    return Err(format!(
                        "Refusing clearnet --tui-attach to non-loopback endpoint '{endpoint}' while Tor/proxy privacy mode ({proxy_addr}) is enabled. Attach to a loopback address or tunnel over SSH."
                    ));
                }
            }
            tui::run_remote_tui(endpoint, data_dir, network, tui_privacy)?;
            Ok(())
        }
        CliAction::Run(config) => {
            #[cfg(not(feature = "operator"))]
            validator::check(&config)?;
            #[cfg(feature = "operator")]
            if config.tui_auto_attach {
                if let Some(probe_addr) =
                    discover_local_dashboard_addr(&config.data_dir, config.dashboard_addr)
                {
                    if let Some(proxy_addr) = config.proxy.or_else(|| {
                        config.tor.then(|| {
                            SocketAddr::from(([127, 0, 0, 1], socks5::DEFAULT_TOR_SOCKS_PORTS[0]))
                        })
                    }) {
                        let _ = P2P_PROXY.set(proxy_addr);
                        P2P_PROXY_IS_TOR.store(
                            config.tor && config.proxy.is_none(),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    tui::run_remote_tui(
                        format!("http://{probe_addr}"),
                        config.data_dir,
                        config.network,
                        config.tui_privacy,
                    )?;
                    return Ok(());
                }
            }
            let start_time = Instant::now();
            run_with_config(start_time, config).await
        }
    }
}

async fn run_with_config(start_time: Instant, mut config: Config) -> Result<(), String> {
    logging::init(logging::LogConfig {
        level: config.log_level,
        format: config.log_format,
        timestamps: config.log_timestamps,
    });

    let spawn_tui = config.tui
        && !config.db_info
        && !config.db_info_keys
        && !config.db_integrity
        && config.snapshot_action.is_none()
        && !config.scan_flatfiles
        && !config.scan_supply
        && !config.scan_fluxnodes
        && config.debug_fluxnode_payee_script.is_none()
        && config.debug_fluxnode_payout_height.is_none()
        && config.debug_fluxnode_payee_candidates.is_none();

    if spawn_tui || config.dashboard_addr.is_some() {
        logging::enable_capture(4096);
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    log_info!(
        "Startup: begin (tui={}, backend={:?}, network={:?}, mode={}, profile={}, data_dir={})",
        config.tui,
        config.backend,
        config.network,
        config.node_mode.as_str(),
        config.profile.as_str(),
        display_path::abbreviate_home_path(&config.data_dir)
    );
    let params = Arc::new(regtest::params(config.network, config.regtest_pon)?);
    let network = config.network;
    let backend = config.backend;
    let status_interval_secs = config.status_interval_secs;
    #[cfg(feature = "operator")]
    let dashboard_addr = config.dashboard_addr;
    let getdata_batch = config.getdata_batch;
    let block_peers_target = config.block_peers;
    let header_peers_target = config.header_peers;
    let header_lead = config.header_lead;
    let header_verify_workers = resolve_header_verify_workers(&config);
    let inflight_per_peer = config.inflight_per_peer;
    let data_dir = &config.data_dir;
    let db_path = data_dir.join("db");
    let blocks_path = data_dir.join("blocks");
    let reindex_flag_path = data_dir.join(REINDEX_REQUEST_FILE_NAME);

    fs::create_dir_all(data_dir).map_err(|err| err.to_string())?;
    let _data_dir_lock = lock_data_dir(data_dir)?;
    regtest::check_directory(data_dir, config.regtest_pon)?;

    let net_totals = Arc::new(NetTotals::default());
    let mut local_services = match config.node_mode {
        NodeMode::Full => NODE_NETWORK,
        NodeMode::Lite => NODE_NETWORK_LIMITED,
    };
    if config.v2_transport {
        local_services |= NODE_FLUX_V2;
    }
    let peer_registry = Arc::new(PeerRegistry::new_with_transport(
        local_services,
        config.v2_only,
    ));
    if config.v2_only {
        log_info!("Flux v2 encrypted P2P transport: strict (--v2-only)");
    } else if config.v2_transport {
        log_info!("Flux v2 encrypted P2P transport: enabled (opportunistic with v1 fallback)");
    } else {
        log_info!("Flux v2 encrypted P2P transport: disabled (--no-v2transport)");
    }

    #[cfg(feature = "operator")]
    let mut tui_thread = TuiThreadGuard::new(shutdown_tx.clone());
    #[cfg(feature = "operator")]
    let tui_channels = if spawn_tui {
        log_info!(
            "Startup: spawning TUI bootstrap at {}ms",
            start_time.elapsed().as_millis()
        );
        let (init_tx, init_rx) = bounded::<tui::TuiInit>(1);
        let (flags_tx, flags_rx) = bounded::<ValidationFlags>(1);
        let tui_data_dir = config.data_dir.clone();
        let tui_conf_path = config.conf_path.clone();
        let tui_start_in_setup = config.tui_start_in_setup;
        let tui_privacy = config.tui_privacy;
        let header_lead = config.header_lead;
        let peer_registry = Arc::clone(&peer_registry);
        let net_totals = Arc::clone(&net_totals);
        let chain_params = Arc::clone(&params);
        let shutdown_rx = shutdown_rx.clone();
        let shutdown_tx = shutdown_tx.clone();
        tui_thread.handle = Some(thread::spawn(move || {
            if let Err(err) = tui::run_tui(
                tui_data_dir,
                tui_conf_path,
                tui_start_in_setup,
                tui_privacy,
                header_lead,
                peer_registry,
                net_totals,
                chain_params,
                network,
                backend,
                start_time,
                shutdown_rx,
                shutdown_tx,
                init_rx,
            ) {
                log_error!("{err}");
            }
        }));
        Some((init_tx, flags_tx, flags_rx))
    } else {
        None
    };

    let mut reindex_from_flatfiles = false;
    if matches!(config.snapshot_action, Some(SnapshotAction::Serve))
        && (config.resync
            || config.reindex
            || reindex_flag_path.exists()
            || !secondary_indexes::selected(&config).is_empty()
            || !matches!(config.backend, Backend::Fjall))
    {
        return Err(
            "snapshot serve requires an empty persistent database without reindex or resync".into(),
        );
    }
    if config.resync {
        log_info!(
            "Resync requested; removing {} and {}",
            db_path.display(),
            blocks_path.display()
        );
        if let Err(err) = fs::remove_dir_all(&db_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(format!(
                    "failed to remove db dir {}: {err}",
                    db_path.display()
                ));
            }
        }
        if let Err(err) = fs::remove_dir_all(&blocks_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(format!(
                    "failed to remove blocks dir {}: {err}",
                    blocks_path.display()
                ));
            }
        }
        let assumeutxo_verify_path = data_dir.join(assumeutxo_bg::ASSUMEUTXO_VERIFY_DIR);
        if let Err(err) = fs::remove_dir_all(&assumeutxo_verify_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(format!(
                    "failed to remove AssumeUTXO verify dir {}: {err}",
                    assumeutxo_verify_path.display()
                ));
            }
        }
        let _ = fs::remove_file(data_dir.join(MEMPOOL_FILE_NAME));
        let _ = fs::remove_file(data_dir.join(FEE_ESTIMATES_FILE_NAME));
        let _ = fs::remove_file(&reindex_flag_path);
    } else if config.reindex || reindex_flag_path.exists() {
        validate_reindex_allowed(config.node_mode, &blocks_path, &db_path)?;
        reindex_from_flatfiles = blocks_path.exists();
        log_info!(
            "Reindex requested; removing {} (preserving {})",
            db_path.display(),
            blocks_path.display()
        );
        if let Err(err) = fs::remove_dir_all(&db_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(format!(
                    "failed to remove db dir {}: {err}",
                    db_path.display()
                ));
            }
        }
        let _ = fs::remove_file(data_dir.join(MEMPOOL_FILE_NAME));
        let _ = fs::remove_file(data_dir.join(FEE_ESTIMATES_FILE_NAME));
        let _ = fs::remove_file(&reindex_flag_path);

        if reindex_from_flatfiles {
            remove_undo_flatfiles(&blocks_path)?;
        }
    }

    let is_offline_tool = config.db_integrity
        || config.scan_flatfiles
        || config.scan_supply
        || config.scan_fluxnodes
        || config.debug_fluxnode_payee_script.is_some()
        || config.debug_fluxnode_payout_height.is_some()
        || config.debug_fluxnode_payee_candidates.is_some();
    let open_store_start = Instant::now();
    let selected = secondary_indexes::selected(&config);
    if !selected.is_empty() && (is_offline_tool || config.db_info) {
        return Err("Run selective reindex separately from read-only inspection commands".into());
    }
    let store = secondary_indexes::open_for_rebuild(&config, &db_path, &selected)?;
    log_info!(
        "Startup: opened store in {}ms",
        open_store_start.elapsed().as_millis()
    );
    let store = Arc::new(store);

    let chainstate_options = chainstate_options_for(&config);
    let schema_start = Instant::now();
    let db_schema_version = ensure_db_schema_version(store.as_ref(), config.node_mode)?;
    ensure_secondary_index_versions(store.as_ref(), chainstate_options)?;
    fluxd_chainstate::snapshot::check_snapshot_import_complete(store.as_ref())
        .map_err(|err| err.to_string())?;
    let assumeutxo_mismatch = Arc::new(AtomicBool::new(false));
    let assumeutxo_bg_health = Arc::new(assumeutxo_bg::AssumeUtxoBgHealth::default());
    if let Some(state) = fluxd_chainstate::assumeutxo::load_assumeutxo_state(store.as_ref())
        .map_err(|err| err.to_string())?
    {
        if let Some(reason) = state.status.mismatch_reason() {
            assumeutxo_mismatch.store(true, AtomicOrdering::SeqCst);
            let _ = shutdown_tx.send(true);
            let msg = format!(
                "AssumeUTXO background verification previously detected a state mismatch at height {}: {reason}. \
                 Refusing to serve untrusted snapshot database. \
                 Operator action required: wipe ONLY `db/`, `blocks/`, and `assumeutxo-verify/` \
                 (preserve `wallet.dat`, `pq_vault.json`, `ssp_vault.json`, and `flux.conf`) \
                 and re-sync from genesis or a verified snapshot.",
                state.snapshot_height
            );
            log_error!("!!! CONSENSUS ALERT: {msg} !!!");
            return Err(msg);
        }
    }
    log_info!(
        "Startup: ensured schemas in {}ms",
        schema_start.elapsed().as_millis()
    );

    let blocks = FlatFileStore::new(&blocks_path, DEFAULT_MAX_FLATFILE_SIZE)
        .map_err(|err| err.to_string())?;
    let undo = FlatFileStore::new_with_prefix(&blocks_path, "undo", DEFAULT_MAX_FLATFILE_SIZE)
        .map_err(|err| err.to_string())?;
    let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
        Arc::clone(&store),
        blocks.with_durability(Arc::clone(store.durability())),
        undo.with_durability(Arc::clone(store.durability())),
        config.utxo_cache_entries,
        chainstate_options,
    ));
    configure_durability(&chainstate, shutdown_tx.clone());

    if !reindex_from_flatfiles && !config.db_info {
        let recovered = chainstate
            .recover_flatfiles_on_startup()
            .map_err(|err| format!("flatfile startup verification failed: {err}"))?;
        if recovered.block_files_recovered > 0 || recovered.undo_files_recovered > 0 {
            log_warn!(
                "Startup flatfile recovery truncated/removed uncommitted tail data (block_files={}, undo_files={})",
                recovered.block_files_recovered,
                recovered.undo_files_recovered
            );
        }
    }

    if !config.db_info && !is_offline_tool && db_schema_version == LEGACY_DB_SCHEMA_VERSION {
        upgrade_db_schema(store.as_ref())?;
    }
    if !config.db_info
        && !is_offline_tool
        && chainstate
            .migrate_genesis_utxo()
            .map_err(|e| e.to_string())?
    {
        chainstate.sync().map_err(|e| e.to_string())?;
        log_info!("Removed legacy zero-value genesis coin from the UTXO set");
    }

    let _ = ASSUMEUTXO_CHECKPOINTS.set(config.assumeutxo_checkpoints.clone());
    if let Some((base, _)) = chainstate.snapshot_base().map_err(|e| e.to_string())? {
        mark_snapshot_pruned(data_dir, base)?;
        let tip = chainstate
            .best_block()
            .map_err(|e| e.to_string())?
            .ok_or("missing active snapshot tip")?;
        peer_registry.restrict_snapshot_services(tip.height.saturating_sub(base));
    }

    if let Some(action) = &config.snapshot_action {
        let started = Instant::now();
        match action {
            #[cfg(not(feature = "operator"))]
            SnapshotAction::Serve => return Err(validator::REQUIRES_OPERATOR.into()),
            #[cfg(feature = "operator")]
            SnapshotAction::Serve => {
                let addr = config.rpc_addr.unwrap_or_else(|| default_rpc_addr(network));
                if !addr.ip().is_loopback() {
                    return Err("snapshot serve requires a loopback RPC address".into());
                }
                if chainstate
                    .best_block()
                    .map_err(|e| e.to_string())?
                    .is_some()
                    || chainstate
                        .best_header()
                        .map_err(|e| e.to_string())?
                        .is_some()
                {
                    return Err("snapshot serve requires an empty chain database".into());
                }
                let (auth, _guard) = rpc::load_or_create_auth(
                    config.rpc_user.clone(),
                    config.rpc_pass.clone(),
                    data_dir,
                    config.rpc_cookie_file.as_deref(),
                    network,
                )?;
                return rpc::serve_snapshot_import(addr, &auth, &chainstate, &params, data_dir)
                    .await;
            }
            SnapshotAction::Export(out_path) => {
                if let Some(parent) = out_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent).map_err(|err| {
                            format!(
                                "failed to create snapshot output directory {}: {err}",
                                parent.display()
                            )
                        })?;
                    }
                }
                let tmp_path = out_path.with_extension("fluxsnap.tmp");
                let file = fs::File::create(&tmp_path).map_err(|err| {
                    format!(
                        "failed to create temp snapshot {}: {err}",
                        tmp_path.display()
                    )
                })?;
                let summary = match chainstate.export_snapshot(network, file) {
                    Ok(summary) => summary,
                    Err(err) => {
                        let _ = fs::remove_file(&tmp_path);
                        return Err(err.to_string());
                    }
                };
                fs::rename(&tmp_path, out_path).map_err(|err| {
                    let _ = fs::remove_file(&tmp_path);
                    format!(
                        "failed to move snapshot {} into place at {}: {err}",
                        tmp_path.display(),
                        out_path.display()
                    )
                })?;
                let bytes = fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
                let elapsed = started.elapsed().as_secs_f64();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "action": "export",
                        "path": out_path.display().to_string(),
                        "network": format!("{:?}", summary.network).to_ascii_lowercase(),
                        "height": summary.height,
                        "block_hash": hash256_to_hex(&summary.block_hash),
                        "total_records": summary.total_records,
                        "utxo_records": summary.utxo_records,
                        "fluxnode_records": summary.fluxnode_records,
                        "header_records": summary.header_records,
                        "checksum": hash256_to_hex(&summary.checksum),
                        "file_sha256": fluxd_chainstate::snapshot::format_sha256_hex(&summary.file_sha256),
                        "size_bytes": bytes,
                        "elapsed_secs": elapsed,
                    }))
                    .map_err(|err| err.to_string())?
                );
                return Ok(());
            }
            SnapshotAction::Import(in_path) => {
                if config.snapshot_background_verify && config.snapshot_allow_unverified {
                    return Err(
                        "--allow-unverified-snapshot cannot be combined with --background-verify; AssumeUTXO snapshots require --expected-checksum <sha256> or a matching --assumeutxo-checkpoint"
                            .to_string(),
                    );
                }
                let file = fs::File::open(in_path).map_err(|err| {
                    format!("failed to open snapshot {}: {err}", in_path.display())
                })?;
                let (summary, assumeutxo_state, checksum_verified) = if config
                    .snapshot_background_verify
                {
                    let (summary, state) =
                        fluxd_chainstate::assumeutxo::activate_assumeutxo_snapshot(
                            chainstate.as_ref(),
                            &params,
                            file,
                            config.snapshot_expected_checksum.as_deref(),
                            &config.assumeutxo_checkpoints,
                        )
                        .map_err(|err| err.to_string())?;
                    (summary, Some(state), true)
                } else {
                    match fluxd_chainstate::assumeutxo::import_authenticated_snapshot(
                        chainstate.as_ref(),
                        &params,
                        file,
                        config.snapshot_expected_checksum.as_deref(),
                        &config.assumeutxo_checkpoints,
                    ) {
                        Ok(summary) => (summary, None, true),
                        Err(
                            fluxd_chainstate::assumeutxo::AssumeUtxoError::UnauthenticatedSnapshot(
                                _,
                            ),
                        ) if config.snapshot_allow_unverified => {
                            log_warn!(
                                    "Importing snapshot {} WITHOUT checksum or checkpoint authentication (--allow-unverified-snapshot): headers and consensus checkpoints are verified, but UTXO and FluxNode state is NOT authenticated against a trusted SHA-256 digest.",
                                    in_path.display()
                                );
                            let retry_file = fs::File::open(in_path).map_err(|err| {
                                format!("failed to reopen snapshot {}: {err}", in_path.display())
                            })?;
                            let summary = chainstate
                                .import_snapshot_unverified(&params, retry_file)
                                .map_err(|err| err.to_string())?;
                            (summary, None, false)
                        }
                        Err(
                            fluxd_chainstate::assumeutxo::AssumeUtxoError::UnauthenticatedSnapshot(
                                msg,
                            ),
                        ) => {
                            return Err(format!(
                                    "refusing unauthenticated snapshot import: {msg} (or pass --allow-unverified-snapshot only for trusted local/regtest tooling)"
                                ));
                        }
                        Err(err) => return Err(err.to_string()),
                    }
                };
                mark_snapshot_pruned(data_dir, summary.height)?;
                let elapsed = started.elapsed().as_secs_f64();
                let mut payload = serde_json::json!({
                    "action": "import",
                    "path": in_path.display().to_string(),
                    "network": format!("{:?}", summary.network).to_ascii_lowercase(),
                    "height": summary.height,
                    "block_hash": hash256_to_hex(&summary.block_hash),
                    "total_records": summary.total_records,
                    "utxo_records": summary.utxo_records,
                    "fluxnode_records": summary.fluxnode_records,
                    "header_records": summary.header_records,
                    "checksum": hash256_to_hex(&summary.checksum),
                    "file_sha256": fluxd_chainstate::snapshot::format_sha256_hex(&summary.file_sha256),
                    "checksum_verified": checksum_verified,
                    "background_verify": assumeutxo_state.is_some(),
                    "elapsed_secs": elapsed,
                });
                if let Some(state) = assumeutxo_state {
                    payload["assumeutxo_status"] = serde_json::json!(state.status.as_str());
                    payload["state_commitment"] =
                        serde_json::json!(fluxd_chainstate::snapshot::format_sha256_hex(
                            &state.snapshot_state_commitment
                        ));
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| err.to_string())?
                );
                return Ok(());
            }
        }
    }

    if config.db_info {
        let info = db_info::collect_db_info(
            chainstate.as_ref(),
            store.as_ref(),
            data_dir,
            backend,
            true,
            config.db_info_keys,
        )?;
        let json = serde_json::to_string_pretty(&info).map_err(|err| err.to_string())?;
        println!("{json}");
        return Ok(());
    }
    let header_peer_book = Arc::new(HeaderPeerBook::default());
    let addr_book = Arc::new(AddrBook::default());
    let added_nodes = Arc::new(Mutex::new(HashSet::<String>::new()));
    let peers_path = data_dir.join(PEERS_FILE_NAME);
    let anchors_path = data_dir.join(ANCHORS_FILE_NAME);
    let banlist_path = data_dir.join(BANLIST_FILE_NAME);
    let mempool_path = data_dir.join(MEMPOOL_FILE_NAME);

    match load_peers_file(&peers_path) {
        Ok(entries) => {
            for (addr, entry) in &entries {
                if (entry.last_services & NODE_FLUX_V2) != 0 {
                    peer_registry.note_peer_v2_capable(*addr);
                }
            }
            let loaded = addr_book.load_entries(entries);
            if loaded > 0 {
                log_info!("Loaded {loaded} peers from {}", peers_path.display());
            }
        }
        Err(err) => log_warn!("failed to load peers file: {err}"),
    }

    match load_and_remove_anchors_file(&anchors_path) {
        Ok(anchors) if !anchors.is_empty() => {
            let loaded = addr_book.insert_anchors(&anchors);
            log_info!(
                "Loaded {loaded} anchor peer(s) from {}",
                anchors_path.display()
            );
        }
        Ok(_) => {}
        Err(err) => log_warn!("failed to load anchor peers: {err}"),
    }

    let active_proxy: Option<SocketAddr> = if is_offline_tool {
        None
    } else if let Some(proxy_addr) = config.proxy {
        let probe_ok = if config.tor {
            socks5::probe_tor_socks5_proxy(proxy_addr, Duration::from_secs(3)).await
        } else {
            socks5::probe_socks5_proxy(proxy_addr, Duration::from_secs(3)).await
        };
        if !probe_ok {
            return Err(format!(
                "SOCKS5 proxy {proxy_addr} (--proxy / proxy=) is not reachable{}.\n\
                 Refusing to fall back to clearnet.\n\n{}",
                if config.tor {
                    " or does not support RFC 1929 stream-isolation auth required by --tor"
                } else {
                    ""
                },
                socks5::tor_install_hint()
            ));
        }
        let _ = P2P_PROXY.set(proxy_addr);
        P2P_PROXY_IS_TOR.store(config.tor, AtomicOrdering::Release);
        log_info!(
            "SOCKS5 proxy active via {proxy_addr} (fail-closed: all outbound P2P proxied; local DNS seeds and external-IP gossip disabled)"
        );
        Some(proxy_addr)
    } else if config.tor {
        match socks5::detect_tor_proxy(Duration::from_secs(2)).await {
            Some(proxy_addr) => {
                let _ = P2P_PROXY.set(proxy_addr);
                P2P_PROXY_IS_TOR.store(true, AtomicOrdering::Release);
                log_info!(
                    "Tor privacy mode active via SOCKS5 {proxy_addr} (fail-closed: all outbound P2P routed over Tor with strict RFC 1929 stream isolation; local DNS seeds and external-IP gossip disabled)"
                );
                Some(proxy_addr)
            }
            None => {
                return Err(format!(
                    "Tor privacy mode (--tor) requested, but no local Tor SOCKS5 proxy responded on 127.0.0.1:9050 or 127.0.0.1:9150.\n\
                     Refusing to fall back to clearnet.\n\n{}",
                    socks5::tor_install_hint()
                ));
            }
        }
    } else {
        None
    };

    let onion_book_opt: Option<(Arc<tor_control::OnionAddrBook>, PathBuf)> =
        if !is_offline_tool && active_proxy.is_some() {
            let onion_book = Arc::new(tor_control::OnionAddrBook::default());
            let onion_peers_path = data_dir.join(tor_control::ONION_PEERS_FILE_NAME);
            match onion_book.load_file(&onion_peers_path) {
                Ok(loaded) => {
                    if loaded > 0 {
                        log_info!(
                            "Loaded {loaded} .onion v3 peer(s) from {}",
                            onion_peers_path.display()
                        );
                    }
                }
                Err(err) => log_warn!("failed to load {}: {err}", onion_peers_path.display()),
            }
            let _ = ONION_ADDR_BOOK.set(Arc::clone(&onion_book));
            {
                let book_for_persist = Arc::clone(&onion_book);
                let path_for_persist = onion_peers_path.clone();
                thread::spawn(move || persist_onion_peers_loop(book_for_persist, path_for_persist));
            }
            Some((onion_book, onion_peers_path))
        } else {
            None
        };

    if !is_offline_tool && !config.addnode_nodes.is_empty() {
        if let Ok(mut guard) = added_nodes.lock() {
            guard.extend(config.addnode_nodes.iter().cloned());
        }
        let mut resolved = Vec::new();
        let mut onion_count = 0usize;
        for node in &config.addnode_nodes {
            if let Some((host, port)) = p2p::parse_onion_v3_endpoint(node, params.default_port) {
                if active_proxy.is_some() {
                    register_onion_addnode(host, port);
                    onion_count += 1;
                } else {
                    log_warn!(
                        "Ignoring .onion peer '{node}' because neither --tor nor --proxy is enabled"
                    );
                }
                continue;
            }
            resolved.extend(resolve_node_addrs(node, params.default_port));
        }
        if onion_count > 0 {
            log_info!("Loaded {onion_count} .onion v3 addnode(s) for Tor/SOCKS5 routing");
        }
        for &addr in &resolved {
            peer_registry.note_peer_v2_capable(addr);
        }
        let inserted = addr_book.insert_many(resolved);
        log_info!(
            "Loaded {} addnode(s) from flux.conf (new {})",
            config.addnode_nodes.len(),
            inserted
        );
    }
    match header_peer_book.load_banlist(&banlist_path) {
        Ok(loaded) => {
            if loaded > 0 {
                log_info!("Loaded {loaded} bans from {}", banlist_path.display());
            }
        }
        Err(err) => log_warn!("failed to load banlist: {err}"),
    }

    {
        let addr_book = Arc::clone(&addr_book);
        let peers_path = peers_path.clone();
        thread::spawn(move || persist_peers_loop(addr_book, peers_path));
    }
    {
        let header_peer_book = Arc::clone(&header_peer_book);
        let banlist_path = banlist_path.clone();
        thread::spawn(move || persist_banlist_loop(header_peer_book, banlist_path));
    }

    log_info!(
        "Initialized chainstate on {:?} ({:?})",
        config.network,
        config.backend
    );

    if config.db_integrity {
        const CHECKLEVEL: u32 = 5;
        const NUMBLOCKS: u32 = 288;

        let verify = crate::verify_chain::verify_chain(chainstate.as_ref(), CHECKLEVEL, NUMBLOCKS);
        let verify_json = match verify.as_ref() {
            Ok(report) => serde_json::json!({
                "ok": true,
                "checklevel": CHECKLEVEL,
                "numblocks": NUMBLOCKS,
                "checked_blocks": report.checked_blocks,
                "skipped_indexes": report.skipped_indexes,
                "history_boundary": report.history_boundary,
            }),
            Err(err) => serde_json::json!({
                "ok": false,
                "checklevel": CHECKLEVEL,
                "numblocks": NUMBLOCKS,
                "error": err,
            }),
        };

        let mut info = db_info::collect_db_info(
            chainstate.as_ref(),
            store.as_ref(),
            data_dir,
            backend,
            false,
            false,
        )?;
        if let Some(obj) = info.as_object_mut() {
            obj.insert("verifychain".to_string(), verify_json);
        } else {
            info = serde_json::json!({
                "verifychain": verify_json,
                "db_info": info,
            });
        }
        let output = serde_json::to_string_pretty(&info).map_err(|err| err.to_string())?;
        println!("{output}");

        let flatfiles_ok = info
            .as_object()
            .and_then(|obj| obj.get("integrity"))
            .and_then(|value| value.get("ok"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if verify.is_err() || !flatfiles_ok {
            std::process::exit(1);
        }
        return Ok(());
    }

    if config.scan_flatfiles {
        scan_flatfiles(chainstate.as_ref(), &blocks_path)?;
        return Ok(());
    }

    if config.scan_supply {
        scan_supply(chainstate.as_ref(), params.as_ref())?;
        return Ok(());
    }

    if config.scan_fluxnodes {
        scan_fluxnodes(chainstate.as_ref())?;
        return Ok(());
    }

    if let Some(script) = config.debug_fluxnode_payee_script.as_deref() {
        debug_find_fluxnode_payee_script(chainstate.as_ref(), script)?;
        return Ok(());
    }

    if let Some(height) = config.debug_fluxnode_payout_height {
        debug_print_expected_fluxnode_payouts(chainstate.as_ref(), params.as_ref(), height)?;
        return Ok(());
    }

    if let Some(args) = config.debug_fluxnode_payee_candidates {
        debug_print_fluxnode_payee_candidates(
            chainstate.as_ref(),
            params.as_ref(),
            args.tier,
            args.height,
            args.limit,
        )?;
        return Ok(());
    }

    let zmq_privacy_mode = config.tor || active_proxy.is_some();
    if let Some(publisher) = zmq::ZmqPublisher::start_with_privacy(
        &config.zmq,
        zmq_privacy_mode,
        config.allow_non_loopback_in_tor,
        shutdown_rx.clone(),
    )
    .await?
    {
        let _ = ZMQ_PUBLISHER.set(publisher);
    }
    #[cfg(feature = "operator")]
    let (rpc_addr, rpc_auth, rpc_allowlist, _rpc_info_guard, _rpc_cookie_guard) = {
        if let Some(bind_addr) = config.ssp_relay_server {
            let bound = ssp_relay::spawn_ssp_relay_server(bind_addr, shutdown_rx.clone()).await?;
            let _ = SSP_RELAY_SERVER_ADDR.set(bound);
            let effective_url = if config.ssp_relay_url == ssp::DEFAULT_SSP_RELAY_URL {
                built_in_ssp_relay_client_url().unwrap_or_else(|| format!("http://{bound}"))
            } else {
                config.ssp_relay_url.clone()
            };
            let _ = SSP_RELAY_URL.set(effective_url.clone());
            log_info!(
                "Built-in SSP Relay listening on http://{bound} (active relay: {effective_url})"
            );
        } else {
            let _ = SSP_RELAY_URL.set(config.ssp_relay_url.clone());
        }
        let _ = FUSION_API_URL.set(config.fusion_api_url.clone());

        let rpc_addr = config.rpc_addr.unwrap_or_else(|| default_rpc_addr(network));
        let (rpc_auth, _rpc_cookie_guard) = rpc::load_or_create_auth(
            config.rpc_user.clone(),
            config.rpc_pass.clone(),
            data_dir,
            config.rpc_cookie_file.as_deref(),
            network,
        )?;
        let _rpc_info_guard = match config.rpc_info_file.as_deref() {
            Some(info_path) => Some(rpc::write_rpc_info_file(info_path, data_dir, rpc_addr)?),
            None => None,
        };
        let rpc_allowlist = rpc::RpcAllowList::from_allow_ips(&config.rpc_allow_ips)
            .map_err(|err| err.to_string())?;
        (
            rpc_addr,
            rpc_auth,
            rpc_allowlist,
            _rpc_info_guard,
            _rpc_cookie_guard,
        )
    };

    {
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut sigterm = match signal(SignalKind::terminate()) {
                    Ok(signal) => signal,
                    Err(err) => {
                        log_warn!("failed to install SIGTERM handler: {err}");
                        let _ = tokio::signal::ctrl_c().await;
                        let _ = shutdown_tx.send(true);
                        return;
                    }
                };
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = sigterm.recv() => {},
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }

            log_info!("Signal received; requesting shutdown.");
            let _ = shutdown_tx.send(true);
        });
    }

    #[cfg(feature = "operator")]
    if !rpc_addr.ip().is_loopback() && config.rpc_allow_ips.is_empty() {
        log_warn!(
            "Warning: RPC is bound to {} but no rpcallowip is set; only localhost connections will be permitted",
            rpc_addr
        );
    }

    let validation_metrics = Arc::new(ValidationMetrics::default());
    let connect_metrics = Arc::new(ConnectMetrics::default());
    let write_lock = Arc::new(Mutex::new(()));
    let sync_metrics = Arc::new(SyncMetrics::default());
    let header_metrics = Arc::new(HeaderMetrics::default());

    let mempool = Arc::new(Mutex::new(mempool::Mempool::new(config.mempool_max_bytes)));
    let mut mempool_policy =
        mempool::MempoolPolicy::standard(config.min_relay_fee_per_kb, config.require_standard);
    mempool_policy.limit_free_relay_kb_per_minute = config.limit_free_relay_kb_per_minute;
    let mempool_policy = Arc::new(mempool_policy);
    let mempool_metrics = Arc::new(stats::MempoolMetrics::default());

    let fee_estimates_path = data_dir.join(FEE_ESTIMATES_FILE_NAME);
    let fee_estimator =
        match fee_estimator::FeeEstimator::load(&fee_estimates_path, config.min_relay_fee_per_kb) {
            Ok(estimator) => estimator,
            Err(err) => {
                log_warn!(
                    "failed to load fee estimates from {}: {err}",
                    fee_estimates_path.display()
                );
                fee_estimator::FeeEstimator::new(config.min_relay_fee_per_kb)
            }
        };
    let fee_estimator = Arc::new(Mutex::new(fee_estimator));

    let (tx_announce, _) = broadcast::channel::<Hash256>(TX_ANNOUNCE_QUEUE);
    let (block_announce, _) = broadcast::channel::<Hash256>(256);
    let _ = BLOCK_ANNOUNCE.set(block_announce.clone());

    #[cfg(feature = "operator")]
    let (wallet, watchtower_engine) = {
        let wallet_start = Instant::now();
        let wallet = wallet::Wallet::load_or_create(data_dir, config.network)
            .map_err(|err| err.to_string())?;
        log_info!(
            "Startup: loaded wallet in {}ms",
            wallet_start.elapsed().as_millis()
        );
        let wallet = Arc::new(Mutex::new(wallet));

        let watchtower_engine = Arc::new(watchtower::WatchtowerEngine::load_or_new(
            data_dir.to_path_buf(),
            watchtower::WatchtowerConfig {
                initial_targets: config.watchtower_targets.clone(),
                webhook: config.watchtower_webhook.clone(),
                confirm_warn_blocks: config.watchtower_confirm_warn_blocks,
                alert_cooldown_secs: watchtower::DEFAULT_ALERT_COOLDOWN_SECS,
            },
        ));
        let _ = WATCHTOWER.set(Arc::clone(&watchtower_engine));
        if watchtower_engine.has_targets() {
            log_info!(
            "FluxNode Watchtower initialized with {} watched target(s) (confirm_warn_blocks={})",
            watchtower_engine.list_targets().len(),
            config.watchtower_confirm_warn_blocks
        );
        }
        (wallet, watchtower_engine)
    };

    #[cfg(feature = "operator")]
    let mempool_flags_tx = tui_channels.map(|(tui_init_tx, flags_tx, mempool_flags_rx)| {
        let _ = tui_init_tx.send(tui::TuiInit {
            chainstate: Arc::clone(&chainstate),
            store: Arc::clone(&store),
            sync_metrics: Arc::clone(&sync_metrics),
            header_metrics: Arc::clone(&header_metrics),
            validation_metrics: Arc::clone(&validation_metrics),
            connect_metrics: Arc::clone(&connect_metrics),
            mempool: Arc::clone(&mempool),
            mempool_policy: Arc::clone(&mempool_policy),
            mempool_metrics: Arc::clone(&mempool_metrics),
            fee_estimator: Arc::clone(&fee_estimator),
            tx_confirm_target: config.tx_confirm_target,
            mempool_flags_rx,
            wallet: Arc::clone(&wallet),
            tx_announce: tx_announce.clone(),
            watchtower: Arc::clone(&watchtower_engine),
        });
        flags_tx
    });

    #[cfg(feature = "operator")]
    proving::prepare(&config, fluxd_shielded::fetch_params)?;
    let params_start = Instant::now();
    // Consensus proof verification always uses compiled-in embedded verifying keys.
    let shielded_params =
        load_params(&config.params_dir, config.network).map_err(|err| err.to_string())?;
    log_info!(
        "Startup: loaded embedded shielded verifying keys in {}ms",
        params_start.elapsed().as_millis()
    );
    let flags = validation_flags(
        Arc::new(shielded_params),
        config.check_script,
        config.assume_valid_checkpoints,
        Some(Arc::clone(&validation_metrics)),
    );
    #[cfg(feature = "operator")]
    if let Some(tx) = mempool_flags_tx.as_ref() {
        let _ = tx.send(flags.clone());
    }

    if reindex_from_flatfiles {
        reindex_blocks_from_flatfiles(
            chainstate.as_ref(),
            &blocks_path,
            params.as_ref(),
            &flags,
            write_lock.as_ref(),
            (config.ibd_batch_mb as usize).saturating_mul(1024 * 1024),
        )?;
    }

    if !reindex_from_flatfiles {
        if config.reindex_txindex {
            rebuild_txindex(chainstate.as_ref(), write_lock.as_ref())?;
        }
        if config.reindex_spentindex {
            rebuild_spentindex(chainstate.as_ref(), write_lock.as_ref())?;
        }
        if config.reindex_addressindex {
            rebuild_addressindex(chainstate.as_ref(), write_lock.as_ref())?;
        }
        if config.reindex_timestampindex {
            secondary_indexes::rebuild_timestamps(chainstate.as_ref(), write_lock.as_ref())?;
        }
        if config.reindex_blockfilterindex {
            rebuild_blockfilterindex(chainstate.as_ref(), write_lock.as_ref())?;
        }
    }

    // The first normal RPC request must see a committed chain tip. The
    // pre-genesis snapshot import server returns earlier in startup.
    ensure_genesis(
        &chainstate,
        params.as_ref(),
        &flags,
        Some(&connect_metrics),
        &write_lock,
    )?;
    let discarded = chainstate
        .prepare_header_sync(&params.consensus)
        .map_err(|e| e.to_string())?;
    if discarded > 0 {
        log_info!("Re-requesting {discarded} legacy headers with authenticated ancestry");
    }
    secondary_indexes::report_readiness(&chainstate)?;
    if chainstate_options.block_filter_index {
        peer_registry.track_filter_index(&chainstate);
    }

    #[cfg(feature = "operator")]
    {
        let chainstate = Arc::clone(&chainstate);
        let store = Arc::clone(&store);
        let write_lock = Arc::clone(&write_lock);
        let mempool = Arc::clone(&mempool);
        let mempool_policy = Arc::clone(&mempool_policy);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let header_metrics = Arc::clone(&header_metrics);
        let fee_estimator = Arc::clone(&fee_estimator);
        let mempool_flags = flags.clone();
        let miner_address = config.miner_address.clone();
        let tx_confirm_target = config.tx_confirm_target;
        let params = params.as_ref().clone();
        let data_dir = data_dir.clone();
        let export_dir = config.export_dir.clone();
        let params_dir = config.params_dir.clone();
        let net_totals = Arc::clone(&net_totals);
        let peer_registry = Arc::clone(&peer_registry);
        let header_peer_book = Arc::clone(&header_peer_book);
        let addr_book = Arc::clone(&addr_book);
        let added_nodes = Arc::clone(&added_nodes);
        let tx_announce = tx_announce.clone();
        let wallet = Arc::clone(&wallet);
        let watchtower = Arc::clone(&watchtower_engine);
        let assumeutxo_mismatch = Arc::clone(&assumeutxo_mismatch);
        let assumeutxo_bg_health = Arc::clone(&assumeutxo_bg_health);
        let shutdown_tx = shutdown_tx.clone();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rpc runtime");
            runtime.block_on(async move {
                if let Err(err) = rpc::serve_rpc(
                    rpc_addr,
                    rpc_auth,
                    rpc_allowlist,
                    chainstate,
                    store,
                    write_lock,
                    mempool,
                    mempool_policy,
                    mempool_metrics,
                    header_metrics,
                    fee_estimator,
                    tx_confirm_target,
                    mempool_flags,
                    miner_address,
                    params,
                    data_dir,
                    export_dir,
                    params_dir,
                    net_totals,
                    peer_registry,
                    header_peer_book,
                    addr_book,
                    added_nodes,
                    tx_announce,
                    wallet,
                    watchtower,
                    assumeutxo_mismatch,
                    assumeutxo_bg_health,
                    shutdown_tx,
                )
                .await
                {
                    log_error!("{err}");
                }
            });
        });
    }
    let verify_settings = resolve_verify_settings(
        &config,
        getdata_batch,
        inflight_per_peer,
        block_peers_target,
    );
    log_info!(
        "Worker settings: header_verify_workers={} verify_workers={} shielded_workers={} verify_queue={}",
        header_verify_workers,
        verify_settings.verify_workers,
        verify_settings.shielded_workers,
        verify_settings.verify_queue
    );

    if chainstate
        .utxo_stats()
        .map_err(|err| err.to_string())?
        .is_none()
    {
        log_info!("UTXO stats missing; rebuilding from UTXO set (one-time).");
        let _guard = write_lock
            .lock()
            .map_err(|_| "write lock poisoned".to_string())?;
        chainstate
            .ensure_utxo_stats()
            .map_err(|err| err.to_string())?;
        log_info!("UTXO stats rebuilt.");
    }

    if chainstate
        .value_pools()
        .map_err(|err| err.to_string())?
        .is_none()
    {
        log_info!("Shielded value pools missing; rebuilding from blocks (one-time).");
        let _guard = write_lock
            .lock()
            .map_err(|_| "write lock poisoned".to_string())?;
        chainstate
            .ensure_value_pools()
            .map_err(|err| err.to_string())?;
        log_info!("Shielded value pools rebuilt.");
    }

    if config.mempool_persist_interval_secs > 0 {
        match load_mempool_file(&mempool_path) {
            Ok(raws) => {
                if !raws.is_empty() {
                    log_info!(
                        "Loading {} mempool tx(s) from {}",
                        raws.len(),
                        mempool_path.display()
                    );
                }
                let (accepted, rejected, evicted, evicted_bytes) = reload_mempool_raw_txs(
                    chainstate.as_ref(),
                    params.as_ref(),
                    &flags,
                    mempool_policy.as_ref(),
                    mempool.as_ref(),
                    fee_estimator.as_ref(),
                    raws,
                );
                if accepted > 0 || rejected > 0 || evicted > 0 {
                    log_info!(
                        "Mempool load complete: accepted {} rejected {} evicted {} ({} bytes)",
                        accepted,
                        rejected,
                        evicted,
                        evicted_bytes
                    );
                }
                if accepted > 0 {
                    mempool_metrics.note_loaded(accepted);
                }
                if rejected > 0 {
                    mempool_metrics.note_load_reject(rejected);
                }
                if evicted > 0 {
                    mempool_metrics.note_evicted(evicted, evicted_bytes);
                }

                if rejected > 0 || evicted > 0 {
                    let snapshot = match mempool.lock() {
                        Ok(guard) => guard.snapshot_topological(),
                        Err(_) => {
                            log_warn!("mempool lock poisoned; skipping mempool rewrite");
                            Vec::new()
                        }
                    };
                    match save_mempool_file(&mempool_path, &snapshot) {
                        Ok(bytes) => mempool_metrics.note_persisted(bytes as u64),
                        Err(err) => {
                            log_warn!(
                                "failed to rewrite {} after load: {err}",
                                mempool_path.display()
                            );
                        }
                    }
                }
            }
            Err(err) => log_warn!("failed to load mempool file: {err}"),
        }

        let mempool = Arc::clone(&mempool);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let mempool_path = mempool_path.clone();
        let interval_secs = config.mempool_persist_interval_secs;
        thread::spawn(move || {
            persist_mempool_loop(mempool, mempool_metrics, mempool_path, interval_secs)
        });
    }

    if config.fee_estimates_persist_interval_secs > 0 {
        let fee_estimator = Arc::clone(&fee_estimator);
        let fee_estimates_path = fee_estimates_path.clone();
        let interval_secs = config.fee_estimates_persist_interval_secs;
        thread::spawn(move || {
            persist_fee_estimates_loop(fee_estimator, fee_estimates_path, interval_secs)
        });
    }

    spawn_status_logger(
        Arc::clone(&chainstate),
        Arc::clone(&store),
        Arc::clone(&sync_metrics),
        Arc::clone(&header_metrics),
        Arc::clone(&validation_metrics),
        Arc::clone(&connect_metrics),
        Arc::clone(&mempool),
        Arc::clone(&mempool_metrics),
        network,
        backend,
        start_time,
        status_interval_secs,
    );

    #[cfg(feature = "operator")]
    let _dashboard_files_guard = {
        let electrum_ctx = Arc::new(electrum::ElectrumContext {
            chainstate: Arc::clone(&chainstate),
            mempool: Arc::clone(&mempool),
            mempool_policy: Arc::clone(&mempool_policy),
            mempool_metrics: Arc::clone(&mempool_metrics),
            fee_estimator: Arc::clone(&fee_estimator),
            mempool_flags: flags.clone(),
            chain_params: Arc::clone(&params),
            tx_announce: tx_announce.clone(),
            block_announce: block_announce.clone(),
            header_cp_cache: Arc::new(electrum::HeaderCheckpointCache::default()),
            touched_cache: Arc::new(electrum::TouchedScripthashCache::default()),
        });

        let privacy_mode = config.tor || active_proxy.is_some();
        for (flag, addr_opt) in [
            ("--dashboard-addr", dashboard_addr),
            ("--electrum-addr", config.electrum_addr),
            ("--esplora-addr", config.esplora_addr),
        ] {
            if let Some(addr) = addr_opt {
                if let Some(warn) = fluxd_p2p::service::validate_tor_service_bind(
                    flag,
                    addr,
                    privacy_mode,
                    config.allow_non_loopback_in_tor,
                )? {
                    log_warn!("{warn}");
                }
            }
        }
        if (config.electrum_addr.is_some()
            || config.esplora_addr.is_some()
            || (dashboard_addr.is_some() && config.esplora_enabled))
            && (!chainstate.index_ready(SecondaryIndex::Tx)
                || !chainstate.index_ready(SecondaryIndex::Address))
        {
            log_warn!(
            "Electrum/Esplora queries require complete txindex and addressindex. Enable both and rebuild missing history."
        );
        }

        let dashboard_files = if let Some(addr) = dashboard_addr {
            let _ = DASHBOARD_ADDR.set(addr);
            if config.esplora_enabled {
                ESPLORA_ENABLED.store(true, AtomicOrdering::Relaxed);
            }
            let dash_addr_path = data_dir.join(DASHBOARD_ADDR_FILE_NAME);
            if let Err(err) = private_file::write_private_file_atomic(
                &dash_addr_path,
                format!("{addr}\n").as_bytes(),
            ) {
                log_warn!("failed to write {}: {err}", dash_addr_path.display());
            }
            let dash_token_path = data_dir.join(DASHBOARD_TOKEN_FILE_NAME);
            let attach_token = Arc::new(generate_dashboard_attach_token());
            let token_payload = zeroize::Zeroizing::new(format!("{}\n", attach_token.as_str()));
            let serve_attach_token = match private_file::write_private_file_atomic(
                &dash_token_path,
                token_payload.as_bytes(),
            ) {
                Ok(()) => Some(Arc::clone(&attach_token)),
                Err(err) => {
                    log_warn!(
                        "failed to write {}: {err} (local TUI auto-attach disabled)",
                        dash_token_path.display()
                    );
                    None
                }
            };
            let chainstate = Arc::clone(&chainstate);
            let store = Arc::clone(&store);
            let sync_metrics = Arc::clone(&sync_metrics);
            let header_metrics = Arc::clone(&header_metrics);
            let validation_metrics = Arc::clone(&validation_metrics);
            let connect_metrics = Arc::clone(&connect_metrics);
            let mempool = Arc::clone(&mempool);
            let mempool_metrics = Arc::clone(&mempool_metrics);
            let net_totals = Arc::clone(&net_totals);
            let peer_registry = Arc::clone(&peer_registry);
            let esplora_ctx = Arc::clone(&electrum_ctx);
            let esplora_enabled = config.esplora_enabled;
            let dash_shutdown = shutdown_rx.clone();
            thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("dashboard runtime");
                runtime.block_on(async move {
                    if let Err(err) = dashboard::serve_dashboard(
                        addr,
                        chainstate,
                        store,
                        sync_metrics,
                        header_metrics,
                        validation_metrics,
                        connect_metrics,
                        mempool,
                        mempool_metrics,
                        net_totals,
                        peer_registry,
                        network,
                        backend,
                        start_time,
                        esplora_ctx,
                        esplora_enabled,
                        serve_attach_token,
                        dash_shutdown,
                    )
                    .await
                    {
                        log_error!("{err}");
                    }
                });
            });
            Some(DashboardFilesGuard {
                addr_path: dash_addr_path,
                token_path: dash_token_path,
            })
        } else {
            None
        };

        if let Some(addr) = config.electrum_addr {
            let _ = ELECTRUM_ADDR.set(addr);
            let ctx = Arc::clone(&electrum_ctx);
            let electrum_shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                if let Err(err) = electrum::serve_electrum(addr, ctx, electrum_shutdown).await {
                    log_error!("{err}");
                }
            });
        }

        if let Some(addr) = config.esplora_addr {
            let _ = ESPLORA_ADDR.set(addr);
            ESPLORA_ENABLED.store(true, AtomicOrdering::Relaxed);
            let ctx = Arc::clone(&electrum_ctx);
            let esplora_shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                if let Err(err) = electrum::serve_esplora(addr, ctx, esplora_shutdown).await {
                    log_error!("{err}");
                }
            });
        }
        dashboard_files
    };

    let mut tor_hidden_service_handle: Option<tokio::task::JoinHandle<()>> = None;
    if config.tor_listen && active_proxy.is_some() {
        // Hard privacy invariant: when --tor-listen is active, bind inbound P2P strictly to
        // 127.0.0.1:<port> (never 0.0.0.0 or any public interface) and never initialize
        // clearnet external IP discovery.
        let local_port = config
            .p2p_addr
            .map(|a| a.port())
            .unwrap_or(params.default_port);
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
        let listener = p2p_server::bind_inbound_p2p(bind_addr).await?;
        let bound_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(local_port);
        let control_addr = config
            .tor_control
            .unwrap_or_else(tor_control::default_tor_control_addr);
        tor_control::validate_tor_control_addr(control_addr, config.allow_remote_tor_control)?;
        if !control_addr.ip().is_loopback() {
            log_warn!(
                "Connecting to non-loopback Tor ControlPort {control_addr} (--allow-remote-tor-control enabled); ensure the link is protected by an encrypted tunnel"
            );
        }
        let resolved_tor_password = if let Some(pw_path) = config.tor_password_file.as_deref() {
            if config.tor_password.is_some() {
                log_warn!(
                    "Both --tor-password-file and --tor-password/torpassword are configured; preferring --tor-password-file ({}) and ignoring inline password",
                    pw_path.display()
                );
            }
            Some(tor_control::read_tor_password_file(pw_path)?)
        } else if let Some(pw) = config.tor_password.as_ref() {
            if config.tor_password_from_argv {
                log_warn!(
                    "Passing --tor-password on the command line exposes credentials in process listings; prefer --tor-password-file or SAFECOOKIE authentication"
                );
            }
            Some(pw.clone())
        } else {
            None
        };
        let mut hs_cfg = tor_control::TorHiddenServiceConfig::new(
            control_addr,
            tor_control::TorControlAuth {
                password: resolved_tor_password,
                cookie_file: config.tor_cookie.clone(),
                allow_null_auth: config.tor_allow_null_auth,
            },
            params.default_port,
            bound_port,
            Some(data_dir.join(tor_control::ONION_KEY_FILE_NAME)),
        );
        hs_cfg.allow_remote_control = config.allow_remote_tor_control;
        let (shared_local_onion, hs_handle) = tor_control::start_tor_hidden_service_shared(
            hs_cfg,
            Some(Arc::new(update_configured_local_onion)),
            shutdown_rx.clone(),
        )
        .await
        .map_err(|err| {
            format!(
                "Failed to establish Tor v3 hidden service (--tor-listen) via ControlPort {control_addr}: {err}\n\
                 Refusing to start without an active Tor hidden service. \
                 Ensure Tor ControlPort is enabled (`ControlPort 9051` and `CookieAuthentication 1` in torrc) \
                 or pass --tor-control / --tor-cookie / --tor-password-file."
            )
        })?;
        let local_onion = shared_local_onion.get();
        tor_hidden_service_handle = Some(hs_handle);
        log_info!(
            "Tor v3 hidden service active: {} (forwarding port {} -> 127.0.0.1:{}; run `fluxd-cli getnetworkinfo` or reveal in TUI for full address)",
            local_onion.redacted_display_addr(),
            local_onion.port,
            bound_port
        );

        let onion_ctx = onion_book_opt
            .as_ref()
            .map(|(book, _)| p2p_server::InboundOnionContext {
                onion_book: Arc::clone(book),
                local_onion: Some(shared_local_onion),
            });
        let chainstate = Arc::clone(&chainstate);
        let params = Arc::clone(&params);
        let addr_book = Arc::clone(&addr_book);
        let peer_book = Arc::clone(&header_peer_book);
        let peer_registry = Arc::clone(&peer_registry);
        let net_totals = Arc::clone(&net_totals);
        let max_connections = config.max_connections;
        let mempool = Arc::clone(&mempool);
        let mempool_policy = Arc::clone(&mempool_policy);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let fee_estimator = Arc::clone(&fee_estimator);
        let flags = flags.clone();
        let tx_announce = tx_announce.clone();
        let block_announce = block_announce.clone();
        let p2p_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(err) = p2p_server::serve_inbound_p2p(
                listener,
                chainstate,
                params,
                addr_book,
                onion_ctx,
                peer_book,
                peer_registry,
                net_totals,
                max_connections,
                mempool,
                mempool_policy,
                mempool_metrics,
                fee_estimator,
                flags,
                tx_announce,
                block_announce,
                p2p_shutdown,
            )
            .await
            {
                log_warn!("p2p listener stopped: {err}");
            }
        });
    } else if config.p2p_listen && active_proxy.is_none() {
        let bind_addr = config.p2p_addr.unwrap_or_else(|| {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), params.default_port)
        });
        let listener = p2p_server::bind_inbound_p2p(bind_addr).await?;
        let listen_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(bind_addr.port());
        if !bind_addr.ip().is_loopback() {
            let _ = EXTERNAL_IP_TRACKER.set(Mutex::new(ExternalIpTracker::new(
                Some(listen_port),
                config.external_ip,
            )));
            if let Some(ext_ip) = config.external_ip {
                log_info!("Advertising configured external P2P endpoint {ext_ip}:{listen_port}");
            }
        }
        let chainstate = Arc::clone(&chainstate);
        let params = Arc::clone(&params);
        let addr_book = Arc::clone(&addr_book);
        let peer_book = Arc::clone(&header_peer_book);
        let peer_registry = Arc::clone(&peer_registry);
        let net_totals = Arc::clone(&net_totals);
        let max_connections = config.max_connections;
        let mempool = Arc::clone(&mempool);
        let mempool_policy = Arc::clone(&mempool_policy);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let fee_estimator = Arc::clone(&fee_estimator);
        let flags = flags.clone();
        let tx_announce = tx_announce.clone();
        let block_announce = block_announce.clone();
        let p2p_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(err) = p2p_server::serve_inbound_p2p(
                listener,
                chainstate,
                params,
                addr_book,
                None,
                peer_book,
                peer_registry,
                net_totals,
                max_connections,
                mempool,
                mempool_policy,
                mempool_metrics,
                fee_estimator,
                flags,
                tx_announce,
                block_announce,
                p2p_shutdown,
            )
            .await
            {
                log_warn!("p2p listener stopped: {err}");
            }
        });
    } else {
        log_info!("P2P listener disabled (--no-p2p-listen)");
    }

    let assumeutxo_activate_notify = Arc::new(Notify::new());
    let _ = ASSUMEUTXO_ACTIVATE_NOTIFY.set(Arc::clone(&assumeutxo_activate_notify));

    // Explicit regtest fixtures are dial targets only. Never place them in
    // the routable address book, advertise them or bypass a configured proxy.
    let manual_loopback: Arc<[SocketAddr]> = config
        .addnode_nodes
        .iter()
        .filter(|_| network == Network::Regtest && active_proxy.is_none())
        .filter_map(|node| node.parse::<SocketAddr>().ok())
        .filter(|addr| addr.ip().is_loopback() && addr.port() != 0)
        .collect();
    let block_peer_ctx = PeerContext {
        manual_loopback: Arc::clone(&manual_loopback),
        net_totals: Arc::clone(&net_totals),
        registry: Arc::clone(&peer_registry),
        kind: PeerKind::Block,
    };
    let header_peer_ctx = PeerContext {
        manual_loopback: Arc::clone(&manual_loopback),
        net_totals: Arc::clone(&net_totals),
        registry: Arc::clone(&peer_registry),
        kind: PeerKind::Header,
    };

    let mut assumeutxo_bg_handle: Option<tokio::task::JoinHandle<()>> = Some(tokio::spawn(
        assumeutxo_bg::assumeutxo_background_loop(assumeutxo_bg::BackgroundVerifyConfig {
            primary_chainstate: Arc::clone(&chainstate),
            write_lock: Arc::clone(&write_lock),
            params: Arc::clone(&params),
            flags: flags.clone(),
            backend,
            data_dir: data_dir.clone(),
            addr_book: Arc::clone(&addr_book),
            header_peer_book: Arc::clone(&header_peer_book),
            peer_ctx: block_peer_ctx.clone(),
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx: shutdown_rx.clone(),
            activate_notify: Arc::clone(&assumeutxo_activate_notify),
            mismatch_detected: Arc::clone(&assumeutxo_mismatch),
            health: Arc::clone(&assumeutxo_bg_health),
            stall_warn_interval: None,
            #[cfg(test)]
            test_fault_hook: None,
        }),
    ));

    let start_height = start_height(&chainstate)?;
    let min_peer_height = chainstate
        .best_header()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(start_height);
    let mut retry_delay = Duration::from_secs(1);
    let initial_peer_count = block_peers_target.saturating_add(1);
    let mut peer_connect_shutdown = shutdown_rx.clone();
    let (mut block_peer, mut block_peers) = loop {
        if *peer_connect_shutdown.borrow() {
            sync_on_shutdown(chainstate.as_ref(), &write_lock)?;
            if assumeutxo_mismatch.load(AtomicOrdering::Acquire) {
                return Err(
                    "AssumeUTXO background verification detected a state mismatch and triggered fail-closed shutdown. \
                     Wipe ONLY `db/`, `blocks/`, and `assumeutxo-verify/` (preserve `wallet.dat`, `pq_vault.json`, `ssp_vault.json`, and `flux.conf`) \
                     and re-sync from genesis or a verified snapshot."
                        .to_string(),
                );
            }
            return Ok(());
        }
        match connect_to_peers(
            params.as_ref(),
            initial_peer_count,
            start_height,
            min_peer_height,
            Some(addr_book.as_ref()),
            &block_peer_ctx,
            Some(header_peer_book.as_ref()),
        )
        .await
        {
            Ok(mut peers) if !peers.is_empty() => {
                // Select primary block peer randomly among eligible peers meeting the local/median
                // height filter rather than rewarding the highest claimed `start_height`.
                let require_full = params.network != Network::Regtest
                    && min_peer_height > start_height.saturating_add(288);
                let primary_idx =
                    select_peer_index_randomized(&peers, start_height, false, require_full)
                        .unwrap_or(0);
                let primary = peers.swap_remove(primary_idx);
                peers.shuffle(&mut rand::thread_rng());
                peers.truncate(block_peers_target);
                break (primary, peers);
            }
            Ok(_) => {
                if *peer_connect_shutdown.borrow() {
                    continue;
                }
                log_warn!(
                    "block peer connect returned no peers; retrying in {}s",
                    retry_delay.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(retry_delay) => {}
                    _ = peer_connect_shutdown.changed() => {}
                }
                retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(30));
            }
            Err(err) => {
                if *peer_connect_shutdown.borrow() {
                    continue;
                }
                log_warn!(
                    "block peer connect failed: {err}; retrying in {}s",
                    retry_delay.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(retry_delay) => {}
                    _ = peer_connect_shutdown.changed() => {}
                }
                retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(30));
            }
        }
    };
    log_info!(
        "Block peer pool ready: primary {} (height {}, rtt {}ms, ver {} {}) + {} parallel peer(s)",
        block_peer.display_addr(),
        block_peer.remote_height(),
        block_peer.handshake_rtt_ms(),
        block_peer.remote_version(),
        block_peer.remote_user_agent(),
        block_peers.len()
    );

    let header_allow_addr_book = config.header_peer_addrs.is_empty();
    let seed_addrs = if !config.header_peer_addrs.is_empty() {
        match parse_peer_addrs(&config.header_peer_addrs, params.default_port) {
            Ok(addrs) => {
                for &addr in &addrs {
                    peer_registry.note_peer_v2_capable(addr);
                }
                log_info!("Using {} header peer(s) from --header-peer", addrs.len());
                addrs
            }
            Err(err) => {
                log_warn!("header peer override failed: {err}");
                Vec::new()
            }
        }
    } else {
        match resolve_seed_addresses(&params).await {
            Ok(addrs) => addrs,
            Err(err) => {
                log_warn!("seed resolve failed: {err}");
                Vec::new()
            }
        }
    };
    let seed_addrs = Arc::new(seed_addrs);
    let addr_book_handle = Arc::clone(&addr_book);
    let addr_seeds = Arc::clone(&seed_addrs);
    let addr_params = Arc::clone(&params);
    let addr_peer_ctx = header_peer_ctx.clone();
    tokio::spawn(async move {
        if let Err(err) = addr_discovery_loop(
            addr_params,
            addr_seeds,
            addr_book_handle,
            start_height,
            addr_peer_ctx,
        )
        .await
        {
            log_warn!("addr discovery stopped: {err}");
        }
    });
    let header_cursor = Arc::new(Mutex::new(init_header_cursor(
        chainstate.as_ref(),
        params.as_ref(),
    )?));

    let header_peers = header_peers_target.max(1);
    log_info!(
        "Header sync using 1 active worker (peer probe target {})",
        header_peers
    );
    let header_notify = Arc::new(Notify::new());
    let block_notify = Arc::new(Notify::new());
    let _ = BLOCK_NOTIFY.set(Arc::clone(&block_notify));
    chainstate.on_header_rewind({
        let blocks = Arc::clone(&block_notify);
        let headers = Arc::clone(&header_notify);
        move || {
            blocks.notify_waiters();
            headers.notify_waiters();
        }
    });
    let header_supervisor_chainstate = Arc::clone(&chainstate);
    let header_supervisor_params = Arc::clone(&params);
    let header_supervisor_seeds = Arc::clone(&seed_addrs);
    let header_supervisor_addr_book = Arc::clone(&addr_book);
    let header_supervisor_peer_book = Arc::clone(&header_peer_book);
    let header_supervisor_lock = Arc::clone(&write_lock);
    let header_supervisor_cursor = Arc::clone(&header_cursor);
    let header_supervisor_metrics = Arc::clone(&header_metrics);
    let header_supervisor_notify = Arc::clone(&header_notify);
    let header_supervisor_peer_ctx = header_peer_ctx.clone();
    let header_supervisor_shutdown_tx = shutdown_tx.clone();
    let header_supervisor_shutdown_rx = shutdown_rx.clone();
    let mut header_supervisor_handle: Option<tokio::task::JoinHandle<()>> =
        Some(tokio::spawn(async move {
            supervise_header_pipeline(
                header_supervisor_chainstate,
                header_supervisor_params,
                header_supervisor_seeds,
                header_supervisor_addr_book,
                header_allow_addr_book,
                header_supervisor_peer_book,
                header_supervisor_lock,
                header_lead,
                header_peers,
                header_verify_workers,
                header_supervisor_cursor,
                header_supervisor_metrics,
                header_supervisor_notify,
                header_supervisor_peer_ctx,
                header_supervisor_shutdown_tx,
                header_supervisor_shutdown_rx,
            )
            .await;
        }));

    if config.tx_peers > 0 {
        let relay_peer_ctx = PeerContext {
            manual_loopback,
            net_totals: Arc::clone(&net_totals),
            registry: Arc::clone(&peer_registry),
            kind: PeerKind::Relay,
        };
        let relay_chainstate = Arc::clone(&chainstate);
        let relay_params = Arc::clone(&params);
        let relay_addr_book = Arc::clone(&addr_book);
        let relay_peer_book = Arc::clone(&header_peer_book);
        let relay_mempool = Arc::clone(&mempool);
        let relay_mempool_policy = Arc::clone(&mempool_policy);
        let relay_mempool_metrics = Arc::clone(&mempool_metrics);
        let relay_fee_estimator = Arc::clone(&fee_estimator);
        let relay_flags = flags.clone();
        let relay_tx_announce = tx_announce.clone();
        let relay_block_announce = block_announce.clone();
        let relay_target = config.tx_peers;
        let mut relay_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let relay = tx_relay::tx_relay_loop(
                relay_chainstate,
                relay_params,
                relay_addr_book,
                relay_peer_book,
                relay_peer_ctx,
                relay_mempool,
                relay_mempool_policy,
                relay_mempool_metrics,
                relay_fee_estimator,
                relay_flags,
                relay_tx_announce,
                relay_block_announce,
                relay_target,
            );
            tokio::select! {
                biased;
                _ = relay_shutdown.wait_for(|stop| *stop) => {}
                result = relay => {
                    if let Err(err) = result {
                        log_warn!("tx relay stopped: {err}");
                    }
                }
            }
        });
    }

    #[cfg(feature = "operator")]
    let watchtower_handle = tokio::spawn(watchtower::watchtower_loop(
        watchtower_engine,
        Arc::clone(&chainstate),
        Arc::clone(&params),
        Arc::clone(&block_notify),
        shutdown_rx.clone(),
    ));

    let mut active_fluxnode_handle: Option<tokio::task::JoinHandle<()>> = None;
    let mut pon_minter_handle: Option<tokio::task::JoinHandle<()>> = None;
    let active_identity = if config.active_fluxnode.enabled {
        let identity = Arc::new(active_fluxnode::ActiveFluxnodeIdentity::from_config(
            &config.active_fluxnode,
            config.network,
        )?);
        // Zeroize and release plaintext operator WIF from `config` immediately after key init.
        config.active_fluxnode.clear_secret();
        let _ = ACTIVE_FLUXNODE.set(Arc::clone(&identity));
        log_info!(
            "Active FluxNode enabled for collateral {}:{} (arcane={}, ponminter={})",
            hash256_to_hex(&identity.collateral.hash),
            identity.collateral.index,
            identity.arcane,
            identity.pon_minter_enabled
        );
        let af_identity = Arc::clone(&identity);
        let af_chainstate = Arc::clone(&chainstate);
        let af_mempool = Arc::clone(&mempool);
        let af_policy = Arc::clone(&mempool_policy);
        let af_params = Arc::clone(&params);
        let af_flags = flags.clone();
        let af_tx_announce = tx_announce.clone();
        let af_block_notify = Arc::clone(&block_notify);
        let af_shutdown = shutdown_rx.clone();
        active_fluxnode_handle = Some(tokio::spawn(async move {
            active_fluxnode::active_fluxnode_loop(
                af_identity,
                af_chainstate,
                af_mempool,
                af_policy,
                af_params,
                af_flags,
                af_tx_announce,
                af_block_notify,
                af_shutdown,
            )
            .await;
        }));
        if identity.pon_minter_enabled {
            let pm_identity = Arc::clone(&identity);
            let pm_chainstate = Arc::clone(&chainstate);
            let pm_write_lock = Arc::clone(&write_lock);
            let pm_mempool = Arc::clone(&mempool);
            let pm_policy = Arc::clone(&mempool_policy);
            let pm_fee_estimator = Arc::clone(&fee_estimator);
            let pm_peer_registry = Arc::clone(&peer_registry);
            let pm_params = Arc::clone(&params);
            let pm_flags = flags.clone();
            let pm_block_announce = block_announce.clone();
            let pm_block_notify = Arc::clone(&block_notify);
            let pm_slot_state_path = data_dir.join(pon_minter::PON_LAST_SLOT_FILE_NAME);
            let pm_shutdown = shutdown_rx.clone();
            pon_minter_handle = Some(tokio::spawn(async move {
                pon_minter::pon_minter_loop(
                    pm_identity,
                    pm_chainstate,
                    pm_write_lock,
                    pm_mempool,
                    pm_policy,
                    pm_fee_estimator,
                    pm_peer_registry,
                    pm_params,
                    pm_flags,
                    pm_block_announce,
                    pm_block_notify,
                    pm_slot_state_path,
                    pm_shutdown,
                )
                .await;
            }));
        }
        Some(identity)
    } else {
        config.active_fluxnode.clear_secret();
        None
    };
    let _ = &active_identity;

    sync_chain(
        &mut block_peer,
        &mut block_peers,
        block_peers_target,
        Arc::clone(&chainstate),
        Arc::clone(&mempool),
        mempool_policy,
        Arc::clone(&fee_estimator),
        Arc::clone(&sync_metrics),
        Arc::clone(&params),
        Arc::clone(&addr_book),
        &block_peer_ctx,
        Some(header_peer_book.as_ref()),
        &flags,
        &verify_settings,
        Arc::clone(&connect_metrics),
        Arc::clone(&write_lock),
        Arc::clone(&header_cursor),
        Arc::clone(&header_notify),
        header_lead,
        getdata_batch,
        inflight_per_peer,
        shutdown_rx.clone(),
    )
    .await?;

    let anchor_addrs = select_anchor_peers(peer_registry.as_ref());
    if !anchor_addrs.is_empty() {
        if let Err(err) = save_anchors_file(&anchors_path, &anchor_addrs) {
            log_warn!("failed to save anchor peers on shutdown: {err}");
        }
    }

    if let Some((onion_book, onion_peers_path)) = &onion_book_opt {
        if !onion_book.is_empty() {
            if let Err(err) = onion_book.save_file(onion_peers_path) {
                log_warn!(
                    "failed to save {} on shutdown: {err}",
                    onion_peers_path.display()
                );
            }
        }
    }

    if *shutdown_rx.borrow() {
        if let Some(handle) = header_supervisor_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(handle) = tor_hidden_service_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        if let Some(handle) = pon_minter_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(handle) = active_fluxnode_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(handle) = assumeutxo_bg_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        #[cfg(feature = "operator")]
        let _ = tokio::time::timeout(Duration::from_secs(2), watchtower_handle).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    sync_on_shutdown(chainstate.as_ref(), &write_lock)?;

    if assumeutxo_mismatch.load(AtomicOrdering::Acquire) {
        return Err(
            "AssumeUTXO background verification detected a state mismatch and shut down fail-closed. \
             Wipe ONLY `db/`, `blocks/`, and `assumeutxo-verify/` (preserve `wallet.dat`, `pq_vault.json`, `ssp_vault.json`, and `flux.conf`) \
             and re-sync from genesis or a verified snapshot."
                .to_string(),
        );
    }

    Ok(())
}

fn sync_on_shutdown<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    let _guard = write_lock
        .lock()
        .map_err(|_| "chainstate write lock poisoned on shutdown".to_string())?;
    chainstate
        .sync()
        .map_err(|err| format!("failed to sync chainstate on shutdown: {err}"))
}

fn scan_supply<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
) -> Result<(), String> {
    let best = chainstate.best_block().map_err(|err| err.to_string())?;
    let Some(best) = best else {
        println!("No blocks found in the local database.");
        return Ok(());
    };
    if best.height < 0 {
        println!("No blocks found in the local database.");
        return Ok(());
    }

    let mut total_coinbase: i128 = 0;
    let mut total_expected: i128 = 0;
    let mut last_progress = Instant::now();

    for height in 0..=best.height {
        let hash = chainstate
            .height_hash(height)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing height index for height {height}"))?;
        let location = chainstate
            .block_location(&hash)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing block location for height {height}"))?;
        let bytes = chainstate
            .read_block(location)
            .map_err(|err| err.to_string())?;
        let block = Block::consensus_decode(&bytes).map_err(|err| err.to_string())?;
        let coinbase = block
            .transactions
            .first()
            .ok_or_else(|| format!("missing coinbase at height {height}"))?;
        let coinbase_value = tx_value_out_for_supply(coinbase)?;
        total_coinbase += coinbase_value as i128;

        let expected = block_subsidy(height, &params.consensus) as i128
            + exchange_fund_amount(height, &params.funding) as i128
            + foundation_fund_amount(height, &params.funding) as i128
            + swap_pool_amount(height as i64, &params.swap_pool) as i128;
        total_expected += expected;

        if height > 0 && height % 100_000 == 0 {
            println!(
                "Scanned height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    let delta = total_coinbase - total_expected;
    println!("Supply scan complete at height {}", best.height);
    println!(
        "Total coinbase out: {} ({})",
        total_coinbase,
        format_amount(total_coinbase)
    );
    println!(
        "Expected subsidy+funds: {} ({})",
        total_expected,
        format_amount(total_expected)
    );
    println!(
        "Coinbase minus expected: {} ({})",
        delta,
        format_amount(delta)
    );
    Ok(())
}

fn scan_fluxnodes<S: KeyValueStore>(chainstate: &ChainState<S>) -> Result<(), String> {
    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    if records.is_empty() {
        println!("No fluxnode records found in the local database.");
        return Ok(());
    }

    let mut total = 0usize;
    let mut confirmed_total = 0usize;
    let mut tier_total = [0usize; 3];
    let mut tier_confirmed = [0usize; 3];
    let mut collateral_value_zero = 0usize;

    let mut min_start: Option<u32> = None;
    let mut max_start: Option<u32> = None;
    let mut min_confirmed: Option<u32> = None;
    let mut max_confirmed: Option<u32> = None;
    let mut min_last_confirmed: Option<u32> = None;
    let mut max_last_confirmed: Option<u32> = None;
    let mut min_last_paid: Option<u32> = None;
    let mut max_last_paid: Option<u32> = None;

    for record in &records {
        total += 1;
        if record.collateral_value == 0 {
            collateral_value_zero += 1;
        }
        if (1..=3).contains(&record.tier) {
            tier_total[(record.tier - 1) as usize] += 1;
        }

        min_start = Some(min_start.map_or(record.start_height, |v| v.min(record.start_height)));
        max_start = Some(max_start.map_or(record.start_height, |v| v.max(record.start_height)));
        min_last_confirmed = Some(
            min_last_confirmed.map_or(record.last_confirmed_height, |v| {
                v.min(record.last_confirmed_height)
            }),
        );
        max_last_confirmed = Some(
            max_last_confirmed.map_or(record.last_confirmed_height, |v| {
                v.max(record.last_confirmed_height)
            }),
        );
        min_last_paid =
            Some(min_last_paid.map_or(record.last_paid_height, |v| v.min(record.last_paid_height)));
        max_last_paid =
            Some(max_last_paid.map_or(record.last_paid_height, |v| v.max(record.last_paid_height)));

        if record.confirmed_height > 0 {
            confirmed_total += 1;
            if (1..=3).contains(&record.tier) {
                tier_confirmed[(record.tier - 1) as usize] += 1;
            }
            min_confirmed = Some(
                min_confirmed.map_or(record.confirmed_height, |v| v.min(record.confirmed_height)),
            );
            max_confirmed = Some(
                max_confirmed.map_or(record.confirmed_height, |v| v.max(record.confirmed_height)),
            );
        }
    }

    println!("Fluxnode DB scan complete");
    println!("Total records: {total}");
    println!("Confirmed records: {confirmed_total}");
    println!(
        "Tier totals: cumulus={} nimbus={} stratus={}",
        tier_total[0], tier_total[1], tier_total[2]
    );
    println!(
        "Tier confirmed: cumulus={} nimbus={} stratus={}",
        tier_confirmed[0], tier_confirmed[1], tier_confirmed[2]
    );
    println!("Records with collateral_value=0: {collateral_value_zero}");
    if let (Some(min), Some(max)) = (min_start, max_start) {
        println!("start_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_confirmed, max_confirmed) {
        println!("confirmed_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_last_confirmed, max_last_confirmed) {
        println!("last_confirmed_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_last_paid, max_last_paid) {
        println!("last_paid_height range: {min}..{max}");
    }
    Ok(())
}

fn debug_find_fluxnode_payee_script<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    target_script: &[u8],
) -> Result<(), String> {
    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    if records.is_empty() {
        println!("No fluxnode records found in the local database.");
        return Ok(());
    }

    let mut matches = 0usize;
    for record in &records {
        let utxo = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?;

        let operator_pubkey = chainstate
            .fluxnode_key(record.operator_pubkey)
            .map_err(|err| err.to_string())?
            .unwrap_or_default();

        let mut candidate_scripts = Vec::new();
        if let Some(key) = record.p2sh_script {
            if let Some(redeem_script) = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
            {
                let script_hash = fluxd_primitives::hash::hash160(&redeem_script);
                let mut script = Vec::with_capacity(23);
                script.extend_from_slice(&[0xa9, 0x14]);
                script.extend_from_slice(&script_hash);
                script.push(0x87);
                candidate_scripts.push(("p2sh(redeem_script)", script));
            }
        }
        if let Some(key) = record.collateral_pubkey {
            if let Some(collateral_pubkey) = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
            {
                let pubkey_hash = fluxd_primitives::hash::hash160(&collateral_pubkey);
                let mut script = Vec::with_capacity(25);
                script.extend_from_slice(&[0x76, 0xa9, 0x14]);
                script.extend_from_slice(&pubkey_hash);
                script.extend_from_slice(&[0x88, 0xac]);
                candidate_scripts.push(("p2pkh(collateral_pubkey)", script));
            }
        }
        if let Some(utxo) = utxo.as_ref() {
            candidate_scripts.push(("collateral_utxo_script", utxo.script_pubkey.clone()));
        }

        let found = candidate_scripts
            .iter()
            .any(|(_, script)| script.as_slice() == target_script);
        if !found {
            continue;
        }

        matches += 1;
        println!(
            "Match {matches}: {}",
            outpoint_to_string(&record.collateral)
        );
        println!(
            "  tier={} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={}",
            record.tier,
            record.confirmed_height,
            record.last_confirmed_height,
            record.last_paid_height,
            record.collateral_value,
        );
        println!(
            "  operator_pubkey_hash160={}",
            hex_encode(&fluxd_primitives::hash::hash160(&operator_pubkey))
        );
        if let Some(utxo) = utxo {
            println!(
                "  utxo: value={} script={}",
                utxo.value,
                hex_encode(&utxo.script_pubkey)
            );
        } else {
            println!("  utxo: missing");
        }
        for (label, script) in candidate_scripts {
            let is_match = script.as_slice() == target_script;
            if is_match {
                println!("  script[{label}]=MATCH {}", hex_encode(&script));
            } else {
                println!("  script[{label}]={}", hex_encode(&script));
            }
        }
    }

    if matches == 0 {
        println!(
            "No fluxnode records matched script {}",
            hex_encode(target_script)
        );
    } else {
        println!("Total matches: {matches}");
    }

    Ok(())
}

fn debug_print_expected_fluxnode_payouts<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    height: i32,
) -> Result<(), String> {
    let payouts = chainstate
        .deterministic_fluxnode_payouts(height, params)
        .map_err(|err| err.to_string())?;
    if payouts.is_empty() {
        println!("No deterministic fluxnode payouts at height {height}");
        return Ok(());
    }

    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    let mut record_by_outpoint = HashMap::new();
    for record in records {
        record_by_outpoint.insert(outpoint_to_string(&record.collateral), record);
    }

    let block_value = fluxd_consensus::block_subsidy(height, &params.consensus);
    println!("Expected fluxnode payouts at height {height} (block_value={block_value})");
    for (tier, outpoint, script_pubkey, amount) in payouts {
        let key = outpoint_to_string(&outpoint);
        println!(
            "- tier={} outpoint={} amount={} script={}",
            tier,
            key,
            amount,
            hex_encode(&script_pubkey)
        );
        if let Some(record) = record_by_outpoint.get(&key) {
            println!(
                "  record: tier={} confirmed_height={} last_confirmed_height={} last_paid_height={} p2sh_script={} collateral_pubkey={}",
                record.tier,
                record.confirmed_height,
                record.last_confirmed_height,
                record.last_paid_height,
                record.p2sh_script.is_some(),
                record.collateral_pubkey.is_some()
            );
        } else {
            println!("  record: missing");
        }
    }

    Ok(())
}

fn debug_print_fluxnode_payee_candidates<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    tier: u8,
    height: i32,
    limit: usize,
) -> Result<(), String> {
    if !(1..=3).contains(&tier) {
        return Err(format!("invalid tier {tier} (expected 1..=3)"));
    }
    if height <= 0 {
        return Err(format!("invalid height {height} (expected > 0)"));
    }
    if limit == 0 {
        return Err("limit must be > 0".to_string());
    }

    let pay_height = height.saturating_sub(1);
    let pay_height_u32 =
        u32::try_from(pay_height).map_err(|_| "height out of range".to_string())?;
    let expiration = {
        use fluxd_consensus::constants::{
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4,
        };

        let upgrades = &params.consensus.upgrades;
        let count = if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Pon) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4
        } else if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Halving) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3
        } else if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Flux) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2
        } else {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1
        };
        u32::try_from(count).unwrap_or_default()
    };
    let expire_height_for_last_confirmed = |last_confirmed_height: u32| -> u32 {
        use fluxd_consensus::constants::{
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4,
        };

        let expiration_for_height = |height: u32| -> u32 {
            let height_i32 = i32::try_from(height).unwrap_or(i32::MAX);
            let upgrades = &params.consensus.upgrades;
            let count = if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Pon) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4
            } else if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Halving) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3
            } else if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Flux) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2
            } else {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1
            };
            u32::try_from(count).unwrap_or_default()
        };

        let mut expiration = expiration_for_height(last_confirmed_height);
        let mut expire_height = last_confirmed_height
            .saturating_add(expiration)
            .saturating_add(1);
        loop {
            let next_expiration = expiration_for_height(expire_height);
            if next_expiration == expiration {
                break;
            }
            expiration = next_expiration;
            expire_height = last_confirmed_height
                .saturating_add(expiration)
                .saturating_add(1);
        }
        expire_height
    };

    let mut candidates: Vec<FluxnodeRecord> = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?
        .into_iter()
        .filter(|record| record.tier == tier && record.confirmed_height > 0)
        .collect();

    candidates.sort_by(|a, b| {
        let a_has_last_paid = a.last_paid_height > 0;
        let b_has_last_paid = b.last_paid_height > 0;
        let a_comparator_height = if a_has_last_paid {
            a.last_paid_height
        } else {
            a.confirmed_height
        };
        let b_comparator_height = if b_has_last_paid {
            b.last_paid_height
        } else {
            b.confirmed_height
        };
        a_comparator_height
            .cmp(&b_comparator_height)
            .then_with(|| a_has_last_paid.cmp(&b_has_last_paid))
            .then_with(|| a.collateral.hash.cmp(&b.collateral.hash))
            .then_with(|| a.collateral.index.cmp(&b.collateral.index))
    });

    println!(
        "Fluxnode payee candidates tier={tier} height={height} (pay_height={pay_height} expiration={expiration})",
    );
    println!("Candidates scanned: {}", candidates.len());

    #[derive(Clone)]
    struct EligibleCandidate {
        idx: usize,
        outpoint: OutPoint,
        comparator_height: u32,
        has_last_paid: bool,
        confirmed_height: u32,
        last_confirmed_height: u32,
        last_paid_height: u32,
        collateral_value: i64,
        script: Vec<u8>,
        utxo_value: i64,
        utxo_script: Vec<u8>,
        is_p2sh: bool,
    }

    let mut eligible: Vec<EligibleCandidate> = Vec::new();
    for (idx, record) in candidates.iter().enumerate() {
        let expired =
            pay_height_u32 >= expire_height_for_last_confirmed(record.last_confirmed_height);
        if expired {
            continue;
        }
        let Some(utxo) = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?
        else {
            continue;
        };
        if !fluxd_consensus::fluxnode_collateral_matches_tier(
            pay_height,
            utxo.value,
            tier,
            &params.fluxnode,
        ) {
            continue;
        }

        let (script, is_p2sh) = if let Some(key) = record.p2sh_script {
            let redeem_script = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing fluxnode redeem script".to_string())?;
            let script_hash = fluxd_primitives::hash::hash160(&redeem_script);
            let mut script = Vec::with_capacity(23);
            script.extend_from_slice(&[0xa9, 0x14]);
            script.extend_from_slice(&script_hash);
            script.push(0x87);
            (script, true)
        } else {
            let collateral_key = record
                .collateral_pubkey
                .ok_or_else(|| "missing fluxnode collateral pubkey key".to_string())?;
            let pubkey_bytes = chainstate
                .fluxnode_key(collateral_key)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing fluxnode collateral pubkey bytes".to_string())?;
            let is_p2sh_signing_key = params.fluxnode.p2sh_public_keys.iter().any(|key| {
                parse_hex_bytes(key.key)
                    .as_ref()
                    .is_some_and(|expected| expected.as_slice() == pubkey_bytes.as_slice())
            });
            if is_p2sh_signing_key {
                (utxo.script_pubkey.clone(), true)
            } else {
                let pubkey_hash = fluxd_primitives::hash::hash160(&pubkey_bytes);
                let mut script = Vec::with_capacity(25);
                script.extend_from_slice(&[0x76, 0xa9, 0x14]);
                script.extend_from_slice(&pubkey_hash);
                script.extend_from_slice(&[0x88, 0xac]);
                (script, false)
            }
        };

        let has_last_paid = record.last_paid_height > 0;
        let comparator_height = if has_last_paid {
            record.last_paid_height
        } else {
            record.confirmed_height
        };
        eligible.push(EligibleCandidate {
            idx,
            outpoint: record.collateral.clone(),
            comparator_height,
            has_last_paid,
            confirmed_height: record.confirmed_height,
            last_confirmed_height: record.last_confirmed_height,
            last_paid_height: record.last_paid_height,
            collateral_value: record.collateral_value,
            script,
            utxo_value: utxo.value,
            utxo_script: utxo.script_pubkey.clone(),
            is_p2sh,
        });
        if eligible.len() >= 10 {
            break;
        }
    }

    for (idx, record) in candidates.iter().enumerate().take(limit) {
        let has_last_paid = record.last_paid_height > 0;
        let comparator_height = if has_last_paid {
            record.last_paid_height
        } else {
            record.confirmed_height
        };
        let outpoint_str = outpoint_to_string(&record.collateral);

        let expired =
            pay_height_u32 >= expire_height_for_last_confirmed(record.last_confirmed_height);
        let utxo = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?;
        let collateral_matches = utxo.as_ref().is_some_and(|utxo| {
            fluxd_consensus::fluxnode_collateral_matches_tier(
                pay_height,
                utxo.value,
                tier,
                &params.fluxnode,
            )
        });

        let mut status = Vec::new();
        if eligible.first().map(|entry| entry.idx) == Some(idx) {
            status.push("WINNER");
        }
        if expired {
            status.push("expired");
        }
        if utxo.is_none() {
            status.push("missing_utxo");
        }
        if !collateral_matches {
            status.push("collateral_mismatch");
        }
        let status = if status.is_empty() {
            "ok".to_string()
        } else {
            status.join(",")
        };

        println!(
            "#{idx:>5} outpoint={outpoint_str} comparator_height={comparator_height} has_last_paid={has_last_paid} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={} [{status}]",
            record.confirmed_height,
            record.last_confirmed_height,
            record.last_paid_height,
            record.collateral_value,
        );

        if let Some(utxo) = utxo {
            println!(
                "      utxo: value={} script={}",
                utxo.value,
                hex_encode(&utxo.script_pubkey)
            );
        } else {
            println!("      utxo: missing");
        }
    }

    if eligible.is_empty() {
        println!("Selected payee: none (no eligible candidates)");
        return Ok(());
    }
    println!("Eligible candidates (first {}):", eligible.len());
    for entry in &eligible {
        println!(
            "- idx={} outpoint={} comparator_height={} has_last_paid={} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={} script={} utxo_value={} utxo_script={} p2sh={}",
            entry.idx,
            outpoint_to_string(&entry.outpoint),
            entry.comparator_height,
            entry.has_last_paid,
            entry.confirmed_height,
            entry.last_confirmed_height,
            entry.last_paid_height,
            entry.collateral_value,
            hex_encode(&entry.script),
            entry.utxo_value,
            hex_encode(&entry.utxo_script),
            entry.is_p2sh,
        );
    }

    Ok(())
}

fn scan_flatfiles<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    blocks_path: &std::path::Path,
) -> Result<(), String> {
    let best = chainstate.best_block().map_err(|err| err.to_string())?;
    let Some(best) = best else {
        println!("No blocks found in the local database.");
        return Ok(());
    };
    if best.height < 0 {
        println!("No blocks found in the local database.");
        return Ok(());
    }

    let mut last_progress = Instant::now();
    for height in 0..=best.height {
        let hash = chainstate
            .height_hash(height)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing height index for height {height}"))?;
        let location = chainstate
            .block_location(&hash)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing block location for height {height}"))?;
        match read_flatfile_len(blocks_path, location.file_id, location.offset) {
            Ok(stored_len) => {
                if stored_len != location.len {
                    return Err(format!(
                        "flatfile length mismatch at height {height} hash {}: expected {} got {} (file data{:05}.dat offset {})",
                        hash256_to_hex(&hash),
                        location.len,
                        stored_len,
                        location.file_id,
                        location.offset
                    ));
                }
            }
            Err(err) => {
                return Err(format!(
                    "flatfile read failed at height {height} hash {} (file data{:05}.dat offset {}): {err}",
                    hash256_to_hex(&hash),
                    location.file_id,
                    location.offset
                ));
            }
        }

        if height > 0 && height % 100_000 == 0 {
            println!(
                "Scanned height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    println!("Flatfile scan complete at height {}", best.height);
    Ok(())
}

fn read_flatfile_len(
    blocks_path: &std::path::Path,
    file_id: u32,
    offset: u64,
) -> Result<u32, String> {
    let path = blocks_path.join(format!("data{file_id:05}.dat"));
    let mut file = File::open(&path).map_err(|err| err.to_string())?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|err| err.to_string())?;
    let mut len_bytes = [0u8; 4];
    file.read_exact(&mut len_bytes)
        .map_err(|err| err.to_string())?;
    Ok(u32::from_le_bytes(len_bytes))
}

fn tx_value_out_for_supply(tx: &Transaction) -> Result<i64, String> {
    let mut total = 0i64;
    for output in &tx.vout {
        if output.value < 0 || output.value > MAX_MONEY {
            return Err("coinbase output value out of range".to_string());
        }
        total = total
            .checked_add(output.value)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    if tx.value_balance <= 0 {
        let balance = -tx.value_balance;
        total = total
            .checked_add(balance)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(balance) || !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    for joinsplit in &tx.join_splits {
        total = total
            .checked_add(joinsplit.vpub_old)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(joinsplit.vpub_old) || !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    Ok(total)
}

fn format_amount(amount: i128) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let abs = amount.abs();
    let whole = abs / COIN as i128;
    let frac = abs % COIN as i128;
    format!("{sign}{whole}.{frac:08}")
}

// Reindexing a snapshot's partial block history would discard the imported base.
fn mark_snapshot_pruned(data_dir: &Path, height: i32) -> Result<(), String> {
    let marker = data_dir.join("blocks").join(".pruned");
    if marker.is_file() {
        return Ok(());
    }
    private_file::write_private_file_atomic(
        &marker,
        format!("snapshot_height={height}\n").as_bytes(),
    )
    .map_err(|err| format!("snapshot is active but the reindex guard could not be saved: {err}"))
}

fn validate_reindex_allowed(
    node_mode: NodeMode,
    blocks_path: &Path,
    db_path: &Path,
) -> Result<(), String> {
    if matches!(node_mode, NodeMode::Lite) {
        return Err(
            "cannot run --reindex in --lite mode because historical block flatfiles are pruned; use --resync instead"
                .to_string(),
        );
    }
    if blocks_path
        .join(".pruned")
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        return Err(
            "cannot run --reindex because this data directory has pruned block flatfiles; use --resync instead"
                .to_string(),
        );
    }
    if blocks_path.exists() {
        let mut min_block_file_id: Option<u32> = None;
        let mut block_file_count = 0usize;
        let entries = fs::read_dir(blocks_path).map_err(|err| {
            format!(
                "failed to inspect blocks dir {} before reindex: {err}",
                blocks_path.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| err.to_string())?;
            if !entry.file_type().map_err(|err| err.to_string())?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with("data") || !name.ends_with(".dat") {
                continue;
            }
            let id_part = &name[4..name.len().saturating_sub(4)];
            let Ok(file_id) = id_part.parse::<u32>() else {
                continue;
            };
            block_file_count = block_file_count.saturating_add(1);
            min_block_file_id = Some(match min_block_file_id {
                Some(prev) => prev.min(file_id),
                None => file_id,
            });
        }
        if let Some(min_id) = min_block_file_id {
            if min_id > 0 {
                return Err(format!(
                    "cannot run --reindex because early block flatfiles were pruned (lowest file is data{min_id:05}.dat, missing data00000.dat); use --resync instead"
                ));
            }
        } else if block_file_count == 0 && db_path.exists() {
            return Err(format!(
                "cannot run --reindex because {} contains no block flatfiles; refusing to delete {}; use --resync instead",
                blocks_path.display(),
                db_path.display()
            ));
        }
    } else if db_path.exists() {
        return Err(format!(
            "cannot run --reindex because {} does not exist; refusing to delete {}; use --resync instead",
            blocks_path.display(),
            db_path.display()
        ));
    }
    Ok(())
}

fn open_store(
    backend: Backend,
    db_path: &PathBuf,
    config: &Config,
    reset_columns: Vec<fluxd_storage::Column>,
) -> Result<Store, String> {
    match backend {
        Backend::Memory => Ok(Store::memory()),
        Backend::Fjall => {
            let options = FjallOptions {
                cache_bytes: config.db_cache_bytes,
                write_buffer_bytes: config.db_write_buffer_bytes,
                journal_bytes: config.db_journal_bytes,
                memtable_bytes: config.db_memtable_bytes,
                flush_workers: config.db_flush_workers,
                compaction_workers: config.db_compaction_workers,
                fsync_ms: config.db_fsync_ms,
                reset_columns,
            };
            if options.fsync_ms != Some(0) {
                log_warn!(
                    "The --db-fsync-ms override buffers database writes. A power failure may lose recent batches. Omit this option for durable publication of every batch."
                );
            }
            let total_memtable_budget = options.total_memtable_budget_bytes();
            if let Some(write_buffer) = options.write_buffer_bytes {
                if write_buffer < total_memtable_budget {
                    log_warn!(
                        "Warning: --db-write-buffer-mb ({}) is below total tuned memtable budget ({} MiB across {} keyspaces); expect frequent flushes",
                        write_buffer / (1024 * 1024),
                        total_memtable_budget / (1024 * 1024),
                        fluxd_storage::Column::ALL.len(),
                    );
                }
            }
            if let Some(journal) = options.journal_bytes {
                let min_journal = total_memtable_budget.saturating_mul(2);
                if journal < min_journal {
                    log_warn!(
                        "Warning: --db-journal-mb ({}) is below 2 × tuned memtable budget ({} MiB); Fjall may throttle writes when journals fill",
                        journal / (1024 * 1024),
                        min_journal / (1024 * 1024),
                    );
                }
            }
            Ok(Store::fjall(
                FjallStore::open_with_options(db_path, options).map_err(|err| {
                    format!(
                        "failed to open fjall database at {}: {err} (if upgrading from schema v1 / older fjall format, run with --reindex for full nodes or --resync for --lite nodes)",
                        db_path.display()
                    )
                })?,
            ))
        }
    }
}

fn ensure_db_schema_version(store: &Store, node_mode: NodeMode) -> Result<u32, String> {
    let rebuild_hint = match node_mode {
        NodeMode::Full => "run with --reindex to rebuild (or --resync if flatfiles were pruned)",
        NodeMode::Lite => "run with --resync to rebuild (--reindex is unavailable in --lite mode)",
    };
    let version = match store
        .get(fluxd_storage::Column::Meta, DB_SCHEMA_VERSION_KEY)
        .map_err(|err| err.to_string())?
    {
        Some(bytes) => {
            let bytes: [u8; 4] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| format!("invalid db schema version length {}", bytes.len()))?;
            u32::from_le_bytes(bytes)
        }
        None => {
            let has_any_data = store_has_any_data(store)?;
            if has_any_data {
                return Err(format!(
                    "database schema version missing (expected {DB_SCHEMA_VERSION}); this data dir was created by an older build; {rebuild_hint}"
                ));
            }
            store
                .put(
                    fluxd_storage::Column::Meta,
                    DB_SCHEMA_VERSION_KEY,
                    &DB_SCHEMA_VERSION.to_le_bytes(),
                )
                .map_err(|err| err.to_string())?;
            DB_SCHEMA_VERSION
        }
    };

    if !matches!(version, LEGACY_DB_SCHEMA_VERSION | DB_SCHEMA_VERSION) {
        return Err(format!(
            "database schema version mismatch (found {version}, expected {DB_SCHEMA_VERSION}); {rebuild_hint}",
        ));
    }

    Ok(version)
}

fn upgrade_db_schema(store: &Store) -> Result<(), String> {
    // Fence downgrade before any new-format writes. If interrupted, every
    // row remains readable and the idempotent genesis cleanup runs again.
    set_meta_u32(store, DB_SCHEMA_VERSION_KEY, DB_SCHEMA_VERSION)?;
    store.sync().map_err(|e| e.to_string())?;
    log_info!("Upgraded the database to schema v{DB_SCHEMA_VERSION}. Restore a pre-upgrade backup before downgrading.");
    Ok(())
}

const SCAN_EARLY_EXIT_SENTINEL: &str = "__fluxd_scan_early_exit__";

fn store_column_has_any(store: &Store, column: fluxd_storage::Column) -> Result<bool, String> {
    let mut found = false;
    let mut visitor = |_: &[u8], _: &[u8]| {
        found = true;
        Err(StoreError::Backend(SCAN_EARLY_EXIT_SENTINEL.to_string()))
    };
    match store.for_each_prefix(column, &[], &mut visitor) {
        Ok(()) => Ok(found),
        Err(StoreError::Backend(message)) if message == SCAN_EARLY_EXIT_SENTINEL => Ok(found),
        Err(err) => Err(err.to_string()),
    }
}

fn store_has_any_data(store: &Store) -> Result<bool, String> {
    for column in fluxd_storage::Column::ALL {
        if store_column_has_any(store, column)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn meta_u32(store: &Store, key: &[u8]) -> Result<Option<u32>, String> {
    match store
        .get(fluxd_storage::Column::Meta, key)
        .map_err(|err| err.to_string())?
    {
        Some(bytes) => {
            let bytes: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
                format!(
                    "invalid u32 meta key length {} for {}",
                    bytes.len(),
                    String::from_utf8_lossy(key)
                )
            })?;
            Ok(Some(u32::from_le_bytes(bytes)))
        }
        None => Ok(None),
    }
}

fn set_meta_u32(store: &Store, key: &[u8], value: u32) -> Result<(), String> {
    let bytes = value.to_le_bytes();
    store
        .put(fluxd_storage::Column::Meta, key, &bytes)
        .map_err(|err| err.to_string())
}

fn ensure_index_schema_version(
    store: &Store,
    name: &str,
    key: &[u8],
    expected: u32,
    rebuild_hint: &str,
    columns: &[fluxd_storage::Column],
) -> Result<u32, String> {
    match meta_u32(store, key)? {
        Some(found) => {
            if found != expected {
                return Err(format!(
                    "{name} schema version mismatch (found {found}, expected {expected}); rebuild with {rebuild_hint}",
                ));
            }
            Ok(found)
        }
        None => {
            let mut has_data = false;
            for column in columns {
                if *column == fluxd_storage::Column::Meta {
                    continue;
                }
                if store_column_has_any(store, *column)? {
                    has_data = true;
                    break;
                }
            }

            if has_data {
                if expected != 1 {
                    return Err(format!(
                        "{name} schema version missing (expected {expected}); rebuild with {rebuild_hint}",
                    ));
                }
                log_warn!("{name} schema version missing; assuming version 1 for a pre-versioned data dir");
                set_meta_u32(store, key, expected)?;
                return Ok(expected);
            }

            set_meta_u32(store, key, expected)?;
            Ok(expected)
        }
    }
}

fn ensure_secondary_index_versions(
    store: &Store,
    options: ChainStateOptions,
) -> Result<(), String> {
    for index in SecondaryIndex::ALL {
        // Unknown keyspace versions are harmless while the index is disabled.
        if !index.enabled(options)
            && store
                .get(fluxd_storage::Column::Meta, index.version_key())
                .map_err(|err| err.to_string())?
                .is_some()
        {
            continue;
        }
        ensure_index_schema_version(
            store,
            index.name(),
            index.version_key(),
            index.version(),
            &format!("--reindex-{}", index.name()),
            index.columns(),
        )?;
    }
    Ok(())
}

fn load_peers_file(path: &Path) -> Result<Vec<(SocketAddr, AddrBookEntry)>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid peers file: {err}"))?;
    let version = value
        .get("version")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as u32;

    match version {
        PEERS_FILE_VERSION_V1 => {
            let file: PeersFileV1 = serde_json::from_value(value)
                .map_err(|err| format!("invalid peers file: {err}"))?;
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for raw in file.addrs {
                if out.len() >= ADDR_BOOK_MAX {
                    break;
                }
                let Ok(addr) = raw.parse::<SocketAddr>() else {
                    continue;
                };
                if addr.port() == 0 {
                    continue;
                }
                if seen.insert(addr) {
                    out.push((addr, AddrBookEntry::default()));
                }
            }
            Ok(out)
        }
        PEERS_FILE_VERSION => {
            let file: PeersFileV2 = serde_json::from_value(value)
                .map_err(|err| format!("invalid peers file: {err}"))?;
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for peer in file.peers {
                if out.len() >= ADDR_BOOK_MAX {
                    break;
                }
                let Ok(addr) = peer.addr.parse::<SocketAddr>() else {
                    continue;
                };
                if addr.port() == 0 {
                    continue;
                }
                if seen.insert(addr) {
                    out.push((
                        addr,
                        AddrBookEntry {
                            last_seen: peer.last_seen,
                            last_success: peer.last_success,
                            last_failure: peer.last_failure,
                            last_attempt: 0,
                            successes: peer.successes,
                            failures: peer.failures,
                            last_failure_epoch: 0,
                            last_height: peer.last_height,
                            last_version: peer.last_version,
                            last_services: 0,
                            last_rtt_ms: 0,
                        },
                    ));
                }
            }
            Ok(out)
        }
        other => Err(format!(
            "unsupported peers file version {} (expected {} or {})",
            other, PEERS_FILE_VERSION, PEERS_FILE_VERSION_V1
        )),
    }
}

fn select_anchor_peers(peer_registry: &PeerRegistry) -> Vec<SocketAddr> {
    let mut outbound: Vec<_> = peer_registry
        .snapshot()
        .into_iter()
        .filter(|peer| {
            !peer.inbound
                && peer.addr.port() != 0
                && peer.remote_host.is_none()
                && p2p::is_globally_routable_ip(peer.addr.ip())
        })
        .collect();
    outbound.sort_by_key(|peer| peer.connected_since);
    let mut out = Vec::new();
    for peer in outbound {
        if !out.contains(&peer.addr) {
            out.push(peer.addr);
            if out.len() >= MAX_ANCHOR_PEERS {
                break;
            }
        }
    }
    out
}

fn save_anchors_file(path: &Path, anchors: &[SocketAddr]) -> Result<(), String> {
    let list: Vec<String> = anchors
        .iter()
        .take(MAX_ANCHOR_PEERS)
        .map(ToString::to_string)
        .collect();
    let payload = serde_json::to_vec(&list).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, payload).map_err(|err| err.to_string())?;
    fs::rename(&tmp, path).map_err(|err| err.to_string())
}

fn load_and_remove_anchors_file(path: &Path) -> Result<Vec<SocketAddr>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let _ = fs::remove_file(path);
    let raw: Vec<String> = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for item in raw.into_iter().take(MAX_ANCHOR_PEERS) {
        if let Ok(addr) = item.parse::<SocketAddr>() {
            if addr.port() != 0 && !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    Ok(out)
}

fn save_peers_file(path: &Path, peers: &[(SocketAddr, AddrBookEntry)]) -> Result<(), String> {
    let mut entries = peers
        .iter()
        .map(|(addr, entry)| PeersFileV2Entry {
            addr: addr.to_string(),
            last_seen: entry.last_seen,
            last_success: entry.last_success,
            last_failure: entry.last_failure,
            successes: entry.successes,
            failures: entry.failures,
            last_height: entry.last_height,
            last_version: entry.last_version,
        })
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| a.addr.cmp(&b.addr));
    entries.dedup_by(|a, b| a.addr == b.addr);
    if entries.len() > ADDR_BOOK_MAX {
        entries.truncate(ADDR_BOOK_MAX);
    }

    let file = PeersFileV2 {
        version: PEERS_FILE_VERSION,
        peers: entries,
    };
    let json = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
    write_file_atomic(path, &json)
}

fn load_mempool_file(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };

    let mut decoder = Decoder::new(&bytes);
    let version = decoder
        .read_u32_le()
        .map_err(|err| format!("invalid mempool file: {err}"))?;
    if version != MEMPOOL_FILE_VERSION {
        return Err(format!(
            "unsupported mempool file version {version} (expected {MEMPOOL_FILE_VERSION})"
        ));
    }
    let count = decoder
        .read_varint()
        .map_err(|err| format!("invalid mempool file: {err}"))?;
    let count = usize::try_from(count).map_err(|_| "mempool file count too large".to_string())?;
    let mut out = Vec::with_capacity(count.min(16_384));
    for _ in 0..count {
        let raw = decoder
            .read_var_bytes()
            .map_err(|err| format!("invalid mempool file: {err}"))?;
        out.push(raw);
    }
    if !decoder.is_empty() {
        return Err("invalid mempool file: trailing bytes".to_string());
    }
    Ok(out)
}

fn save_mempool_file(path: &Path, entries: &[(Hash256, Vec<u8>)]) -> Result<usize, String> {
    let mut encoder = Encoder::new();
    encoder.write_u32_le(MEMPOOL_FILE_VERSION);
    encoder.write_varint(entries.len() as u64);
    for (_, raw) in entries {
        encoder.write_var_bytes(raw);
    }
    let bytes = encoder.into_inner();
    let len = bytes.len();
    write_file_atomic(path, &bytes)?;
    Ok(len)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    private_file::write_private_file_atomic(path, bytes).map_err(|err| err.to_string())
}

const MAX_MEMPOOL_RELOAD_PASSES: usize = 64;

/// Reload raw mempool transactions with multi-pass dependency resolution so child transactions
/// stored before their parents (e.g., from legacy txid-sorted `mempool.dat` files) are accepted
/// once their parents enter the mempool.
fn reload_mempool_raw_txs<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    flags: &ValidationFlags,
    mempool_policy: &mempool::MempoolPolicy,
    mempool: &Mutex<mempool::Mempool>,
    fee_estimator: &Mutex<fee_estimator::FeeEstimator>,
    raws: Vec<Vec<u8>>,
) -> (u64, u64, u64, u64) {
    let mut accepted = 0u64;
    let mut rejected = 0u64;
    let mut evicted = 0u64;
    let mut evicted_bytes = 0u64;
    let current_estimate = current_fee_estimate(chainstate);
    let mut pending = raws;

    for _pass in 0..MAX_MEMPOOL_RELOAD_PASSES {
        if pending.is_empty() {
            break;
        }
        let mut deferred = Vec::new();
        let mut progress = 0u64;

        for raw in pending {
            let tx = match Transaction::consensus_decode(&raw) {
                Ok(tx) => tx,
                Err(_) => {
                    rejected += 1;
                    continue;
                }
            };
            let txid = match tx.txid() {
                Ok(txid) => txid,
                Err(_) => {
                    rejected += 1;
                    continue;
                }
            };
            let prevouts = match mempool.lock() {
                Ok(guard) => {
                    if guard.contains(&txid) {
                        accepted += 1;
                        progress += 1;
                        continue;
                    }
                    if guard.check_pre_verify_conflicts(&txid, &tx, false).is_err() {
                        rejected += 1;
                        continue;
                    }
                    guard.prevouts_for_tx(&tx)
                }
                Err(_) => {
                    log_warn!("mempool lock poisoned");
                    rejected += 1;
                    continue;
                }
            };

            let entry = match mempool::build_mempool_entry(
                chainstate,
                &prevouts,
                params,
                flags,
                mempool_policy,
                tx,
                raw.clone(),
                false,
            ) {
                Ok(entry) => entry,
                Err(err) if err.kind == mempool::MempoolErrorKind::MissingInput => {
                    deferred.push(raw);
                    continue;
                }
                Err(_) => {
                    rejected += 1;
                    continue;
                }
            };
            let tx_info = fee_estimator::MempoolTxInfo {
                txid: entry.txid,
                height: u32::try_from(entry.height.max(0)).unwrap_or(0),
                fee: entry.fee,
                size: entry.size(),
                starting_priority: entry.starting_priority(),
                was_clear_at_entry: entry.was_clear_at_entry,
            };

            let insert_outcome = match mempool.lock() {
                Ok(mut guard) => match guard.insert(entry) {
                    Ok(outcome) => {
                        evicted = evicted.saturating_add(outcome.evicted);
                        evicted_bytes = evicted_bytes.saturating_add(outcome.evicted_bytes);
                        Ok(outcome)
                    }
                    Err(err) => Err(err.kind),
                },
                Err(_) => {
                    log_warn!("mempool lock poisoned");
                    rejected += 1;
                    continue;
                }
            };

            match insert_outcome {
                Ok(outcome) => {
                    if let Ok(mut estimator) = fee_estimator.lock() {
                        estimator.process_transaction(tx_info, current_estimate);
                        for txid in outcome.evicted_txids {
                            estimator.remove_transaction(&txid);
                        }
                    }
                    accepted += 1;
                    progress += 1;
                }
                Err(mempool::MempoolErrorKind::AlreadyInMempool) => {
                    accepted += 1;
                    progress += 1;
                }
                Err(mempool::MempoolErrorKind::MissingInput) => {
                    deferred.push(raw);
                }
                Err(_) => {
                    rejected += 1;
                }
            }
        }

        if deferred.is_empty() {
            pending = Vec::new();
            break;
        }
        if progress == 0 {
            rejected = rejected.saturating_add(deferred.len() as u64);
            pending = Vec::new();
            break;
        }
        pending = deferred;
    }

    if !pending.is_empty() {
        rejected = rejected.saturating_add(pending.len() as u64);
    }

    (accepted, rejected, evicted, evicted_bytes)
}

fn persist_peers_loop(addr_book: Arc<AddrBook>, path: PathBuf) {
    let mut last_revision = addr_book.revision().saturating_sub(1);
    loop {
        thread::sleep(Duration::from_secs(PEERS_PERSIST_INTERVAL_SECS));
        let revision = addr_book.revision();
        if revision == last_revision {
            continue;
        }
        let snapshot = addr_book.snapshot();
        if let Err(err) = save_peers_file(&path, &snapshot) {
            log_warn!("failed to persist {}: {err}", path.display());
            continue;
        }
        last_revision = revision;
    }
}

fn persist_banlist_loop(peer_book: Arc<HeaderPeerBook>, path: PathBuf) {
    let mut last_revision = peer_book.banlist_revision();
    loop {
        thread::sleep(Duration::from_secs(BANLIST_PERSIST_INTERVAL_SECS));
        let revision = peer_book.banlist_revision();
        if revision == last_revision {
            continue;
        }
        if let Err(err) = peer_book.save_banlist(&path) {
            log_warn!("failed to persist {}: {err}", path.display());
            continue;
        }
        last_revision = revision;
    }
}

fn persist_onion_peers_loop(onion_book: Arc<tor_control::OnionAddrBook>, path: PathBuf) {
    let mut last_revision = onion_book.revision();
    loop {
        thread::sleep(Duration::from_secs(PEERS_PERSIST_INTERVAL_SECS));
        let revision = onion_book.revision();
        if revision == last_revision {
            continue;
        }
        if let Err(err) = onion_book.save_file(&path) {
            log_warn!("failed to persist {}: {err}", path.display());
            continue;
        }
        last_revision = revision;
    }
}

fn persist_mempool_loop(
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_metrics: Arc<stats::MempoolMetrics>,
    path: PathBuf,
    interval_secs: u64,
) {
    if interval_secs == 0 {
        return;
    }
    let mut last_revision = mempool.lock().map(|guard| guard.revision()).unwrap_or(0);

    loop {
        thread::sleep(Duration::from_secs(interval_secs));
        let (revision, snapshot) = {
            let guard = match mempool.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    log_warn!("mempool lock poisoned");
                    continue;
                }
            };
            let revision = guard.revision();
            if revision == last_revision || guard.is_reconciling() {
                continue;
            }
            let snapshot = guard.snapshot_topological();
            (revision, snapshot)
        };

        let persisted = match save_mempool_file(&path, &snapshot) {
            Ok(bytes) => bytes as u64,
            Err(err) => {
                log_warn!("failed to persist {}: {err}", path.display());
                continue;
            }
        };
        mempool_metrics.note_persisted(persisted);
        last_revision = revision;
    }
}

fn persist_fee_estimates_loop(
    fee_estimator: Arc<Mutex<fee_estimator::FeeEstimator>>,
    path: PathBuf,
    interval_secs: u64,
) {
    if interval_secs == 0 {
        return;
    }
    let mut last_revision = fee_estimator
        .lock()
        .map(|guard| guard.revision().saturating_sub(1))
        .unwrap_or(0);

    loop {
        thread::sleep(Duration::from_secs(interval_secs));
        let revision = {
            let guard = match fee_estimator.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    log_warn!("fee estimator lock poisoned");
                    continue;
                }
            };
            let revision = guard.revision();
            if revision == last_revision {
                continue;
            }
            match guard.save(&path) {
                Ok(_) => revision,
                Err(err) => {
                    log_warn!("failed to persist {}: {err}", path.display());
                    continue;
                }
            }
        };
        last_revision = revision;
    }
}

fn start_height<S: KeyValueStore>(chainstate: &ChainState<S>) -> Result<i32, String> {
    if let Some(best) = chainstate.best_block().map_err(|err| err.to_string())? {
        return Ok(best.height);
    }
    if let Some(best) = chainstate.best_header().map_err(|err| err.to_string())? {
        return Ok(best.height);
    }
    Ok(0)
}

fn header_gap<S: KeyValueStore>(chainstate: &ChainState<S>) -> Result<(i32, i32), String> {
    let best_header = chainstate
        .best_header()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(0);
    let best_block = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(0);
    Ok((best_header - best_block, best_header))
}

fn current_fee_estimate<S: KeyValueStore>(chainstate: &ChainState<S>) -> bool {
    let best_header = chainstate
        .best_header()
        .ok()
        .flatten()
        .map(|tip| tip.height.max(0))
        .unwrap_or(0);
    let best_block = chainstate
        .best_block()
        .ok()
        .flatten()
        .map(|tip| tip.height.max(0))
        .unwrap_or(0);
    best_header.saturating_sub(best_block) <= 1
}

fn max_fetch_blocks(peer_count: usize, getdata_batch: usize, inflight_per_peer: usize) -> usize {
    let peers = peer_count.max(1);
    let per_peer = getdata_batch.saturating_mul(inflight_per_peer.max(1));
    peers.saturating_mul(per_peer)
}

async fn connect_to_peer(
    params: &ChainParams,
    start_height: i32,
    min_height: i32,
    addr_book: &AddrBook,
    peer_ctx: &PeerContext,
    peer_book: Option<&HeaderPeerBook>,
) -> Result<Peer, String> {
    let probe_target = if min_height > 0 && addr_book.len() > 0 {
        4
    } else {
        6
    };
    let mut peers = connect_to_peers(
        params,
        probe_target,
        start_height,
        min_height,
        Some(addr_book),
        peer_ctx,
        peer_book,
    )
    .await?;
    let require_full = matches!(peer_ctx.kind, PeerKind::Block)
        && params.network != Network::Regtest
        && min_height > start_height.saturating_add(288);
    let idx =
        select_peer_index_randomized(&peers, start_height.max(min_height), false, require_full)
            .ok_or_else(|| "unable to connect to any seed".to_string())?;
    Ok(peers.swap_remove(idx))
}

async fn connect_to_peers(
    params: &ChainParams,
    count: usize,
    start_height: i32,
    min_height: i32,
    addr_book: Option<&AddrBook>,
    peer_ctx: &PeerContext,
    peer_book: Option<&HeaderPeerBook>,
) -> Result<Vec<Peer>, String> {
    connect_to_peers_excluding(
        params,
        count,
        start_height,
        min_height,
        addr_book,
        peer_ctx,
        peer_book,
        &HashSet::new(),
    )
    .await
}

async fn connect_to_peers_excluding(
    params: &ChainParams,
    count: usize,
    start_height: i32,
    min_height: i32,
    addr_book: Option<&AddrBook>,
    peer_ctx: &PeerContext,
    peer_book: Option<&HeaderPeerBook>,
    excluded_addrs: &HashSet<String>,
) -> Result<Vec<Peer>, String> {
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut min_height = min_height;
    if params.network != Network::Regtest {
        let pon_height = params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
        if pon_height > 0 && min_height < pon_height {
            min_height = pon_height;
        }
    }
    // Historical block downloads (>288 blocks behind tip) need full archival NODE_NETWORK peers
    // rather than pruned NODE_NETWORK_LIMITED nodes that will return `notfound`.
    let require_full_history = matches!(peer_ctx.kind, PeerKind::Block)
        && params.network != Network::Regtest
        && min_height > start_height.saturating_add(288);

    let is_allowed = |addr: SocketAddr| peer_book.map(|book| !book.is_banned(addr)).unwrap_or(true);
    let mut all_candidates = Vec::new();
    let mut seen = HashSet::new();
    for &addr in peer_ctx.manual_loopback.iter() {
        if seen.insert(addr) && is_allowed(addr) {
            all_candidates.push(addr);
        }
    }

    if let Some(peer_book) = peer_book {
        // Keep throughput/RTT-ranked preferred peers in priority order at the front.
        let preferred = peer_book.preferred(HEADER_PEER_PROBE_COUNT);
        for addr in preferred {
            if seen.insert(addr) && is_allowed(addr) {
                all_candidates.push(addr);
            }
        }
    }

    if let Some(addr_book) = addr_book {
        for addr in addr_book.sample_for_height(ADDR_BOOK_SAMPLE, min_height) {
            if seen.insert(addr) && is_allowed(addr) {
                all_candidates.push(addr);
            }
        }
    }

    let mut seed_addrs = resolve_seed_addresses(params).await?;
    seed_addrs.shuffle(&mut rand::thread_rng());
    for addr in seed_addrs {
        if seen.insert(addr) && is_allowed(addr) {
            all_candidates.push(addr);
        }
    }

    let mut candidates: Vec<SocketAddr> = if excluded_addrs.is_empty() {
        all_candidates.clone()
    } else {
        all_candidates
            .iter()
            .copied()
            .filter(|addr| !excluded_addrs.contains(&addr.to_string()))
            .collect()
    };

    let mut skip_onion_display: HashSet<String> = peer_ctx
        .registry
        .snapshot()
        .into_iter()
        .map(|p| p.display_addr())
        .collect();
    skip_onion_display.extend(excluded_addrs.iter().cloned());
    let max_onion_candidates = count.saturating_mul(3).clamp(6, 18);
    let mut onion_candidates: Vec<(String, u16)> = if configured_p2p_proxy().is_some() {
        collect_onion_candidates(&skip_onion_display, max_onion_candidates)
    } else {
        Vec::new()
    };

    // If every candidate was deprioritized/excluded (e.g. small peer pool or transient outage),
    // fall back to the unfiltered candidate set so validation can keep retrying cleanly.
    if candidates.is_empty() && onion_candidates.is_empty() && !excluded_addrs.is_empty() {
        candidates = all_candidates;
        if configured_p2p_proxy().is_some() {
            let connected_only: HashSet<String> = peer_ctx
                .registry
                .snapshot()
                .into_iter()
                .map(|p| p.display_addr())
                .collect();
            onion_candidates = collect_onion_candidates(&connected_only, max_onion_candidates);
        }
    }

    if candidates.is_empty() && onion_candidates.is_empty() {
        return Err("no peer addresses available".to_string());
    }
    log_debug!(
        "Peer candidates {} (+ {} .onion)",
        candidates.len(),
        onion_candidates.len()
    );

    let mut peers = Vec::new();
    let mut connected_addrs = HashSet::new();
    let mut limited_fallback = Vec::new();
    let mut behind = Vec::new();
    let mut behind_peers = 0usize;
    let mut behind_logged = 0usize;
    const MAX_BEHIND_LOGGED: usize = 8;
    let mut failures = 0usize;
    let mut failures_logged = 0usize;
    const MAX_CONNECT_ERRORS_LOGGED: usize = 8;
    let mut join_set = JoinSet::new();
    let mut next_onion_index = 0usize;
    let max_onion_parallel = onion_candidates
        .len()
        .min(count.saturating_mul(2).clamp(4, 12));
    if let Some(proxy) = configured_p2p_proxy() {
        while next_onion_index < onion_candidates.len() && join_set.len() < max_onion_parallel {
            let (onion_host, onion_port) = onion_candidates[next_onion_index].clone();
            if let Some(onion_book) = global_onion_addr_book() {
                onion_book.record_attempt(&onion_host, onion_port);
            }
            let magic = params.message_start;
            let peer_ctx = peer_ctx.clone();
            join_set.spawn(async move {
                let host_tag = onion_host.clone();
                match connect_and_handshake_onion(
                    onion_host,
                    onion_port,
                    proxy,
                    magic,
                    start_height,
                    peer_ctx,
                )
                .await
                {
                    Ok((addr, peer)) => (addr, Some((host_tag, onion_port)), Ok(peer)),
                    Err(err) => (
                        SocketAddr::from(([0, 0, 0, 0], onion_port)),
                        Some((host_tag, onion_port)),
                        Err(err),
                    ),
                }
            });
            next_onion_index += 1;
        }
    }
    let mut next_index = 0usize;
    let max_parallel =
        (candidates.len() + max_onion_parallel).min(count.saturating_mul(4).clamp(12, 28));

    while next_index < candidates.len() && join_set.len() < max_parallel {
        let addr = candidates[next_index];
        let magic = params.message_start;
        let peer_ctx = peer_ctx.clone();
        if let Some(addr_book) = addr_book {
            addr_book.record_attempt(addr);
        }
        join_set.spawn(async move {
            let result = connect_and_handshake(addr, magic, start_height, peer_ctx).await;
            (addr, None, result.map(|(_addr, peer)| peer))
        });
        next_index += 1;
    }

    while let Some(result) = join_set.join_next().await {
        match result {
            Ok((addr, onion_meta, Ok(peer))) => {
                if let Some((ref onion_host, onion_port)) = onion_meta {
                    if let Some(onion_book) = global_onion_addr_book() {
                        onion_book.record_success(onion_host, onion_port);
                    }
                } else if p2p::is_globally_routable_ip(addr.ip()) {
                    if let Some(addr_book) = addr_book {
                        addr_book.record_success(addr, &peer);
                    }
                    if let Some(peer_book) = peer_book {
                        peer_book.record_rtt(addr, peer.handshake_rtt_ms());
                    }
                }

                let remote_height = peer.remote_height();
                let remote_version = peer.remote_version();
                let remote_services = peer.remote_services();
                let remote_agent = peer.remote_user_agent().to_string();
                if min_height > 0 && remote_height >= 0 && remote_height < min_height {
                    behind_peers = behind_peers.saturating_add(1);
                    if behind_logged < MAX_BEHIND_LOGGED {
                        log_debug!(
                            "Peer {addr} behind (height {} < {}), skipping (ver {} ua {})",
                            remote_height,
                            min_height,
                            remote_version,
                            remote_agent
                        );
                        behind_logged += 1;
                    }
                    behind.push(peer);
                } else if require_full_history && (remote_services & NODE_NETWORK) == 0 {
                    log_debug!(
                        "Peer {addr} lacks NODE_NETWORK (services {:#x}); reserving as fallback during historical IBD",
                        remote_services
                    );
                    limited_fallback.push(peer);
                } else if connected_addrs.insert(addr) {
                    log_debug!(
                        "Connected to {} (transport {}{} height {} rtt {}ms ver {} ua {})",
                        peer.display_addr(),
                        peer.transport_protocol().as_str(),
                        peer.v2_session_id_prefix()
                            .map(|sid| format!(" sid={sid}"))
                            .unwrap_or_default(),
                        remote_height,
                        peer.handshake_rtt_ms(),
                        remote_version,
                        remote_agent
                    );
                    peers.push(peer);
                }
                if peers.len() >= count {
                    join_set.abort_all();
                    break;
                }
            }
            Ok((addr, onion_meta, Err(err))) => {
                if let Some((ref onion_host, onion_port)) = onion_meta {
                    if let Some(onion_book) = global_onion_addr_book() {
                        onion_book.record_failure(onion_host, onion_port);
                    }
                } else if p2p::is_globally_routable_ip(addr.ip()) {
                    if let Some(addr_book) = addr_book {
                        addr_book.record_failure(addr);
                    }
                }
                failures = failures.saturating_add(1);
                if failures_logged < MAX_CONNECT_ERRORS_LOGGED {
                    log_debug!("{err}");
                    failures_logged += 1;
                }
            }
            Err(err) => {
                log_warn!("peer task failed: {err}");
            }
        }

        if next_onion_index < onion_candidates.len() {
            if let Some(proxy) = configured_p2p_proxy() {
                let (onion_host, onion_port) = onion_candidates[next_onion_index].clone();
                if let Some(onion_book) = global_onion_addr_book() {
                    onion_book.record_attempt(&onion_host, onion_port);
                }
                let magic = params.message_start;
                let peer_ctx = peer_ctx.clone();
                join_set.spawn(async move {
                    let host_tag = onion_host.clone();
                    match connect_and_handshake_onion(
                        onion_host,
                        onion_port,
                        proxy,
                        magic,
                        start_height,
                        peer_ctx,
                    )
                    .await
                    {
                        Ok((addr, peer)) => (addr, Some((host_tag, onion_port)), Ok(peer)),
                        Err(err) => (
                            SocketAddr::from(([0, 0, 0, 0], onion_port)),
                            Some((host_tag, onion_port)),
                            Err(err),
                        ),
                    }
                });
                next_onion_index += 1;
                continue;
            }
        }

        if next_index < candidates.len() {
            let addr = candidates[next_index];
            let magic = params.message_start;
            let peer_ctx = peer_ctx.clone();
            if let Some(addr_book) = addr_book {
                addr_book.record_attempt(addr);
            }
            join_set.spawn(async move {
                let result = connect_and_handshake(addr, magic, start_height, peer_ctx).await;
                (addr, None, result.map(|(_addr, peer)| peer))
            });
            next_index += 1;
        }
    }

    if failures > failures_logged {
        log_debug!(
            "peer connect: {} additional failure(s) suppressed",
            failures - failures_logged
        );
    }
    if behind_peers > behind_logged {
        log_debug!(
            "peer connect: {} additional behind peer(s) suppressed",
            behind_peers - behind_logged
        );
    }

    if peers.len() < count && !limited_fallback.is_empty() && peers.is_empty() {
        limited_fallback.sort_by_key(|p| p.handshake_rtt_ms());
        for peer in limited_fallback {
            if connected_addrs.insert(peer.addr()) {
                peers.push(peer);
                if peers.len() >= count {
                    break;
                }
            }
        }
    }

    if peers.is_empty() && !behind.is_empty() {
        let fallback = behind
            .into_iter()
            .max_by_key(|peer| peer.remote_height())
            .expect("behind checked to be non-empty");
        log_warn!(
            "All peers behind target height {}; using highest behind peer at {}",
            min_height,
            fallback.remote_height()
        );
        peers.push(fallback);
    }

    if peers.is_empty() {
        Err("unable to connect to any seed".to_string())
    } else {
        Ok(peers)
    }
}

fn collect_onion_candidates(
    already_connected_display: &HashSet<String>,
    limit: usize,
) -> Vec<(String, u16)> {
    if limit == 0 {
        return Vec::new();
    }
    let self_onion = configured_local_onion();
    let self_pubkey = configured_local_onion_endpoint().map(|ep| ep.pubkey);
    let mut seen: HashSet<(String, u16)> = HashSet::new();
    let mut out = Vec::new();

    for (host, port) in onion_addnodes_snapshot() {
        let display = format!("{host}:{port}");
        if self_onion.as_deref() == Some(display.as_str())
            || already_connected_display.contains(&display)
        {
            continue;
        }
        if seen.insert((host.clone(), port)) {
            out.push((host, port));
            if out.len() >= limit {
                return out;
            }
        }
    }

    if let Some(onion_book) = global_onion_addr_book() {
        let remaining = limit.saturating_sub(out.len());
        for (host, port) in onion_book.sample_hosts(remaining.saturating_mul(2), self_pubkey) {
            let display = format!("{host}:{port}");
            if self_onion.as_deref() == Some(display.as_str())
                || already_connected_display.contains(&display)
            {
                continue;
            }
            if seen.insert((host.clone(), port)) {
                out.push((host, port));
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    out
}

async fn connect_and_handshake(
    addr: SocketAddr,
    magic: [u8; 4],
    start_height: i32,
    peer_ctx: PeerContext,
) -> Result<(SocketAddr, Peer), String> {
    let proxy = configured_p2p_proxy();
    let transport_pref = peer_ctx.registry.outbound_transport_preference(addr);
    let connect_timeout = Duration::from_secs(match (proxy.is_some(), transport_pref) {
        (true, TransportPreference::V2WithV1Fallback) => 30,
        (true, _) => 20,
        (false, TransportPreference::V2WithV1Fallback) => {
            DEFAULT_CONNECT_TIMEOUT_SECS + flux_v2_transport::V2_PROBE_TIMEOUT_SECS + 2
        }
        (false, TransportPreference::V2Only) => {
            DEFAULT_CONNECT_TIMEOUT_SECS + flux_v2_transport::V2_STRICT_HANDSHAKE_TIMEOUT_SECS
        }
        (false, TransportPreference::V1Only) => DEFAULT_CONNECT_TIMEOUT_SECS,
    });
    let handshake_timeout = Duration::from_secs(if proxy.is_some() {
        25
    } else {
        DEFAULT_HANDSHAKE_TIMEOUT_SECS
    });
    let connect = Peer::connect_with_transport(
        addr,
        proxy,
        magic,
        peer_ctx.kind,
        Arc::clone(&peer_ctx.registry),
        Arc::clone(&peer_ctx.net_totals),
        transport_pref,
    );
    let peer = match tokio::time::timeout(connect_timeout, connect).await {
        Ok(Ok(peer)) => peer,
        Ok(Err(err)) => return Err(format!("failed to connect to {addr}: {err}")),
        Err(_) => return Err(format!("connection timed out for {addr}")),
    };

    let mut peer = peer;
    let handshake = tokio::time::timeout(handshake_timeout, peer.handshake(start_height)).await;
    match handshake {
        Ok(Ok(())) => {
            if proxy.is_none() {
                if let Some(obs_ip) = peer.observed_local_ip() {
                    record_observed_external_ip(addr.ip(), obs_ip);
                }
                if let Some(ext_addr) = advertised_external_addr() {
                    let services = peer_ctx.registry.local_services();
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        peer.send_self_addr(ext_addr.ip(), ext_addr.port(), services),
                    )
                    .await;
                }
            } else if peer.wants_addrv2() {
                if let Some(local_onion) = configured_local_onion_endpoint() {
                    let services = peer_ctx.registry.local_services();
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        peer.send_self_onion_addr(&local_onion.pubkey, local_onion.port, services),
                    )
                    .await;
                }
            }
            Ok((addr, peer))
        }
        Ok(Err(err)) => Err(format!("handshake failed for {addr}: {err}")),
        Err(_) => Err(format!("handshake timed out for {addr}")),
    }
}

async fn connect_and_handshake_onion(
    onion_host: String,
    port: u16,
    proxy: SocketAddr,
    magic: [u8; 4],
    start_height: i32,
    peer_ctx: PeerContext,
) -> Result<(SocketAddr, Peer), String> {
    let transport_pref = if peer_ctx.registry.v2_only() {
        TransportPreference::V2Only
    } else if peer_ctx.registry.v2_transport_enabled() {
        TransportPreference::V2WithV1Fallback
    } else {
        TransportPreference::V1Only
    };
    let connect = Peer::connect_onion_with_transport(
        &onion_host,
        port,
        proxy,
        magic,
        peer_ctx.kind,
        Arc::clone(&peer_ctx.registry),
        Arc::clone(&peer_ctx.net_totals),
        transport_pref,
    );
    let mut peer = match tokio::time::timeout(Duration::from_secs(45), connect).await {
        Ok(Ok(peer)) => peer,
        Ok(Err(err)) => return Err(format!("failed to connect to {onion_host}:{port}: {err}")),
        Err(_) => return Err(format!("connection timed out for {onion_host}:{port}")),
    };
    let synthetic_addr = peer.addr();
    match tokio::time::timeout(Duration::from_secs(45), peer.handshake(start_height)).await {
        Ok(Ok(())) => {
            if peer.wants_addrv2() {
                if let Some(local_onion) = configured_local_onion_endpoint() {
                    let services = peer_ctx.registry.local_services();
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        peer.send_self_onion_addr(&local_onion.pubkey, local_onion.port, services),
                    )
                    .await;
                }
            }
            Ok((synthetic_addr, peer))
        }
        Ok(Err(err)) => Err(format!("handshake failed for {onion_host}:{port}: {err}")),
        Err(_) => Err(format!("handshake timed out for {onion_host}:{port}")),
    }
}

const DNS_LOOKUP_TIMEOUT_SECS: u64 = 3;
const SEED_CACHE_TTL_SECS: u64 = 300;

static SEED_ADDR_CACHE: OnceLock<Mutex<HashMap<([u8; 4], u16), (Instant, Vec<SocketAddr>)>>> =
    OnceLock::new();

async fn resolve_seed_addresses(params: &ChainParams) -> Result<Vec<SocketAddr>, String> {
    let cache = SEED_ADDR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cache_key = (params.message_start, params.default_port);
    if let Ok(guard) = cache.lock() {
        if let Some((cached_at, cached)) = guard.get(&cache_key) {
            if cached_at.elapsed() < Duration::from_secs(SEED_CACHE_TTL_SECS) && !cached.is_empty()
            {
                let mut addrs = cached.clone();
                addrs.shuffle(&mut rand::thread_rng());
                return Ok(addrs);
            }
        }
    }

    let mut addrs = Vec::new();
    let mut seen = HashSet::new();
    let mut dns_queries: Vec<String> = Vec::new();

    for seed in params.fixed_seeds {
        if let Ok(addr) = seed.parse::<SocketAddr>() {
            if seen.insert(addr) {
                addrs.push(addr);
            }
            continue;
        }
        let host = if seed.contains(':') {
            seed.to_string()
        } else {
            format!("{seed}:{}", params.default_port)
        };
        dns_queries.push(host);
    }
    if let Some(proxy_addr) = configured_p2p_proxy() {
        static LOGGED_PROXY_DNS_SKIP: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !LOGGED_PROXY_DNS_SKIP.swap(true, AtomicOrdering::Relaxed) {
            log_info!(
                "Proxy/Tor privacy mode active ({proxy_addr}): skipping clearnet DNS seeds to prevent local DNS leaks ({} fixed seed IP(s))",
                addrs.len()
            );
        }
        addrs.shuffle(&mut rand::thread_rng());
        return Ok(addrs);
    }

    for seed in params.dns_seeds {
        dns_queries.push(format!("{seed}:{}", params.default_port));
    }

    // Resolve all DNS seeds concurrently with a per-seed timeout so one dead seed
    // never stalls startup or peer refills.
    let mut join_set = JoinSet::new();
    for host in dns_queries {
        join_set.spawn(async move {
            let res = tokio::time::timeout(
                Duration::from_secs(DNS_LOOKUP_TIMEOUT_SECS),
                tokio::net::lookup_host(host.clone()),
            )
            .await;
            match res {
                Ok(Ok(entries)) => (host, Ok(entries.collect::<Vec<_>>())),
                Ok(Err(err)) => (host, Err(err.to_string())),
                Err(_) => (host, Err("dns lookup timed out".to_string())),
            }
        });
    }
    while let Some(result) = join_set.join_next().await {
        if let Ok((host, outcome)) = result {
            match outcome {
                Ok(entries) => {
                    for addr in entries {
                        if seen.insert(addr) {
                            addrs.push(addr);
                        }
                    }
                }
                Err(err) => {
                    log_debug!("failed to resolve seed {host}: {err}");
                }
            }
        }
    }

    if !addrs.is_empty() {
        if let Ok(mut guard) = cache.lock() {
            guard.insert(cache_key, (Instant::now(), addrs.clone()));
        }
    }
    addrs.shuffle(&mut rand::thread_rng());
    Ok(addrs)
}

pub(crate) fn is_routable_peer_addr(addr: SocketAddr, default_port: u16) -> bool {
    addr.port() == default_port && p2p::is_globally_routable_ip(addr.ip())
}

pub(crate) fn harvest_addr_payload(
    addr_book: &AddrBook,
    payload: &[u8],
    default_port: u16,
) -> usize {
    let Ok(addrs) = parse_addr_with_services(payload) else {
        return 0;
    };
    let filtered: Vec<(SocketAddr, u64)> = addrs
        .into_iter()
        .filter(|(addr, _)| is_routable_peer_addr(*addr, default_port))
        .collect();
    addr_book.insert_many_with_services(filtered)
}

pub(crate) fn harvest_addrv2_payload_with_onion(
    addr_book: &AddrBook,
    onion_book: Option<&tor_control::OnionAddrBook>,
    exclude_local_onion: Option<[u8; 32]>,
    payload: &[u8],
    default_port: u16,
) -> (usize, usize) {
    let Ok(parsed) = p2p::parse_addrv2_full(payload) else {
        return (0, 0);
    };
    let filtered: Vec<(SocketAddr, u64)> = parsed
        .clearnet_with_services
        .into_iter()
        .filter(|(addr, _)| is_routable_peer_addr(*addr, default_port))
        .collect();
    let clearnet_added = addr_book.insert_many_with_services(filtered);
    let onion_added = match onion_book {
        Some(book) if !parsed.tor_v3.is_empty() => {
            book.insert_many_addrv2_throttled(&parsed.tor_v3, exclude_local_onion)
        }
        _ => 0,
    };
    (clearnet_added, onion_added)
}

pub(crate) fn harvest_addrv2_payload(
    addr_book: &AddrBook,
    payload: &[u8],
    default_port: u16,
) -> usize {
    let onion_book = if configured_p2p_proxy().is_some() {
        global_onion_addr_book().map(|b| b.as_ref())
    } else {
        None
    };
    let exclude_local = configured_local_onion_endpoint().map(|ep| ep.pubkey);
    let (clearnet_added, onion_added) = harvest_addrv2_payload_with_onion(
        addr_book,
        onion_book,
        exclude_local,
        payload,
        default_port,
    );
    clearnet_added + onion_added
}

async fn addr_discovery_loop(
    params: Arc<ChainParams>,
    seed_addrs: Arc<Vec<SocketAddr>>,
    addr_book: Arc<AddrBook>,
    start_height: i32,
    peer_ctx: PeerContext,
) -> Result<(), String> {
    loop {
        let bootstrapping = addr_book.len() < ADDR_BOOK_BOOTSTRAP_TARGET;
        let sleep_dur = if bootstrapping {
            Duration::from_secs(ADDR_DISCOVERY_BOOTSTRAP_INTERVAL_SECS)
        } else {
            Duration::from_secs(ADDR_DISCOVERY_INTERVAL_SECS)
        };
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for addr in seed_addrs.iter() {
            if seen.insert(*addr) {
                candidates.push(*addr);
            }
        }
        for addr in addr_book.sample(ADDR_DISCOVERY_SAMPLE) {
            if seen.insert(addr) {
                candidates.push(addr);
            }
        }
        let onion_probes = if configured_p2p_proxy().is_some() {
            collect_onion_candidates(&HashSet::new(), 2)
        } else {
            Vec::new()
        };
        if candidates.is_empty() && onion_probes.is_empty() {
            tokio::time::sleep(sleep_dur).await;
            continue;
        }
        candidates.shuffle(&mut rand::thread_rng());
        let desired_probes = if bootstrapping {
            ADDR_DISCOVERY_BOOTSTRAP_PEERS
        } else {
            ADDR_DISCOVERY_PEERS
        };
        let probe_count = desired_probes.min(candidates.len());
        let magic = params.message_start;
        let mut join_set = JoinSet::new();
        for addr in candidates.into_iter().take(probe_count) {
            let addr_book = Arc::clone(&addr_book);
            let default_port = params.default_port;
            let peer_ctx = peer_ctx.clone();
            join_set.spawn(async move {
                if let Err(err) = discover_addrs_from_peer(
                    addr,
                    magic,
                    start_height,
                    default_port,
                    addr_book,
                    peer_ctx,
                )
                .await
                {
                    log_debug!("addr discovery failed for {addr}: {err}");
                }
            });
        }
        if let Some(proxy) = configured_p2p_proxy() {
            for (onion_host, onion_port) in onion_probes {
                let addr_book = Arc::clone(&addr_book);
                let default_port = params.default_port;
                let peer_ctx = peer_ctx.clone();
                join_set.spawn(async move {
                    if let Err(err) = discover_addrs_from_onion_peer(
                        onion_host.clone(),
                        onion_port,
                        proxy,
                        magic,
                        start_height,
                        default_port,
                        addr_book,
                        peer_ctx,
                    )
                    .await
                    {
                        log_debug!(
                            "onion addr discovery failed for {onion_host}:{onion_port}: {err}"
                        );
                    }
                });
            }
        }
        while join_set.join_next().await.is_some() {}
        tokio::time::sleep(sleep_dur).await;
    }
}

async fn discover_addrs_from_peer(
    addr: SocketAddr,
    magic: [u8; 4],
    start_height: i32,
    default_port: u16,
    addr_book: Arc<AddrBook>,
    peer_ctx: PeerContext,
) -> Result<(), String> {
    addr_book.record_attempt(addr);
    let (_addr, mut peer) = match connect_and_handshake(addr, magic, start_height, peer_ctx).await {
        Ok(value) => value,
        Err(err) => {
            addr_book.record_failure(addr);
            return Err(err);
        }
    };
    addr_book.record_success(addr, &peer);
    collect_getaddr_responses(&mut peer, &addr.to_string(), default_port, &addr_book).await
}

#[allow(clippy::too_many_arguments)]
async fn discover_addrs_from_onion_peer(
    onion_host: String,
    onion_port: u16,
    proxy: SocketAddr,
    magic: [u8; 4],
    start_height: i32,
    default_port: u16,
    addr_book: Arc<AddrBook>,
    peer_ctx: PeerContext,
) -> Result<(), String> {
    if let Some(onion_book) = global_onion_addr_book() {
        onion_book.record_attempt(&onion_host, onion_port);
    }
    let (_addr, mut peer) = match connect_and_handshake_onion(
        onion_host.clone(),
        onion_port,
        proxy,
        magic,
        start_height,
        peer_ctx,
    )
    .await
    {
        Ok(value) => value,
        Err(err) => {
            if let Some(onion_book) = global_onion_addr_book() {
                onion_book.record_failure(&onion_host, onion_port);
            }
            return Err(err);
        }
    };
    if let Some(onion_book) = global_onion_addr_book() {
        onion_book.record_success(&onion_host, onion_port);
    }
    let label = format!("{onion_host}:{onion_port}");
    collect_getaddr_responses(&mut peer, &label, default_port, &addr_book).await
}

async fn collect_getaddr_responses(
    peer: &mut Peer,
    peer_label: &str,
    default_port: u16,
    addr_book: &AddrBook,
) -> Result<(), String> {
    peer.send_getaddr().await?;
    let deadline = Instant::now() + Duration::from_secs(ADDR_DISCOVERY_TIMEOUT_SECS);
    let mut new_addrs: Vec<(SocketAddr, u64)> = Vec::new();
    let mut new_onions = Vec::new();
    let tor_active = configured_p2p_proxy().is_some();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        let message = tokio::time::timeout(remaining, peer.read_message()).await;
        match message {
            Ok(Ok((command, payload))) => match command.as_str() {
                "addr" => match parse_addr_with_services(&payload) {
                    Ok(addrs) => new_addrs.extend(
                        addrs
                            .into_iter()
                            .filter(|(addr, _)| is_routable_peer_addr(*addr, default_port)),
                    ),
                    Err(err) => return Err(err),
                },
                "addrv2" => match p2p::parse_addrv2_full(&payload) {
                    Ok(parsed) => {
                        new_addrs.extend(
                            parsed
                                .clearnet_with_services
                                .into_iter()
                                .filter(|(addr, _)| is_routable_peer_addr(*addr, default_port)),
                        );
                        if tor_active {
                            new_onions.extend(parsed.tor_v3);
                        }
                    }
                    Err(err) => return Err(err),
                },
                "ping" => {
                    peer.send_message("pong", &payload).await?;
                }
                _ => {}
            },
            Ok(Err(err)) => return Err(err),
            Err(_) => break,
        }
        // Don't stop on a 1-address post-verack self-announcement; wait for the bulk
        // `getaddr` reply (typically 100-1000 addrs) or deadline.
        if new_addrs.len() + new_onions.len() >= ADDR_DISCOVERY_MIN_BULK_ADDRS {
            break;
        }
    }
    for &(discovered_addr, services) in &new_addrs {
        if (services & NODE_FLUX_V2) != 0 {
            peer.note_peer_v2_capable(discovered_addr);
        }
    }
    let added = addr_book.insert_many_with_services(new_addrs);
    if added > 0 {
        log_debug!(
            "Addr discovery: learned {} addrs from {} (book {})",
            added,
            peer_label,
            addr_book.len()
        );
    }
    if tor_active && !new_onions.is_empty() {
        if let Some(onion_book) = global_onion_addr_book() {
            let exclude_local = configured_local_onion_endpoint().map(|ep| ep.pubkey);
            let added_onions = onion_book.insert_many_addrv2_throttled(&new_onions, exclude_local);
            if added_onions > 0 {
                log_debug!(
                    "Addr discovery: learned {} .onion v3 peer(s) from {} (onion book {})",
                    added_onions,
                    peer_label,
                    onion_book.len()
                );
            }
        }
    }
    Ok(())
}

fn parse_peer_addrs(values: &[String], default_port: u16) -> Result<Vec<SocketAddr>, String> {
    let mut addrs = Vec::new();
    let mut seen = HashSet::new();
    for raw in values {
        let resolved = resolve_node_addrs(raw, default_port);
        if resolved.is_empty() {
            return Err(format!("invalid header peer '{raw}'"));
        }
        for addr in resolved {
            if addr.port() == 0 {
                continue;
            }
            if seen.insert(addr) {
                addrs.push(addr);
            }
        }
    }
    if addrs.is_empty() {
        return Err("no valid header peers provided".to_string());
    }
    Ok(addrs)
}

fn validation_flags(
    shielded_params: Arc<ShieldedParams>,
    check_script: bool,
    assume_valid_checkpoints: bool,
    metrics: Option<Arc<ValidationMetrics>>,
) -> ValidationFlags {
    ValidationFlags {
        check_pow: true,
        check_pon: true,
        check_script,
        check_shielded: true,
        assume_valid_checkpoints,
        shielded_params: Some(shielded_params),
        metrics,
    }
}

fn tx_needs_shielded(tx: &Transaction) -> bool {
    !(tx.join_splits.is_empty() && tx.shielded_spends.is_empty() && tx.shielded_outputs.is_empty())
}

fn block_needs_shielded(block: &Block) -> bool {
    block.transactions.iter().any(tx_needs_shielded)
}

fn remove_undo_flatfiles(blocks_path: &Path) -> Result<(), String> {
    let entries = match fs::read_dir(blocks_path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };

    let mut removed = 0usize;
    for entry in entries {
        let entry = entry.map_err(|err| err.to_string())?;
        if !entry.file_type().map_err(|err| err.to_string())?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("undo") || !name.ends_with(".dat") {
            continue;
        }
        fs::remove_file(entry.path()).map_err(|err| err.to_string())?;
        removed += 1;
    }

    if removed > 0 {
        log_info!(
            "Removed {removed} undo flatfile(s) under {}",
            blocks_path.display()
        );
    }
    Ok(())
}

fn reindex_blocks_from_flatfiles<S: KeyValueStore + IbdBatchControl>(
    chainstate: &ChainState<S>,
    blocks_path: &Path,
    params: &ChainParams,
    flags: &ValidationFlags,
    write_lock: &Mutex<()>,
    flush_threshold: usize,
) -> Result<(), String> {
    if chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Err("reindex expected empty chainstate (db not wiped?)".to_string());
    }

    let mut guard =
        IbdBatchGuard::enter(chainstate, write_lock, flush_threshold > 0, flush_threshold)?;
    log_info!(
        "Reindexing from flatfiles under {} (no network)",
        blocks_path.display()
    );

    let mut connected_blocks: u64 = 0;
    let mut last_progress = Instant::now();
    for file_id in 0u32.. {
        let path = blocks_path.join(format!("data{file_id:05}.dat"));
        if !path.exists() {
            break;
        }
        let mut file = File::open(&path).map_err(|err| err.to_string())?;
        let mut offset: u64 = 0;
        loop {
            let mut len_bytes = [0u8; 4];
            match file.read_exact(&mut len_bytes) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
                Err(err) => {
                    return Err(format!(
                        "flatfile read failed for {} at offset {}: {err}",
                        path.display(),
                        offset
                    ));
                }
            }
            let len = u32::from_le_bytes(len_bytes);
            if len == 0 {
                return Err(format!(
                    "flatfile record has invalid length 0 ({} offset {})",
                    path.display(),
                    offset
                ));
            }
            if len > fluxd_consensus::constants::MAX_BLOCK_SIZE {
                return Err(format!(
                    "flatfile record length {} exceeds MAX_BLOCK_SIZE ({} offset {})",
                    len,
                    path.display(),
                    offset
                ));
            }

            let mut bytes = vec![0u8; len as usize];
            file.read_exact(&mut bytes).map_err(|err| {
                format!(
                    "flatfile read failed for {} payload (len {}) at offset {}: {err}",
                    path.display(),
                    len,
                    offset
                )
            })?;

            let location = FileLocation {
                file_id,
                offset,
                len,
            };
            offset = offset
                .checked_add(4)
                .and_then(|value| value.checked_add(u64::from(len)))
                .ok_or_else(|| "flatfile offset overflow".to_string())?;

            let block = Block::consensus_decode(&bytes).map_err(|_| {
                format!(
                    "invalid block encoding in {} at offset {}",
                    path.display(),
                    location.offset
                )
            })?;
            let hash = block.header.hash();

            loop {
                match chainstate.best_block().map_err(|err| err.to_string())? {
                    Some(tip) => {
                        if tip.hash == block.header.prev_block {
                            break;
                        }
                        let batch = chainstate
                            .disconnect_block(&tip.hash)
                            .map_err(|err| err.to_string())?;
                        let _guard = write_lock
                            .lock()
                            .map_err(|_| "write lock poisoned".to_string())?;
                        chainstate
                            .commit_batch(batch)
                            .map_err(|err| err.to_string())?;
                    }
                    None => {
                        if block.header.prev_block != [0u8; 32] {
                            return Err(format!(
                                "orphan block {} (prev {}) in {} at offset {}",
                                hash256_to_hex(&hash),
                                hash256_to_hex(&block.header.prev_block),
                                path.display(),
                                location.offset
                            ));
                        }
                        break;
                    }
                }
            }

            let height = chainstate
                .best_block()
                .map_err(|err| err.to_string())?
                .map(|tip| tip.height.saturating_add(1))
                .unwrap_or(0);
            if height == 0 && hash != params.consensus.hash_genesis_block {
                return Err(format!(
                    "genesis hash mismatch in {} at offset {}: got {} expected {}",
                    path.display(),
                    location.offset,
                    hash256_to_hex(&hash),
                    hash256_to_hex(&params.consensus.hash_genesis_block),
                ));
            }

            let batch = chainstate
                .connect_block(
                    &block,
                    height,
                    params,
                    flags,
                    false,
                    None,
                    None,
                    Some(bytes.as_slice()),
                    Some(location),
                )
                .map_err(|err| err.to_string())?;
            let _guard = write_lock
                .lock()
                .map_err(|_| "write lock poisoned".to_string())?;
            chainstate
                .commit_batch(batch)
                .map_err(|err| err.to_string())?;

            drop(_guard);
            guard.maybe_flush_threshold()?;
            connected_blocks = connected_blocks.saturating_add(1);
            if connected_blocks > 0 && connected_blocks.is_multiple_of(100_000) {
                let tip = chainstate
                    .best_block()
                    .map_err(|err| err.to_string())?
                    .map(|tip| tip.height)
                    .unwrap_or(-1);
                log_info!(
                    "Reindex progress: connected {} blocks (tip {}, elapsed {:?})",
                    connected_blocks,
                    tip,
                    last_progress.elapsed()
                );
                last_progress = Instant::now();
            }
        }
    }

    guard.flush_and_disable()?;
    match chainstate.best_block().map_err(|err| err.to_string())? {
        Some(tip) => log_info!(
            "Reindex complete at height {} ({})",
            tip.height,
            hash256_to_hex(&tip.hash)
        ),
        None => log_info!("Reindex complete (no blocks found in flatfiles)"),
    }

    Ok(())
}

fn rebuild_txindex<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    let Some(best) = secondary_indexes::begin(chainstate, SecondaryIndex::Tx)? else {
        log_info!("Tx index rebuild requested but no blocks are present");
        return Ok(());
    };

    log_info!("Rebuilding tx index up to height {}", best.height);
    let mut last_progress = Instant::now();

    let mut previous = [0; 32];
    let mut batch = WriteBatch::new();
    for height in 0..=best.height {
        let (block_location, block) =
            secondary_indexes::read_block(chainstate, height, &mut previous)?;

        batch.reserve(block.transactions.len());
        for (tx_index, tx) in block.transactions.iter().enumerate() {
            let txid = tx.txid().map_err(|err| err.to_string())?;
            let location = fluxd_chainstate::txindex::TxLocation {
                block: block_location,
                index: tx_index as u32,
            };
            batch.put(fluxd_storage::Column::TxIndex, txid, location.encode());
        }

        secondary_indexes::flush_rebuild_batch(chainstate, &mut batch, height, best.height)?;

        if height > 0 && height % 100_000 == 0 {
            log_info!(
                "Rebuilt tx index at height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    chainstate
        .publish_rebuilt_index(SecondaryIndex::Tx, &best)
        .map_err(|err| err.to_string())?;

    log_info!("Tx index rebuild complete at height {}", best.height);
    Ok(())
}

fn rebuild_spentindex<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    const TX_CACHE_CAPACITY: usize = 50_000;

    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    let Some(best) = secondary_indexes::begin(chainstate, SecondaryIndex::Spent)? else {
        log_info!("Spent index rebuild requested but no blocks are present");
        return Ok(());
    };

    log_info!("Rebuilding spent index up to height {}", best.height);
    let mut last_progress = Instant::now();
    let mut tx_cache = TxOutCache::new(TX_CACHE_CAPACITY);

    let mut previous = [0; 32];
    let mut batch = WriteBatch::new();
    for height in 0..=best.height {
        let (_, block) = secondary_indexes::read_block(chainstate, height, &mut previous)?;

        let estimated_inputs = block
            .transactions
            .iter()
            .skip(1)
            .map(|tx| tx.vin.len())
            .sum::<usize>();
        let estimated_outputs = block
            .transactions
            .iter()
            .map(|tx| tx.vout.len())
            .sum::<usize>();
        batch.reserve(estimated_inputs.saturating_add(4));

        let mut created: HashMap<fluxd_chainstate::utxo::OutPointKey, CachedTxOut> =
            HashMap::with_capacity(estimated_outputs);
        let mut spent_outpoints: HashSet<fluxd_chainstate::utxo::OutPointKey> =
            HashSet::with_capacity(estimated_inputs);

        for (tx_index, tx) in block.transactions.iter().enumerate() {
            let txid = tx.txid().map_err(|err| err.to_string())?;

            if tx_index != 0 {
                for (input_index, input) in tx.vin.iter().enumerate() {
                    let outpoint_key = fluxd_chainstate::utxo::outpoint_key_bytes(&input.prevout);
                    if !spent_outpoints.insert(outpoint_key) {
                        return Err(format!(
                            "duplicate prevout {}:{} at height {} (tx {})",
                            hash256_to_hex(&input.prevout.hash),
                            input.prevout.index,
                            height,
                            hash256_to_hex(&txid)
                        ));
                    }

                    let prevout = match created.remove(&outpoint_key) {
                        Some(prevout) => prevout,
                        None => resolve_prevout_txout(chainstate, &mut tx_cache, &input.prevout)?,
                    };
                    let details = fluxd_chainstate::spentindex::SpentIndexDetails {
                        satoshis: prevout.value,
                        address_type: prevout.address_type,
                        address_hash: prevout.address_hash,
                    };
                    let value = fluxd_chainstate::spentindex::SpentIndexValue {
                        txid,
                        input_index: input_index as u32,
                        block_height: height as u32,
                        details: Some(details),
                    };
                    batch.put(
                        fluxd_storage::Column::SpentIndex,
                        outpoint_key.as_bytes(),
                        value.encode(),
                    );
                }
            }

            if height == 0 && txid == fluxd_chainstate::state::GENESIS_COINBASE_TXID {
                continue;
            }
            let mut outputs = Vec::with_capacity(tx.vout.len());
            for (out_index, output) in tx.vout.iter().enumerate() {
                let script_hash =
                    fluxd_chainstate::address_index::script_hash(&output.script_pubkey);
                let (address_type, address_hash) = spent_address_info(&output.script_pubkey);
                let out = CachedTxOut {
                    value: output.value,
                    script_hash,
                    address_type,
                    address_hash,
                };
                outputs.push(out);

                let outpoint = OutPoint {
                    hash: txid,
                    index: out_index as u32,
                };
                created.insert(fluxd_chainstate::utxo::outpoint_key_bytes(&outpoint), out);
            }

            tx_cache.insert(txid, outputs);
        }

        secondary_indexes::flush_rebuild_batch(chainstate, &mut batch, height, best.height)?;

        if height > 0 && height % 100_000 == 0 {
            log_info!(
                "Rebuilt spent index at height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    chainstate
        .publish_rebuilt_index(SecondaryIndex::Spent, &best)
        .map_err(|err| err.to_string())?;

    log_info!("Spent index rebuild complete at height {}", best.height);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct CachedTxOut {
    value: i64,
    script_hash: Option<Hash256>,
    address_type: u32,
    address_hash: [u8; 20],
}

fn spent_address_info(script_pubkey: &[u8]) -> (u32, [u8; 20]) {
    if script_pubkey.len() == 25
        && script_pubkey[0] == 0x76
        && script_pubkey[1] == 0xa9
        && script_pubkey[2] == 0x14
        && script_pubkey[23] == 0x88
        && script_pubkey[24] == 0xac
    {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&script_pubkey[3..23]);
        return (1, hash);
    }
    if script_pubkey.len() == 23
        && script_pubkey[0] == 0xa9
        && script_pubkey[1] == 0x14
        && script_pubkey[22] == 0x87
    {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&script_pubkey[2..22]);
        return (2, hash);
    }
    (0, [0u8; 20])
}

struct TxOutCache {
    entries: HashMap<Hash256, Vec<CachedTxOut>>,
    order: VecDeque<Hash256>,
    capacity: usize,
}

impl TxOutCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn insert(&mut self, txid: Hash256, outputs: Vec<CachedTxOut>) {
        if self.capacity == 0 {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.entries.entry(txid) {
            e.insert(outputs);
            return;
        }
        self.entries.insert(txid, outputs);
        self.order.push_back(txid);
        while self.entries.len() > self.capacity {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
    }

    fn output(&self, txid: &Hash256, index: u32) -> Option<CachedTxOut> {
        let outputs = self.entries.get(txid)?;
        outputs.get(index as usize).copied()
    }
}

fn address_delta_key(
    script_hash: &Hash256,
    height: u32,
    tx_index: u32,
    txid: &Hash256,
    index: u32,
    spending: bool,
) -> [u8; 77] {
    let mut key = [0u8; 77];
    key[0..32].copy_from_slice(script_hash);
    key[32..36].copy_from_slice(&height.to_be_bytes());
    key[36..40].copy_from_slice(&tx_index.to_be_bytes());
    key[40..72].copy_from_slice(txid);
    key[72..76].copy_from_slice(&index.to_le_bytes());
    key[76] = if spending { 1 } else { 0 };
    key
}

fn rebuild_addressindex<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    const TX_CACHE_CAPACITY: usize = 50_000;

    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    let Some(best) = secondary_indexes::begin(chainstate, SecondaryIndex::Address)? else {
        log_info!("Address index rebuild requested but no blocks are present");
        return Ok(());
    };

    log_info!("Rebuilding address indexes up to height {}", best.height);
    let mut last_progress = Instant::now();
    let mut tx_cache = TxOutCache::new(TX_CACHE_CAPACITY);

    #[derive(Clone, Debug)]
    struct CreatedOutput {
        outpoint: OutPoint,
        out: CachedTxOut,
    }

    let mut previous = [0; 32];
    let mut batch = WriteBatch::new();
    for height in 0..=best.height {
        let (_, block) = secondary_indexes::read_block(chainstate, height, &mut previous)?;

        let estimated_inputs = block
            .transactions
            .iter()
            .skip(1)
            .map(|tx| tx.vin.len())
            .sum::<usize>();
        let estimated_outputs = block
            .transactions
            .iter()
            .map(|tx| tx.vout.len())
            .sum::<usize>();

        batch.reserve(
            estimated_inputs
                .saturating_mul(2)
                .saturating_add(estimated_outputs.saturating_mul(2))
                .saturating_add(block.transactions.len()),
        );

        let mut created: HashMap<fluxd_chainstate::utxo::OutPointKey, CreatedOutput> =
            HashMap::with_capacity(estimated_outputs);
        let mut spent_outpoints: HashSet<fluxd_chainstate::utxo::OutPointKey> =
            HashSet::with_capacity(estimated_inputs);

        for (tx_index, tx) in block.transactions.iter().enumerate() {
            let txid = tx.txid().map_err(|err| err.to_string())?;

            if tx_index != 0 {
                for (input_index, input) in tx.vin.iter().enumerate() {
                    let outpoint_key = fluxd_chainstate::utxo::outpoint_key_bytes(&input.prevout);
                    if !spent_outpoints.insert(outpoint_key) {
                        return Err(format!(
                            "duplicate prevout {}:{} at height {} (tx {})",
                            hash256_to_hex(&input.prevout.hash),
                            input.prevout.index,
                            height,
                            hash256_to_hex(&txid)
                        ));
                    }

                    let created_in_block = created.remove(&outpoint_key);
                    let (prev, was_created_in_block) = match created_in_block {
                        Some(created) => (created.out, true),
                        None => (
                            resolve_prevout_txout(chainstate, &mut tx_cache, &input.prevout)?,
                            false,
                        ),
                    };

                    let Some(script_hash) = prev.script_hash else {
                        continue;
                    };
                    if !was_created_in_block {
                        let key =
                            fluxd_chainstate::address_index::address_outpoint_key_with_script_hash(
                                &script_hash,
                                &input.prevout,
                            );
                        batch.delete(fluxd_storage::Column::AddressOutpoint, key);
                    }
                    let satoshis = prev
                        .value
                        .checked_neg()
                        .ok_or_else(|| "prevout value out of range".to_string())?;
                    let delta_key = address_delta_key(
                        &script_hash,
                        height as u32,
                        tx_index as u32,
                        &txid,
                        input_index as u32,
                        true,
                    );
                    batch.put(
                        fluxd_storage::Column::AddressDelta,
                        delta_key,
                        satoshis.to_le_bytes(),
                    );
                }
            }

            if height == 0 && txid == fluxd_chainstate::state::GENESIS_COINBASE_TXID {
                continue;
            }
            let mut outputs = Vec::with_capacity(tx.vout.len());
            for (out_index, output) in tx.vout.iter().enumerate() {
                let script_hash =
                    fluxd_chainstate::address_index::script_hash(&output.script_pubkey);
                let (address_type, address_hash) = spent_address_info(&output.script_pubkey);
                let out = CachedTxOut {
                    value: output.value,
                    script_hash,
                    address_type,
                    address_hash,
                };
                outputs.push(out);

                if let Some(script_hash) = script_hash {
                    let delta_key = address_delta_key(
                        &script_hash,
                        height as u32,
                        tx_index as u32,
                        &txid,
                        out_index as u32,
                        false,
                    );
                    batch.put(
                        fluxd_storage::Column::AddressDelta,
                        delta_key,
                        output.value.to_le_bytes(),
                    );
                }

                let outpoint = OutPoint {
                    hash: txid,
                    index: out_index as u32,
                };
                created.insert(
                    fluxd_chainstate::utxo::outpoint_key_bytes(&outpoint),
                    CreatedOutput { outpoint, out },
                );
            }

            tx_cache.insert(txid, outputs);
        }

        for created_output in created.values() {
            let Some(script_hash) = created_output.out.script_hash else {
                continue;
            };
            let key = fluxd_chainstate::address_index::address_outpoint_key_with_script_hash(
                &script_hash,
                &created_output.outpoint,
            );
            batch.put(fluxd_storage::Column::AddressOutpoint, key, []);
        }

        secondary_indexes::flush_rebuild_batch(chainstate, &mut batch, height, best.height)?;

        if height > 0 && height % 100_000 == 0 {
            log_info!(
                "Rebuilt address index at height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    chainstate
        .publish_rebuilt_index(SecondaryIndex::Address, &best)
        .map_err(|err| err.to_string())?;

    log_info!("Address index rebuild complete at height {}", best.height);
    Ok(())
}

fn rebuild_blockfilterindex<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    let Some(best) = chainstate.best_block().map_err(|err| err.to_string())? else {
        log_info!("Block filter index rebuild requested but no blocks are present");
        return Ok(());
    };

    log_info!(
        "Rebuilding BIP 157/158 compact block filter index up to height {}",
        best.height
    );
    let mut last_progress = Instant::now();
    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    let rebuilt = chainstate
        .rebuild_block_filter_index(|height, _tip| {
            if height > 0 && height % 100_000 == 0 {
                log_info!(
                    "Rebuilt compact block filter index at height {} (elapsed {:?})",
                    height,
                    last_progress.elapsed()
                );
                last_progress = Instant::now();
            }
        })
        .map_err(|err| err.to_string())?;

    log_info!(
        "Compact block filter index rebuild complete ({} blocks, tip height {})",
        rebuilt,
        best.height
    );
    Ok(())
}

fn resolve_prevout_txout<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    tx_cache: &mut TxOutCache,
    prevout: &OutPoint,
) -> Result<CachedTxOut, String> {
    if let Some(cached) = tx_cache.output(&prevout.hash, prevout.index) {
        return Ok(cached);
    }

    let location = chainstate
        .tx_location(&prevout.hash)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| {
            format!(
                "missing tx index entry for prevout {}:{}",
                hash256_to_hex(&prevout.hash),
                prevout.index
            )
        })?;
    let bytes = chainstate
        .read_block(location.block)
        .map_err(|err| err.to_string())?;
    let block =
        Block::consensus_decode(&bytes).map_err(|_| "invalid block encoding".to_string())?;
    let tx = block
        .transactions
        .get(location.index as usize)
        .ok_or_else(|| {
            format!(
                "tx index points beyond block tx list (prevout {})",
                hash256_to_hex(&prevout.hash)
            )
        })?;
    let txid = tx.txid().map_err(|err| err.to_string())?;
    if txid != prevout.hash {
        return Err(format!(
            "tx index mismatch for prevout {}: got txid {}",
            hash256_to_hex(&prevout.hash),
            hash256_to_hex(&txid)
        ));
    }

    let mut outputs = Vec::with_capacity(tx.vout.len());
    for output in &tx.vout {
        let (address_type, address_hash) = spent_address_info(&output.script_pubkey);
        outputs.push(CachedTxOut {
            value: output.value,
            script_hash: fluxd_chainstate::address_index::script_hash(&output.script_pubkey),
            address_type,
            address_hash,
        });
    }

    let out = outputs
        .get(prevout.index as usize)
        .copied()
        .ok_or_else(|| {
            format!(
                "prevout {}:{} refers to missing vout",
                hash256_to_hex(&prevout.hash),
                prevout.index
            )
        })?;
    tx_cache.insert(txid, outputs);
    Ok(out)
}

fn chainstate_options_for(config: &Config) -> ChainStateOptions {
    match config.node_mode {
        NodeMode::Full => ChainStateOptions {
            index_tx: config.index_tx
                || config.reindex_txindex
                || config.reindex_addressindex
                || config.reindex_spentindex,
            index_spent: config.index_spent || config.reindex_spentindex,
            index_address: config.index_address || config.reindex_addressindex,
            index_timestamp: config.index_timestamp || config.reindex_timestampindex,
            block_filter_index: config.block_filter_index || config.reindex_blockfilterindex,
            ..ChainStateOptions::standard()
        },
        NodeMode::Lite => ChainStateOptions::lite(),
    }
}

fn ensure_genesis<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    flags: &ValidationFlags,
    connect_metrics: Option<&ConnectMetrics>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    if chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Ok(());
    }

    let genesis = build_genesis_block(params)?;
    let batch = chainstate
        .connect_block(
            &genesis,
            0,
            params,
            flags,
            false,
            None,
            connect_metrics,
            None,
            None,
        )
        .map_err(|err| err.to_string())?;
    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    chainstate
        .commit_batch(batch)
        .map_err(|err| err.to_string())?;
    log_info!("Inserted genesis block");
    Ok(())
}

pub(crate) fn build_genesis_block(params: &ChainParams) -> Result<Block, String> {
    let (nonce_hex, solution_hex, bits) = match params.network {
        Network::Mainnet => (
            GENESIS_MAINNET_NONCE_HEX,
            GENESIS_MAINNET_SOLUTION_HEX,
            GENESIS_MAINNET_BITS,
        ),
        Network::Testnet => (
            GENESIS_TESTNET_NONCE_HEX,
            GENESIS_TESTNET_SOLUTION_HEX,
            GENESIS_TESTNET_BITS,
        ),
        Network::Regtest => (
            GENESIS_REGTEST_NONCE_HEX,
            GENESIS_REGTEST_SOLUTION_HEX,
            GENESIS_REGTEST_BITS,
        ),
    };

    let nonce = hash256_from_hex(nonce_hex).map_err(|_| "invalid genesis nonce".to_string())?;
    let solution = decode_hex(solution_hex)?;
    let script_sig = genesis_script_sig();
    let script_pubkey = genesis_script_pubkey()?;

    let tx = Transaction {
        f_overwintered: false,
        version: 1,
        version_group_id: 0,
        vin: vec![TxIn {
            prevout: OutPoint::null(),
            script_sig,
            sequence: u32::MAX,
        }],
        vout: vec![TxOut {
            value: 0,
            script_pubkey,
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

    let txid = tx.txid().map_err(|err| err.to_string())?;
    let txid_hex = hash256_to_hex(&txid);
    let header = BlockHeader {
        version: CURRENT_VERSION,
        prev_block: [0u8; 32],
        merkle_root: txid,
        final_sapling_root: [0u8; 32],
        time: params.consensus.genesis_time,
        bits,
        nonce,
        solution,
        nodes_collateral: OutPoint::null(),
        block_sig: Vec::new(),
    };
    let block = Block {
        header,
        transactions: vec![tx],
    };

    let actual_hash = block.header.hash();
    if actual_hash != params.consensus.hash_genesis_block {
        return Err(format!(
            "genesis hash mismatch (expected {}, got {}, txid {})",
            hash256_to_hex(&params.consensus.hash_genesis_block),
            hash256_to_hex(&actual_hash),
            txid_hex
        ));
    }

    Ok(block)
}

fn genesis_script_sig() -> Vec<u8> {
    let mut script = Vec::new();
    push_data(&mut script, &script_num_to_vec(520617983));
    push_data(&mut script, &script_num_to_vec(4));
    push_data(&mut script, GENESIS_TIMESTAMP.as_bytes());
    script
}

fn genesis_script_pubkey() -> Result<Vec<u8>, String> {
    let pubkey = decode_hex(GENESIS_PUBKEY_HEX)?;
    let mut script = Vec::with_capacity(pubkey.len() + 2);
    push_data(&mut script, &pubkey);
    script.push(0xac);
    Ok(script)
}

fn push_data(script: &mut Vec<u8>, data: &[u8]) {
    match data.len() {
        0..=75 => script.push(data.len() as u8),
        76..=0xff => {
            script.push(0x4c);
            script.push(data.len() as u8);
        }
        0x100..=0xffff => {
            script.push(0x4d);
            script.extend_from_slice(&(data.len() as u16).to_le_bytes());
        }
        _ => {
            script.push(0x4e);
            script.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
    }
    script.extend_from_slice(data);
}

fn script_num_to_vec(value: i64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    let mut abs = value.unsigned_abs();
    let mut result = Vec::new();
    while abs > 0 {
        result.push((abs & 0xff) as u8);
        abs >>= 8;
    }
    let sign_bit = 0x80u8;
    if let Some(last) = result.last_mut() {
        if (*last & sign_bit) != 0 {
            result.push(if value < 0 { sign_bit } else { 0 });
        } else if value < 0 {
            *last |= sign_bit;
        }
    }
    result
}

fn decode_hex(input: &str) -> Result<Vec<u8>, String> {
    let mut hex = input.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }

    if hex.is_empty() {
        return Err("empty hex string".to_string());
    }

    let mut owned = String::new();
    if hex.len() % 2 == 1 {
        owned.push('0');
        owned.push_str(hex);
        hex = owned.as_str();
    }

    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let byte =
            u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| "invalid hex string".to_string())?;
        bytes.push(byte);
    }
    Ok(bytes)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

enum HeaderBatch {
    Full(Vec<BlockHeader>),
    Compact(Vec<CompactBlockHeader>),
}

impl HeaderBatch {
    fn is_empty(&self) -> bool {
        match self {
            HeaderBatch::Full(v) => v.is_empty(),
            HeaderBatch::Compact(v) => v.is_empty(),
        }
    }

    fn len(&self) -> usize {
        match self {
            HeaderBatch::Full(v) => v.len(),
            HeaderBatch::Compact(v) => v.len(),
        }
    }

    fn first_prev_block(&self) -> Option<Hash256> {
        match self {
            HeaderBatch::Full(v) => v.first().map(|h| h.prev_block),
            HeaderBatch::Compact(v) => v.first().map(|h| h.header.prev_block),
        }
    }

    fn last_hash(&self) -> Option<Hash256> {
        match self {
            HeaderBatch::Full(v) => v.last().map(|h| h.hash()),
            HeaderBatch::Compact(v) => v.last().map(|h| h.block_hash()),
        }
    }

    fn is_contiguous(&self) -> bool {
        match self {
            HeaderBatch::Full(v) => headers_are_contiguous(v),
            HeaderBatch::Compact(v) => v
                .windows(2)
                .all(|pair| pair[1].header.prev_block == pair[0].block_hash()),
        }
    }

    fn split_off_at(self, at: usize) -> (Self, Self) {
        match self {
            HeaderBatch::Full(mut v) => {
                let rem = v.split_off(at);
                (HeaderBatch::Full(v), HeaderBatch::Full(rem))
            }
            HeaderBatch::Compact(mut v) => {
                let rem = v.split_off(at);
                (HeaderBatch::Compact(v), HeaderBatch::Compact(rem))
            }
        }
    }

    fn empty_like(&self) -> Self {
        match self {
            HeaderBatch::Full(_) => HeaderBatch::Full(Vec::new()),
            HeaderBatch::Compact(_) => HeaderBatch::Compact(Vec::new()),
        }
    }

    /// Merges `other` onto the end of `self` when both batches have the same wire kind
    /// and form a contiguous header chain (`other.first_prev_block() == self.last_hash()`).
    fn try_extend(&mut self, other: HeaderBatch) -> Result<(), HeaderBatch> {
        if other.is_empty() {
            return Ok(());
        }
        if self.is_empty() {
            *self = other;
            return Ok(());
        }
        if self.last_hash() != other.first_prev_block() {
            return Err(other);
        }
        match (self, other) {
            (HeaderBatch::Full(dst), HeaderBatch::Full(src)) => {
                dst.extend(src);
                Ok(())
            }
            (HeaderBatch::Compact(dst), HeaderBatch::Compact(src)) => {
                dst.extend(src);
                Ok(())
            }
            (_, other) => Err(other),
        }
    }
}

// Keep the cursor generation with queued work across channel backpressure.
// A header can arrive after its branch was rejected and the peer rotated.
struct DownloadedHeaders {
    generation: u64,
    headers: HeaderBatch,
}

const MAX_HEADER_PIPELINE_RESTARTS: usize = 5;
const HEADER_PIPELINE_RESTART_BACKOFF: Duration = Duration::from_secs(1);

async fn supervise_paired_tasks<F1, Fut1, F2, Fut2>(
    mut spawn_commit: F1,
    mut spawn_sync: F2,
    max_restarts: usize,
    backoff: Duration,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    F1: FnMut(mpsc::Receiver<DownloadedHeaders>) -> Fut1,
    Fut1: std::future::Future<Output = Result<(), String>> + Send + 'static,
    F2: FnMut(mpsc::Sender<DownloadedHeaders>) -> Fut2,
    Fut2: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let mut restarts = 0usize;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let (header_tx, header_rx) = mpsc::channel(HEADER_BATCH_QUEUE);
        let mut commit_handle = tokio::spawn(spawn_commit(header_rx));
        let mut sync_handle = tokio::spawn(spawn_sync(header_tx));

        enum ExitSource {
            Shutdown,
            Commit(Result<Result<(), String>, tokio::task::JoinError>),
            Sync(Result<Result<(), String>, tokio::task::JoinError>),
        }

        let exit = tokio::select! {
            _ = shutdown_rx.changed() => ExitSource::Shutdown,
            res = &mut commit_handle => ExitSource::Commit(res),
            res = &mut sync_handle => ExitSource::Sync(res),
        };

        let (task_name, reason, unrecoverable) = match exit {
            ExitSource::Shutdown => {
                commit_handle.abort();
                sync_handle.abort();
                let _ = commit_handle.await;
                let _ = sync_handle.await;
                break;
            }
            ExitSource::Commit(res) => {
                sync_handle.abort();
                let _ = sync_handle.await;
                match res {
                    Ok(Ok(())) => ("header commit", "exited unexpectedly".to_string(), false),
                    Ok(Err(err)) => {
                        let fatal = err.contains("write lock poisoned");
                        ("header commit", err, fatal)
                    }
                    Err(join_err) => ("header commit", format!("panicked: {join_err}"), false),
                }
            }
            ExitSource::Sync(res) => {
                commit_handle.abort();
                let _ = commit_handle.await;
                match res {
                    Ok(Ok(())) => ("header sync", "exited unexpectedly".to_string(), false),
                    Ok(Err(err)) => ("header sync", err, false),
                    Err(join_err) => ("header sync", format!("panicked: {join_err}"), false),
                }
            }
        };

        if *shutdown_rx.borrow() {
            break;
        }

        restarts = restarts.saturating_add(1);
        if unrecoverable || restarts > max_restarts {
            log_error!(
                "CRITICAL: {task_name} task failed ({reason}); restart budget exhausted ({restarts}/{max_restarts}), initiating clean shutdown"
            );
            let _ = shutdown_tx.send(true);
            break;
        }

        log_error!(
            "CRITICAL: {task_name} task stopped ({reason}); restarting header sync pipeline ({restarts}/{max_restarts})"
        );
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_header_pipeline<S: KeyValueStore + Send + Sync + 'static>(
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    seed_addrs: Arc<Vec<SocketAddr>>,
    addr_book: Arc<AddrBook>,
    allow_addr_book: bool,
    peer_book: Arc<HeaderPeerBook>,
    write_lock: Arc<Mutex<()>>,
    header_lead: i32,
    header_peers: usize,
    header_verify_workers: usize,
    header_cursor: Arc<Mutex<HeaderCursor>>,
    header_metrics: Arc<HeaderMetrics>,
    header_notify: Arc<Notify>,
    peer_ctx: PeerContext,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let commit_chainstate = Arc::clone(&chainstate);
    let commit_params = Arc::clone(&params);
    let commit_lock = Arc::clone(&write_lock);
    let commit_cursor = Arc::clone(&header_cursor);
    let commit_metrics = Arc::clone(&header_metrics);
    let commit_notify = Arc::clone(&header_notify);

    supervise_paired_tasks(
        move |header_rx| {
            header_commit_loop(
                header_rx,
                Arc::clone(&commit_chainstate),
                Arc::clone(&commit_params),
                Arc::clone(&commit_lock),
                header_lead,
                header_verify_workers,
                Arc::clone(&commit_cursor),
                Arc::clone(&commit_metrics),
                Arc::clone(&commit_notify),
            )
        },
        move |header_tx| {
            header_sync_loop(
                Arc::clone(&chainstate),
                Arc::clone(&params),
                Arc::clone(&seed_addrs),
                Arc::clone(&addr_book),
                allow_addr_book,
                Arc::clone(&peer_book),
                header_tx,
                header_lead,
                header_peers,
                Arc::clone(&header_cursor),
                Arc::clone(&header_metrics),
                peer_ctx.clone(),
            )
        },
        MAX_HEADER_PIPELINE_RESTARTS,
        HEADER_PIPELINE_RESTART_BACKOFF,
        shutdown_tx,
        shutdown_rx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn header_sync_loop<S: KeyValueStore + Send + Sync + 'static>(
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    seed_addrs: Arc<Vec<SocketAddr>>,
    addr_book: Arc<AddrBook>,
    allow_addr_book: bool,
    peer_book: Arc<HeaderPeerBook>,
    header_tx: mpsc::Sender<DownloadedHeaders>,
    header_lead: i32,
    header_peers: usize,
    header_cursor: Arc<Mutex<HeaderCursor>>,
    header_metrics: Arc<HeaderMetrics>,
    peer_ctx: PeerContext,
) -> Result<(), String> {
    let idle_sleep = Duration::from_secs(IDLE_SLEEP_SECS);
    let mut download_state = HeaderDownloadState::new(chainstate.as_ref(), params.as_ref())?;
    loop {
        if let Err(err) = header_peer_loop(
            Arc::clone(&chainstate),
            params.clone(),
            Arc::clone(&seed_addrs),
            Arc::clone(&addr_book),
            allow_addr_book,
            Arc::clone(&peer_book),
            header_tx.clone(),
            header_lead,
            header_peers,
            Arc::clone(&header_cursor),
            &mut download_state,
            Arc::clone(&header_metrics),
            peer_ctx.clone(),
        )
        .await
        {
            log_warn!("header worker stopped: {err}");
        }
        tokio::time::sleep(idle_sleep).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn header_peer_loop<S: KeyValueStore + Send + Sync + 'static>(
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    seed_addrs: Arc<Vec<SocketAddr>>,
    addr_book: Arc<AddrBook>,
    allow_addr_book: bool,
    peer_book: Arc<HeaderPeerBook>,
    header_tx: mpsc::Sender<DownloadedHeaders>,
    header_lead: i32,
    header_peers: usize,
    header_cursor: Arc<Mutex<HeaderCursor>>,
    download_state: &mut HeaderDownloadState,
    header_metrics: Arc<HeaderMetrics>,
    peer_ctx: PeerContext,
) -> Result<(), String> {
    let idle_sleep = Duration::from_secs(IDLE_SLEEP_SECS);
    let mut last_peer_addr: Option<SocketAddr> = None;
    loop {
        let height = match start_height(&chainstate) {
            Ok(height) => height,
            Err(err) => {
                log_warn!("header sync start height failed: {err}");
                tokio::time::sleep(idle_sleep).await;
                continue;
            }
        };
        let preferred = peer_book.preferred(HEADER_PEER_PROBE_COUNT);
        let addr_book_opt = if allow_addr_book {
            Some(addr_book.as_ref())
        } else {
            None
        };
        let mut peer = match connect_to_cached_seed(
            &params,
            &seed_addrs,
            &preferred,
            header_peers,
            height,
            addr_book_opt,
            Some(peer_book.as_ref()),
            &peer_ctx,
            last_peer_addr,
        )
        .await
        {
            Ok(peer) => peer,
            Err(err) => {
                log_warn!("header peer connect failed: {err}");
                tokio::time::sleep(idle_sleep).await;
                continue;
            }
        };
        log_debug!("Header peer handshake complete");
        log_debug!("Header peer height {}", peer.remote_height());
        log_debug!(
            "Header peer version {} ua {}",
            peer.remote_version(),
            peer.remote_user_agent()
        );
        // Never carry an unanchored provisional compact header buffer across peer switches.
        if download_state.has_provisional_compact() {
            download_state.reset(chainstate.as_ref(), &params)?;
        }
        let peer_addr = peer.addr();
        last_peer_addr = Some(peer_addr);
        let connected_at = Instant::now();
        let rotate_after = Duration::from_secs(rand::Rng::gen_range(
            &mut rand::thread_rng(),
            HEADER_PEER_ROTATE_MIN_SECS..=HEADER_PEER_ROTATE_MAX_SECS,
        ));
        let peer_supports_cmpheaders =
            peer.remote_version() >= fluxd_consensus::constants::PROTOCOL_VERSION;
        let latest_checkpoint = ChainState::<S>::latest_checkpoint_height(&params.consensus);
        let mut legacy_batches = 0usize;
        let mut last_headers_at = Instant::now();
        let mut timeout_failures = 0usize;
        let mut consecutive_empty_while_behind = 0usize;
        let mut probing = true;
        let mut at_tip_push_mode = false;
        let mut consecutive_unsolicited_pushes = 0usize;
        let mut await_existing_getheaders = false;

        loop {
            if peer_ctx.registry.take_disconnect_request(peer_addr) {
                log_debug!("Disconnect requested for header peer {peer_addr}; reconnecting");
                break;
            }
            if !probing
                && !download_state.has_provisional_compact()
                && connected_at.elapsed() >= rotate_after
            {
                log_debug!(
                    "Periodic header peer rotation for {peer_addr} after {:?}",
                    connected_at.elapsed()
                );
                break;
            }
            if download_state.reset_if_rewound(chainstate.as_ref(), &params)? {
                log_info!("Header tip rewound, resetting download state and rotating header peer {peer_addr}");
                break;
            }
            let remote_height = peer.remote_height();
            let mut committed_header_height = 0i32;
            if let Some(best_header) = chainstate.best_header().map_err(|err| err.to_string())? {
                committed_header_height = best_header.height;
                if best_header.height > download_state.tip_height {
                    download_state.reset(chainstate.as_ref(), &params)?;
                }
            }
            let best_block_height = chainstate
                .best_block()
                .map_err(|err| err.to_string())?
                .map(|tip| tip.height)
                .unwrap_or(-1);
            if download_state.reset_if_rewound(chainstate.as_ref(), &params)? {
                break;
            }
            let fetch_gap = download_state.tip_height.saturating_sub(best_block_height);
            let behind = if remote_height > 0 {
                remote_height > download_state.tip_height
            } else {
                fetch_gap > 0
            };
            if remote_height > 0 && remote_height < download_state.tip_height {
                let lag = download_state.tip_height.saturating_sub(remote_height);
                if lag > 4 {
                    if lag > HEADER_BEHIND_BAN_THRESHOLD {
                        peer_book.ban_for(peer_addr, HEADER_BEHIND_BAN_SECS);
                    }
                    peer_book.record_failure(peer_addr);
                    addr_book.record_failure(peer_addr);
                    log_debug!(
                        "header peer behind (remote {} < tip {}), reconnecting",
                        remote_height,
                        download_state.tip_height
                    );
                    break;
                }
            }
            let pon_active = params
                .consensus
                .pon_blocks_active(download_state.tip_height);
            let effective_header_lead = if header_lead > 0 {
                header_lead
            } else if pon_active && download_state.tip_height >= latest_checkpoint {
                MAX_UNVALIDATED_PON_HEADER_LEAD
            } else {
                0
            };
            let should_fetch_headers = effective_header_lead == 0
                || fetch_gap < effective_header_lead
                || download_state.has_provisional_compact();
            if !should_fetch_headers {
                sync_pacing::wait_for_room(BLOCK_NOTIFY.get().map(Arc::as_ref), idle_sleep, || {
                    download_state.has_room(chainstate.as_ref(), effective_header_lead)
                })
                .await?;
                continue;
            }

            let locator = match build_download_locator(&chainstate, &params, download_state) {
                Ok(value) => value,
                Err(err) => {
                    log_warn!("header locator failed: {err}");
                    tokio::time::sleep(idle_sleep).await;
                    continue;
                }
            };

            let headers_timeout = if probing {
                HEADERS_TIMEOUT_SECS_PROBE
            } else if behind {
                HEADERS_TIMEOUT_SECS_BEHIND
            } else {
                HEADERS_TIMEOUT_SECS_IDLE
            };
            let request_start = Instant::now();
            let headers_result =
                if at_tip_push_mode && !behind && !probing && peer_supports_cmpheaders {
                    match wait_for_pushed_headers(
                        &mut peer,
                        &locator,
                        Some((addr_book.as_ref(), params.default_port)),
                        Duration::from_secs(HEADER_PUSH_WAIT_SECS),
                    )
                    .await
                    {
                        Ok(Some(batch)) => Ok(Ok(batch)),
                        Ok(None) => {
                            // Quiet interval elapsed without a push: run a single getheaders probe
                            // for liveness/fork detection on the next cycle.
                            at_tip_push_mode = false;
                            if last_headers_at.elapsed()
                                > Duration::from_secs(HEADER_IDLE_REPROBE_SECS)
                            {
                                log_warn!(
                                    "header peer idle at height {} for {:?}; reconnecting",
                                    download_state.tip_height,
                                    last_headers_at.elapsed()
                                );
                                peer_book.record_failure(peer_addr);
                                addr_book.record_failure(peer_addr);
                                break;
                            }
                            continue;
                        }
                        Err(err) => Ok(Err(err)),
                    }
                } else if await_existing_getheaders {
                    await_existing_getheaders = false;
                    tokio::time::timeout(
                        Duration::from_secs(headers_timeout),
                        read_headers_response(
                            &mut peer,
                            Some((addr_book.as_ref(), params.default_port)),
                        ),
                    )
                    .await
                } else {
                    tokio::time::timeout(
                        Duration::from_secs(headers_timeout),
                        request_headers(
                            &mut peer,
                            &locator,
                            Some((addr_book.as_ref(), params.default_port)),
                        ),
                    )
                    .await
                };
            if download_state.reset_if_rewound(chainstate.as_ref(), &params)? {
                break;
            }
            match headers_result {
                Ok(Ok(headers)) => {
                    header_metrics.record_request(1, request_start.elapsed());
                    timeout_failures = 0;
                    if headers.is_empty() {
                        if download_state.has_provisional_compact() {
                            log_warn!(
                                "header peer {peer_addr} stopped sending compact headers before reaching checkpoint; discarding provisional buffer"
                            );
                            download_state.reset(chainstate.as_ref(), &params)?;
                            peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                            addr_book.record_failure(peer_addr);
                            break;
                        }
                        if behind {
                            consecutive_empty_while_behind =
                                consecutive_empty_while_behind.saturating_add(1);
                            log_warn!(
                                "header peer {} returned no headers while behind ({}/{})",
                                peer_addr,
                                consecutive_empty_while_behind,
                                MAX_CONSECUTIVE_EMPTY_BEHIND_HEADERS
                            );
                            peer_book.record_failure(peer_addr);
                            addr_book.record_failure(peer_addr);
                            if consecutive_empty_while_behind
                                >= MAX_CONSECUTIVE_EMPTY_BEHIND_HEADERS
                            {
                                peer_book.ban_for(peer_addr, HEADER_BEHIND_BAN_SECS);
                                break;
                            }
                            tokio::time::sleep(idle_sleep).await;
                        } else if last_headers_at.elapsed()
                            > Duration::from_secs(HEADER_IDLE_REPROBE_SECS)
                        {
                            log_warn!(
                                "header peer idle at height {} for {:?}; reconnecting",
                                download_state.tip_height,
                                last_headers_at.elapsed()
                            );
                            peer_book.record_failure(peer_addr);
                            addr_book.record_failure(peer_addr);
                            break;
                        } else if peer_supports_cmpheaders {
                            // Caught up at tip on a sendheaders-capable peer: switch immediately
                            // to passive push reception instead of sleeping and polling.
                            at_tip_push_mode = true;
                        } else {
                            tokio::time::sleep(idle_sleep).await;
                        }
                        continue;
                    }
                    at_tip_push_mode = !behind && peer_supports_cmpheaders && headers.len() < 16;
                    peer_book.record_success(peer_addr);
                    if !headers.is_contiguous() {
                        log_warn!("non-continuous headers sequence from peer");
                        download_state.reset(chainstate.as_ref(), &params)?;
                        peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                        addr_book.record_failure(peer_addr);
                        break;
                    }
                    let first_prev = headers.first_prev_block().unwrap_or([0u8; 32]);
                    let is_compact_batch = matches!(&headers, HeaderBatch::Compact(_));
                    if !is_compact_batch && download_state.has_provisional_compact() {
                        log_warn!(
                            "header peer {peer_addr} switched away from compact headers before checkpoint; discarding provisional buffer"
                        );
                        download_state.reset(chainstate.as_ref(), &params)?;
                        peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                        addr_book.record_failure(peer_addr);
                        break;
                    }
                    if first_prev != download_state.tip_hash {
                        let prev = first_prev;
                        let prev_entry = download_state
                            .pending
                            .get(&prev)
                            .cloned()
                            .or_else(|| chainstate.header_entry(&prev).ok().flatten());
                        if is_compact_batch {
                            let overlaps_current_tip = !download_state.has_provisional_compact()
                                && prev_entry.is_some()
                                && match &headers {
                                    HeaderBatch::Compact(v) => {
                                        v.iter().any(|h| h.block_hash() == download_state.tip_hash)
                                    }
                                    HeaderBatch::Full(_) => false,
                                };
                            if overlaps_current_tip {
                                log_debug!(
                                    "compact header batch overlaps current tip {}; continuing linear validation",
                                    hash256_to_hex(&download_state.tip_hash)
                                );
                            } else if is_unsolicited_tip_push(behind, &headers)
                                && consecutive_unsolicited_pushes < MAX_UNSOLICITED_TIP_PUSHES
                                && !download_state.has_provisional_compact()
                            {
                                consecutive_unsolicited_pushes += 1;
                                await_existing_getheaders = true;
                                log_debug!(
                                    "ignoring unsolicited {}-header compact tip push ({}) from {} while syncing at height {}",
                                    headers.len(),
                                    hash256_to_hex(&prev),
                                    peer_addr,
                                    download_state.tip_height
                                );
                                continue;
                            } else {
                                log_warn!(
                                    "rejecting forking or non-connecting compact header batch from {peer_addr} (prev {})",
                                    hash256_to_hex(&prev)
                                );
                                download_state.reset(chainstate.as_ref(), &params)?;
                                peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                                addr_book.record_failure(peer_addr);
                                break;
                            }
                        } else if let Some(entry) = prev_entry {
                            log_debug!(
                            "header batch forks from tip {}; switching to ancestor {} at height {}",
                            hash256_to_hex(&download_state.tip_hash),
                            hash256_to_hex(&prev),
                            entry.height
                        );
                            download_state.tip_hash = prev;
                            download_state.tip_height = entry.height;
                            download_state.pending.clear();
                            download_state.cache = HeaderValidationCache::default();
                        } else if is_unsolicited_tip_push(behind, &headers)
                            && consecutive_unsolicited_pushes < MAX_UNSOLICITED_TIP_PUSHES
                        {
                            // While syncing headers behind tip, `sendheaders`-enabled peers
                            // push unsolicited 1-block live tip announcements every ~30s ahead
                            // of our in-flight `getheaders` response. Drain the real response
                            // instead of resetting/banning a healthy peer.
                            consecutive_unsolicited_pushes += 1;
                            await_existing_getheaders = true;
                            log_debug!(
                                "ignoring unsolicited {}-header tip push ({}) from {} while syncing at height {}",
                                headers.len(),
                                hash256_to_hex(&prev),
                                peer_addr,
                                download_state.tip_height
                            );
                            continue;
                        } else {
                            log_warn!(
                                "header batch does not connect to known header {}; resetting",
                                hash256_to_hex(&prev)
                            );
                            download_state.reset(chainstate.as_ref(), &params)?;
                            peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                            addr_book.record_failure(peer_addr);
                            break;
                        }
                    }
                    consecutive_unsolicited_pushes = 0;
                    let touches_stalled_root = header_cursor.lock().ok().is_some_and(|cursor| {
                        if cursor.stalled_roots.is_empty() {
                            return false;
                        }
                        match &headers {
                            HeaderBatch::Full(full) => full.iter().any(|h| {
                                cursor.is_stalled_root(&h.hash())
                                    || cursor.is_stalled_root(&h.prev_block)
                            }),
                            HeaderBatch::Compact(compact) => compact.iter().any(|h| {
                                cursor.is_stalled_root(&h.block_hash())
                                    || cursor.is_stalled_root(&h.header.prev_block)
                            }),
                        }
                    });
                    if touches_stalled_root {
                        log_warn!(
                            "Header peer {peer_addr} served headers on recently stalled unfetchable branch; rotating peer"
                        );
                        download_state.reset(chainstate.as_ref(), &params)?;
                        peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                        addr_book.record_failure(peer_addr);
                        break;
                    }
                    let validate_start = Instant::now();
                    let val_res = run_blocking_inline(|| match &headers {
                        HeaderBatch::Full(full) => chainstate.validate_headers_batch_with_cache(
                            full,
                            &params.consensus,
                            &mut download_state.pending,
                            false, // skip PoW here; commit loop validates in parallel
                            &mut download_state.cache,
                        ),
                        HeaderBatch::Compact(compact) => {
                            download_state.cache = HeaderValidationCache::default();
                            chainstate.validate_compact_headers_batch(
                                compact,
                                &params.consensus,
                                &mut download_state.pending,
                            )
                        }
                    });
                    if download_state.reset_if_rewound(chainstate.as_ref(), &params)? {
                        break;
                    }
                    let validated = match val_res {
                        Ok(validated) => validated,
                        Err(err) => {
                            log_warn!("header validation failed: {err}");
                            download_state.reset(chainstate.as_ref(), &params)?;
                            let is_state_conflict = matches!(
                                err,
                                ChainStateError::MissingHeader
                                    | ChainStateError::InvalidHeader(
                                        "compact header conflicts with existing parent"
                                            | "compact header forks from active header chain"
                                    )
                            );
                            if is_compact_batch && !is_state_conflict {
                                peer_book.record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                            } else {
                                peer_book.record_failure(peer_addr);
                            }
                            addr_book.record_failure(peer_addr);
                            break;
                        }
                    };
                    header_metrics.record_validate(headers.len() as u64, validate_start.elapsed());
                    if let Some((hash, entry)) = validated.last() {
                        download_state.tip_hash = *hash;
                        download_state.tip_height = entry.height;
                    }
                    peer.bump_remote_height(download_state.tip_height);
                    addr_book.record_success(peer_addr, &peer);
                    probing = false;
                    consecutive_empty_while_behind = 0;
                    last_headers_at = Instant::now();
                    let is_full_batch = matches!(&headers, HeaderBatch::Full(_));
                    log_debug!("Received {} headers", headers.len());
                    let batch_to_send = match headers {
                        HeaderBatch::Full(full) => Some(HeaderBatch::Full(full)),
                        HeaderBatch::Compact(compact) => {
                            match download_state.stage_compact_batch(
                                compact,
                                &validated,
                                &params.consensus,
                            ) {
                                Ok(ready) => ready,
                                Err(err) => {
                                    log_warn!(
                                        "compact header buffering rejected peer {peer_addr}: {err}"
                                    );
                                    download_state.reset(chainstate.as_ref(), &params)?;
                                    peer_book
                                        .record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                                    addr_book.record_failure(peer_addr);
                                    break;
                                }
                            }
                        }
                    };
                    if let Some(HeaderBatch::Compact(ready)) = &batch_to_send {
                        // Provisional intervals never span source connections. Verify
                        // while the source is known. The writer independently verifies
                        // every interval again against its own committed prefix.
                        if let Some(first) = ready
                            .first()
                            .and_then(|h| download_state.pending.get(&h.block_hash()))
                        {
                            if let Err(err) = run_blocking_inline(|| {
                                chainstate.check_compact_source(
                                    ready,
                                    first.height,
                                    &params.consensus,
                                )
                            }) {
                                log_warn!(
                                    "Rejected compact header interval from {peer_addr}: {err}"
                                );
                                if matches!(err, ChainStateError::CompactSegmentMismatch) {
                                    peer_book
                                        .record_bad_chain(peer_addr, HEADER_BAD_CHAIN_BAN_SECS);
                                    addr_book.record_failure(peer_addr);
                                }
                                download_state.reset(chainstate.as_ref(), &params)?;
                                break;
                            }
                        }
                    }
                    if let Some(batch) = batch_to_send {
                        let downloaded = DownloadedHeaders {
                            generation: download_state.rewind_generation,
                            headers: batch,
                        };
                        if header_tx.send(downloaded).await.is_err() {
                            return Ok(());
                        }
                    }
                    download_state.prune_committed(committed_header_height);
                    // If we are still far below the latest checkpoint and stuck on a legacy
                    // <170021 peer (160 full headers/RTT + Equihash PoW), switch as soon as a
                    // v9.1.0+ `cmpheaders` peer (2,000 compact headers/RTT, 0 PoW) is known.
                    if is_full_batch
                        && !peer_supports_cmpheaders
                        && download_state.tip_height.saturating_add(2_000) < latest_checkpoint
                    {
                        legacy_batches = legacy_batches.saturating_add(1);
                        if legacy_batches >= 4
                            && addr_book.has_cmpheaders_peer(download_state.tip_height)
                        {
                            log_debug!(
                                "Switching off legacy header peer {peer_addr} (v{}) to probe cmpheaders v170021+ peer",
                                peer.remote_version()
                            );
                            break;
                        }
                    }
                }
                Ok(Err(err)) => {
                    if behind {
                        log_debug!("header request failed: {err}");
                    }
                    peer_book.record_failure(peer_addr);
                    addr_book.record_failure(peer_addr);
                    break;
                }
                Err(_) => {
                    if behind {
                        log_debug!("header request timed out");
                    }
                    peer_book.record_failure(peer_addr);
                    addr_book.record_failure(peer_addr);
                    timeout_failures = timeout_failures.saturating_add(1);
                    if behind && timeout_failures >= HEADER_TIMEOUT_RETRIES_BEHIND {
                        log_warn!("header peer timed out while behind; reconnecting");
                        break;
                    }
                    let stall_limit = HEADER_STALL_SECS_IDLE;
                    if timeout_failures >= HEADER_TIMEOUT_RETRIES_IDLE
                        && last_headers_at.elapsed() > Duration::from_secs(stall_limit)
                    {
                        log_warn!(
                            "header peer stalled ({} timeouts, last headers {:?} ago), reconnecting",
                            timeout_failures,
                            last_headers_at.elapsed()
                        );
                        break;
                    }
                    tokio::time::sleep(idle_sleep).await;
                    continue;
                }
            }
        }
        if download_state.has_provisional_compact() {
            download_state.reset(chainstate.as_ref(), &params)?;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_to_cached_seed(
    params: &ChainParams,
    seed_addrs: &Arc<Vec<SocketAddr>>,
    preferred_addrs: &[SocketAddr],
    target_peers: usize,
    start_height: i32,
    addr_book: Option<&AddrBook>,
    peer_book: Option<&HeaderPeerBook>,
    peer_ctx: &PeerContext,
    exclude_addr: Option<SocketAddr>,
) -> Result<Peer, String> {
    let is_allowed = |addr: SocketAddr| peer_book.map(|book| !book.is_banned(addr)).unwrap_or(true);
    let mut preferred_candidates = Vec::new();
    let mut seen = HashSet::new();
    for addr in preferred_addrs {
        if exclude_addr == Some(*addr) {
            continue;
        }
        if seen.insert(*addr) && is_allowed(*addr) {
            preferred_candidates.push(*addr);
        }
    }
    if !preferred_candidates.is_empty() {
        preferred_candidates.shuffle(&mut rand::thread_rng());
        let preferred_target = target_peers.min(preferred_candidates.len()).clamp(1, 3);
        let peers = connect_to_candidates(
            &preferred_candidates,
            params.message_start,
            start_height,
            preferred_target,
            addr_book,
            peer_ctx,
        )
        .await;
        if let Some(peer) = pick_sync_header_peer(peers, start_height) {
            return Ok(peer);
        }
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for addr in seed_addrs.iter() {
        if exclude_addr == Some(*addr) {
            continue;
        }
        if seen.insert(*addr) && is_allowed(*addr) {
            candidates.push(*addr);
        }
    }
    if let Some(addr_book) = addr_book {
        for addr in addr_book.sample_for_height(ADDR_BOOK_SAMPLE, start_height) {
            if exclude_addr == Some(addr) {
                continue;
            }
            if seen.insert(addr) && is_allowed(addr) {
                candidates.push(addr);
            }
        }
    }
    if candidates.is_empty() {
        if let Some(fallback) = exclude_addr.filter(|&addr| is_allowed(addr)) {
            candidates.push(fallback);
        }
    }
    if candidates.is_empty() {
        if let Some(proxy) = configured_p2p_proxy() {
            let onion_candidates =
                collect_onion_candidates(&HashSet::new(), target_peers.clamp(1, 4));
            if !onion_candidates.is_empty() {
                let mut onion_peers = Vec::new();
                for (host, port) in onion_candidates {
                    if let Ok((_addr, peer)) = connect_and_handshake_onion(
                        host.clone(),
                        port,
                        proxy,
                        params.message_start,
                        start_height,
                        peer_ctx.clone(),
                    )
                    .await
                    {
                        if let Some(onion_book) = global_onion_addr_book() {
                            onion_book.record_success(&host, port);
                        }
                        onion_peers.push(peer);
                        if onion_peers.len() >= target_peers.max(1) {
                            break;
                        }
                    } else if let Some(onion_book) = global_onion_addr_book() {
                        onion_book.record_failure(&host, port);
                    }
                }
                if let Some(best) = pick_sync_header_peer(onion_peers, start_height) {
                    return Ok(best);
                }
            }
        }
        return Err("no cached peer addresses available".to_string());
    }
    candidates.shuffle(&mut rand::thread_rng());
    let peers = connect_to_candidates(
        &candidates,
        params.message_start,
        start_height,
        target_peers,
        addr_book,
        peer_ctx,
    )
    .await;
    if let Some(peer) = pick_sync_header_peer(peers, start_height) {
        return Ok(peer);
    }
    // If all non-excluded peers failed (e.g., single-peer regtest), fall back to the previous peer.
    if let Some(fallback) = exclude_addr.filter(|&addr| is_allowed(addr)) {
        let fallback_peers = connect_to_candidates(
            &[fallback],
            params.message_start,
            start_height,
            1,
            addr_book,
            peer_ctx,
        )
        .await;
        if let Some(peer) = pick_sync_header_peer(fallback_peers, start_height) {
            return Ok(peer);
        }
    }
    Err("unable to connect to any cached seed".to_string())
}

async fn connect_to_candidates(
    candidates: &[SocketAddr],
    magic: [u8; 4],
    start_height: i32,
    target_peers: usize,
    addr_book: Option<&AddrBook>,
    peer_ctx: &PeerContext,
) -> Vec<Peer> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let probe_count = candidates.len();
    let target_peers = target_peers.max(1).min(probe_count);
    let attempt_target = probe_count.min(target_peers.saturating_mul(8).max(target_peers));
    let max_parallel = attempt_target.clamp(1, 16);
    let mut join_set = JoinSet::new();
    let mut next_index = 0usize;
    let mut peers = Vec::new();
    let mut failures = 0usize;
    let mut failures_logged = 0usize;
    const MAX_CONNECT_ERRORS_LOGGED: usize = 4;

    while next_index < attempt_target && join_set.len() < max_parallel {
        let addr = candidates[next_index];
        let peer_ctx = peer_ctx.clone();
        if let Some(addr_book) = addr_book {
            addr_book.record_attempt(addr);
        }
        join_set.spawn(async move {
            let result = connect_and_handshake(addr, magic, start_height, peer_ctx).await;
            (addr, result.map(|(_addr, peer)| peer))
        });
        next_index += 1;
    }

    while let Some(result) = join_set.join_next().await {
        match result {
            Ok((addr, Ok(peer))) => {
                if let Some(addr_book) = addr_book {
                    addr_book.record_success(addr, &peer);
                }
                peers.push(peer);
                if peers.len() >= target_peers {
                    join_set.abort_all();
                    break;
                }
            }
            Ok((addr, Err(err))) => {
                if p2p::is_globally_routable_ip(addr.ip()) {
                    if let Some(addr_book) = addr_book {
                        addr_book.record_failure(addr);
                    }
                }
                failures = failures.saturating_add(1);
                if failures_logged < MAX_CONNECT_ERRORS_LOGGED {
                    log_debug!("{err}");
                    failures_logged += 1;
                }
            }
            Err(err) => log_warn!("peer task failed: {err}"),
        }

        if next_index < attempt_target {
            let addr = candidates[next_index];
            let peer_ctx = peer_ctx.clone();
            if let Some(addr_book) = addr_book {
                addr_book.record_attempt(addr);
            }
            join_set.spawn(async move {
                let result = connect_and_handshake(addr, magic, start_height, peer_ctx).await;
                (addr, result.map(|(_addr, peer)| peer))
            });
            next_index += 1;
        }
    }

    if failures > failures_logged {
        log_debug!(
            "peer connect: {} additional failure(s) suppressed",
            failures - failures_logged
        );
    }

    peers
}

/// Ranking key for selecting the best header-sync peer.
///
/// Strongly prefers protocol >= 170021 (`cmpheaders`: 2,000 compact headers/RTT, 0 Equihash PoW
/// vs 160 full headers/RTT) among peers within 16 blocks of the highest observed tip, breaking
/// ties by highest height and then lowest handshake RTT.
const SYNC_PEER_MEDIAN_TOLERANCE: i32 = 16;
const HEADER_PEER_ROTATE_MIN_SECS: u64 = 20 * 60;
const HEADER_PEER_ROTATE_MAX_SECS: u64 = 40 * 60;

#[derive(Clone, Copy, Debug)]
struct SyncPeerCandidate {
    remote_version: i32,
    remote_height: i32,
    remote_services: u64,
}

/// Treat claimed `start_height` strictly as a minimum eligibility filter rather than a max-score
/// criterion so a peer advertising an inflated height cannot monopolize header or block sync slots.
fn select_sync_peer_index_with_rng<R: rand::Rng + ?Sized>(
    candidates: &[SyncPeerCandidate],
    local_height: i32,
    prefer_cmpheaders: bool,
    require_full_network: bool,
    rng: &mut R,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    let mut heights: Vec<i32> = candidates.iter().map(|c| c.remote_height).collect();
    heights.sort_unstable();
    // Lower median ensures an inflated claim in a 2-peer pool cannot exclude an honest peer.
    let median_height = heights[(heights.len() - 1) / 2];

    let min_eligible = local_height.max(median_height.saturating_sub(SYNC_PEER_MEDIAN_TOLERANCE));
    let mut eligible: Vec<usize> = (0..candidates.len())
        .filter(|&i| candidates[i].remote_height >= min_eligible)
        .collect();
    if eligible.is_empty() {
        let fallback_min = median_height.saturating_sub(SYNC_PEER_MEDIAN_TOLERANCE);
        eligible = (0..candidates.len())
            .filter(|&i| candidates[i].remote_height >= fallback_min)
            .collect();
    }
    if eligible.is_empty() {
        eligible = (0..candidates.len()).collect();
    }

    if require_full_network {
        let full: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&i| (candidates[i].remote_services & NODE_NETWORK) != 0)
            .collect();
        if !full.is_empty() {
            eligible = full;
        }
    }

    if prefer_cmpheaders {
        let cmp: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&i| {
                candidates[i].remote_version >= fluxd_consensus::constants::PROTOCOL_VERSION
            })
            .collect();
        if !cmp.is_empty() {
            eligible = cmp;
        }
    }

    let pick = rng.gen_range(0..eligible.len());
    Some(eligible[pick])
}

fn select_peer_index_randomized(
    peers: &[Peer],
    local_height: i32,
    prefer_cmpheaders: bool,
    require_full_network: bool,
) -> Option<usize> {
    let candidates: Vec<SyncPeerCandidate> = peers
        .iter()
        .map(|peer| SyncPeerCandidate {
            remote_version: peer.remote_version(),
            remote_height: peer.remote_height(),
            remote_services: peer.remote_services(),
        })
        .collect();
    let mut rng = rand::thread_rng();
    select_sync_peer_index_with_rng(
        &candidates,
        local_height,
        prefer_cmpheaders,
        require_full_network,
        &mut rng,
    )
}

fn pick_sync_header_peer(mut peers: Vec<Peer>, local_height: i32) -> Option<Peer> {
    let idx = select_peer_index_randomized(&peers, local_height, true, false)?;
    Some(peers.swap_remove(idx))
}
fn init_header_cursor<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
) -> Result<HeaderCursor, String> {
    let best = chainstate.best_header().map_err(|err| err.to_string())?;
    let (tip_hash, tip_height) = if let Some(tip) = best {
        (Some(tip.hash), Some(tip.height))
    } else {
        (Some(params.consensus.hash_genesis_block), Some(0))
    };
    Ok(HeaderCursor {
        tip_hash,
        tip_height,
        generation: 0,
        stalled_roots: HashMap::new(),
    })
}

fn build_download_locator<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    state: &HeaderDownloadState,
) -> Result<Vec<Hash256>, String> {
    if state.tip_hash != params.consensus.hash_genesis_block
        && !state.pending.contains_key(&state.tip_hash)
        && chainstate
            .header_entry(&state.tip_hash)
            .map_err(|err| err.to_string())?
            .is_none()
    {
        return build_locator(chainstate, &params.consensus.hash_genesis_block);
    }

    let mut locator = Vec::with_capacity(32);
    let mut hash = state.tip_hash;
    let mut height = state.tip_height;
    let mut step: i32 = 1;

    loop {
        locator.push(hash);
        if height <= 0 {
            break;
        }
        let target_height = height.saturating_sub(step).max(0);
        // Walk uncommitted in-memory pending headers linearly until we reach the DB-backed chain,
        // then jump directly in O(log H) using skip pointers.
        while height > target_height && state.pending.contains_key(&hash) {
            let entry = &state.pending[&hash];
            hash = entry.prev_hash;
            height = entry.height.saturating_sub(1);
        }
        if height > target_height {
            hash = chainstate
                .header_ancestor_hash(&hash, target_height)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing header entry while building locator".to_string())?;
            height = target_height;
        }
        if locator.len() >= 10 {
            step = step.saturating_mul(2);
        }
    }

    if locator.last() != Some(&params.consensus.hash_genesis_block) {
        locator.push(params.consensus.hash_genesis_block);
    }

    Ok(locator)
}

fn cap_header_gap<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    header_lead: i32,
    write_lock: &Mutex<()>,
    cursor: &Arc<Mutex<HeaderCursor>>,
) -> Result<(), String> {
    if header_lead <= 0 {
        return Ok(());
    }

    let best_header = match chainstate.best_header().map_err(|err| err.to_string())? {
        Some(tip) => tip,
        None => return Ok(()),
    };
    let best_block_height = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(-1);
    let gap = best_header.height.saturating_sub(best_block_height);
    if gap <= header_lead {
        return Ok(());
    }

    let target_height = best_block_height.saturating_add(header_lead).max(0);
    let target_hash = chainstate
        .header_ancestor_hash(&best_header.hash, target_height)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "missing header entry while capping header lead".to_string())?;
    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    chainstate
        .set_best_header(&target_hash)
        .map_err(|err| err.to_string())?;
    if let Ok(mut cursor) = cursor.lock() {
        cursor.tip_hash = Some(target_hash);
        cursor.tip_height = Some(target_height);
        cursor.generation = cursor.generation.saturating_add(1);
    }
    log_info!(
        "Capped header lead at height {} (gap {})",
        target_height,
        header_lead
    );

    Ok(())
}

fn headers_are_contiguous(headers: &[BlockHeader]) -> bool {
    headers
        .windows(2)
        .all(|pair| pair[1].prev_block == pair[0].hash())
}

fn commit_headers_batch<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    headers: &HeaderBatch,
    header_verify_workers: usize,
    header_metrics: &HeaderMetrics,
) -> Result<(), String> {
    if headers.is_empty() {
        return Ok(());
    }
    let commit_start = Instant::now();
    let mut batch = WriteBatch::new();
    let entries = match headers {
        HeaderBatch::Full(full) => {
            if header_verify_workers > 1 {
                let pow_start = Instant::now();
                prevalidate_pow_headers(chainstate, params, full, header_verify_workers)?;
                header_metrics.record_pow(full.len() as u64, pow_start.elapsed());
            }
            if header_verify_workers > 1 {
                chainstate
                    .insert_headers_batch_with_pow(full, &params.consensus, &mut batch, false)
                    .map_err(|err| err.to_string())?
            } else {
                chainstate
                    .insert_headers_batch(full, &params.consensus, &mut batch)
                    .map_err(|err| err.to_string())?
            }
        }
        HeaderBatch::Compact(compact) => chainstate
            .insert_compact_headers_batch(compact, &params.consensus, &mut batch)
            .map_err(|err| err.to_string())?,
    };
    chainstate
        .commit_batch(batch)
        .map_err(|err| err.to_string())?;
    header_metrics.record_commit(headers.len() as u64, commit_start.elapsed());
    log_debug!("Committed {} headers", headers.len());
    if let Some((_, last_entry)) = entries.last() {
        if let Ok(Some(best)) = chainstate.best_header() {
            if last_entry.height > best.height {
                let last_hash = headers.last_hash();
                let work_cmp = match last_entry.chainwork.cmp(&best.chainwork) {
                    Ordering::Greater => "gt",
                    Ordering::Equal => "eq",
                    Ordering::Less => "lt",
                };
                log_warn!(
                    "header chainwork behind: last {} {} bits {:#x} work {} ({}) best {} {} work {}",
                    last_entry.height,
                    last_hash
                        .as_ref()
                        .map(hash256_to_hex)
                        .unwrap_or_else(|| "-".to_string()),
                    last_entry.bits,
                    bytes_to_hex(&last_entry.chainwork),
                    work_cmp,
                    best.height,
                    hash256_to_hex(&best.hash),
                    bytes_to_hex(&best.chainwork)
                );
            }
        }
    }
    Ok(())
}

fn prevalidate_pow_headers<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    headers: &[BlockHeader],
    workers: usize,
) -> Result<(), String> {
    if headers.is_empty() {
        return Ok(());
    }

    let mut pending_heights: HashMap<Hash256, i32> = HashMap::new();
    let mut jobs: Vec<(&BlockHeader, i32)> = Vec::new();

    for header in headers {
        let hash = header.hash();
        if let Some(entry) = chainstate
            .header_entry(&hash)
            .map_err(|err| err.to_string())?
        {
            if !entry.is_compact_header() || entry.has_block() {
                pending_heights.insert(hash, entry.height);
                continue;
            }
        }

        let height =
            if header.prev_block == [0u8; 32] && hash == params.consensus.hash_genesis_block {
                0
            } else {
                let prev_height = if let Some(height) = pending_heights.get(&header.prev_block) {
                    *height
                } else if let Some(entry) = chainstate
                    .header_entry(&header.prev_block)
                    .map_err(|err| err.to_string())?
                {
                    entry.height
                } else {
                    return Err("missing header entry while prevalidating pow".to_string());
                };
                prev_height + 1
            };

        pending_heights.insert(hash, height);
        if !header.is_pon() {
            jobs.push((header, height));
        }
    }

    if jobs.is_empty() {
        return Ok(());
    }

    if workers <= 1 {
        for (header, height) in jobs {
            pow_validation::validate_pow_header(header, height, &params.consensus)
                .map_err(|err| err.to_string())?;
        }
        return Ok(());
    }

    let threads = workers.min(jobs.len());
    let next = AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let error: Mutex<Option<String>> = Mutex::new(None);

    thread::scope(|scope| {
        for _ in 0..threads {
            let error = &error;
            let failed = &failed;
            let next = &next;
            let jobs = &jobs;
            scope.spawn(move || loop {
                if failed.load(AtomicOrdering::Relaxed) {
                    break;
                }
                let index = next.fetch_add(1, AtomicOrdering::Relaxed);
                if index >= jobs.len() {
                    break;
                }
                let (header, height) = jobs[index];
                if let Err(err) =
                    pow_validation::validate_pow_header(header, height, &params.consensus)
                {
                    if let Ok(mut guard) = error.lock() {
                        if guard.is_none() {
                            *guard = Some(err.to_string());
                        }
                    }
                    failed.store(true, AtomicOrdering::Release);
                    break;
                }
            });
        }
    });

    if let Ok(guard) = error.lock() {
        if let Some(err) = guard.clone() {
            return Err(format!("pow prevalidation failed: {err}"));
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn header_commit_loop<S: KeyValueStore + Send + Sync + 'static>(
    mut header_rx: mpsc::Receiver<DownloadedHeaders>,
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    write_lock: Arc<Mutex<()>>,
    header_lead: i32,
    header_verify_workers: usize,
    header_cursor: Arc<Mutex<HeaderCursor>>,
    header_metrics: Arc<HeaderMetrics>,
    header_notify: Arc<Notify>,
) -> Result<(), String> {
    const MAX_PENDING_HEADER_BATCHES: usize = 64;
    const MAX_COALESCED_HEADER_BATCHES: usize = 8;
    let mut pending: HashMap<Hash256, HeaderBatch> = HashMap::new();
    let mut lookahead: Option<DownloadedHeaders> = None;
    let mut pending_generation = chainstate.header_rewind_generation();
    loop {
        let DownloadedHeaders {
            generation,
            mut headers,
        } = match lookahead.take() {
            Some(batch) => batch,
            None => match header_rx.recv().await {
                Some(batch) => batch,
                None => break,
            },
        };
        if generation != pending_generation {
            pending.clear();
            pending_generation = generation;
        }
        if generation != chainstate.header_rewind_generation() || headers.is_empty() {
            continue;
        }
        // Coalesce contiguous queued header batches (up to 8x = 16,000 compact headers or
        // 1,280 full headers) into a single WriteBatch and parallel PoW sweep.
        let mut coalesced = 1usize;
        while coalesced < MAX_COALESCED_HEADER_BATCHES {
            let Ok(next) = header_rx.try_recv() else {
                break;
            };
            if next.generation != generation {
                lookahead = Some(next);
                break;
            }
            if next.headers.is_empty() {
                continue;
            }
            match headers.try_extend(next.headers) {
                Ok(()) => coalesced = coalesced.saturating_add(1),
                Err(non_contiguous) => {
                    lookahead = Some(DownloadedHeaders {
                        generation,
                        headers: non_contiguous,
                    });
                    break;
                }
            }
        }
        let commit_res = run_blocking_inline(|| {
            queue_or_commit_headers(
                chainstate.as_ref(),
                params.as_ref(),
                &write_lock,
                &mut pending,
                generation,
                MAX_PENDING_HEADER_BATCHES,
                header_lead,
                header_verify_workers,
                &header_metrics,
                headers,
            )
        });
        if let Err(err) = commit_res {
            if err.contains("write lock poisoned") {
                return Err(err);
            }
            log_warn!("header commit rejected peer batch (continuing): {err}");
            pending.clear();
            lookahead = None;
            refresh_header_cursor(chainstate.as_ref(), &header_cursor)?;
            chainstate.invalidate_header_downloads();
            header_notify.notify_waiters();
            continue;
        }
        let drain_res = run_blocking_inline(|| {
            drain_ready_header_batches(
                chainstate.as_ref(),
                params.as_ref(),
                &write_lock,
                &mut pending,
                generation,
                header_lead,
                header_verify_workers,
                &header_metrics,
            )
        });
        if let Err(err) = drain_res {
            if err.contains("write lock poisoned") {
                return Err(err);
            }
            log_warn!("header drain rejected peer batch (continuing): {err}");
            pending.clear();
            lookahead = None;
            refresh_header_cursor(chainstate.as_ref(), &header_cursor)?;
            chainstate.invalidate_header_downloads();
            header_notify.notify_waiters();
        }
        if let Err(err) = refresh_header_cursor(chainstate.as_ref(), &header_cursor) {
            log_warn!("header cursor refresh failed (continuing): {err}");
        }
        header_notify.notify_waiters();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn queue_or_commit_headers<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    write_lock: &Mutex<()>,
    pending: &mut HashMap<Hash256, HeaderBatch>,
    generation: u64,
    max_pending_batches: usize,
    header_lead: i32,
    header_verify_workers: usize,
    header_metrics: &HeaderMetrics,
    headers: HeaderBatch,
) -> Result<(), String> {
    if headers.is_empty() {
        return Ok(());
    }
    let prev = headers.first_prev_block().unwrap_or([0u8; 32]);
    let prev_exists = if prev == params.consensus.hash_genesis_block {
        true
    } else {
        chainstate
            .header_entry(&prev)
            .map_err(|err| err.to_string())?
            .is_some()
    };
    if !prev_exists {
        if pending.len() >= max_pending_batches {
            log_debug!("header batch dropped (pending orphan queue full)");
            return Ok(());
        }
        if pending.is_empty() {
            log_debug!("header batch queued (prev missing)");
        }
        pending.entry(prev).or_insert(headers);
        return Ok(());
    }

    let (commit_headers, remainder) =
        split_headers_by_lead(chainstate, params, header_lead, prev, headers)?;
    if commit_headers.is_empty() {
        log_debug!("header lead clamp: nothing committed");
        if let Some(queued) = remainder {
            pending.entry(prev).or_insert(queued);
        }
        return Ok(());
    }

    let _guard = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    if generation != chainstate.header_rewind_generation() {
        return Ok(());
    }
    commit_headers_batch(
        chainstate,
        params,
        &commit_headers,
        header_verify_workers,
        header_metrics,
    )?;
    if let Some(queued) = remainder {
        if let Some(last_hash) = commit_headers.last_hash() {
            pending.entry(last_hash).or_insert(queued);
        }
    }
    Ok(())
}

fn drain_ready_header_batches<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    write_lock: &Mutex<()>,
    pending: &mut HashMap<Hash256, HeaderBatch>,
    generation: u64,
    header_lead: i32,
    header_verify_workers: usize,
    header_metrics: &HeaderMetrics,
) -> Result<(), String> {
    loop {
        let ready: Vec<Hash256> = pending
            .keys()
            .filter_map(|prev| {
                let exists = if *prev == params.consensus.hash_genesis_block {
                    true
                } else {
                    chainstate.header_entry(prev).ok().flatten().is_some()
                };
                if exists {
                    Some(*prev)
                } else {
                    None
                }
            })
            .collect();
        if ready.is_empty() {
            break;
        }
        let mut did_commit = false;
        for prev in ready {
            if let Some(headers) = pending.remove(&prev) {
                let (commit_headers, remainder) =
                    split_headers_by_lead(chainstate, params, header_lead, prev, headers)?;
                if commit_headers.is_empty() {
                    if let Some(queued) = remainder {
                        pending.entry(prev).or_insert(queued);
                    }
                    continue;
                }
                let _guard = write_lock
                    .lock()
                    .map_err(|_| "write lock poisoned".to_string())?;
                if generation != chainstate.header_rewind_generation() {
                    return Ok(());
                }
                commit_headers_batch(
                    chainstate,
                    params,
                    &commit_headers,
                    header_verify_workers,
                    header_metrics,
                )?;
                if let Some(queued) = remainder {
                    if let Some(last_hash) = commit_headers.last_hash() {
                        pending.entry(last_hash).or_insert(queued);
                    }
                }
                did_commit = true;
            }
        }
        if !did_commit {
            break;
        }
    }
    Ok(())
}

fn split_headers_by_lead<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    header_lead: i32,
    prev_hash: Hash256,
    headers: HeaderBatch,
) -> Result<(HeaderBatch, Option<HeaderBatch>), String> {
    if headers.is_empty() {
        return Ok((headers, None));
    }
    if header_lead <= 0 {
        return Ok((headers, None));
    }
    // Never slice a checkpoint-anchored compact PoW segment mid-way before its checkpoint.
    if matches!(&headers, HeaderBatch::Compact(v) if v.iter().any(|h| !h.header.is_pon())) {
        return Ok((headers, None));
    }

    let best_block_height = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(-1);
    let max_height = best_block_height.saturating_add(header_lead);
    let prev_height = if prev_hash == params.consensus.hash_genesis_block {
        -1
    } else {
        chainstate
            .header_entry(&prev_hash)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing header entry while trimming headers".to_string())?
            .height
    };
    let allowed = max_height.saturating_sub(prev_height);
    if allowed <= 0 {
        let empty = headers.empty_like();
        return Ok((empty, Some(headers)));
    }
    let allowed = allowed as usize;
    if allowed >= headers.len() {
        return Ok((headers, None));
    }
    let (head, remainder) = headers.split_off_at(allowed);
    Ok((head, Some(remainder)))
}

fn refresh_header_cursor<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    cursor: &Arc<Mutex<HeaderCursor>>,
) -> Result<(), String> {
    let best = match chainstate.best_header().map_err(|err| err.to_string())? {
        Some(tip) => tip,
        None => return Ok(()),
    };
    let mut cursor = match cursor.lock() {
        Ok(cursor) => cursor,
        Err(_) => return Ok(()),
    };
    if cursor.tip_hash == Some(best.hash) && cursor.tip_height == Some(best.height) {
        return Ok(());
    }
    let cursor_height = cursor.tip_height.unwrap_or(i32::MIN);
    if cursor_height > best.height {
        return Ok(());
    }
    cursor.tip_hash = Some(best.hash);
    cursor.tip_height = Some(best.height);
    cursor.generation = cursor.generation.saturating_add(1);
    log_debug!("Header tip advanced to {}", best.height);
    Ok(())
}

fn recover_stalled_header_tip<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    write_lock: &Mutex<()>,
    header_cursor: &Arc<Mutex<HeaderCursor>>,
    header_notify: &Notify,
    stalled_root: Hash256,
    gap: i32,
) -> Result<bool, String> {
    let writer = write_lock
        .lock()
        .map_err(|_| "write lock poisoned".to_string())?;
    if chainstate
        .reorg_fallback()
        .map_err(|err| err.to_string())?
        .is_some()
    {
        // Activation owns both tips while a fork trial is pending.
        return Ok(false);
    }
    let Some(best_header) = chainstate.best_header().map_err(|err| err.to_string())? else {
        return Ok(false);
    };
    let best_block = chainstate.best_block().map_err(|err| err.to_string())?;
    let latest_checkpoint = ChainState::<S>::latest_checkpoint_height(&params.consensus);
    let pon_active_at_header = params.consensus.pon_blocks_active(best_header.height);
    let best_header_descends_from_best_block = match best_block.as_ref() {
        Some(bb) => {
            best_header.height >= bb.height
                && chainstate
                    .header_ancestor_hash(&best_header.hash, bb.height)
                    .map_err(|err| err.to_string())?
                    == Some(bb.hash)
        }
        None => {
            best_header.height >= 0
                && chainstate
                    .header_ancestor_hash(&best_header.hash, 0)
                    .map_err(|err| err.to_string())?
                    == Some(params.consensus.hash_genesis_block)
        }
    };
    let best_is_checkpoint_anchored = chainstate
        .is_checkpoint_ancestor(&best_header.hash, best_header.height, &params.consensus)
        .map_err(|err| err.to_string())?;
    let stalled_is_blockless_compact = chainstate
        .header_entry(&stalled_root)
        .map_err(|err| err.to_string())?
        .is_some_and(|e| e.is_compact_header() && !e.has_block());
    let stalled_is_unanchored_compact = best_header.height < latest_checkpoint
        && !best_is_checkpoint_anchored
        && stalled_is_blockless_compact;

    // Only permanently mark `STATUS_FAILED` for unanchored pre-checkpoint compact entries.
    // Honest competing full-header branches use rewind + cooldown instead of permanent failure so
    // transient Tor latency or slow block peers cannot brick an active reorg branch.
    let should_mark_failed = stalled_is_unanchored_compact;
    let should_purge_blockless_compact = stalled_is_blockless_compact && !should_mark_failed;
    let should_rewind = !best_header_descends_from_best_block
        || stalled_is_blockless_compact
        || (pon_active_at_header && best_header.height >= latest_checkpoint);
    if !should_rewind {
        return Ok(false);
    }

    let (rewind_hash, rewind_height) = match best_block.as_ref() {
        Some(bb) => (bb.hash, bb.height),
        None => {
            if chainstate
                .header_entry(&params.consensus.hash_genesis_block)
                .map_err(|err| err.to_string())?
                .is_none()
            {
                return Ok(false);
            }
            (params.consensus.hash_genesis_block, 0)
        }
    };
    if best_header.hash == rewind_hash {
        return Ok(false);
    }

    let is_hardcoded_cp = |h: &Hash256| {
        *h == params.consensus.hash_genesis_block
            || params.consensus.checkpoints.iter().any(|cp| cp.hash == *h)
    };

    let mut purged_compact = 0usize;
    let rewind_res: Result<(), String> = {
        if should_mark_failed && best_block.is_some() {
            let mut fail_batch = WriteBatch::new();
            if !is_hardcoded_cp(&stalled_root)
                && chainstate
                    .header_entry(&stalled_root)
                    .map_err(|err| err.to_string())?
                    .is_some()
            {
                chainstate
                    .mark_header_failed(&mut fail_batch, &stalled_root)
                    .map_err(|err| err.to_string())?;
            }
            if best_header.hash != stalled_root && !is_hardcoded_cp(&best_header.hash) {
                chainstate
                    .mark_header_failed(&mut fail_batch, &best_header.hash)
                    .map_err(|err| err.to_string())?;
            }
            chainstate
                .commit_reorg_header(fail_batch, &rewind_hash)
                .map_err(|err| err.to_string())
        } else if should_purge_blockless_compact {
            purged_compact = chainstate
                .purge_blockless_compact_chain_and_rewind(&best_header.hash, &rewind_hash)
                .map_err(|err| err.to_string())?;
            Ok(())
        } else {
            chainstate
                .set_best_header(&rewind_hash)
                .map_err(|err| err.to_string())
        }
    };

    drop(writer);
    if let Err(err) = rewind_res {
        log_warn!("failed to rewind stalled header tip: {err}");
        return Ok(false);
    }

    if let Ok(mut cursor) = header_cursor.lock() {
        cursor.tip_hash = Some(rewind_hash);
        cursor.tip_height = Some(rewind_height);
        cursor.generation = cursor.generation.saturating_add(1);
        cursor.record_stalled_root(stalled_root);
    }
    header_notify.notify_waiters();
    log_warn!(
        "Block fetch stalled across fresh peers on branch root {} (gap {}, marked_failed={}, purged_compact={}); rewound header tip to {} ({})",
        hash256_to_hex(&stalled_root),
        gap,
        should_mark_failed,
        purged_compact,
        rewind_height,
        hash256_to_hex(&rewind_hash),
    );
    Ok(true)
}

#[allow(unreachable_code)]
#[allow(clippy::too_many_arguments)]
async fn sync_chain<S: KeyValueStore + IbdBatchControl + 'static>(
    block_peer: &mut Peer,
    block_peers: &mut Vec<Peer>,
    block_peers_target: usize,
    chainstate: Arc<ChainState<S>>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    policy: Arc<mempool::MempoolPolicy>,
    fee_estimator: Arc<Mutex<fee_estimator::FeeEstimator>>,
    metrics: Arc<SyncMetrics>,
    params: Arc<ChainParams>,
    addr_book: Arc<AddrBook>,
    peer_ctx: &PeerContext,
    peer_book: Option<&HeaderPeerBook>,
    flags: &ValidationFlags,
    verify_settings: &VerifySettings,
    connect_metrics: Arc<ConnectMetrics>,
    write_lock: Arc<Mutex<()>>,
    header_cursor: Arc<Mutex<HeaderCursor>>,
    header_notify: Arc<Notify>,
    header_lead: i32,
    getdata_batch: usize,
    inflight_per_peer: usize,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    struct InFlightConnect {
        hashes: HashSet<Hash256>,
        handle: tokio::task::JoinHandle<Result<(), String>>,
    }

    let idle_sleep = Duration::from_secs(IDLE_SLEEP_SECS);
    let verify_pool = Arc::new(VerifyPool::new(*verify_settings));
    let mut in_flight_connect: Option<InFlightConnect> = None;
    let mut last_progress_height = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|tip| tip.height)
        .unwrap_or(-1);
    let mut last_progress_at = Instant::now();
    let mut consecutive_stalls = 0u32;
    let mut last_peer_refill_at = Instant::now() - Duration::from_secs(BLOCK_PEER_REFILL_SECS);
    let mut trimmed_at_startup = false;
    if let Ok((startup_gap, _)) = header_gap(chainstate.as_ref()) {
        if startup_gap <= 10 {
            let (utxos, headers, fn_keys) = chainstate.trim_caches_post_ibd();
            trim_process_memory();
            trimmed_at_startup = true;
            log_debug!(
                "Startup steady-state cache cap applied (gap {}; trimmed {} UTXO / {} header / {} FluxNode entries)",
                startup_gap,
                utxos,
                headers,
                fn_keys
            );
        }
    }
    let mut ibd_memory_dirty = !trimmed_at_startup;
    let mut quiet_tip = sync_pacing::QuietTip::default();
    let recovery = Arc::new(reorg::Settings {
        policy,
        shutdown: shutdown.clone(),
    });
    loop {
        if *shutdown.borrow() {
            log_info!("Shutdown requested; stopping sync loop.");
            break;
        }
        if in_flight_connect
            .as_ref()
            .is_some_and(|job| job.handle.is_finished())
        {
            if let Some(in_flight) = in_flight_connect.take() {
                match in_flight.handle.await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if !is_transient_block_error(&err) {
                            return Err(err);
                        }
                        log_debug!("block connect failed (transient): {err}");
                    }
                    Err(err) => return Err(format!("block connect task failed: {err}")),
                }
            }
        }
        if in_flight_connect.is_none() {
            run_blocking_inline(|| {
                cap_header_gap(
                    chainstate.as_ref(),
                    header_lead,
                    write_lock.as_ref(),
                    &header_cursor,
                )
            })?;
        }
        let best_block_height = chainstate
            .best_block()
            .map_err(|err| err.to_string())?
            .map(|tip| tip.height)
            .unwrap_or(-1);
        if best_block_height > last_progress_height {
            last_progress_height = best_block_height;
            last_progress_at = Instant::now();
            consecutive_stalls = 0;
        }
        let (gap, best_header_height) = header_gap(chainstate.as_ref())?;
        let should_trim = quiet_tip.ready(
            best_block_height,
            gap != 0 || in_flight_connect.is_some(),
            Instant::now(),
        );
        if gap > 100 {
            if !ibd_memory_dirty {
                chainstate.restore_ibd_cache_capacities();
                ibd_memory_dirty = true;
            }
        } else if gap == 0 {
            // While synced at tip waiting for the next 30s PoN block, idle wait time must
            // not trip the block-download stall timer the instant the next header arrives.
            last_progress_at = Instant::now();
            consecutive_stalls = 0;
            if ibd_memory_dirty && should_trim {
                ibd_memory_dirty = false;
                let rss_before = stats::process_rss_bytes();
                let (utxos, headers, fn_keys) = chainstate.trim_caches_post_ibd();
                trim_process_memory();
                let rss_after = stats::process_rss_bytes();
                log_info!(
                    "Post-IBD memory trim: evicted {} UTXO / {} header / {} FluxNode cache entries (RSS {:.1} MiB -> {:.1} MiB)",
                    utxos,
                    headers,
                    fn_keys,
                    rss_before.unwrap_or(0) as f64 / (1024.0 * 1024.0),
                    rss_after.unwrap_or(0) as f64 / (1024.0 * 1024.0),
                );
            }
        }

        if peer_ctx.registry.take_disconnect_request(block_peer.addr()) {
            let addr = block_peer.addr();
            log_info!("Disconnect requested for block peer {addr}; reconnecting");
            match connect_to_peer(
                params.as_ref(),
                best_block_height,
                best_header_height,
                addr_book.as_ref(),
                peer_ctx,
                peer_book,
            )
            .await
            {
                Ok(new_peer) => {
                    *block_peer = new_peer;
                }
                Err(err) => {
                    log_warn!("disconnect reconnect failed for block peer {addr}: {err}");
                }
            }
        }

        let mut disconnected_block_peers: Vec<SocketAddr> = Vec::new();
        block_peers.retain(|peer| {
            let addr = peer.addr();
            if peer_ctx.registry.take_disconnect_request(addr) {
                disconnected_block_peers.push(addr);
                false
            } else {
                true
            }
        });
        if !disconnected_block_peers.is_empty() {
            log_info!(
                "Disconnect requested for {} additional block peer(s)",
                disconnected_block_peers.len()
            );
            last_peer_refill_at = Instant::now() - Duration::from_secs(BLOCK_PEER_REFILL_SECS);
        }

        if block_peers_target > 0
            && block_peers.len() < block_peers_target
            && last_peer_refill_at.elapsed() > Duration::from_secs(BLOCK_PEER_REFILL_SECS)
        {
            let needed = block_peers_target.saturating_sub(block_peers.len());
            let start_height = best_block_height;
            let mut existing: HashSet<SocketAddr> =
                block_peers.iter().map(|peer| peer.addr()).collect();
            existing.insert(block_peer.addr());
            match connect_to_peers(
                params.as_ref(),
                needed,
                start_height,
                best_header_height,
                Some(addr_book.as_ref()),
                peer_ctx,
                peer_book,
            )
            .await
            {
                Ok(mut new_peers) => {
                    new_peers.retain(|peer| existing.insert(peer.addr()));
                    if !new_peers.is_empty() {
                        log_info!("Connected {} additional block peer(s)", new_peers.len());
                        block_peers.extend(new_peers);
                    }
                }
                Err(err) => {
                    log_warn!("refill block peers failed: {err}");
                }
            }
            last_peer_refill_at = Instant::now();
        }
        let max_fetch = max_fetch_blocks(
            block_peers.len().saturating_add(1),
            getdata_batch,
            inflight_per_peer,
        );
        // Walk forward past in-flight and already-buffered competing-fork blocks so deep
        // forks cannot stall when more than `max_fetch` blocks are buffered on disk.
        let missing = if let Some(job) = &in_flight_connect {
            collect_missing_blocks_filtered(chainstate.as_ref(), max_fetch, false, |hash, _| {
                Ok(!job.hashes.contains(hash)
                    && !chainstate
                        .has_unconnected_block(hash)
                        .map_err(|err| err.to_string())?)
            })?
            .ok_or("unexpected deferred download scan")?
        } else if let Some(missing) =
            collect_missing_blocks_filtered(chainstate.as_ref(), max_fetch, true, |_, _| Ok(true))?
        {
            missing
        } else {
            let missing = reorg::recover(
                &chainstate,
                &write_lock,
                &mempool,
                &fee_estimator,
                &params,
                flags,
                &recovery,
                max_fetch,
            )
            .await?;
            if *shutdown.borrow() {
                break;
            }
            missing
        };
        if !missing.is_empty() {
            if gap > 0 && last_progress_at.elapsed() > Duration::from_secs(BLOCK_STALL_SECS) {
                consecutive_stalls = consecutive_stalls.saturating_add(1);
                if consecutive_stalls >= 2
                    && run_blocking_inline(|| {
                        recover_stalled_header_tip(
                            chainstate.as_ref(),
                            params.as_ref(),
                            write_lock.as_ref(),
                            &header_cursor,
                            header_notify.as_ref(),
                            missing[0],
                            gap,
                        )
                    })?
                {
                    consecutive_stalls = 0;
                    last_progress_at = Instant::now();
                    continue;
                }
                log_warn!(
                    "no block progress for {}s; reconnecting block peers",
                    last_progress_at.elapsed().as_secs()
                );
                let best_header_height = chainstate
                    .best_header()
                    .map_err(|err| err.to_string())?
                    .map(|tip| tip.height)
                    .unwrap_or(best_block_height);
                let start_height = best_block_height;
                match connect_to_peer(
                    params.as_ref(),
                    start_height,
                    best_header_height,
                    addr_book.as_ref(),
                    peer_ctx,
                    peer_book,
                )
                .await
                {
                    Ok(new_peer) => {
                        *block_peer = new_peer;
                    }
                    Err(err) => {
                        log_warn!("reconnect block peer failed: {err}");
                    }
                }
                if block_peers_target > 0 {
                    match connect_to_peers(
                        params.as_ref(),
                        block_peers_target,
                        start_height,
                        best_header_height,
                        Some(addr_book.as_ref()),
                        peer_ctx,
                        peer_book,
                    )
                    .await
                    {
                        Ok(new_peers) => {
                            *block_peers = new_peers;
                        }
                        Err(err) => {
                            log_warn!("reconnect block peers failed: {err}");
                        }
                    }
                }
                last_progress_at = Instant::now();
            }
            // At tip on a protocol 170021+ peer, request BIP 152 compact blocks first and
            // reconstruct directly from mempool (with getblocktxn diff fallback), falling back
            // transparently to full block download if anything fails.
            let try_compact = missing.len() <= 2
                && gap <= 2
                && block_peer.remote_version() >= fluxd_consensus::constants::PROTOCOL_VERSION;
            let compact_received = if try_compact {
                let compact_future = fetch_tip_blocks_compact(
                    block_peer,
                    &missing,
                    mempool.as_ref(),
                    Some((addr_book.as_ref(), params.default_port)),
                    Arc::clone(&metrics),
                );
                let compact_res = tokio::select! {
                    _ = shutdown.changed() => {
                        log_info!("Shutdown requested; aborting compact block fetch.");
                        break;
                    }
                    result = compact_future => result,
                };
                match compact_res {
                    Ok(received) => Some(received),
                    Err(err) => {
                        log_debug!("compact tip fetch fell back to full block download: {err}");
                        None
                    }
                }
            } else {
                None
            };
            let download_result = if let Some(received) = compact_received {
                Ok(received)
            } else {
                let download_future = download_blocks(
                    block_peer,
                    block_peers,
                    peer_book,
                    Some((Arc::clone(&addr_book), params.default_port)),
                    Arc::clone(&metrics),
                    &missing,
                    getdata_batch,
                    inflight_per_peer,
                );
                tokio::select! {
                    _ = shutdown.changed() => {
                        log_info!("Shutdown requested; aborting block fetch.");
                        break;
                    }
                    result = download_future => result,
                }
            };

            // Before committing the newly downloaded batch (or handling download failure),
            // finish any previous overlapping connect batch so heights commit in strict order.
            let mut connect_err: Option<String> = None;
            if let Some(in_flight) = in_flight_connect.take() {
                match in_flight.handle.await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => connect_err = Some(err),
                    Err(err) => return Err(format!("block connect task failed: {err}")),
                }
            }
            if let Some(err) = connect_err {
                if !is_transient_block_error(&err) {
                    return Err(err);
                }
                log_debug!("overlapping block connect failed: {err}");
            }

            let fetch_result: Result<(), String> = match download_result {
                Ok(received) => {
                    let in_flight_hashes: HashSet<Hash256> = missing.iter().copied().collect();
                    let handle = spawn_connect_batch(
                        Arc::clone(&chainstate),
                        Arc::clone(&mempool),
                        Arc::clone(&fee_estimator),
                        Arc::clone(&metrics),
                        Arc::clone(&params),
                        flags.clone(),
                        *verify_settings,
                        Arc::clone(&verify_pool),
                        Arc::clone(&connect_metrics),
                        Arc::clone(&write_lock),
                        Arc::clone(&recovery),
                        missing,
                        received,
                    );
                    if i64::from(gap) > (max_fetch as i64) {
                        // During IBD, immediately overlap downloading the next batch while this
                        // batch verifies and connects on background threads.
                        in_flight_connect = Some(InFlightConnect {
                            hashes: in_flight_hashes,
                            handle,
                        });
                        Ok(())
                    } else {
                        // Near tip, await completion immediately for minimal latency.
                        match handle.await {
                            Ok(result) => result,
                            Err(err) => Err(format!("block connect task failed: {err}")),
                        }
                    }
                }
                Err(err) => Err(err),
            };
            if let Err(err) = fetch_result {
                if is_transient_block_error(&err) {
                    log_debug!("block fetch failed: {err}");
                    let best_header_height = chainstate
                        .best_header()
                        .map_err(|err| err.to_string())?
                        .map(|tip| tip.height)
                        .unwrap_or(best_block_height);
                    let start_height = best_block_height;
                    match connect_to_peer(
                        params.as_ref(),
                        start_height,
                        best_header_height,
                        addr_book.as_ref(),
                        peer_ctx,
                        peer_book,
                    )
                    .await
                    {
                        Ok(new_peer) => {
                            *block_peer = new_peer;
                        }
                        Err(err) => {
                            log_warn!("reconnect block peer failed: {err}");
                        }
                    }
                    if block_peers_target > 0 {
                        match connect_to_peers(
                            params.as_ref(),
                            block_peers_target,
                            start_height,
                            best_header_height,
                            Some(addr_book.as_ref()),
                            peer_ctx,
                            peer_book,
                        )
                        .await
                        {
                            Ok(new_peers) => {
                                *block_peers = new_peers;
                            }
                            Err(err) => {
                                log_warn!("reconnect block peers failed: {err}");
                            }
                        }
                    }
                    last_progress_at = Instant::now();
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(idle_sleep) => {}
                    }
                    continue;
                }
                return Err(err);
            }
        } else if let Some(in_flight) = in_flight_connect.take() {
            match in_flight.handle.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if !is_transient_block_error(&err) {
                        return Err(err);
                    }
                    log_debug!("in-flight block connect failed: {err}");
                }
                Err(err) => return Err(format!("block connect task failed: {err}")),
            }
        } else {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = header_notify.notified() => {}
                _ = tokio::time::sleep(idle_sleep) => {}
            }
        }
    }

    if let Some(in_flight) = in_flight_connect {
        in_flight
            .handle
            .await
            .map_err(|err| format!("block connect task failed on shutdown: {err}"))??;
    }
    Ok(())
}

fn is_transient_block_error(err: &str) -> bool {
    let err = err.to_lowercase();
    [
        "peer",
        "stalled",
        "timeout",
        "timed out",
        "notfound",
        "reject",
        "connection",
        "broken pipe",
        "reset by peer",
        "invalid magic",
        "invalid block",
        "payload",
        "eof",
    ]
    .iter()
    .any(|marker| err.contains(marker))
}

fn block_peer_ban_secs(err: &str) -> Option<u64> {
    let err = err.to_lowercase();
    if err.contains("notfound") {
        // Honest peers legitimately reply `notfound` for pruned or competing-fork blocks;
        // do not ban them so an attacker cannot trigger self-banning via forged headers.
        return None;
    }
    if err.contains("reject")
        || err.contains("invalid block")
        || err.contains("invalid magic")
        || err.contains("payload")
    {
        return Some(BLOCK_PEER_BAN_SECS_PROTOCOL);
    }
    if err.contains("stalled") || err.contains("timeout") || err.contains("timed out") {
        return Some(BLOCK_PEER_BAN_SECS_TIMEOUT);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn spawn_status_logger<S: KeyValueStore + Send + Sync + 'static>(
    chainstate: Arc<ChainState<S>>,
    store: Arc<Store>,
    sync_metrics: Arc<SyncMetrics>,
    header_metrics: Arc<HeaderMetrics>,
    validation_metrics: Arc<ValidationMetrics>,
    connect_metrics: Arc<ConnectMetrics>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_metrics: Arc<stats::MempoolMetrics>,
    network: Network,
    backend: Backend,
    start_time: Instant,
    interval_secs: u64,
) {
    if interval_secs == 0 {
        return;
    }

    let interval = Duration::from_secs(interval_secs);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        let mut last: Option<stats::StatsSnapshot> = None;
        let mut last_minter_alert = Instant::now();
        loop {
            ticker.tick().await;
            match snapshot_stats(
                &chainstate,
                Some(store.as_ref()),
                network,
                backend,
                start_time,
                Some(&sync_metrics),
                Some(&header_metrics),
                Some(&validation_metrics),
                Some(&connect_metrics),
                Some(mempool.as_ref()),
                Some(mempool_metrics.as_ref()),
            ) {
                Ok(stats) => {
                    if let Some(reason) = &stats.ponminter_halt_reason {
                        if last_minter_alert.elapsed() >= Duration::from_secs(600) {
                            log_error!("PONMinter remains halted ({reason}). Check the slot record and storage before restarting.");
                            last_minter_alert = Instant::now();
                        }
                    }
                    let header_hash = short_hash(stats.best_header_hash.as_ref());
                    let block_hash = short_hash(stats.best_block_hash.as_ref());
                    let (headers_per_sec, blocks_per_sec) = rates_from_last(&stats, last.as_ref());
                    let (download_ms, verify_ms, commit_ms) =
                        stage_ms_from_last(&stats, last.as_ref());
                    let (header_req_ms, header_val_ms, header_commit_ms, header_pow_ms) =
                        header_ms_from_last(&stats, last.as_ref());
                    let (validate_ms, script_ms, shield_ms) =
                        validation_ms_from_last(&stats, last.as_ref());
                    let (utxo_ms, index_ms, anchor_ms, flat_ms) =
                        connect_ms_from_last(&stats, last.as_ref());
                    log_info!(
                        "Status: headers {} blocks {} gap {} h/s {} b/s {} dl_ms {} ver_ms {} db_ms {} hdr_req_ms {} hdr_val_ms {} hdr_commit_ms {} hdr_pow_ms {} val_ms {} script_ms {} shield_ms {} utxo_ms {} idx_ms {} anchor_ms {} flat_ms {} header {} block {} uptime {}s",
                        stats.best_header_height,
                        stats.best_block_height,
                        stats.header_gap,
                        headers_per_sec,
                        blocks_per_sec,
                        download_ms,
                        verify_ms,
                        commit_ms,
                        header_req_ms,
                        header_val_ms,
                        header_commit_ms,
                        header_pow_ms,
                        validate_ms,
                        script_ms,
                        shield_ms,
                        utxo_ms,
                        index_ms,
                        anchor_ms,
                        flat_ms,
                        header_hash,
                        block_hash,
                        stats.uptime_secs
                    );
                    last = Some(stats);
                }
                Err(err) => {
                    log_warn!("status snapshot failed: {err}");
                }
            }
        }
    });
}

fn short_hash(value: Option<&String>) -> &str {
    match value {
        Some(hash) => {
            let end = hash.len().min(12);
            &hash[..end]
        }
        None => "-",
    }
}

fn rates_from_last(
    current: &stats::StatsSnapshot,
    last: Option<&stats::StatsSnapshot>,
) -> (String, String) {
    let Some(prev) = last else {
        return ("-".to_string(), "-".to_string());
    };
    let delta_time = current.unix_time_secs.saturating_sub(prev.unix_time_secs);
    if delta_time == 0 {
        return ("-".to_string(), "-".to_string());
    }
    let headers_delta = current.header_count.saturating_sub(prev.header_count);
    let blocks_delta = current.block_count.saturating_sub(prev.block_count);
    let headers_per_sec = headers_delta as f64 / delta_time as f64;
    let blocks_per_sec = blocks_delta as f64 / delta_time as f64;
    (
        format!("{headers_per_sec:.2}"),
        format!("{blocks_per_sec:.2}"),
    )
}

fn stage_ms_from_last(
    current: &stats::StatsSnapshot,
    last: Option<&stats::StatsSnapshot>,
) -> (String, String, String) {
    let Some(prev) = last else {
        return ("-".to_string(), "-".to_string(), "-".to_string());
    };

    let download_blocks = current.download_blocks.saturating_sub(prev.download_blocks);
    let verify_blocks = current.verify_blocks.saturating_sub(prev.verify_blocks);
    let commit_blocks = current.commit_blocks.saturating_sub(prev.commit_blocks);

    let download_ms = if download_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.download_us.saturating_sub(prev.download_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / download_blocks as f64)
    };
    let verify_ms = if verify_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.verify_us.saturating_sub(prev.verify_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / verify_blocks as f64)
    };
    let commit_ms = if commit_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.commit_us.saturating_sub(prev.commit_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / commit_blocks as f64)
    };

    (download_ms, verify_ms, commit_ms)
}

fn header_ms_from_last(
    current: &stats::StatsSnapshot,
    last: Option<&stats::StatsSnapshot>,
) -> (String, String, String, String) {
    let Some(prev) = last else {
        return (
            "-".to_string(),
            "-".to_string(),
            "-".to_string(),
            "-".to_string(),
        );
    };

    let request_batches = current
        .header_request_batches
        .saturating_sub(prev.header_request_batches);
    let validate_headers = current
        .header_validate_headers
        .saturating_sub(prev.header_validate_headers);
    let commit_headers = current
        .header_commit_headers
        .saturating_sub(prev.header_commit_headers);
    let pow_headers = current
        .header_pow_headers
        .saturating_sub(prev.header_pow_headers);

    let request_ms = if request_batches == 0 {
        "-".to_string()
    } else {
        let delta_us = current
            .header_request_us
            .saturating_sub(prev.header_request_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / request_batches as f64)
    };
    let commit_ms = if commit_headers == 0 {
        "-".to_string()
    } else {
        let delta_us = current
            .header_commit_us
            .saturating_sub(prev.header_commit_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / commit_headers as f64)
    };
    let validate_ms = if validate_headers == 0 {
        "-".to_string()
    } else {
        let delta_us = current
            .header_validate_us
            .saturating_sub(prev.header_validate_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / validate_headers as f64)
    };
    let pow_ms = if pow_headers == 0 {
        "-".to_string()
    } else {
        let delta_us = current.header_pow_us.saturating_sub(prev.header_pow_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / pow_headers as f64)
    };

    (request_ms, validate_ms, commit_ms, pow_ms)
}

fn validation_ms_from_last(
    current: &stats::StatsSnapshot,
    last: Option<&stats::StatsSnapshot>,
) -> (String, String, String) {
    let Some(prev) = last else {
        return ("-".to_string(), "-".to_string(), "-".to_string());
    };

    let validate_blocks = current.validate_blocks.saturating_sub(prev.validate_blocks);
    let script_blocks = current.script_blocks.saturating_sub(prev.script_blocks);
    let shielded_txs = current.shielded_txs.saturating_sub(prev.shielded_txs);

    let validate_ms = if validate_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.validate_us.saturating_sub(prev.validate_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / validate_blocks as f64)
    };
    let script_ms = if script_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.script_us.saturating_sub(prev.script_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / script_blocks as f64)
    };
    let shield_ms = if shielded_txs == 0 {
        "-".to_string()
    } else {
        let delta_us = current.shielded_us.saturating_sub(prev.shielded_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / shielded_txs as f64)
    };

    (validate_ms, script_ms, shield_ms)
}

fn connect_ms_from_last(
    current: &stats::StatsSnapshot,
    last: Option<&stats::StatsSnapshot>,
) -> (String, String, String, String) {
    let Some(prev) = last else {
        return (
            "-".to_string(),
            "-".to_string(),
            "-".to_string(),
            "-".to_string(),
        );
    };

    let utxo_blocks = current.utxo_blocks.saturating_sub(prev.utxo_blocks);
    let index_blocks = current.index_blocks.saturating_sub(prev.index_blocks);
    let anchor_blocks = current.anchor_blocks.saturating_sub(prev.anchor_blocks);
    let flat_blocks = current.flatfile_blocks.saturating_sub(prev.flatfile_blocks);

    let utxo_ms = if utxo_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.utxo_us.saturating_sub(prev.utxo_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / utxo_blocks as f64)
    };
    let index_ms = if index_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.index_us.saturating_sub(prev.index_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / index_blocks as f64)
    };
    let anchor_ms = if anchor_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.anchor_us.saturating_sub(prev.anchor_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / anchor_blocks as f64)
    };
    let flat_ms = if flat_blocks == 0 {
        "-".to_string()
    } else {
        let delta_us = current.flatfile_us.saturating_sub(prev.flatfile_us) as f64;
        format!("{:.2}", delta_us / 1000.0 / flat_blocks as f64)
    };

    (utxo_ms, index_ms, anchor_ms, flat_ms)
}

fn verify_shielded_block(
    block: &Block,
    height: i32,
    consensus: &fluxd_consensus::params::ConsensusParams,
    shielded_params: &ShieldedParams,
    metrics: Option<&ValidationMetrics>,
) -> Result<(), (String, BlockFailureClass)> {
    use rayon::prelude::*;

    let map_shielded_err = |err: ShieldedError| -> (String, BlockFailureClass) {
        let msg = err.to_string();
        let failure_class = ChainStateError::from(ValidationError::from(err)).failure_class();
        (msg, failure_class)
    };

    let branch_id = current_epoch_branch_id(height, &consensus.upgrades);
    let shielded_txs: Vec<&Transaction> = block
        .transactions
        .iter()
        .filter(|tx| tx_needs_shielded(tx))
        .collect();
    if shielded_txs.len() >= 2 {
        shielded_txs
            .par_iter()
            .try_for_each(|tx| -> Result<(), (String, BlockFailureClass)> {
                let start = Instant::now();
                verify_transaction(tx, branch_id, shielded_params).map_err(map_shielded_err)?;
                if let Some(metrics) = metrics {
                    metrics.record_shielded(start.elapsed());
                }
                Ok(())
            })?;
    } else {
        for tx in shielded_txs {
            let start = Instant::now();
            verify_transaction(tx, branch_id, shielded_params).map_err(map_shielded_err)?;
            if let Some(metrics) = metrics {
                metrics.record_shielded(start.elapsed());
            }
        }
    }
    Ok(())
}

fn collect_missing_blocks_filtered<S: KeyValueStore, F>(
    chainstate: &ChainState<S>,
    max_count: usize,
    defer_recovery: bool,
    mut include: F,
) -> Result<Option<Vec<fluxd_consensus::Hash256>>, String>
where
    F: FnMut(&fluxd_consensus::Hash256, bool) -> Result<bool, String>,
{
    // A cancelled trial can have no staged bodies and a rewound header
    // equal to the temporary block tip. Recovery still owns that tip.
    if defer_recovery
        && chainstate
            .reorg_fallback()
            .map_err(|err| err.to_string())?
            .is_some()
    {
        return Ok(None);
    }
    if max_count == 0 {
        return Ok(Some(Vec::new()));
    }

    let best_header = match chainstate.best_header().map_err(|err| err.to_string())? {
        Some(tip) => tip,
        None => return Ok(Some(Vec::new())),
    };

    let best_block = match chainstate.best_block().map_err(|err| err.to_string())? {
        Some(tip) => tip,
        None => return Ok(Some(Vec::new())),
    };

    if best_header.hash == best_block.hash {
        return Ok(Some(Vec::new()));
    }

    // Only stored bodies on the selected path require activation. Retained
    // bodies on an unrelated fork must not force every sync tick off the fast path.
    let check_staged = defer_recovery && chainstate.has_unconnected_blocks();

    let (anchor_hash, anchor_height) = if header_descends_from(
        chainstate,
        best_header.hash,
        best_block.hash,
        best_block.height,
    )? {
        (best_block.hash, best_block.height)
    } else {
        if defer_recovery {
            return Ok(None);
        }
        find_common_ancestor(
            chainstate,
            best_header.hash,
            best_header.height,
            best_block.hash,
            best_block.height,
        )?
    };

    let mut window_start = anchor_height.saturating_add(1);
    if window_start > best_header.height {
        return Ok(Some(Vec::new()));
    }

    const SCAN_WINDOW: i32 = 512;
    let mut missing = Vec::with_capacity(max_count);
    let mut prev_anchor_hash = anchor_hash;

    while missing.len() < max_count && window_start <= best_header.height {
        let window_end = window_start
            .saturating_add(SCAN_WINDOW - 1)
            .min(best_header.height);
        let end_hash = chainstate
            .header_ancestor_hash(&best_header.hash, window_end)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing header entry while scanning for blocks".to_string())?;

        let mut window_hashes: Vec<(Hash256, bool, bool)> = Vec::new();
        let mut hash = end_hash;
        loop {
            if hash == prev_anchor_hash {
                break;
            }
            let entry = chainstate
                .header_entry(&hash)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing header entry while scanning for blocks".to_string())?;
            if defer_recovery
                && (entry.has_block()
                    || entry.is_failed()
                    || (check_staged
                        && chainstate
                            .has_unconnected_block(&hash)
                            .map_err(|e| e.to_string())?))
            {
                return Ok(None);
            }
            window_hashes.push((hash, entry.is_failed(), entry.has_block()));
            if entry.height <= window_start || entry.height <= 0 {
                break;
            }
            hash = entry.prev_hash;
        }
        window_hashes.reverse();

        let mut hit_failed = false;
        for (h, is_failed, has_block) in window_hashes {
            if is_failed {
                hit_failed = true;
                break;
            }
            if include(&h, has_block)? {
                missing.push(h);
                if missing.len() >= max_count {
                    break;
                }
            }
        }
        if hit_failed {
            break;
        }
        prev_anchor_hash = end_hash;
        window_start = window_end.saturating_add(1);
    }

    Ok(Some(missing))
}

fn build_locator<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    genesis_hash: &fluxd_consensus::Hash256,
) -> Result<Vec<fluxd_consensus::Hash256>, String> {
    let tip = match chainstate.best_header().map_err(|err| err.to_string())? {
        Some(tip) => tip,
        None => return Ok(vec![*genesis_hash]),
    };

    let mut locator = Vec::with_capacity(32);
    let mut hash = tip.hash;
    let mut height = tip.height;
    let mut step: i32 = 1;

    loop {
        locator.push(hash);
        if height <= 0 {
            break;
        }
        let target_height = height.saturating_sub(step).max(0);
        hash = chainstate
            .header_ancestor_hash(&hash, target_height)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing header entry while building locator".to_string())?;
        height = target_height;
        if locator.len() >= 10 {
            step = step.saturating_mul(2);
        }
    }

    if locator.last() != Some(genesis_hash) {
        locator.push(*genesis_hash);
    }

    Ok(locator)
}

fn header_descends_from<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    hash: fluxd_consensus::Hash256,
    ancestor_hash: fluxd_consensus::Hash256,
    ancestor_height: i32,
) -> Result<bool, String> {
    if hash == ancestor_hash {
        return Ok(true);
    }

    let entry = chainstate
        .header_entry(&hash)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "missing header entry while checking ancestry".to_string())?;
    if entry.height < ancestor_height {
        return Ok(false);
    }
    let ancestor = chainstate
        .header_ancestor_hash(&hash, ancestor_height)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "missing header entry while checking ancestry".to_string())?;
    Ok(ancestor == ancestor_hash)
}

fn find_common_ancestor<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    a_hash: Hash256,
    a_height: i32,
    b_hash: Hash256,
    b_height: i32,
) -> Result<(Hash256, i32), String> {
    let max_height = a_height.min(b_height);
    if max_height < 0 {
        return Err("missing header entry while finding ancestor".to_string());
    }

    let mut low: i32 = 0;
    let mut high: i32 = max_height;
    while low < high {
        let mid = low + (high - low + 1) / 2;
        let mid_a = chainstate
            .header_ancestor_hash(&a_hash, mid)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing header entry while finding ancestor".to_string())?;
        let mid_b = chainstate
            .header_ancestor_hash(&b_hash, mid)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing header entry while finding ancestor".to_string())?;
        if mid_a == mid_b {
            low = mid;
        } else {
            high = mid.saturating_sub(1);
        }
    }

    let ancestor = chainstate
        .header_ancestor_hash(&a_hash, low)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "missing header entry while finding ancestor".to_string())?;
    Ok((ancestor, low))
}

const MAX_UNSOLICITED_TIP_PUSHES: usize = 4;

fn is_unsolicited_tip_push(behind: bool, headers: &HeaderBatch) -> bool {
    behind && !headers.is_empty() && headers.len() <= 8
}

async fn read_headers_response(
    peer: &mut Peer,
    addr_harvest: Option<(&AddrBook, u16)>,
) -> Result<HeaderBatch, String> {
    loop {
        let (command, payload) = read_message_with_timeout(peer).await?;
        match command.as_str() {
            "headers" => return parse_headers(&payload).map(HeaderBatch::Full),
            "cmpheaders" => return parse_cmpheaders(&payload).map(HeaderBatch::Compact),
            _ => handle_aux_message(peer, &command, &payload, addr_harvest).await?,
        }
    }
}

async fn request_headers(
    peer: &mut Peer,
    locator: &[fluxd_consensus::Hash256],
    addr_harvest: Option<(&AddrBook, u16)>,
) -> Result<HeaderBatch, String> {
    peer.send_getheaders(locator).await?;
    read_headers_response(peer, addr_harvest).await
}

/// Passively awaits unsolicited tip announcements (`headers`, `cmpctblock`, or block `inv`)
/// from a `sendheaders`-enabled peer so new PON blocks trigger sync in milliseconds without
/// waiting for polling intervals. Returns `Ok(None)` on quiet timeout so the caller can probe.
async fn wait_for_pushed_headers(
    peer: &mut Peer,
    locator: &[fluxd_consensus::Hash256],
    addr_harvest: Option<(&AddrBook, u16)>,
    max_wait: Duration,
) -> Result<Option<HeaderBatch>, String> {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(now);
        let (command, payload) = match tokio::time::timeout(remaining, peer.read_message()).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(err)) => return Err(err),
            Err(_) => return Ok(None),
        };
        match command.as_str() {
            "headers" => {
                let batch = parse_headers(&payload)?;
                if !batch.is_empty() {
                    return Ok(Some(HeaderBatch::Full(batch)));
                }
            }
            "cmpheaders" => {
                let batch = parse_cmpheaders(&payload)?;
                if !batch.is_empty() {
                    return Ok(Some(HeaderBatch::Compact(batch)));
                }
            }
            "cmpctblock" => {
                if let Ok(cmpct) = parse_cmpctblock(&payload) {
                    return Ok(Some(HeaderBatch::Full(vec![cmpct.header])));
                }
            }
            "inv" => {
                let has_block_inv = parse_inv(&payload)
                    .map(|items| items.iter().any(|item| item.inv_type == MSG_BLOCK))
                    .unwrap_or(false);
                if has_block_inv {
                    peer.send_getheaders(locator).await?;
                }
            }
            _ => handle_aux_message(peer, &command, &payload, addr_harvest).await?,
        }
    }
}

enum CompactReconstructStep {
    Complete(Block),
    Missing {
        partial: PartiallyDownloadedBlock,
        indexes: Vec<u16>,
    },
    Fallback(&'static str),
}

fn reconstruct_compact_block_from_mempool(
    cmpct: &CompactBlock,
    mempool: &Mutex<mempool::Mempool>,
) -> CompactReconstructStep {
    let Ok(guard) = mempool.lock() else {
        return CompactReconstructStep::Fallback("mempool lock poisoned");
    };
    let iter = guard.entries().map(|entry| (&entry.txid, &entry.tx));
    match PartiallyDownloadedBlock::init_from_compact(cmpct, iter) {
        Ok((partial, CompactBlockStatus::Complete)) => match partial.fill_block(Vec::new()) {
            Ok(block) => CompactReconstructStep::Complete(block),
            Err(_) => CompactReconstructStep::Fallback("complete compact fill failed"),
        },
        Ok((partial, CompactBlockStatus::MissingTransactions)) => {
            let indexes = partial.missing_indexes();
            CompactReconstructStep::Missing { partial, indexes }
        }
        Ok((_, CompactBlockStatus::CollisionFallback))
        | Err(CompactBlockStatus::CollisionFallback) => {
            CompactReconstructStep::Fallback("short txid collision")
        }
        Ok((_, CompactBlockStatus::Invalid)) | Err(_) => {
            CompactReconstructStep::Fallback("invalid compact block structure")
        }
    }
}

async fn fetch_tip_blocks_compact(
    peer: &mut Peer,
    hashes: &[Hash256],
    mempool: &Mutex<mempool::Mempool>,
    addr_harvest: Option<(&AddrBook, u16)>,
    metrics: Arc<SyncMetrics>,
) -> Result<HashMap<Hash256, ReceivedBlock>, String> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let started = Instant::now();
    let mut wanted: HashSet<Hash256> = hashes.iter().copied().collect();
    let mut partials: HashMap<Hash256, PartiallyDownloadedBlock> = HashMap::new();
    let mut received: HashMap<Hash256, ReceivedBlock> = HashMap::with_capacity(hashes.len());
    peer.send_getdata_cmpct_blocks(hashes).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(COMPACT_BLOCK_TIMEOUT_SECS);
    while !wanted.is_empty() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err("compact block tip fetch timed out".to_string());
        }
        let remaining = deadline.saturating_duration_since(now);
        let (command, payload) = match tokio::time::timeout(remaining, peer.read_message()).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err("compact block tip fetch timed out".to_string()),
        };
        match command.as_str() {
            "cmpctblock" => {
                let cmpct = parse_cmpctblock(&payload)?;
                let hash = cmpct.header.hash();
                if !wanted.contains(&hash) {
                    continue;
                }
                match reconstruct_compact_block_from_mempool(&cmpct, mempool) {
                    CompactReconstructStep::Complete(block) => {
                        let prev_block = block.header.prev_block;
                        let bytes = block
                            .consensus_encode()
                            .map_err(|err| format!("compact block encode failed: {err}"))?;
                        wanted.remove(&hash);
                        received.insert(hash, ReceivedBlock { prev_block, bytes });
                    }
                    CompactReconstructStep::Missing { partial, indexes } => {
                        let req = BlockTransactionsRequest {
                            block_hash: hash,
                            indexes,
                        };
                        peer.send_getblocktxn(&req).await?;
                        partials.insert(hash, partial);
                    }
                    CompactReconstructStep::Fallback(reason) => {
                        return Err(format!("compact block fallback ({reason})"));
                    }
                }
            }
            "blocktxn" => {
                let resp = parse_blocktxn(&payload)?;
                let Some(partial) = partials.remove(&resp.block_hash) else {
                    continue;
                };
                let block = partial
                    .fill_block(resp.txn)
                    .map_err(|_| "compact blocktxn fill failed".to_string())?;
                let hash = block.header.hash();
                let prev_block = block.header.prev_block;
                let bytes = block
                    .consensus_encode()
                    .map_err(|err| format!("compact block encode failed: {err}"))?;
                wanted.remove(&hash);
                received.insert(hash, ReceivedBlock { prev_block, bytes });
            }
            "block" => {
                let bytes = payload;
                let header = BlockHeader::consensus_decode_prefix(&bytes)
                    .map_err(|err| format!("peer invalid block decode: {err}"))?;
                let hash = header.hash();
                if wanted.remove(&hash) {
                    partials.remove(&hash);
                    received.insert(
                        hash,
                        ReceivedBlock {
                            prev_block: header.prev_block,
                            bytes,
                        },
                    );
                }
            }
            "notfound" => return Err("peer returned notfound for compact block".to_string()),
            "reject" => return Err("peer rejected compact block request".to_string()),
            _ => handle_aux_message(peer, &command, &payload, addr_harvest).await?,
        }
    }
    metrics.record_download(received.len() as u64, started.elapsed());
    Ok(received)
}

#[allow(clippy::too_many_arguments)]
fn spawn_connect_batch<S: KeyValueStore + IbdBatchControl + 'static>(
    chainstate: Arc<ChainState<S>>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    fee_estimator: Arc<Mutex<fee_estimator::FeeEstimator>>,
    metrics: Arc<SyncMetrics>,
    params: Arc<ChainParams>,
    flags: ValidationFlags,
    verify_settings: VerifySettings,
    verify_pool: Arc<VerifyPool>,
    connect_metrics: Arc<ConnectMetrics>,
    write_lock: Arc<Mutex<()>>,
    recovery: Arc<reorg::Settings>,
    hashes: Vec<fluxd_consensus::Hash256>,
    mut received: HashMap<fluxd_consensus::Hash256, ReceivedBlock>,
) -> tokio::task::JoinHandle<Result<(), String>> {
    let mut pending: VecDeque<fluxd_consensus::Hash256> = hashes.into();
    tokio::task::spawn_blocking(move || {
        connect_pending(
            chainstate.as_ref(),
            mempool.as_ref(),
            fee_estimator.as_ref(),
            params.as_ref(),
            &flags,
            metrics.as_ref(),
            &verify_settings,
            verify_pool.as_ref(),
            connect_metrics.as_ref(),
            write_lock.as_ref(),
            &recovery,
            &mut pending,
            &mut received,
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn download_blocks(
    peer: &mut Peer,
    block_peers: &mut Vec<Peer>,
    peer_book: Option<&HeaderPeerBook>,
    addr_harvest: Option<(Arc<AddrBook>, u16)>,
    metrics: Arc<SyncMetrics>,
    hashes: &[fluxd_consensus::Hash256],
    getdata_batch: usize,
    inflight_per_peer: usize,
) -> Result<HashMap<fluxd_consensus::Hash256, ReceivedBlock>, String> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }

    if block_peers.is_empty() {
        let addr = peer.addr();
        let result = download_blocks_single(
            peer,
            addr_harvest,
            Arc::clone(&metrics),
            hashes,
            getdata_batch,
            inflight_per_peer,
        )
        .await;
        if let Some(peer_book) = peer_book {
            match &result {
                Ok(_) => peer_book.record_success(addr),
                Err(err) => {
                    peer_book.record_failure(addr);
                    if let Some(secs) = block_peer_ban_secs(err) {
                        peer_book.ban_for(addr, secs);
                    }
                }
            }
        }
        return result;
    }

    download_blocks_multi(
        peer,
        block_peers,
        peer_book,
        addr_harvest,
        metrics,
        hashes,
        getdata_batch,
        inflight_per_peer,
    )
    .await
}

async fn download_blocks_single(
    peer: &mut Peer,
    addr_harvest: Option<(Arc<AddrBook>, u16)>,
    metrics: Arc<SyncMetrics>,
    hashes: &[fluxd_consensus::Hash256],
    getdata_batch: usize,
    inflight_per_peer: usize,
) -> Result<HashMap<fluxd_consensus::Hash256, ReceivedBlock>, String> {
    let chunks: Vec<Vec<fluxd_consensus::Hash256>> = hashes
        .chunks(getdata_batch)
        .map(|chunk| chunk.to_vec())
        .collect();
    let download_start = Instant::now();
    let received =
        fetch_blocks_on_peer_inner(peer, chunks, inflight_per_peer, addr_harvest).await?;
    metrics.record_download(received.len() as u64, download_start.elapsed());
    Ok(received)
}

fn adaptive_chunk_size(
    remaining: usize,
    peer_count: usize,
    inflight_per_peer: usize,
    getdata_batch: usize,
) -> usize {
    let max_chunk = getdata_batch.max(1);
    if peer_count <= 1 || remaining <= MIN_ADAPTIVE_CHUNK {
        return max_chunk;
    }
    let slots = peer_count
        .saturating_mul(inflight_per_peer.max(1))
        .saturating_mul(2)
        .max(1);
    (remaining / slots).clamp(MIN_ADAPTIVE_CHUNK.min(max_chunk), max_chunk)
}

fn is_chronically_slow_peer(bps: f64, median_bps: f64) -> bool {
    median_bps > SLOW_PEER_MIN_BPS
        && bps > 0.0
        && bps < SLOW_PEER_MIN_BPS
        && bps < median_bps * SLOW_PEER_MEDIAN_RATIO
}

struct InFlightChunk {
    owner: SocketAddr,
    remaining: HashSet<Hash256>,
    last_progress: Instant,
    hedged: bool,
}

/// Coordinates parallel block downloads across peers with dynamic work-stealing
/// and speculative tail-hedging so slow peers never stall a batch.
struct BlockDownloadCoordinator {
    queue: VecDeque<Vec<Hash256>>,
    needed: HashSet<Hash256>,
    received: HashMap<Hash256, ReceivedBlock>,
    in_flight: Vec<InFlightChunk>,
    getdata_batch: usize,
    hedge_delay: Duration,
}

impl BlockDownloadCoordinator {
    fn new(
        hashes: &[Hash256],
        chunk_size: usize,
        getdata_batch: usize,
        hedge_delay: Duration,
    ) -> Self {
        let chunk_size = chunk_size.max(1);
        let queue: VecDeque<Vec<Hash256>> = hashes
            .chunks(chunk_size)
            .map(|chunk| chunk.to_vec())
            .collect();
        let needed: HashSet<Hash256> = hashes.iter().copied().collect();
        Self {
            queue,
            needed,
            received: HashMap::with_capacity(hashes.len()),
            in_flight: Vec::new(),
            getdata_batch: getdata_batch.max(1),
            hedge_delay,
        }
    }

    fn is_done(&self) -> bool {
        self.needed.is_empty()
    }

    fn queue_is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn pop_or_hedge(&mut self, owner: SocketAddr, allow_hedge: bool) -> Option<Vec<Hash256>> {
        if self.needed.is_empty() {
            return None;
        }
        while let Some(chunk) = self.queue.pop_front() {
            let filtered: Vec<Hash256> = chunk
                .into_iter()
                .filter(|h| self.needed.contains(h))
                .collect();
            if filtered.is_empty() {
                continue;
            }
            let remaining: HashSet<Hash256> = filtered.iter().copied().collect();
            self.in_flight.push(InFlightChunk {
                owner,
                remaining,
                last_progress: Instant::now(),
                hedged: false,
            });
            return Some(filtered);
        }

        if !allow_hedge {
            return None;
        }

        // Speculative tail hedging: if another peer has held unreceived blocks for >= hedge_delay,
        // let this idle fast peer race for them.
        let now = Instant::now();
        let target_idx = self
            .in_flight
            .iter()
            .enumerate()
            .filter(|(_, chunk)| {
                chunk.owner != owner
                    && !chunk.hedged
                    && !chunk.remaining.is_empty()
                    && now.saturating_duration_since(chunk.last_progress) >= self.hedge_delay
            })
            .min_by_key(|(_, chunk)| chunk.last_progress)
            .map(|(idx, _)| idx)?;

        self.in_flight[target_idx].hedged = true;
        let stolen: Vec<Hash256> = self.in_flight[target_idx]
            .remaining
            .iter()
            .copied()
            .filter(|h| self.needed.contains(h))
            .take(self.getdata_batch)
            .collect();
        if stolen.is_empty() {
            return None;
        }
        let remaining: HashSet<Hash256> = stolen.iter().copied().collect();
        self.in_flight.push(InFlightChunk {
            owner,
            remaining,
            last_progress: now,
            hedged: true,
        });
        Some(stolen)
    }

    /// Records a downloaded block. Returns `(accepted_new, batch_complete)`.
    fn record_block(
        &mut self,
        owner: SocketAddr,
        hash: Hash256,
        block: ReceivedBlock,
    ) -> (bool, bool) {
        let now = Instant::now();
        let accepted = self.needed.remove(&hash);
        if accepted {
            self.received.insert(hash, block);
        }
        for chunk in &mut self.in_flight {
            if chunk.remaining.remove(&hash) && chunk.owner == owner {
                chunk.last_progress = now;
            }
        }
        self.in_flight.retain(|chunk| !chunk.remaining.is_empty());
        (accepted, self.needed.is_empty())
    }

    fn release_peer(&mut self, owner: SocketAddr) {
        let mut orphaned = Vec::new();
        let mut kept = Vec::with_capacity(self.in_flight.len());
        for chunk in self.in_flight.drain(..) {
            if chunk.owner == owner {
                for hash in chunk.remaining {
                    if self.needed.contains(&hash) {
                        orphaned.push(hash);
                    }
                }
            } else {
                kept.push(chunk);
            }
        }
        self.in_flight = kept;

        if orphaned.is_empty() {
            return;
        }
        let still_in_flight: HashSet<Hash256> = self
            .in_flight
            .iter()
            .flat_map(|chunk| chunk.remaining.iter().copied())
            .collect();
        let mut requeue = Vec::new();
        let mut seen = HashSet::new();
        for hash in orphaned {
            if !still_in_flight.contains(&hash) && seen.insert(hash) {
                requeue.push(hash);
            }
        }
        if requeue.is_empty() {
            return;
        }
        for chunk in requeue.chunks(self.getdata_batch).rev() {
            self.queue.push_front(chunk.to_vec());
        }
    }

    fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    fn peer_has_remaining(&self, owner: SocketAddr) -> bool {
        self.in_flight
            .iter()
            .any(|chunk| chunk.owner == owner && !chunk.remaining.is_empty())
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_blocks_multi(
    block_peer: &mut Peer,
    block_peers: &mut Vec<Peer>,
    peer_book: Option<&HeaderPeerBook>,
    addr_harvest: Option<(Arc<AddrBook>, u16)>,
    metrics: Arc<SyncMetrics>,
    hashes: &[fluxd_consensus::Hash256],
    getdata_batch: usize,
    inflight_per_peer: usize,
) -> Result<HashMap<fluxd_consensus::Hash256, ReceivedBlock>, String> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }

    let mut received: HashMap<fluxd_consensus::Hash256, ReceivedBlock> = HashMap::new();

    let mut peers = std::mem::take(block_peers);
    let mut primary_alive = true;
    let mut rounds = 0usize;
    let max_rounds = 3usize;

    while rounds < max_rounds {
        let remaining: Vec<fluxd_consensus::Hash256> = hashes
            .iter()
            .copied()
            .filter(|hash| !received.contains_key(hash))
            .collect();
        if remaining.is_empty() || (!primary_alive && peers.is_empty()) {
            break;
        }
        rounds = rounds.saturating_add(1);

        let total_peers = peers.len().saturating_add(usize::from(primary_alive));
        let chunk_size = adaptive_chunk_size(
            remaining.len(),
            total_peers,
            inflight_per_peer,
            getdata_batch,
        );
        let coordinator = Arc::new(Mutex::new(BlockDownloadCoordinator::new(
            &remaining,
            chunk_size,
            getdata_batch,
            Duration::from_secs(BLOCK_HEDGE_DELAY_SECS),
        )));
        let done_notify = Arc::new(Notify::new());
        let work_notify = Arc::new(Notify::new());
        let multi_peer = total_peers > 1;

        let before = received.len();
        let download_start = Instant::now();
        let mut join_set = JoinSet::new();
        for peer in peers.drain(..) {
            let coordinator = Arc::clone(&coordinator);
            let done_notify = Arc::clone(&done_notify);
            let work_notify = Arc::clone(&work_notify);
            let peer_harvest = addr_harvest
                .as_ref()
                .map(|(book, port)| (Arc::clone(book), *port));
            join_set.spawn(async move {
                let mut peer = peer;
                let outcome = fetch_blocks_on_peer_coordinated(
                    &mut peer,
                    &coordinator,
                    &done_notify,
                    &work_notify,
                    inflight_per_peer,
                    multi_peer,
                    peer_harvest,
                )
                .await;
                (peer, outcome)
            });
        }

        let peer_tasks = async move {
            let mut out = Vec::new();
            while let Some(result) = join_set.join_next().await {
                match result {
                    Ok(entry) => out.push(entry),
                    Err(err) => log_warn!("block peer join failed: {err}"),
                }
            }
            out
        };

        let (block_peer_outcome, peer_outcomes) = if primary_alive {
            let coordinator_for_primary = Arc::clone(&coordinator);
            let notify_for_primary = Arc::clone(&done_notify);
            let work_for_primary = Arc::clone(&work_notify);
            let primary_harvest = addr_harvest
                .as_ref()
                .map(|(book, port)| (Arc::clone(book), *port));
            let block_peer_task = fetch_blocks_on_peer_coordinated(
                block_peer,
                &coordinator_for_primary,
                &notify_for_primary,
                &work_for_primary,
                inflight_per_peer,
                multi_peer,
                primary_harvest,
            );
            let (primary_res, secondary_res) = tokio::join!(block_peer_task, peer_tasks);
            (Some(primary_res), secondary_res)
        } else {
            (None, peer_tasks.await)
        };

        if let Ok(mut guard) = coordinator.lock() {
            received.extend(guard.received.drain());
        }

        let mut peer_speeds: Vec<f64> = Vec::new();
        let block_peer_addr = block_peer.addr();
        if let Some(block_peer_outcome) = block_peer_outcome {
            if block_peer_outcome.blocks_received > 0 {
                if let Some(peer_book) = peer_book {
                    peer_book.record_success(block_peer_addr);
                    peer_book.record_throughput(
                        block_peer_addr,
                        block_peer_outcome.bytes_received,
                        block_peer_outcome.elapsed,
                    );
                }
                if let Some(bps) = block_peer_outcome.bps() {
                    peer_speeds.push(bps);
                }
            }
            if let Some(err) = block_peer_outcome.error {
                primary_alive = false;
                log_debug!("block peer fetch failed: {err}");
                if let Some(peer_book) = peer_book {
                    peer_book.record_failure(block_peer_addr);
                    if let Some(secs) = block_peer_ban_secs(&err) {
                        peer_book.ban_for(block_peer_addr, secs);
                    }
                }
            }
        }

        let mut healthy_peers: Vec<(Peer, Option<f64>)> = Vec::new();
        for (peer, outcome) in peer_outcomes {
            let addr = peer.addr();
            if outcome.blocks_received > 0 {
                if let Some(peer_book) = peer_book {
                    peer_book.record_success(addr);
                    peer_book.record_throughput(addr, outcome.bytes_received, outcome.elapsed);
                }
            }
            if let Some(err) = outcome.error {
                log_debug!("block peer fetch failed: {err}");
                if let Some(peer_book) = peer_book {
                    peer_book.record_failure(addr);
                    if let Some(secs) = block_peer_ban_secs(&err) {
                        peer_book.ban_for(addr, secs);
                    }
                }
                continue;
            }
            let bps = outcome.bps();
            if let Some(speed) = bps {
                peer_speeds.push(speed);
            }
            healthy_peers.push((peer, bps));
        }

        // Automatically evict chronically slow laggard peers when we have faster peers available
        // so the refill loop quickly replaces them with high-throughput peers.
        let median_bps = if peer_speeds.len() >= 3 {
            peer_speeds.sort_by(|a, b| a.total_cmp(b));
            peer_speeds[peer_speeds.len() / 2]
        } else {
            0.0
        };
        let mut next_peers = Vec::with_capacity(healthy_peers.len());
        for (peer, bps) in healthy_peers {
            if let Some(speed) = bps {
                if next_peers.len() + 1 >= 2 && is_chronically_slow_peer(speed, median_bps) {
                    log_debug!(
                        "Dropping slow block peer {} ({:.0} KiB/s vs median {:.0} KiB/s)",
                        peer.addr(),
                        speed / 1024.0,
                        median_bps / 1024.0
                    );
                    if let Some(peer_book) = peer_book {
                        peer_book.record_failure(peer.addr());
                    }
                    continue;
                }
            }
            next_peers.push(peer);
        }
        peers = next_peers;

        let downloaded = received.len().saturating_sub(before);
        if downloaded > 0 {
            metrics.record_download(downloaded as u64, download_start.elapsed());
        }

        if downloaded == 0 {
            break;
        }
    }

    *block_peers = peers;

    if received.is_empty() {
        return Err("no blocks received from any peer".to_string());
    }
    if let Some(next) = hashes.first().copied() {
        if !received.contains_key(&next) {
            return Err("peer download missing next tip block".to_string());
        }
    }
    Ok(received)
}

struct BlockPeerFetchOutcome {
    blocks_received: u64,
    bytes_received: u64,
    elapsed: Duration,
    error: Option<String>,
}

impl BlockPeerFetchOutcome {
    fn bps(&self) -> Option<f64> {
        let secs = self.elapsed.as_secs_f64();
        if self.bytes_received == 0 || secs <= 0.001 {
            return None;
        }
        Some((self.bytes_received as f64) / secs)
    }
}

async fn fetch_blocks_on_peer_coordinated(
    peer: &mut Peer,
    coordinator: &Arc<Mutex<BlockDownloadCoordinator>>,
    done_notify: &Arc<Notify>,
    work_notify: &Arc<Notify>,
    inflight_per_peer: usize,
    multi_peer: bool,
    addr_harvest: Option<(Arc<AddrBook>, u16)>,
) -> BlockPeerFetchOutcome {
    let addr = peer.addr();
    let started = Instant::now();
    let mut blocks_received = 0u64;
    let mut bytes_received = 0u64;
    let mut local_inflight: Vec<HashSet<fluxd_consensus::Hash256>> = Vec::new();
    let inflight_target = inflight_per_peer.max(1);

    let finish = |blocks_received, bytes_received, error| {
        if let Ok(mut guard) = coordinator.lock() {
            guard.release_peer(addr);
        }
        work_notify.notify_waiters();
        BlockPeerFetchOutcome {
            blocks_received,
            bytes_received,
            elapsed: started.elapsed(),
            error,
        }
    };

    let pop_chunk = |allow_hedge: bool| -> Option<Vec<Hash256>> {
        let Ok(mut guard) = coordinator.lock() else {
            return None;
        };
        guard.pop_or_hedge(addr, allow_hedge)
    };

    while local_inflight.len() < inflight_target {
        let Some(chunk) = pop_chunk(false) else {
            break;
        };
        maybe_log_block_request(chunk.len());
        if let Err(err) = peer.send_getdata_blocks(&chunk).await {
            return finish(blocks_received, bytes_received, Some(err));
        }
        local_inflight.push(chunk.into_iter().collect());
    }

    let mut last_block_at = Instant::now();
    loop {
        let (batch_done, queue_empty, peer_has_remaining) = match coordinator.lock() {
            Ok(guard) => (
                guard.is_done(),
                guard.queue_is_empty(),
                guard.peer_has_remaining(addr),
            ),
            Err(_) => return finish(blocks_received, bytes_received, None),
        };
        if batch_done {
            return finish(blocks_received, bytes_received, None);
        }
        if !peer_has_remaining {
            local_inflight.clear();
        }

        // Refill up to inflight_target from fresh queue or speculative tail hedging.
        while local_inflight.len() < inflight_target {
            let Some(chunk) = pop_chunk(multi_peer) else {
                break;
            };
            maybe_log_block_request(chunk.len());
            if let Err(err) = peer.send_getdata_blocks(&chunk).await {
                return finish(blocks_received, bytes_received, Some(err));
            }
            local_inflight.push(chunk.into_iter().collect());
            last_block_at = Instant::now();
        }

        if local_inflight.is_empty() {
            let (has_queued, has_in_flight) = match coordinator.lock() {
                Ok(guard) => (!guard.queue_is_empty(), guard.has_in_flight()),
                Err(_) => (false, false),
            };
            if has_queued {
                continue;
            }
            if !multi_peer || !has_in_flight {
                return finish(blocks_received, bytes_received, None);
            }
            // Wait briefly for either batch completion, a failed peer releasing work back
            // onto the queue, or another peer's tail chunk crossing BLOCK_HEDGE_DELAY_SECS.
            tokio::select! {
                _ = done_notify.notified() => {
                    return finish(blocks_received, bytes_received, None);
                }
                _ = work_notify.notified() => {
                    continue;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    continue;
                }
            }
        }

        let tail_straggler = multi_peer && queue_empty;
        let idle_limit = if tail_straggler {
            BLOCK_STRAGGLER_IDLE_SECS
        } else {
            BLOCK_IDLE_SECS
        };
        let read_timeout = if tail_straggler {
            BLOCK_STRAGGLER_IDLE_SECS
        } else {
            BLOCK_READ_TIMEOUT_SECS
        };
        let read_retries = if tail_straggler {
            1
        } else {
            BLOCK_READ_TIMEOUT_RETRIES
        };
        if last_block_at.elapsed() > Duration::from_secs(idle_limit) {
            return finish(
                blocks_received,
                bytes_received,
                Some("block peer stalled (no blocks received)".to_string()),
            );
        }

        let read_res = tokio::select! {
            biased;
            _ = done_notify.notified() => {
                return finish(blocks_received, bytes_received, None);
            }
            res = read_message_with_timeout_opts(peer, read_timeout, read_retries) => res,
        };
        let (command, payload) = match read_res {
            Ok(message) => message,
            Err(err) => return finish(blocks_received, bytes_received, Some(err)),
        };

        match command.as_str() {
            "block" => {
                let bytes = payload;
                let byte_len = bytes.len() as u64;
                // Decode ONLY the header prefix on the async network thread; full transaction
                // and script deserialization runs in parallel across VerifyPool worker threads.
                let header = match BlockHeader::consensus_decode_prefix(&bytes) {
                    Ok(header) => header,
                    Err(err) => {
                        return finish(
                            blocks_received,
                            bytes_received,
                            Some(format!("peer invalid block decode: {err}")),
                        );
                    }
                };
                let hash = header.hash();
                let prev_block = header.prev_block;
                let mut matched_local = false;
                if let Some(pos) = local_inflight
                    .iter_mut()
                    .position(|set| set.contains(&hash))
                {
                    matched_local = true;
                    local_inflight[pos].remove(&hash);
                    if local_inflight[pos].is_empty() {
                        local_inflight.remove(pos);
                    }
                }
                let (accepted, done) = match coordinator.lock() {
                    Ok(mut guard) => {
                        guard.record_block(addr, hash, ReceivedBlock { prev_block, bytes })
                    }
                    Err(_) => (false, true),
                };
                if matched_local || accepted {
                    blocks_received = blocks_received.saturating_add(1);
                    bytes_received = bytes_received.saturating_add(byte_len);
                    last_block_at = Instant::now();
                }
                if done {
                    done_notify.notify_waiters();
                    return finish(blocks_received, bytes_received, None);
                }
            }
            "notfound" => {
                let message = match parse_inv(&payload) {
                    Ok(items) if !items.is_empty() => {
                        let first = hash256_to_hex(&items[0].hash);
                        format!(
                            "peer returned notfound for {} item(s) (first {})",
                            items.len(),
                            first
                        )
                    }
                    _ => "peer returned notfound for block request".to_string(),
                };
                return finish(blocks_received, bytes_received, Some(message));
            }
            "reject" => {
                match parse_reject(&payload) {
                    Ok(reject) => {
                        let suffix = reject
                            .data
                            .map(|hash| format!(" {}", hash256_to_hex(&hash)))
                            .unwrap_or_default();
                        let message = format!(
                            "peer sent reject for {} (code {} reason {}){}",
                            reject.message, reject.code, reject.reason, suffix
                        );
                        // Unrelated transaction/message rejects must not drop or ban an active
                        // block-download peer.
                        if reject.message != "block" && reject.message != "getdata" {
                            log_debug!("ignoring non-block reject from {}: {}", addr, message);
                            continue;
                        }
                        return finish(blocks_received, bytes_received, Some(message));
                    }
                    Err(err) => {
                        return finish(
                            blocks_received,
                            bytes_received,
                            Some(format!("peer sent reject (unparseable): {err}")),
                        );
                    }
                }
            }
            _ => {
                let harvest_ref = addr_harvest
                    .as_ref()
                    .map(|(book, port)| (book.as_ref(), *port));
                if let Err(err) = handle_aux_message(peer, &command, &payload, harvest_ref).await {
                    return finish(blocks_received, bytes_received, Some(err));
                }
            }
        }
    }
}

async fn fetch_blocks_on_peer_inner(
    peer: &mut Peer,
    chunks: Vec<Vec<fluxd_consensus::Hash256>>,
    inflight_per_peer: usize,
    addr_harvest: Option<(Arc<AddrBook>, u16)>,
) -> Result<HashMap<fluxd_consensus::Hash256, ReceivedBlock>, String> {
    let mut received: HashMap<fluxd_consensus::Hash256, ReceivedBlock> = HashMap::new();
    if chunks.is_empty() {
        return Ok(received);
    }

    let mut inflight: Vec<HashSet<fluxd_consensus::Hash256>> = Vec::new();
    let mut next_index = 0usize;

    let inflight_target = inflight_per_peer.max(1);
    while next_index < chunks.len() && inflight.len() < inflight_target {
        let chunk = &chunks[next_index];
        maybe_log_block_request(chunk.len());
        peer.send_getdata_blocks(chunk).await?;
        inflight.push(chunk.iter().copied().collect());
        next_index += 1;
    }

    let mut last_block_at = Instant::now();
    while !inflight.is_empty() {
        if last_block_at.elapsed() > Duration::from_secs(BLOCK_IDLE_SECS) {
            return Err("block peer stalled (no blocks received)".to_string());
        }
        let (command, payload) = read_message_with_timeout_opts(
            peer,
            BLOCK_READ_TIMEOUT_SECS,
            BLOCK_READ_TIMEOUT_RETRIES,
        )
        .await?;
        match command.as_str() {
            "block" => {
                let bytes = payload;
                let header = BlockHeader::consensus_decode_prefix(&bytes)
                    .map_err(|err| format!("peer invalid block decode: {err}"))?;
                let hash = header.hash();
                let prev_block = header.prev_block;
                let mut matched = false;
                if let Some(pos) = inflight.iter_mut().position(|set| set.contains(&hash)) {
                    matched = true;
                    let set = &mut inflight[pos];
                    set.remove(&hash);
                    if set.is_empty() {
                        inflight.remove(pos);
                        if next_index < chunks.len() {
                            let chunk = &chunks[next_index];
                            maybe_log_block_request(chunk.len());
                            peer.send_getdata_blocks(chunk).await?;
                            inflight.push(chunk.iter().copied().collect());
                            next_index += 1;
                        }
                    }
                }
                if matched {
                    received.insert(hash, ReceivedBlock { prev_block, bytes });
                    last_block_at = Instant::now();
                }
            }
            "notfound" => {
                let message = match parse_inv(&payload) {
                    Ok(items) if !items.is_empty() => {
                        let first = hash256_to_hex(&items[0].hash);
                        format!(
                            "peer returned notfound for {} item(s) (first {})",
                            items.len(),
                            first
                        )
                    }
                    _ => "peer returned notfound for block request".to_string(),
                };
                return Err(message);
            }
            "reject" => {
                let message = match parse_reject(&payload) {
                    Ok(reject) => {
                        let suffix = reject
                            .data
                            .map(|hash| format!(" {}", hash256_to_hex(&hash)))
                            .unwrap_or_default();
                        format!(
                            "peer sent reject for {} (code {} reason {}){}",
                            reject.message, reject.code, reject.reason, suffix
                        )
                    }
                    Err(err) => format!("peer sent reject (unparseable): {err}"),
                };
                return Err(message);
            }
            _ => {
                let harvest_ref = addr_harvest
                    .as_ref()
                    .map(|(book, port)| (book.as_ref(), *port));
                handle_aux_message(peer, &command, &payload, harvest_ref).await?;
            }
        }
    }

    Ok(received)
}

struct DeferredZmqBlock {
    hash: Hash256,
    height: i32,
    block: Arc<Block>,
    txids: Vec<Hash256>,
    bytes: Arc<Vec<u8>>,
}

fn emit_zmq_block_committed(
    zmq: &zmq::ZmqPublisher,
    hash: &Hash256,
    height: i32,
    block: &Block,
    txids: &[Hash256],
    bytes: &[u8],
) {
    zmq.notify_block_committed(hash, height, Some(bytes));
    if zmq.has_topic(zmq::ZmqTopic::HashTx) || zmq.has_topic(zmq::ZmqTopic::RawTx) {
        for (tx, txid) in block.transactions.iter().zip(txids.iter()) {
            let raw = if zmq.has_topic(zmq::ZmqTopic::RawTx) {
                tx.consensus_encode().ok()
            } else {
                None
            };
            zmq.notify_tx(txid, raw.as_deref());
        }
    }
}

/// Deferred flatfile writes are allowed only inside the lifetime of a buffering
/// overlay. Once a barrier fails, leave unpublished writes sealed until restart.
struct IbdBatchGuard<'a, S: KeyValueStore + IbdBatchControl> {
    chainstate: &'a ChainState<S>,
    write_lock: &'a Mutex<()>,
    active: bool,
    flush_threshold: usize,
    deferred_zmq: Vec<DeferredZmqBlock>,
}

impl<'a, S: KeyValueStore + IbdBatchControl> IbdBatchGuard<'a, S> {
    fn enter(
        chainstate: &'a ChainState<S>,
        write_lock: &'a Mutex<()>,
        active: bool,
        flush_threshold: usize,
    ) -> Result<Self, String> {
        let active = if active {
            let store = chainstate.store();
            let _guard = write_lock.lock().map_err(|_| {
                store.halt_ibd("write lock poisoned on IBD entry");
                "write lock poisoned on IBD entry".to_string()
            })?;
            let buffering = store.enable_ibd_buffering().map_err(|err| {
                store.halt_ibd(&err.to_string());
                err.to_string()
            })?;
            if buffering {
                chainstate
                    .try_set_flatfile_sync_on_append(false)
                    .map_err(|err| {
                        store.halt_ibd(&err.to_string());
                        err.to_string()
                    })?;
            }
            buffering
        } else {
            false
        };
        Ok(Self {
            chainstate,
            write_lock,
            active,
            flush_threshold,
            deferred_zmq: Vec::new(),
        })
    }

    fn record_committed_block(
        &mut self,
        hash: Hash256,
        height: i32,
        block: Arc<Block>,
        txids: Vec<Hash256>,
        bytes: Arc<Vec<u8>>,
    ) {
        let Some(zmq) = zmq_publisher() else {
            return;
        };
        if self.active {
            self.deferred_zmq.push(DeferredZmqBlock {
                hash,
                height,
                block,
                txids,
                bytes,
            });
        } else {
            emit_zmq_block_committed(zmq, &hash, height, block.as_ref(), &txids, &bytes);
        }
    }

    fn drain_zmq(&mut self) {
        if let Some(zmq) = zmq_publisher() {
            for item in self.deferred_zmq.drain(..) {
                emit_zmq_block_committed(
                    zmq,
                    &item.hash,
                    item.height,
                    item.block.as_ref(),
                    &item.txids,
                    &item.bytes,
                );
            }
        } else {
            self.deferred_zmq.clear();
        }
    }

    fn maybe_flush_threshold(&mut self) -> Result<(), String> {
        if !self.active || self.flush_threshold == 0 {
            return Ok(());
        }
        if self.chainstate.store().ibd_dirty_bytes() < self.flush_threshold {
            return Ok(());
        }
        self.flush(false)
    }

    fn flush_and_disable(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        self.flush(true)?;
        trim_process_memory();
        Ok(())
    }

    fn flush(&mut self, finish: bool) -> Result<(), String> {
        if let Err(err) = self.sync_locked(finish) {
            // Drop must never retry an uncertain sync, including a failed
            // threshold flush. A panic during sync still takes the abort path.
            self.active = false;
            self.chainstate.store().halt_ibd(&err);
            self.deferred_zmq.clear();
            return Err(format!("IBD durability failure: {err}"));
        }
        self.active = !finish;
        self.drain_zmq();
        Ok(())
    }

    fn sync_locked(&self, finish: bool) -> Result<(), String> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| "write lock poisoned during IBD sync".to_string())?;
        if finish {
            // Restore synchronous appends before allowing any pass-through
            // writes. Block preparation can append outside the writer lock.
            self.chainstate
                .try_set_flatfile_sync_on_append(true)
                .map_err(|err| err.to_string())?;
        }
        self.chainstate.sync().map_err(|err| err.to_string())?;
        if finish {
            self.chainstate
                .store()
                .disable_clean_ibd_buffer()
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }
}

impl<S: KeyValueStore + IbdBatchControl> Drop for IbdBatchGuard<'_, S> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if thread::panicking() {
            self.chainstate.store().halt_ibd("panic during IBD batch");
        } else if let Err(err) = self.flush_and_disable() {
            log_error!("Failed to close IBD batch on early return: {err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn connect_pending<S: KeyValueStore + IbdBatchControl>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<mempool::Mempool>,
    fee_estimator: &Mutex<fee_estimator::FeeEstimator>,
    params: &ChainParams,
    flags: &ValidationFlags,
    metrics: &SyncMetrics,
    verify_settings: &VerifySettings,
    verify_pool: &VerifyPool,
    connect_metrics: &ConnectMetrics,
    write_lock: &Mutex<()>,
    recovery: &reorg::Settings,
    pending: &mut VecDeque<fluxd_consensus::Hash256>,
    received: &mut HashMap<fluxd_consensus::Hash256, ReceivedBlock>,
) -> Result<(), String> {
    if received.is_empty() {
        return Ok(());
    }

    let reject = |hash: &Hash256| {
        let _writer = write_lock
            .lock()
            .map_err(|_| "write lock poisoned".to_string())?;
        chainstate
            .reject_indexed_block(hash)
            .map_err(|err| err.to_string())
    };
    let recover = |hash, bytes: &[u8]| {
        reorg::Activation {
            chainstate,
            write_lock,
            mempool,
            fee_estimator,
            params,
            flags,
            policy: &recovery.policy,
        }
        .stage_and_run(hash, bytes, &|| recovery.cancelled())
    };
    let (event_tx, event_rx) = unbounded::<PipelineEvent>();

    let mut pre_flags = flags.clone();
    pre_flags.check_pow = false;
    pre_flags.check_pon = false;
    pre_flags.check_shielded = false;
    pre_flags.metrics = flags.metrics.clone();
    let pre_flags = Arc::new(pre_flags);
    // Prevalidation delegates shielded work to the dedicated pool. Never allow
    // missing verifying keys to turn that delegation into an unchecked success.
    if flags.check_shielded && flags.shielded_params.is_none() {
        return Err("shielded verification requires loaded parameters".into());
    }
    let shielded_enabled = flags.check_shielded;
    let shielded_params = flags.shielded_params.clone();
    let validation_metrics = flags.metrics.clone();
    let consensus = Arc::new(params.consensus.clone());

    let mut batch_blocks: Vec<(Hash256, i32, ReceivedBlock, bool)> =
        Vec::with_capacity(received.len());
    for hash in pending.iter().copied() {
        let Some(received_block) = received.remove(&hash) else {
            break;
        };
        let (height, compact_pow) = match chainstate
            .header_entry(&hash)
            .map_err(|err| err.to_string())?
        {
            Some(entry) => (entry.height, entry.height > 0 && entry.is_compact_header()),
            None => {
                if hash == params.consensus.hash_genesis_block {
                    (0, false)
                } else {
                    return Err("missing header entry for block".to_string());
                }
            }
        };
        batch_blocks.push((hash, height, received_block, compact_pow));
    }
    received.clear();

    // O(1) batch checkpoint-ancestor fast check: if the batch forms a cryptographically
    // contiguous prev_block chain and its tail block is a verified ancestor of a hardcoded
    // consensus checkpoint, every block in the batch is guaranteed to be a checkpoint ancestor.
    let batch_all_checkpoint_ancestors = flags.assume_valid_checkpoints
        && !batch_blocks.is_empty()
        && batch_blocks
            .windows(2)
            .all(|pair| pair[1].2.prev_block == pair[0].0)
        && {
            let (tail_hash, tail_height, _, _) = batch_blocks.last().expect("non-empty batch");
            chainstate
                .is_checkpoint_ancestor(tail_hash, *tail_height, &params.consensus)
                .unwrap_or(false)
        };

    let tx_schedule = verify_settings.tx_schedule(batch_blocks.len());
    let mut received_heights = HashMap::with_capacity(batch_blocks.len());
    for (hash, height, received_block, compact_pow) in batch_blocks {
        let bytes = Arc::new(received_block.bytes);
        let job = VerifyJob {
            tx_schedule,
            compact_pow,
            hash,
            height,
            bytes,
            pre_flags: Arc::clone(&pre_flags),
            consensus: Arc::clone(&consensus),
            benchmarking_public_keys: params.fluxnode.benchmarking_public_keys,
            shielded_enabled,
            shielded_params: shielded_params.clone(),
            validation_metrics: validation_metrics.clone(),
            event_tx: event_tx.clone(),
        };
        verify_pool.submit(job)?;
        received_heights.insert(hash, height);
    }
    drop(event_tx);

    let batch_len = received_heights.len();
    let use_ibd_batching = verify_settings.ibd_batch_bytes > 0 && batch_len >= IBD_BATCH_MIN_BLOCKS;
    let mut ibd_guard = IbdBatchGuard::enter(
        chainstate,
        write_lock,
        use_ibd_batching,
        verify_settings.ibd_batch_bytes,
    )?;

    let mut pending_verify = received_heights.len();
    let mut pending_shielded = 0usize;
    let mut verified: HashMap<fluxd_consensus::Hash256, VerifiedBlock> = HashMap::new();
    let mut waiting_shielded: HashMap<fluxd_consensus::Hash256, VerifiedBlock> = HashMap::new();
    let mut shielded_ready: HashSet<fluxd_consensus::Hash256> = HashSet::new();
    let mut connect_flags = flags.clone();
    if shielded_enabled {
        connect_flags.check_shielded = false;
    }
    if batch_all_checkpoint_ancestors {
        // Already proved the entire contiguous batch sits below a verified checkpoint;
        // avoid repeating per-block skip-pointer walks inside connect_block.
        connect_flags.check_script = false;
        connect_flags.assume_valid_checkpoints = false;
    }

    let mut connections = chainstate.pending_blocks(params);
    while let Some(hash) = pending.front().copied() {
        if let Some(verified_block) = verified.remove(&hash) {
            if chainstate
                .reorg_fallback()
                .map_err(|err| err.to_string())?
                .is_some()
            {
                ibd_guard.flush_and_disable()?;
                recover(hash, verified_block.bytes.as_slice())?;
                return Ok(());
            }
            let verify_start = Instant::now();
            let prepared = match connections.prepare_preverified(
                verified_block.block.as_ref(),
                verified_block.height,
                &connect_flags,
                verified_block.txids.as_slice(),
                &verified_block.preverified_fluxnode_sigs,
                verified_block.checked_solution.as_ref(),
                connect_metrics,
                verified_block.bytes.as_slice(),
            ) {
                Ok(prepared) => prepared,
                Err(fluxd_chainstate::state::ChainStateError::InvalidHeader(
                    "block does not extend best block tip",
                ))
                | Err(fluxd_chainstate::state::ChainStateError::InvalidHeader(
                    "block height does not match header index",
                )) => {
                    // Flush any buffered IBD blocks cleanly before handling a competing fork.
                    ibd_guard.flush_and_disable()?;
                    if recover(hash, verified_block.bytes.as_slice())?.disconnected {
                        return Ok(());
                    }
                    pending.pop_front();
                    continue;
                }
                Err(err) => {
                    ibd_guard.flush_and_disable()?;
                    let failure_class = err.failure_class();
                    if failure_class == BlockFailureClass::LocalError {
                        return Err(err.to_string());
                    }
                    let non_poisoning = !failure_class.is_poisoning();
                    if failure_class == BlockFailureClass::ConsensusInvalid {
                        reject(&hash)?;
                    }
                    log_warn!(
                        "rejecting peer invalid block at height {} ({}, non_poisoning={}): {}",
                        verified_block.height,
                        hash256_to_hex(&hash),
                        non_poisoning,
                        err
                    );
                    return Err(format!(
                        "peer invalid block at height {} ({}): {}",
                        verified_block.height,
                        hash256_to_hex(&hash),
                        err
                    ));
                }
            };
            metrics.record_verify(1, verify_start.elapsed());

            let commit_start = Instant::now();
            let purge = {
                let _guard = write_lock
                    .lock()
                    .map_err(|_| "write lock poisoned".to_string())?;
                match chainstate.best_block().map_err(|err| err.to_string())? {
                    // Another writer already took responsibility for this block.
                    // Never repeat announcements or publish a provisional tip.
                    Some(tip) if tip.hash == hash => {
                        pending.pop_front();
                        continue;
                    }
                    Some(tip)
                        if tip.hash == verified_block.block.header.prev_block
                            && chainstate
                                .reorg_fallback()
                                .map_err(|err| err.to_string())?
                                .is_none() =>
                    {
                        prepared.commit().map_err(|err| err.to_string())?;
                        metrics.record_commit(1, commit_start.elapsed());
                        // Finish the purge before a competing writer can disconnect
                        // and replay this block. Reuse the existing writer guard.
                        Some(purge_mempool_for_connected_block(
                            mempool,
                            verified_block.height,
                            verified_block.block.as_ref(),
                            verified_block.txids.as_slice(),
                        )?)
                    }
                    _ => None,
                }
            };
            let Some(purge) = purge else {
                ibd_guard.flush_and_disable()?;
                log_warn!(
                    "block commit tip moved at height {} ({}); attempting reorg",
                    verified_block.height,
                    hash256_to_hex(&hash)
                );
                recover(hash, verified_block.bytes.as_slice())?;
                return Ok(());
            };
            if !purge.removed_txids.is_empty() || !purge.mined_entries.is_empty() {
                let current_estimate = current_fee_estimate(chainstate);
                if let Ok(mut estimator) = fee_estimator.lock() {
                    for txid in &purge.removed_txids {
                        estimator.remove_transaction(txid);
                    }
                    estimator.process_block(
                        u32::try_from(verified_block.height.max(0)).unwrap_or(0),
                        purge.mined_entries.as_slice(),
                        current_estimate,
                    );
                }
            }
            ibd_guard.record_committed_block(
                hash,
                verified_block.height,
                verified_block.block,
                verified_block.txids,
                verified_block.bytes,
            );
            ibd_guard.maybe_flush_threshold()?;
            notify_new_block();
            announce_near_tip(chainstate, hash, verified_block.height);

            pending.pop_front();
            continue;
        }

        if !received_heights.contains_key(&hash) {
            break;
        }

        if pending_verify == 0 && pending_shielded == 0 {
            break;
        }

        let event = match event_rx.recv_timeout(Duration::from_secs(CONNECT_PIPELINE_IDLE_SECS)) {
            Ok(event) => event,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                ibd_guard.flush_and_disable()?;
                let height = received_heights.get(&hash).copied().unwrap_or(-1);
                return Err(format!(
                        "block verify pipeline stalled for {}s (height {} hash {} pending_verify {} pending_shielded {} verified {} waiting_shielded {} shielded_ready {})",
                        CONNECT_PIPELINE_IDLE_SECS,
                        height,
                        hash256_to_hex(&hash),
                        pending_verify,
                        pending_shielded,
                        verified.len(),
                        waiting_shielded.len(),
                        shielded_ready.len(),
                    ));
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            PipelineEvent::Verify(result) => {
                pending_verify = pending_verify.saturating_sub(1);
                if let Some((error, failure_class)) = result.error {
                    ibd_guard.flush_and_disable()?;
                    if failure_class == BlockFailureClass::LocalError {
                        return Err(error);
                    }
                    let non_poisoning = !failure_class.is_poisoning();
                    if failure_class == BlockFailureClass::ConsensusInvalid {
                        reject(&result.hash)?;
                    }
                    log_warn!(
                        "rejecting peer invalid block during pre-validation at height {} ({}, non_poisoning={}): {}",
                        result.height,
                        hash256_to_hex(&result.hash),
                        non_poisoning,
                        error
                    );
                    return Err(format!(
                        "peer invalid block at height {} ({}): {}",
                        result.height,
                        hash256_to_hex(&result.hash),
                        error
                    ));
                }
                let Some(block) = result.block else {
                    ibd_guard.flush_and_disable()?;
                    return Err(format!(
                        "peer invalid block decode at height {} ({})",
                        result.height,
                        hash256_to_hex(&result.hash),
                    ));
                };
                let entry = VerifiedBlock {
                    height: result.height,
                    block,
                    bytes: result.bytes,
                    txids: result.txids,
                    preverified_fluxnode_sigs: result.preverified_fluxnode_sigs,
                    checked_solution: result.checked_solution,
                };
                if result.needs_shielded {
                    if shielded_ready.remove(&result.hash) {
                        verified.insert(result.hash, entry);
                    } else {
                        pending_shielded = pending_shielded.saturating_add(1);
                        waiting_shielded.insert(result.hash, entry);
                    }
                } else {
                    verified.insert(result.hash, entry);
                }
            }
            PipelineEvent::Shielded(result) => {
                if let Some((error, failure_class)) = result.error {
                    ibd_guard.flush_and_disable()?;
                    if failure_class == BlockFailureClass::LocalError {
                        return Err(error);
                    }
                    if failure_class == BlockFailureClass::ConsensusInvalid {
                        reject(&result.hash)?;
                    }
                    log_warn!(
                        "rejecting peer invalid block (shielded verification failed for {}): {}",
                        hash256_to_hex(&result.hash),
                        error
                    );
                    return Err(format!(
                        "peer invalid block (shielded verification failed for {}): {}",
                        hash256_to_hex(&result.hash),
                        error
                    ));
                }
                if let Some(entry) = waiting_shielded.remove(&result.hash) {
                    pending_shielded = pending_shielded.saturating_sub(1);
                    verified.insert(result.hash, entry);
                } else {
                    shielded_ready.insert(result.hash);
                }
            }
        }
    }

    ibd_guard.flush_and_disable()?;
    Ok(())
}

#[derive(Default)]
struct MempoolPurgeOutcome {
    removed_txids: Vec<Hash256>,
    mined_entries: Vec<fee_estimator::BlockTxInfo>,
}

fn purge_mempool_for_connected_block(
    mempool: &Mutex<mempool::Mempool>,
    block_height: i32,
    block: &Block,
    txids: &[Hash256],
) -> Result<MempoolPurgeOutcome, String> {
    if txids.len() != block.transactions.len() {
        return Err("transaction id cache mismatch".to_string());
    }

    let mut guard = mempool
        .lock()
        .map_err(|_| "mempool lock poisoned".to_string())?;
    let next_height = block_height.saturating_add(1);
    let purged = guard.purge_for_block(block, Some(txids), next_height);

    let mut outcome = MempoolPurgeOutcome::default();
    for entry in purged.mined {
        outcome.removed_txids.push(entry.txid);
        outcome.mined_entries.push(fee_estimator::BlockTxInfo {
            fee: entry.fee,
            size: entry.size(),
            height: u32::try_from(entry.height.max(0)).unwrap_or(0),
            priority: entry.current_priority(block_height),
            was_clear_at_entry: entry.was_clear_at_entry,
        });
    }
    outcome
        .removed_txids
        .extend(purged.conflicted.into_iter().map(|entry| entry.txid));
    outcome
        .removed_txids
        .extend(purged.expired.into_iter().map(|entry| entry.txid));

    Ok(outcome)
}

async fn read_message_with_timeout(peer: &mut Peer) -> Result<(String, Vec<u8>), String> {
    read_message_with_timeout_opts(peer, READ_TIMEOUT_SECS, READ_TIMEOUT_RETRIES).await
}

async fn read_message_with_timeout_opts(
    peer: &mut Peer,
    timeout_secs: u64,
    retries: usize,
) -> Result<(String, Vec<u8>), String> {
    let retries = retries.max(1);
    for attempt in 0..retries {
        let read =
            tokio::time::timeout(Duration::from_secs(timeout_secs), peer.read_message()).await;
        match read {
            Ok(result) => return result,
            Err(_) if attempt + 1 == retries => {
                return Err("peer read timed out".to_string());
            }
            Err(_) => {
                log_debug!("peer read timed out (attempt {}/{})", attempt + 1, retries);
            }
        }
    }

    Err("peer read timed out".to_string())
}

async fn handle_aux_message(
    peer: &mut Peer,
    command: &str,
    payload: &[u8],
    addr_harvest: Option<(&AddrBook, u16)>,
) -> Result<(), String> {
    match command {
        "ping" => peer.send_message("pong", payload).await?,
        "version" => peer.send_message("verack", &[]).await?,
        "addr" => {
            if let Some((addr_book, default_port)) = addr_harvest {
                let _ = harvest_addr_payload(addr_book, payload, default_port);
            }
        }
        "addrv2" => {
            if let Some((addr_book, default_port)) = addr_harvest {
                let _ = harvest_addrv2_payload(addr_book, payload, default_port);
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_args(default_tui: bool) -> Result<CliAction, String> {
    parse_args_from(std::env::args().skip(1), default_tui)
}

fn project_root_from_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for ancestor in exe.ancestors() {
        if ancestor.file_name().and_then(|value| value.to_str()) == Some("target") {
            return ancestor.parent().map(|path| path.to_path_buf());
        }
    }
    None
}

#[cfg(unix)]
fn current_effective_uid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

#[cfg(unix)]
fn path_owned_by_current_uid(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = current_effective_uid();
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return false;
        }
        return meta.uid() == uid;
    }
    // If the target directory does not exist yet, verify the nearest existing ancestor is owned
    // by the current UID and is not a symlink.
    let mut cur = path.parent();
    while let Some(ancestor) = cur {
        if let Ok(meta) = fs::symlink_metadata(ancestor) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return false;
            }
            return meta.uid() == uid;
        }
        cur = ancestor.parent();
    }
    false
}

#[cfg(not(unix))]
fn path_owned_by_current_uid(_path: &Path) -> bool {
    true
}

// Avoid mutating process-wide environment variables during parallel unit tests.
// Resolve both the pointer and the fallback data directory inside the same private root.
#[cfg(test)]
fn test_config_root() -> PathBuf {
    thread_local! {
        static ROOT: tempfile::TempDir = tempfile::tempdir().expect("temporary config root");
    }
    ROOT.with(|dir| dir.path().to_owned())
}

#[cfg(test)]
fn config_home() -> Option<std::ffi::OsString> {
    Some(test_config_root().into_os_string())
}

#[cfg(not(test))]
fn config_home() -> Option<std::ffi::OsString> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
}

#[cfg(test)]
fn xdg_config_home() -> Option<std::ffi::OsString> {
    Some(test_config_root().join(".config").into_os_string())
}

#[cfg(not(test))]
fn xdg_config_home() -> Option<std::ffi::OsString> {
    std::env::var_os("XDG_CONFIG_HOME")
}

#[cfg(feature = "operator")]
pub(crate) fn user_datadir_pointer_path() -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home() {
        let xdg_path = PathBuf::from(&xdg);
        if !xdg.is_empty() && xdg_path.is_absolute() {
            return Some(xdg_path.join("fluxd-rust").join(DATADIR_POINTER_FILE_NAME));
        }
    }
    if let Some(home) = config_home() {
        if !home.is_empty() {
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("fluxd-rust")
                    .join(DATADIR_POINTER_FILE_NAME),
            );
        }
    }
    None
}

fn default_datadir_pointer_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(xdg) = xdg_config_home() {
        let xdg_path = PathBuf::from(&xdg);
        if !xdg.is_empty() && xdg_path.is_absolute() {
            candidates.push(xdg_path.join("fluxd-rust").join(DATADIR_POINTER_FILE_NAME));
        }
    }
    if let Some(home) = config_home() {
        if !home.is_empty() {
            let home_path = PathBuf::from(home);
            candidates.push(
                home_path
                    .join(".config")
                    .join("fluxd-rust")
                    .join(DATADIR_POINTER_FILE_NAME),
            );
            candidates.push(
                home_path
                    .join(".fluxd-rust")
                    .join(DATADIR_POINTER_FILE_NAME),
            );
        }
    }
    candidates
}

fn read_datadir_pointer(pointer: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(pointer).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if !path_owned_by_current_uid(pointer) {
        return None;
    }
    let contents = fs::read_to_string(pointer).ok()?;
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let candidate = PathBuf::from(line);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            let base = pointer.parent()?;
            base.join(candidate)
        };
        if !path_owned_by_current_uid(&resolved) {
            return None;
        }
        return Some(resolved);
    }
    None
}

pub(crate) fn resolve_default_data_dir() -> PathBuf {
    // Only trust data-dir pointers under the user's XDG config / $HOME directory (never CWD
    // or executable directories) and verify UID ownership on Unix.
    let trusted_candidates = default_datadir_pointer_candidates();
    for candidate in &trusted_candidates {
        if let Some(dir) = read_datadir_pointer(candidate) {
            return dir;
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        let cwd_pointer = cwd.join(DATADIR_POINTER_FILE_NAME);
        if cwd_pointer.is_file() && !trusted_candidates.iter().any(|p| p == &cwd_pointer) {
            static WARNED_CWD_POINTER: std::sync::Once = std::sync::Once::new();
            WARNED_CWD_POINTER.call_once(|| {
                eprintln!(
                    "Warning: ignoring untrusted {} in current working directory; pass --data-dir or move the pointer under ~/.config/fluxd-rust/{}",
                    DATADIR_POINTER_FILE_NAME,
                    DATADIR_POINTER_FILE_NAME,
                );
            });
        }
    }

    if let Some(home) = config_home() {
        if !home.is_empty() {
            let home_dir = PathBuf::from(home).join(".fluxd-rust");
            if cfg!(test) || home_dir.exists() {
                return home_dir;
            }
            if let Some(root) = project_root_from_exe() {
                let legacy = root.join(DEFAULT_DATA_DIR);
                if legacy.exists() {
                    return legacy;
                }
            }
            return home_dir;
        }
    }

    if let Some(root) = project_root_from_exe() {
        return root.join(DEFAULT_DATA_DIR);
    }
    PathBuf::from(DEFAULT_DATA_DIR)
}

fn parse_cli_bool(flag: &str, opt_val: Option<&str>) -> Result<bool, String> {
    match opt_val {
        None => Ok(true),
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!(
                "invalid boolean value '{v}' for '{flag}' (expected 1|0|true|false)"
            )),
        },
    }
}

/// Normalizes C++ `fluxd` single-dash (`-datadir=/path`, `-daemon`, `-fluxnode=1`) and
/// GNU `--key=value` CLI arguments into the canonical flag stream expected by `parse_args_from`
/// and `cli::try_parse_simple_command`.
fn normalize_cli_args(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let stop_after_positional = raw
        .first()
        .is_some_and(|cmd| matches!(cmd.as_str(), "rpc" | "ssp" | "pq" | "nodes" | "fusion"));
    let mut passthrough = false;
    let mut expect_flag_value = false;
    for (idx, arg) in raw.iter().enumerate() {
        if passthrough {
            out.push(arg.clone());
            continue;
        }
        if expect_flag_value {
            out.push(arg.clone());
            expect_flag_value = false;
            continue;
        }
        if idx > 0 && stop_after_positional && !arg.starts_with('-') {
            out.push(arg.clone());
            passthrough = true;
            continue;
        }
        // Keep short single-letter flags (`-d`, `-h`, `-v`) and negative numbers (`-5`, `-100`) untouched.
        if !arg.starts_with('-') || arg.len() <= 2 || arg[1..].chars().all(|c| c.is_ascii_digit()) {
            out.push(arg.clone());
            continue;
        }
        let is_double = arg.starts_with("--");
        let stripped = if is_double { &arg[2..] } else { &arg[1..] };
        let (raw_key, opt_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        let key_lower = raw_key.to_ascii_lowercase();

        // Map C++ `fluxd` flag names / aliases to canonical `fluxd-rust` flags.
        let mut push_kv = |canonical: &str| {
            out.push(canonical.to_string());
            if let Some(v) = opt_val {
                out.push(v.to_string());
            } else {
                expect_flag_value = true;
            }
        };
        match key_lower.as_str() {
            "datadir" | "data-dir" => push_kv("--data-dir"),
            "conf" => push_kv("--conf"),
            "daemon" | "background" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--daemon".to_string());
                } else {
                    out.push("--no-daemon".to_string());
                }
            }
            "testnet" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--testnet".to_string());
                }
            }
            "regtest" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--regtest".to_string());
                }
            }
            "lite" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--lite".to_string());
                } else {
                    out.push("--full".to_string());
                }
            }
            "prune" => match opt_val {
                None => out.push("--lite".to_string()),
                Some(v) => match parse_cli_bool(arg, Some(v)) {
                    Ok(true) => out.push("--lite".to_string()),
                    Ok(false) => out.push("--full".to_string()),
                    Err(_) => match v.trim().parse::<u64>() {
                        Ok(0) => out.push("--full".to_string()),
                        Ok(_) => out.push("--lite".to_string()),
                        Err(_) => {
                            return Err(format!(
                                "invalid prune value '{v}' for '{arg}' (expected 0|1|true|false|<MB>)"
                            ));
                        }
                    },
                },
            },
            "insightexplorer" | "explorer" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--explorer".to_string());
                }
            }
            "tor" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--tor".to_string());
                } else {
                    out.push("--no-tor".to_string());
                }
            }
            "tor-listen" | "torlisten" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--tor-listen".to_string());
                } else {
                    out.push("--no-tor-listen".to_string());
                }
            }
            "tor-control" | "torcontrol" => push_kv("--tor-control"),
            "allow-remote-tor-control" | "allowremotetorcontrol" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--allow-remote-tor-control".to_string());
                } else {
                    out.push("--no-allow-remote-tor-control".to_string());
                }
            }
            "tor-allow-null-auth" | "torallownullauth" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--tor-allow-null-auth".to_string());
                } else {
                    out.push("--no-tor-allow-null-auth".to_string());
                }
            }
            "tor-password" | "torpassword" => push_kv("--tor-password"),
            "tor-password-file" | "torpasswordfile" => push_kv("--tor-password-file"),
            "tor-cookie" | "torcookie" => push_kv("--tor-cookie"),
            "allow-non-loopback-in-tor" | "allownonloopbackintor" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--allow-non-loopback-in-tor".to_string());
                } else {
                    out.push("--no-allow-non-loopback-in-tor".to_string());
                }
            }
            "v2transport" | "v2-transport" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--v2transport".to_string());
                } else {
                    out.push("--no-v2transport".to_string());
                }
            }
            "nov2transport" | "no-v2transport" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--no-v2transport".to_string());
                } else {
                    out.push("--v2transport".to_string());
                }
            }
            "v2only" | "v2-only" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--v2-only".to_string());
                } else {
                    out.push("--no-v2-only".to_string());
                }
            }
            "proxy" => push_kv("--proxy"),
            "externalip" | "external-ip" => push_kv("--external-ip"),
            "port" => push_kv("--port"),
            "bind" | "p2p-addr" | "p2paddr" => push_kv("--p2p-addr"),
            "addnode" => push_kv("--addnode"),
            "assumeutxocheckpoint" | "assumeutxo-checkpoint" => push_kv("--assumeutxo-checkpoint"),
            "background-verify" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--background-verify".to_string());
                }
            }
            "dbcache" | "db-cache-mb" => push_kv("--db-cache-mb"),
            "maxmempool" | "mempool-max-mb" => push_kv("--mempool-max-mb"),
            "rpcport" | "rpc-port" => push_kv("--rpc-port"),
            "rpcbind" | "rpc-bind" => push_kv("--rpc-bind"),
            "rpccookiefile" | "rpc-cookie-file" => push_kv("--rpc-cookie-file"),
            "rpcinfofile" | "rpc-info-file" => push_kv("--rpc-info-file"),
            "rpc-addr" => push_kv("--rpc-addr"),
            "reindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--reindex".to_string());
                }
            }
            "resync" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--resync".to_string());
                }
            }
            "txindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--txindex".to_string());
                }
            }
            "spentindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--spentindex".to_string());
                }
            }
            "addressindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--addressindex".to_string());
                }
            }
            "timestampindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--timestampindex".to_string());
                }
            }
            "blockfilterindex" => {
                let enabled = match opt_val {
                    Some(v) if v.trim().eq_ignore_ascii_case("basic") => true,
                    other => parse_cli_bool(arg, other)?,
                };
                if enabled {
                    out.push("--blockfilterindex".to_string());
                } else {
                    out.push("--no-blockfilterindex".to_string());
                }
            }
            "reindex-timestampindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--reindex-timestampindex".to_string());
                }
            }
            "reindex-blockfilterindex" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--reindex-blockfilterindex".to_string());
                }
            }
            "fluxnode" | "zelnode" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--fluxnode".to_string());
                }
            }
            "fluxnodeprivkey" | "zelnodeprivkey" => push_kv("--fluxnodeprivkey"),
            "fluxnodeoutpoint" | "zelnodeoutpoint" => push_kv("--fluxnodeoutpoint"),
            "fluxnodeindex" | "zelnodeindex" => push_kv("--fluxnodeindex"),
            "fluxbenchdpath" | "fluxbenchd-path" => push_kv("--fluxbenchd-path"),
            "fluxbenchclipath" | "fluxbench-cli-path" => push_kv("--fluxbench-cli-path"),
            "arcane" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--arcane".to_string());
                }
            }
            "ponminter" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--pon-minter".to_string());
                } else {
                    out.push("--no-pon-minter".to_string());
                }
            }
            "rpcuser" | "rpc-user" => push_kv("--rpc-user"),
            "rpcpassword" | "rpc-pass" => push_kv("--rpc-pass"),
            "rpcallowip" | "rpc-allow-ip" => push_kv("--rpc-allow-ip"),
            "exportdir" | "export-dir" => push_kv("--export-dir"),
            "maxconnections" | "max-connections" => push_kv("--max-connections"),
            "listen" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--p2p-listen".to_string());
                } else {
                    out.push("--no-p2p-listen".to_string());
                }
            }
            "zmqpubhashblock"
            | "zmqpubhashtx"
            | "zmqpubrawblock"
            | "zmqpubrawtx"
            | "zmqpubhashblockheight"
            | "zmqpubchainreorg"
            | "zmqpubcheckedblock"
            | "zmqpubfluxnodelistdelta"
            | "zmqpubfluxnodestatus" => {
                let flag = format!("--{key_lower}");
                push_kv(&flag);
            }
            "ssprelay" | "ssp-relay" => push_kv("--ssp-relay"),
            "ssprelayserver" | "ssp-relay-server" => push_kv("--ssp-relay-server"),
            "fusionapi" | "fusion-api" => push_kv("--fusion-api"),
            "electrumaddr" | "electrum-addr" => push_kv("--electrum-addr"),
            "esploraaddr" | "esplora-addr" => push_kv("--esplora-addr"),
            "esplora" => {
                if parse_cli_bool(arg, opt_val)? {
                    out.push("--esplora".to_string());
                } else {
                    out.push("--no-esplora".to_string());
                }
            }
            "watchfluxnode" | "watch-fluxnode" => push_kv("--watch-fluxnode"),
            "watchwebhook" | "watch-webhook" => push_kv("--watch-webhook"),
            "watchwebhookformat" | "watch-webhook-format" => push_kv("--watch-webhook-format"),
            "watchconfirmwarnblocks" | "watch-confirm-warn-blocks" => {
                push_kv("--watch-confirm-warn-blocks")
            }
            // C++ `fluxd` compatibility no-op flags accepted in systemd / FluxOS scripts.
            "server" | "printtoconsole" | "shrinkdebugfile" => {
                let _ = parse_cli_bool(arg, opt_val)?;
            }
            _ => {
                if is_double {
                    if let Some(v) = opt_val {
                        out.push(format!("--{raw_key}"));
                        out.push(v.to_string());
                    } else {
                        out.push(arg.clone());
                    }
                } else {
                    out.push(arg.clone());
                }
            }
        }
    }
    Ok(out)
}

fn parse_args_from<I>(raw_args: I, default_tui: bool) -> Result<CliAction, String>
where
    I: IntoIterator<Item = String>,
{
    let raw_vec: Vec<String> = raw_args.into_iter().collect();
    #[cfg(feature = "operator")]
    if raw_vec.first().map(String::as_str) == Some("cold") {
        if let Some(simple_cmd) = cli::try_parse_simple_command(&raw_vec)? {
            return Ok(CliAction::Simple(simple_cmd));
        }
    }
    let normalized_args = normalize_cli_args(&raw_vec)?;
    #[cfg(feature = "operator")]
    if let Some(simple_cmd) = cli::try_parse_simple_command(&normalized_args)? {
        return Ok(CliAction::Simple(simple_cmd));
    }

    let mut backend = Backend::Fjall;
    let mut node_mode = NodeMode::Full;
    let mut node_mode_set = false;
    let mut profile: Option<RunProfile> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut conf_path: Option<PathBuf> = None;
    let mut params_dir: Option<PathBuf> = None;
    let mut fetch_params = false;
    let mut no_fetch_params = false;
    #[cfg(feature = "operator")]
    let mut background = false;
    #[cfg(feature = "operator")]
    let mut daemon_disabled = false;
    #[cfg(feature = "operator")]
    let mut headless_set = false;
    let mut reindex = false;
    let mut resync = false;
    let mut reindex_txindex = false;
    let mut reindex_spentindex = false;
    let mut reindex_addressindex = false;
    let mut reindex_timestampindex = false;
    let mut reindex_blockfilterindex = false;
    let mut index_tx = false;
    let mut index_tx_set = false;
    let mut index_spent = false;
    let mut index_spent_set = false;
    let mut index_address = false;
    let mut index_address_set = false;
    let mut index_timestamp = false;
    let mut index_timestamp_set = false;
    let mut block_filter_index = false;
    let mut block_filter_index_set = false;
    let mut db_info = false;
    let mut db_info_keys = false;
    let mut db_integrity = false;
    let mut snapshot_action: Option<SnapshotAction> = None;
    let mut snapshot_expected_checksum: Option<String> = None;
    let mut snapshot_background_verify = false;
    let mut snapshot_allow_unverified = false;
    let mut assumeutxo_checkpoint_specs: Vec<String> = Vec::new();
    let mut assumeutxo_checkpoint_seen: HashSet<String> = HashSet::new();
    let mut scan_flatfiles = false;
    let mut scan_supply = false;
    let mut scan_fluxnodes = false;
    let mut debug_fluxnode_payee_script: Option<Vec<u8>> = None;
    let mut debug_fluxnode_payout_height: Option<i32> = None;
    let mut debug_fluxnode_payee_candidates: Option<DebugFluxnodePayeeCandidates> = None;
    let mut check_script = true;
    let mut regtest_pon = false;
    let mut assume_valid_checkpoints = true;
    let mut assume_valid_set = false;
    let mut log_level = logging::Level::Info;
    let mut log_level_set = false;
    let mut log_level_explicit = false;
    let mut log_format = logging::Format::Text;
    let mut log_format_set = false;
    let mut log_timestamps = true;
    let mut log_timestamps_set = false;
    let mut p2p_listen = true;
    let mut p2p_listen_set = false;
    let mut v2_transport = true;
    let mut v2_transport_set = false;
    let mut v2_only = false;
    let mut v2_only_set = false;
    let mut p2p_addr: Option<SocketAddr> = None;
    let mut p2p_addr_set = false;
    let mut p2p_bind_explicit = false;
    let mut p2p_port_cli: Option<u16> = None;
    let mut tor = false;
    let mut tor_set = false;
    let mut tor_listen = false;
    let mut tor_listen_set = false;
    let mut tor_control: Option<SocketAddr> = None;
    let mut tor_control_set = false;
    let mut allow_remote_tor_control = false;
    let mut allow_remote_tor_control_set = false;
    let mut tor_allow_null_auth = false;
    let mut tor_allow_null_auth_set = false;
    let mut tor_password: Option<zeroize::Zeroizing<String>> = None;
    let mut tor_password_set = false;
    let mut tor_password_from_argv = false;
    let mut tor_password_file: Option<PathBuf> = None;
    let mut tor_password_file_set = false;
    let mut tor_cookie: Option<PathBuf> = None;
    let mut tor_cookie_set = false;
    let mut allow_non_loopback_in_tor = false;
    let mut allow_non_loopback_in_tor_set = false;
    let mut proxy: Option<SocketAddr> = None;
    let mut proxy_set = false;
    let mut external_ip: Option<IpAddr> = None;
    let mut external_ip_set = false;
    let mut rpc_addr: Option<SocketAddr> = None;
    let mut rpc_addr_set = false;
    let mut rpc_bind_cli: Option<IpAddr> = None;
    let mut rpc_port_cli: Option<u16> = None;
    let mut rpc_user: Option<String> = None;
    let mut rpc_user_set = false;
    let mut rpc_pass: Option<String> = None;
    let mut rpc_pass_set = false;
    let mut rpc_cookie_file: Option<PathBuf> = None;
    let mut rpc_cookie_file_set = false;
    let mut rpc_info_file: Option<PathBuf> = None;
    let mut rpc_info_file_set = false;
    let mut export_dir: Option<PathBuf> = None;
    let mut export_dir_set = false;
    let mut rpc_allow_ips: Vec<String> = Vec::new();
    let mut zmq_config = zmq::ZmqConfig::default();
    let mut network = Network::Mainnet;
    let mut network_set = false;
    let mut getdata_batch: usize = DEFAULT_GETDATA_BATCH;
    let mut getdata_batch_set = false;
    let mut block_peers: usize = DEFAULT_BLOCK_PEERS;
    let mut block_peers_set = false;
    let mut header_peers: usize = DEFAULT_HEADER_PEERS;
    let mut header_peers_set = false;
    let mut header_lead: i32 = DEFAULT_HEADER_LEAD;
    let mut header_lead_set = false;
    let mut header_peer_addrs: Vec<String> = Vec::new();
    let mut addnode_nodes: Vec<String> = Vec::new();
    let mut addnode_nodes_seen: HashSet<String> = HashSet::new();
    let mut max_connections: usize = DEFAULT_MAX_CONNECTIONS;
    let mut max_connections_set = false;
    let mut tx_peers: usize = DEFAULT_TX_PEERS;
    let mut tx_peers_set = false;
    let mut inflight_per_peer: usize = DEFAULT_INFLIGHT_PER_PEER;
    let mut inflight_per_peer_set = false;
    let mut require_standard: Option<bool> = None;
    let mut min_relay_fee_per_kb: i64 = 100;
    let mut min_relay_fee_per_kb_set = false;
    let mut limit_free_relay_kb_per_minute: u64 = 500;
    let mut limit_free_relay_kb_per_minute_set = false;
    let mut miner_address: Option<String> = None;
    let mut miner_address_set = false;
    let mut tx_confirm_target: u32 = DEFAULT_TX_CONFIRM_TARGET;
    let mut tx_confirm_target_set = false;
    let mut mempool_max_mb: u64 = DEFAULT_MEMPOOL_MAX_MB;
    let mut mempool_max_mb_set = false;
    let mut mempool_persist_interval_secs: u64 = DEFAULT_MEMPOOL_PERSIST_INTERVAL_SECS;
    let mut mempool_persist_interval_set = false;
    let mut fee_estimates_persist_interval_secs: u64 = DEFAULT_FEE_ESTIMATES_PERSIST_INTERVAL_SECS;
    let mut fee_estimates_persist_interval_set = false;
    let mut status_interval_secs: u64 = 15;
    let mut status_interval_set = false;
    let mut tui = cfg!(feature = "operator")
        && default_tui
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    #[cfg(feature = "operator")]
    let mut tui_explicit = false;
    #[cfg(feature = "operator")]
    let mut tui_privacy = false;
    #[cfg(feature = "operator")]
    let mut tui_attach: Option<String> = None;
    let mut dashboard_addr: Option<SocketAddr> = None;
    let mut electrum_addr: Option<SocketAddr> = None;
    let mut electrum_addr_set = false;
    let mut esplora_addr: Option<SocketAddr> = None;
    let mut esplora_addr_set = false;
    let mut esplora_enabled = false;
    let mut esplora_enabled_set = false;
    let mut db_cache_mb: u64 = DEFAULT_DB_CACHE_MB;
    let mut db_cache_set = false;
    let mut db_write_buffer_mb: u64 = DEFAULT_DB_WRITE_BUFFER_MB;
    let mut db_journal_mb: u64 = DEFAULT_DB_JOURNAL_MB;
    let mut db_memtable_mb: u64 = DEFAULT_DB_MEMTABLE_MB;
    let mut db_flush_workers: usize = DEFAULT_DB_FLUSH_WORKERS;
    let mut db_compaction_workers: usize = DEFAULT_DB_COMPACTION_WORKERS;
    let mut db_write_buffer_set = false;
    let mut db_journal_set = false;
    let mut db_memtable_set = false;
    let mut db_flush_workers_set = false;
    let mut db_compaction_workers_set = false;
    let mut db_fsync_ms = FjallOptions::default().fsync_ms;
    let mut utxo_cache_entries: usize = DEFAULT_UTXO_CACHE_ENTRIES;
    let mut utxo_cache_entries_set = false;
    let mut header_verify_workers: usize = 0;
    let mut header_verify_workers_set = false;
    let mut verify_workers: usize = 0;
    let mut verify_workers_set = false;
    let mut verify_queue: usize = 0;
    let mut verify_queue_set = false;
    let mut shielded_workers: usize = 0;
    let mut shielded_workers_set = false;
    let mut ibd_batch_mb: u64 = DEFAULT_IBD_BATCH_MB;
    let mut ibd_batch_mb_set = false;
    let mut active_fluxnode = active_fluxnode::ActiveFluxnodeConfig {
        pon_minter: true,
        ..Default::default()
    };
    let mut active_fluxnode_enabled_set = false;
    let mut active_fluxnode_arcane_set = false;
    let mut active_fluxnode_pon_minter_set = false;
    #[cfg(feature = "operator")]
    let mut ssp_relay_url = ssp::DEFAULT_SSP_RELAY_URL.to_string();
    #[cfg(feature = "operator")]
    let mut ssp_relay_url_set = false;
    #[cfg(feature = "operator")]
    let mut ssp_relay_server: Option<SocketAddr> = None;
    #[cfg(feature = "operator")]
    let mut ssp_relay_server_set = false;
    #[cfg(feature = "operator")]
    let mut fusion_api_url = fusion::DEFAULT_FUSION_API_URL.to_string();
    #[cfg(feature = "operator")]
    let mut fusion_api_url_set = false;
    #[cfg(feature = "operator")]
    let mut watchtower_targets: Vec<watchtower::WatchTarget> = Vec::new();
    #[cfg(feature = "operator")]
    let mut watchtower_target_keys: HashSet<String> = HashSet::new();
    #[cfg(feature = "operator")]
    let mut watchtower_webhook_url: Option<String> = None;
    #[cfg(feature = "operator")]
    let mut watchtower_webhook_url_set = false;
    #[cfg(feature = "operator")]
    let mut watchtower_webhook_format = watchtower::WebhookFormat::Auto;
    #[cfg(feature = "operator")]
    let mut watchtower_webhook_format_set = false;
    #[cfg(feature = "operator")]
    let mut watchtower_confirm_warn_blocks: u32 = watchtower::DEFAULT_CONFIRM_WARN_BLOCKS;
    #[cfg(feature = "operator")]
    let mut watchtower_confirm_warn_blocks_set = false;
    #[cfg(feature = "operator")]
    let normalized_for_forward = normalized_args.clone();
    let mut args = normalized_args.into_iter().peekable();

    if let Some(first) = args.peek().map(|value| value.as_str()) {
        match first {
            "help" => {
                let _ = args.next();
                if args
                    .peek()
                    .is_some_and(|v| v == "--all" || v == "all" || v == "advanced")
                {
                    return Ok(CliAction::PrintAdvancedHelp);
                }
                return Ok(CliAction::PrintHelp);
            }
            "version" => return Ok(CliAction::PrintVersion),
            "start" => {
                let _ = args.next();
            }
            "lite" => {
                node_mode = NodeMode::Lite;
                node_mode_set = true;
                let _ = args.next();
            }
            #[cfg(feature = "operator")]
            "tui" => {
                tui = true;
                tui_explicit = true;
                let _ = args.next();
            }
            "reindex" => {
                reindex = true;
                tui = false;
                let _ = args.next();
            }
            "resync" => {
                resync = true;
                tui = false;
                let _ = args.next();
            }
            "db-info" => {
                db_info = true;
                let _ = args.next();
            }
            "db-info-keys" => {
                db_info = true;
                db_info_keys = true;
                let _ = args.next();
            }
            "db-integrity" => {
                db_integrity = true;
                let _ = args.next();
            }
            "snapshot" => {
                let _ = args.next();
                let sub = args.next().ok_or_else(|| {
                    "missing snapshot subcommand (expected export, import, inspect or serve)"
                        .to_string()
                })?;
                let mut file = || {
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| format!("missing file path for `snapshot {sub} <file>`"))
                };
                tui = false;
                match sub.as_str() {
                    "serve" => snapshot_action = Some(SnapshotAction::Serve),
                    "export" => snapshot_action = Some(SnapshotAction::Export(file()?)),
                    "import" => snapshot_action = Some(SnapshotAction::Import(file()?)),
                    "inspect" => return Ok(CliAction::SnapshotInspect(file()?)),
                    other => {
                        return Err(format!(
                            "unknown snapshot subcommand '{other}' (expected export | import | inspect | serve)"
                        ));
                    }
                }
            }
            "scan-flatfiles" => {
                scan_flatfiles = true;
                let _ = args.next();
            }
            "scan-supply" => {
                scan_supply = true;
                let _ = args.next();
            }
            "scan-fluxnodes" => {
                scan_fluxnodes = true;
                let _ = args.next();
            }
            _ => {}
        }
    }
    while let Some(arg) = args.next() {
        #[cfg(not(feature = "operator"))]
        validator::check_option(&arg)?;
        match arg.as_str() {
            "--backend" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --backend\n{}", usage()))?;
                backend = Backend::parse(&value)
                    .ok_or_else(|| format!("invalid backend '{value}'\n{}", usage()))?;
            }
            "--node-mode" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --node-mode\n{}", usage()))?;
                node_mode = NodeMode::parse(&value).ok_or_else(|| {
                    format!(
                        "invalid node mode '{value}' (expected full|lite)\n{}",
                        usage()
                    )
                })?;
                node_mode_set = true;
            }
            "--lite" => {
                node_mode = NodeMode::Lite;
                node_mode_set = true;
            }
            "--full" => {
                node_mode = NodeMode::Full;
                node_mode_set = true;
            }
            "--data-dir" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --data-dir\n{}", usage()))?;
                data_dir = Some(PathBuf::from(value));
            }
            "--conf" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --conf\n{}", usage()))?;
                conf_path = Some(PathBuf::from(value));
            }
            "--params-dir" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --params-dir\n{}", usage()))?;
                params_dir = Some(PathBuf::from(value));
            }
            "--expected-checksum" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --expected-checksum\n{}", usage()))?;
                snapshot_expected_checksum = Some(value);
            }
            arg if arg.starts_with("--expected-checksum=") => {
                let value = arg.strip_prefix("--expected-checksum=").unwrap_or("");
                if value.is_empty() {
                    return Err(format!(
                        "missing value for --expected-checksum\n{}",
                        usage()
                    ));
                }
                snapshot_expected_checksum = Some(value.to_string());
            }
            "--background-verify" => {
                snapshot_background_verify = true;
            }
            "--allow-unverified-snapshot" => {
                snapshot_allow_unverified = true;
            }
            "--assumeutxo-checkpoint" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --assumeutxo-checkpoint\n{}", usage())
                })?;
                let spec = value.trim().to_string();
                if spec.is_empty() {
                    return Err(format!(
                        "missing value for --assumeutxo-checkpoint\n{}",
                        usage()
                    ));
                }
                if assumeutxo_checkpoint_seen.insert(spec.clone()) {
                    assumeutxo_checkpoint_specs.push(spec);
                }
            }
            arg if arg.starts_with("--assumeutxo-checkpoint=") => {
                let value = arg.strip_prefix("--assumeutxo-checkpoint=").unwrap_or("");
                let spec = value.trim().to_string();
                if spec.is_empty() {
                    return Err(format!(
                        "missing value for --assumeutxo-checkpoint\n{}",
                        usage()
                    ));
                }
                if assumeutxo_checkpoint_seen.insert(spec.clone()) {
                    assumeutxo_checkpoint_specs.push(spec);
                }
            }
            "--profile" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --profile\n{}", usage()))?;
                if value.eq_ignore_ascii_case("auto") {
                    profile = None;
                } else {
                    profile = Some(RunProfile::parse(&value).ok_or_else(|| {
                        format!(
                            "invalid profile '{value}' (expected auto|low-ram|balanced|fast)\n{}",
                            usage()
                        )
                    })?);
                }
            }
            "--low-ram" => {
                profile = Some(RunProfile::Low);
            }
            "--fast" => {
                profile = Some(RunProfile::High);
            }
            "--fetch-params" => {
                fetch_params = true;
            }
            "--no-fetch-params" => {
                no_fetch_params = true;
            }
            #[cfg(feature = "operator")]
            "-d" | "--daemon" | "--background" => {
                background = true;
                daemon_disabled = false;
                tui = false;
            }
            #[cfg(feature = "operator")]
            "--no-daemon" => {
                background = false;
                daemon_disabled = true;
            }
            "--headless" | "--no-tui" => {
                tui = false;
                #[cfg(feature = "operator")]
                {
                    headless_set = true;
                }
            }
            "--testnet" => {
                network = Network::Testnet;
                network_set = true;
            }
            "--regtest" => {
                network = Network::Regtest;
                network_set = true;
            }
            "--reindex" => {
                reindex = true;
            }
            "--resync" => {
                resync = true;
            }
            "--reindex-txindex" => {
                reindex_txindex = true;
            }
            "--reindex-spentindex" => {
                reindex_spentindex = true;
            }
            "--reindex-addressindex" => {
                reindex_addressindex = true;
            }
            "--reindex-timestampindex" => {
                reindex_timestampindex = true;
            }
            "--reindex-blockfilterindex" => {
                reindex_blockfilterindex = true;
            }
            "--explorer" | "--insightexplorer" => {
                index_tx = true;
                index_tx_set = true;
                index_spent = true;
                index_spent_set = true;
                index_address = true;
                index_address_set = true;
                index_timestamp = true;
                index_timestamp_set = true;
                block_filter_index = true;
                block_filter_index_set = true;
            }
            "--txindex" => {
                index_tx = true;
                index_tx_set = true;
            }
            "--spentindex" => {
                index_spent = true;
                index_spent_set = true;
            }
            "--addressindex" => {
                index_address = true;
                index_address_set = true;
            }
            "--timestampindex" => {
                index_timestamp = true;
                index_timestamp_set = true;
            }
            "--blockfilterindex" => {
                block_filter_index = true;
                block_filter_index_set = true;
            }
            "--no-blockfilterindex" => {
                block_filter_index = false;
                block_filter_index_set = true;
            }
            "--db-info" => {
                db_info = true;
            }
            "--db-info-keys" => {
                db_info = true;
                db_info_keys = true;
            }
            "--db-integrity" => {
                db_integrity = true;
            }
            "--scan-flatfiles" => {
                scan_flatfiles = true;
            }
            "--scan-supply" => {
                scan_supply = true;
            }
            "--scan-fluxnodes" => {
                scan_fluxnodes = true;
            }
            "--debug-fluxnode-payee-script" => {
                let value = args.next().ok_or_else(|| {
                    format!(
                        "missing value for --debug-fluxnode-payee-script\n{}",
                        usage()
                    )
                })?;
                debug_fluxnode_payee_script = Some(parse_hex_bytes(&value).ok_or_else(|| {
                    format!(
                        "invalid script hex for --debug-fluxnode-payee-script\n{}",
                        usage()
                    )
                })?);
            }
            "--debug-fluxnode-payouts" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --debug-fluxnode-payouts\n{}", usage())
                })?;
                debug_fluxnode_payout_height = Some(value.parse::<i32>().map_err(|_| {
                    format!("invalid height for --debug-fluxnode-payouts\n{}", usage())
                })?);
            }
            "--debug-fluxnode-payee-candidates" => {
                let tier = args.next().ok_or_else(|| {
                    format!(
                        "missing tier for --debug-fluxnode-payee-candidates\n{}",
                        usage()
                    )
                })?;
                let height = args.next().ok_or_else(|| {
                    format!(
                        "missing height for --debug-fluxnode-payee-candidates\n{}",
                        usage()
                    )
                })?;
                let tier = tier.parse::<u8>().map_err(|_| {
                    format!(
                        "invalid tier for --debug-fluxnode-payee-candidates\n{}",
                        usage()
                    )
                })?;
                let height = height.parse::<i32>().map_err(|_| {
                    format!(
                        "invalid height for --debug-fluxnode-payee-candidates\n{}",
                        usage()
                    )
                })?;
                debug_fluxnode_payee_candidates = Some(DebugFluxnodePayeeCandidates {
                    tier,
                    height,
                    limit: 50,
                });
            }
            "--log-level" | "--loglevel" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --log-level\n{}", usage()))?;
                log_level = logging::Level::parse(&value)
                    .ok_or_else(|| format!("invalid log level '{value}'\n{}", usage()))?;
                log_level_set = true;
                log_level_explicit = true;
            }
            "--log-format" | "--logformat" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --log-format\n{}", usage()))?;
                log_format = logging::Format::parse(&value)
                    .ok_or_else(|| format!("invalid log format '{value}'\n{}", usage()))?;
                log_format_set = true;
            }
            "--log-timestamps" | "--logtimestamps" => {
                log_timestamps = true;
                log_timestamps_set = true;
            }
            "--no-log-timestamps" | "--no-logtimestamps" => {
                log_timestamps = false;
                log_timestamps_set = true;
            }
            "--skip-script" => {
                check_script = false;
            }
            "--regtest-pon" => regtest_pon = true,
            "--verify-all-scripts" | "--no-assumevalid" => {
                assume_valid_checkpoints = false;
                assume_valid_set = true;
            }
            "--miner-address" | "--mineraddress" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --miner-address\n{}", usage()))?;
                miner_address = Some(value);
                miner_address_set = true;
            }
            "--txconfirmtarget" | "--tx-confirm-target" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --txconfirmtarget\n{}", usage()))?;
                tx_confirm_target = value
                    .parse::<u32>()
                    .map_err(|_| format!("invalid txconfirmtarget '{value}'\n{}", usage()))?;
                if tx_confirm_target == 0 {
                    return Err(format!("txconfirmtarget must be > 0\n{}", usage()));
                }
                tx_confirm_target_set = true;
            }
            "--p2p-addr" | "--p2paddr" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --p2p-addr\n{}", usage()))?;
                p2p_addr = Some(
                    parse_socket_addr_with_default_port(&value, default_p2p_addr(network).port())
                        .ok_or_else(|| format!("invalid p2p addr '{value}'\n{}", usage()))?,
                );
                p2p_addr_set = true;
                p2p_bind_explicit = true;
            }
            "--port" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --port\n{}", usage()))?;
                p2p_port_cli = Some(
                    value
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --port '{value}'\n{}", usage()))?,
                );
            }
            "--tor" => {
                tor = true;
                tor_set = true;
            }
            "--no-tor" => {
                tor = false;
                tor_set = true;
            }
            "--tor-listen" => {
                tor_listen = true;
                tor_listen_set = true;
            }
            "--no-tor-listen" => {
                tor_listen = false;
                tor_listen_set = true;
            }
            "--tor-control" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --tor-control\n{}", usage()))?;
                tor_control = Some(value.parse::<SocketAddr>().map_err(|_| {
                    format!(
                        "invalid --tor-control '{value}' (expected host:port, e.g. 127.0.0.1:9051)\n{}",
                        usage()
                    )
                })?);
                tor_control_set = true;
            }
            "--allow-remote-tor-control" => {
                allow_remote_tor_control = true;
                allow_remote_tor_control_set = true;
            }
            "--no-allow-remote-tor-control" => {
                allow_remote_tor_control = false;
                allow_remote_tor_control_set = true;
            }
            "--tor-allow-null-auth" => {
                tor_allow_null_auth = true;
                tor_allow_null_auth_set = true;
            }
            "--no-tor-allow-null-auth" => {
                tor_allow_null_auth = false;
                tor_allow_null_auth_set = true;
            }
            "--tor-password" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --tor-password\n{}", usage()))?;
                tor_password = Some(zeroize::Zeroizing::new(value));
                tor_password_set = true;
                tor_password_from_argv = true;
            }
            "--tor-password-file" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --tor-password-file\n{}", usage()))?;
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "invalid empty --tor-password-file path\n{}",
                        usage()
                    ));
                }
                tor_password_file = Some(PathBuf::from(trimmed));
                tor_password_file_set = true;
            }
            "--tor-cookie" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --tor-cookie\n{}", usage()))?;
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(format!("invalid empty --tor-cookie path\n{}", usage()));
                }
                tor_cookie = Some(PathBuf::from(trimmed));
                tor_cookie_set = true;
            }
            "--allow-non-loopback-in-tor" => {
                allow_non_loopback_in_tor = true;
                allow_non_loopback_in_tor_set = true;
            }
            "--no-allow-non-loopback-in-tor" => {
                allow_non_loopback_in_tor = false;
                allow_non_loopback_in_tor_set = true;
            }
            "--proxy" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --proxy\n{}", usage()))?;
                proxy = Some(value.parse::<SocketAddr>().map_err(|_| {
                    format!(
                        "invalid --proxy '{value}' (expected host:port, e.g. 127.0.0.1:9050)\n{}",
                        usage()
                    )
                })?);
                proxy_set = true;
            }
            "--external-ip" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --external-ip\n{}", usage()))?;
                let parsed = value.parse::<IpAddr>().map_err(|_| {
                    format!(
                        "invalid --external-ip '{value}' (expected IPv4 or IPv6 address)\n{}",
                        usage()
                    )
                })?;
                if !p2p::is_globally_routable_ip(parsed) {
                    return Err(format!(
                        "invalid --external-ip '{value}' (must be a globally routable public IP)\n{}",
                        usage()
                    ));
                }
                external_ip = Some(parsed);
                external_ip_set = true;
            }
            "--p2p-listen" => {
                p2p_listen = true;
                p2p_listen_set = true;
            }
            "--no-p2p-listen" | "--no-listen" => {
                p2p_listen = false;
                p2p_listen_set = true;
            }
            "--v2transport" => {
                v2_transport = true;
                v2_transport_set = true;
            }
            "--no-v2transport" => {
                v2_transport = false;
                v2_transport_set = true;
            }
            "--v2-only" => {
                v2_only = true;
                v2_only_set = true;
            }
            "--no-v2-only" => {
                v2_only = false;
                v2_only_set = true;
            }
            "--rpc-addr" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-addr\n{}", usage()))?;
                rpc_addr = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|_| format!("invalid rpc addr '{value}'\n{}", usage()))?,
                );
                rpc_addr_set = true;
            }
            "--rpc-bind" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-bind\n{}", usage()))?;
                if let Ok(sock) = value.parse::<SocketAddr>() {
                    rpc_addr = Some(sock);
                    rpc_addr_set = true;
                } else if let Ok(ip) = value.parse::<IpAddr>() {
                    rpc_bind_cli = Some(ip);
                } else {
                    return Err(format!("invalid --rpc-bind '{value}'\n{}", usage()));
                }
            }
            "--rpc-port" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-port\n{}", usage()))?;
                rpc_port_cli = Some(
                    value
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --rpc-port '{value}'\n{}", usage()))?,
                );
            }
            "--rpc-user" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-user\n{}", usage()))?;
                rpc_user = Some(value);
                rpc_user_set = true;
            }
            "--rpc-pass" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-pass\n{}", usage()))?;
                rpc_pass = Some(value);
                rpc_pass_set = true;
            }
            "--rpc-cookie-file" | "--rpccookiefile" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpccookiefile\n{}", usage()))?;
                if !value.trim().is_empty() {
                    rpc_cookie_file = Some(PathBuf::from(value.trim()));
                    rpc_cookie_file_set = true;
                }
            }
            "--rpc-info-file" | "--rpcinfofile" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpcinfofile\n{}", usage()))?;
                if !value.trim().is_empty() {
                    rpc_info_file = Some(PathBuf::from(value.trim()));
                    rpc_info_file_set = true;
                }
            }
            "--export-dir" | "--exportdir" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --export-dir\n{}", usage()))?;
                if value.trim().is_empty() {
                    return Err(format!("--export-dir must not be empty\n{}", usage()));
                }
                export_dir = Some(PathBuf::from(value.trim()));
                export_dir_set = true;
            }
            "--rpc-allow-ip" | "--rpcallowip" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --rpc-allow-ip\n{}", usage()))?;
                rpc_allow_ips.push(value);
            }
            "--zmqpubhashblock" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --zmqpubhashblock\n{}", usage()))?;
                zmq_config.set(zmq::ZmqTopic::HashBlock, value);
            }
            "--zmqpubhashtx" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --zmqpubhashtx\n{}", usage()))?;
                zmq_config.set(zmq::ZmqTopic::HashTx, value);
            }
            "--zmqpubrawblock" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --zmqpubrawblock\n{}", usage()))?;
                zmq_config.set(zmq::ZmqTopic::RawBlock, value);
            }
            "--zmqpubrawtx" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --zmqpubrawtx\n{}", usage()))?;
                zmq_config.set(zmq::ZmqTopic::RawTx, value);
            }
            "--zmqpubhashblockheight" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --zmqpubhashblockheight\n{}", usage())
                })?;
                zmq_config.set(zmq::ZmqTopic::HashBlockHeight, value);
            }
            "--zmqpubchainreorg" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --zmqpubchainreorg\n{}", usage()))?;
                zmq_config.set(zmq::ZmqTopic::ChainReorg, value);
            }
            "--zmqpubcheckedblock" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --zmqpubcheckedblock\n{}", usage())
                })?;
                zmq_config.set(zmq::ZmqTopic::CheckedBlock, value);
            }
            "--zmqpubfluxnodelistdelta" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --zmqpubfluxnodelistdelta\n{}", usage())
                })?;
                zmq_config.set(zmq::ZmqTopic::FluxnodeListDelta, value);
            }
            "--zmqpubfluxnodestatus" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --zmqpubfluxnodestatus\n{}", usage())
                })?;
                zmq_config.set(zmq::ZmqTopic::FluxnodeStatus, value);
            }
            #[cfg(feature = "operator")]
            "--ssp-relay" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --ssp-relay\n{}", usage()))?;
                ssp_relay_url = value.trim().trim_end_matches('/').to_string();
                ssp_relay_url_set = true;
            }
            #[cfg(feature = "operator")]
            "--ssp-relay-server" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --ssp-relay-server\n{}", usage()))?;
                let parsed = value.parse::<SocketAddr>().map_err(|_| {
                    format!(
                        "invalid --ssp-relay-server address '{value}' (expected host:port)\n{}",
                        usage()
                    )
                })?;
                ssp_relay_server = Some(parsed);
                ssp_relay_server_set = true;
            }
            #[cfg(feature = "operator")]
            "--fusion-api" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --fusion-api\n{}", usage()))?;
                let trimmed = value.trim().trim_end_matches('/');
                fusion::validate_fusion_api_url(trimmed)
                    .map_err(|err| format!("invalid --fusion-api '{value}': {err}\n{}", usage()))?;
                fusion_api_url = trimmed.to_string();
                fusion_api_url_set = true;
            }
            #[cfg(feature = "operator")]
            "--watch-fluxnode" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --watch-fluxnode\n{}", usage()))?;
                let parsed = watchtower::WatchTarget::parse(&value)
                    .map_err(|err| {
                        format!("invalid --watch-fluxnode '{value}': {err}\n{}", usage())
                    })?
                    .with_source(watchtower::WatchTargetSource::Config);
                let key = parsed.canonical_key();
                if watchtower_target_keys.insert(key) {
                    watchtower_targets.push(parsed);
                }
            }
            #[cfg(feature = "operator")]
            "--watch-webhook" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --watch-webhook\n{}", usage()))?;
                let trimmed = value.trim();
                watchtower::validate_webhook_url_syntax(trimmed).map_err(|err| {
                    format!("invalid --watch-webhook '{trimmed}': {err}\n{}", usage())
                })?;
                watchtower_webhook_url = Some(trimmed.to_string());
                watchtower_webhook_url_set = true;
            }
            #[cfg(feature = "operator")]
            "--watch-webhook-format" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --watch-webhook-format\n{}", usage())
                })?;
                watchtower_webhook_format = watchtower::WebhookFormat::parse(&value)
                    .map_err(|err| format!("{err}\n{}", usage()))?;
                watchtower_webhook_format_set = true;
            }
            #[cfg(feature = "operator")]
            "--watch-confirm-warn-blocks" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --watch-confirm-warn-blocks\n{}", usage())
                })?;
                watchtower_confirm_warn_blocks = value.parse::<u32>().map_err(|_| {
                    format!("invalid --watch-confirm-warn-blocks '{value}'\n{}", usage())
                })?;
                watchtower_confirm_warn_blocks_set = true;
            }
            "--network" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --network\n{}", usage()))?;
                network = match value.as_str() {
                    "mainnet" => Network::Mainnet,
                    "testnet" => Network::Testnet,
                    "regtest" => Network::Regtest,
                    _ => return Err(format!("invalid network '{value}'\n{}", usage())),
                };
                network_set = true;
            }
            "--getdata-batch" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --getdata-batch\n{}", usage()))?;
                getdata_batch = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid getdata batch '{value}'\n{}", usage()))?;
                getdata_batch_set = true;
                if getdata_batch == 0 {
                    return Err(format!("getdata batch must be > 0\n{}", usage()));
                }
            }
            "--block-peers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --block-peers\n{}", usage()))?;
                block_peers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid block peers '{value}'\n{}", usage()))?;
                block_peers_set = true;
            }
            "--maxconnections" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --maxconnections\n{}", usage()))?;
                max_connections = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid maxconnections '{value}'\n{}", usage()))?;
                max_connections_set = true;
                if max_connections == 0 {
                    return Err(format!("maxconnections must be > 0\n{}", usage()));
                }
            }
            "--header-peers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --header-peers\n{}", usage()))?;
                header_peers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid header peers '{value}'\n{}", usage()))?;
                header_peers_set = true;
                if header_peers == 0 {
                    return Err(format!("header peers must be > 0\n{}", usage()));
                }
            }
            "--header-peer" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --header-peer\n{}", usage()))?;
                header_peer_addrs.push(value);
            }
            "--addnode" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --addnode\n{}", usage()))?;
                let node = value.trim().to_string();
                if !node.is_empty() && addnode_nodes_seen.insert(node.clone()) {
                    addnode_nodes.push(node);
                }
            }
            "--header-lead" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --header-lead\n{}", usage()))?;
                header_lead = value
                    .parse::<i32>()
                    .map_err(|_| format!("invalid header lead '{value}'\n{}", usage()))?;
                header_lead_set = true;
                if header_lead < 0 {
                    return Err(format!("header lead must be >= 0\n{}", usage()));
                }
            }
            "--tx-peers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --tx-peers\n{}", usage()))?;
                tx_peers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid tx peers '{value}'\n{}", usage()))?;
                tx_peers_set = true;
            }
            "--inflight-per-peer" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --inflight-per-peer\n{}", usage()))?;
                inflight_per_peer = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid inflight per peer '{value}'\n{}", usage()))?;
                inflight_per_peer_set = true;
                if inflight_per_peer == 0 {
                    return Err(format!("inflight per peer must be > 0\n{}", usage()));
                }
            }
            "--minrelaytxfee" | "--min-relay-tx-fee" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --minrelaytxfee\n{}", usage()))?;
                min_relay_fee_per_kb =
                    parse_fee_rate_per_kb(&value).map_err(|err| format!("{err}\n{}", usage()))?;
                min_relay_fee_per_kb_set = true;
            }
            "--limitfreerelay" | "--limit-free-relay" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --limitfreerelay\n{}", usage()))?;
                limit_free_relay_kb_per_minute = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid limitfreerelay '{value}'\n{}", usage()))?;
                limit_free_relay_kb_per_minute_set = true;
            }
            "--accept-non-standard" => {
                require_standard = Some(false);
            }
            "--require-standard" => {
                require_standard = Some(true);
            }
            "--mempool-max-mb" | "--maxmempool" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --mempool-max-mb\n{}", usage()))?;
                mempool_max_mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid mempool max mb '{value}'\n{}", usage()))?;
                mempool_max_mb_set = true;
            }
            "--mempool-persist-interval" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --mempool-persist-interval\n{}", usage())
                })?;
                mempool_persist_interval_secs = value.parse::<u64>().map_err(|_| {
                    format!("invalid mempool persist interval '{value}'\n{}", usage())
                })?;
                mempool_persist_interval_set = true;
            }
            "--fee-estimates-persist-interval" => {
                let value = args.next().ok_or_else(|| {
                    format!(
                        "missing value for --fee-estimates-persist-interval\n{}",
                        usage()
                    )
                })?;
                fee_estimates_persist_interval_secs = value.parse::<u64>().map_err(|_| {
                    format!(
                        "invalid fee estimates persist interval '{value}'\n{}",
                        usage()
                    )
                })?;
                fee_estimates_persist_interval_set = true;
            }
            "--status-interval" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --status-interval\n{}", usage()))?;
                status_interval_secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid status interval '{value}'\n{}", usage()))?;
                status_interval_set = true;
            }
            #[cfg(feature = "operator")]
            "--tui" => {
                tui = true;
                tui_explicit = true;
            }
            #[cfg(feature = "operator")]
            "--tui-privacy" => {
                tui_privacy = true;
            }
            #[cfg(feature = "operator")]
            "--tui-attach" | "--attach" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --tui-attach\n{}", cli::short_usage())
                })?;
                tui_attach = Some(value);
            }
            "--db-cache-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --db-cache-mb\n{}", usage()))?;
                let mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid db cache '{value}'\n{}", usage()))?;
                db_cache_mb = mb;
                db_cache_set = true;
            }
            "--db-write-buffer-mb" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --db-write-buffer-mb\n{}", usage())
                })?;
                let mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid db write buffer '{value}'\n{}", usage()))?;
                db_write_buffer_mb = mb;
                db_write_buffer_set = true;
            }
            "--db-journal-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --db-journal-mb\n{}", usage()))?;
                let mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid db journal '{value}'\n{}", usage()))?;
                db_journal_mb = mb;
                db_journal_set = true;
            }
            "--db-memtable-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --db-memtable-mb\n{}", usage()))?;
                let mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid db memtable '{value}'\n{}", usage()))?;
                let bytes = mb_to_bytes(mb);
                if bytes > u64::from(u32::MAX) {
                    return Err(format!("db memtable too large '{value}'\n{}", usage()));
                }
                db_memtable_mb = mb;
                db_memtable_set = true;
            }
            "--db-flush-workers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --db-flush-workers\n{}", usage()))?;
                let workers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid db flush workers '{value}'\n{}", usage()))?;
                if workers == 0 {
                    return Err(format!("db flush workers must be > 0\n{}", usage()));
                }
                db_flush_workers = workers;
                db_flush_workers_set = true;
            }
            "--db-compaction-workers" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --db-compaction-workers\n{}", usage())
                })?;
                let workers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid db compaction workers '{value}'\n{}", usage()))?;
                if workers == 0 {
                    return Err(format!("db compaction workers must be > 0\n{}", usage()));
                }
                db_compaction_workers = workers;
                db_compaction_workers_set = true;
            }
            "--db-fsync-ms" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --db-fsync-ms\n{}", usage()))?;
                let ms = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid db fsync ms '{value}'\n{}", usage()))?;
                if ms > u64::from(u16::MAX) {
                    return Err(format!("db fsync ms too large '{value}'\n{}", usage()));
                }
                let ms = ms as u16;
                db_fsync_ms = if ms == 0 { None } else { Some(ms) };
            }
            "--utxo-cache-entries" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --utxo-cache-entries\n{}", usage())
                })?;
                utxo_cache_entries = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid utxo cache entries '{value}'\n{}", usage()))?;
                utxo_cache_entries_set = true;
            }
            "--header-verify-workers" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --header-verify-workers\n{}", usage())
                })?;
                header_verify_workers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid header verify workers '{value}'\n{}", usage()))?;
                header_verify_workers_set = true;
            }
            "--verify-workers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --verify-workers\n{}", usage()))?;
                verify_workers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid verify workers '{value}'\n{}", usage()))?;
                verify_workers_set = true;
            }
            "--verify-queue" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --verify-queue\n{}", usage()))?;
                verify_queue = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid verify queue '{value}'\n{}", usage()))?;
                verify_queue_set = true;
            }
            "--shielded-workers" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --shielded-workers\n{}", usage()))?;
                shielded_workers = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid shielded workers '{value}'\n{}", usage()))?;
                shielded_workers_set = true;
            }
            "--ibd-batch-mb" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --ibd-batch-mb\n{}", usage()))?;
                ibd_batch_mb = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --ibd-batch-mb '{value}'\n{}", usage()))?;
                ibd_batch_mb_set = true;
            }
            "--fluxnode" | "-fluxnode" | "--zelnode" | "-zelnode" => {
                active_fluxnode.enabled = true;
                active_fluxnode_enabled_set = true;
            }
            "--fluxnodeprivkey" | "--zelnodeprivkey" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}\n{}", usage()))?;
                active_fluxnode.privkey_wif = Some(zeroize::Zeroizing::new(value));
            }
            "--fluxnodeoutpoint" | "--zelnodeoutpoint" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}\n{}", usage()))?;
                active_fluxnode.outpoint_hash = Some(value);
            }
            "--fluxnodeindex" | "--zelnodeindex" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for {arg}\n{}", usage()))?;
                let idx = value
                    .parse::<u32>()
                    .map_err(|_| format!("invalid {arg} '{value}'\n{}", usage()))?;
                active_fluxnode.outpoint_index = Some(idx);
            }
            "--fluxbenchd-path" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --fluxbenchd-path\n{}", usage()))?;
                let validated = active_fluxnode::validate_configured_binary_path(
                    Some(Path::new(&value)),
                    "--fluxbenchd-path",
                )?;
                active_fluxnode.fluxbench_daemon_path = validated;
            }
            "--fluxbench-cli-path" => {
                let value = args.next().ok_or_else(|| {
                    format!("missing value for --fluxbench-cli-path\n{}", usage())
                })?;
                let validated = active_fluxnode::validate_configured_binary_path(
                    Some(Path::new(&value)),
                    "--fluxbench-cli-path",
                )?;
                active_fluxnode.fluxbench_cli_path = validated;
            }
            "--arcane" => {
                active_fluxnode.arcane = true;
                active_fluxnode_arcane_set = true;
            }
            "--pon-minter" => {
                active_fluxnode.pon_minter = true;
                active_fluxnode_pon_minter_set = true;
            }
            "--no-pon-minter" => {
                active_fluxnode.pon_minter = false;
                active_fluxnode_pon_minter_set = true;
            }
            "--dashboard-addr" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --dashboard-addr\n{}", usage()))?;
                dashboard_addr = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|_| format!("invalid dashboard addr '{value}'\n{}", usage()))?,
                );
            }
            "--electrum-addr" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --electrum-addr\n{}", usage()))?;
                electrum_addr = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|_| format!("invalid electrum addr '{value}'\n{}", usage()))?,
                );
                electrum_addr_set = true;
            }
            "--esplora-addr" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for --esplora-addr\n{}", usage()))?;
                esplora_addr = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|_| format!("invalid esplora addr '{value}'\n{}", usage()))?,
                );
                esplora_addr_set = true;
            }
            "--esplora" => {
                esplora_enabled = true;
                esplora_enabled_set = true;
            }
            "--no-esplora" => {
                esplora_enabled = false;
                esplora_enabled_set = true;
            }
            "--help" | "-h" => return Ok(CliAction::PrintHelp),
            "--help-all" | "--advanced-help" => return Ok(CliAction::PrintAdvancedHelp),
            "--version" | "-V" => return Ok(CliAction::PrintVersion),
            other => {
                return Err(format!(
                    "Unknown command or option '{other}'.\n  Tip: Run `fluxd-rust --help` for simple commands, or `fluxd-rust --help-all` for advanced flags."
                ));
            }
        }
    }

    #[cfg(feature = "operator")]
    if background {
        let resolved_dir = data_dir.clone().unwrap_or_else(resolve_default_data_dir);
        let forward_args: Vec<String> = normalized_for_forward
            .into_iter()
            .filter(|a| {
                a != "-d"
                    && a != "--daemon"
                    && a != "--background"
                    && a != "-daemon"
                    && !a.starts_with("--daemon=")
                    && !a.starts_with("-daemon=")
            })
            .collect();
        return Ok(CliAction::Simple(cli::SimpleCommand::BackgroundStart {
            data_dir: resolved_dir,
            forward_args,
        }));
    }
    #[cfg(feature = "operator")]
    let data_dir_for_attach = data_dir.clone().unwrap_or_else(resolve_default_data_dir);
    #[cfg(feature = "operator")]
    if let Some(endpoint) = tui_attach {
        let attach_conf = conf_path
            .clone()
            .unwrap_or_else(|| data_dir_for_attach.join("flux.conf"));
        let resolved_attach_proxy = resolve_tui_attach_proxy(
            &attach_conf,
            proxy,
            tor,
            tor_listen,
            proxy_set || tor_set || tor_listen_set,
        );
        logging::init(logging::LogConfig {
            level: log_level,
            format: log_format,
            timestamps: log_timestamps,
        });
        return Ok(CliAction::TuiAttach {
            endpoint,
            data_dir: data_dir_for_attach,
            network,
            proxy: resolved_attach_proxy,
            tui_privacy,
        });
    }

    let data_dir = data_dir.unwrap_or_else(resolve_default_data_dir);
    let conf_file = conf_path.unwrap_or_else(|| data_dir.join("flux.conf"));
    let conf_exists = conf_file.exists();
    let mut unsupported_conf_keys: Vec<String> = Vec::new();
    if let Some(conf) = load_flux_conf(&conf_file)? {
        #[cfg(not(feature = "operator"))]
        validator::check_file(&conf)?;
        if !network_set {
            if let Some(values) = conf.get("regtest") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(true) => network = Network::Regtest,
                        Some(false) => {}
                        None => {
                            return Err(format!(
                                "invalid regtest value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
            if network != Network::Regtest {
                if let Some(values) = conf.get("testnet") {
                    if let Some(raw) = values.last() {
                        match parse_conf_bool(raw) {
                            Some(true) => network = Network::Testnet,
                            Some(false) => {}
                            None => {
                                return Err(format!(
                                    "invalid testnet value '{raw}' in {}",
                                    conf_file.display()
                                ));
                            }
                        }
                    }
                }
            }
        }

        let params = chain_params(network);
        let default_port = params.default_port;

        if !rpc_user_set {
            if let Some(values) = conf.get("rpcuser") {
                if let Some(value) = values.last() {
                    rpc_user = Some(value.clone());
                }
            }
        }
        if !rpc_pass_set {
            if let Some(values) = conf.get("rpcpassword") {
                if let Some(value) = values.last() {
                    rpc_pass = Some(value.clone());
                }
            }
        }
        if !rpc_cookie_file_set {
            if let Some(values) = conf.get("rpccookiefile") {
                if let Some(value) = values.last() {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        rpc_cookie_file = Some(PathBuf::from(trimmed));
                    }
                }
            }
        }
        if !rpc_info_file_set {
            if let Some(values) = conf.get("rpcinfofile") {
                if let Some(value) = values.last() {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        rpc_info_file = Some(PathBuf::from(trimmed));
                    }
                }
            }
        }
        if !export_dir_set {
            if let Some(values) = conf.get("exportdir") {
                if let Some(value) = values.last() {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        export_dir = Some(PathBuf::from(trimmed));
                    }
                }
            }
        }
        if let Some(values) = conf.get("rpcallowip") {
            rpc_allow_ips.extend(values.iter().cloned());
        }
        for (key, topic) in [
            ("zmqpubhashblock", zmq::ZmqTopic::HashBlock),
            ("zmqpubhashtx", zmq::ZmqTopic::HashTx),
            ("zmqpubrawblock", zmq::ZmqTopic::RawBlock),
            ("zmqpubrawtx", zmq::ZmqTopic::RawTx),
            ("zmqpubhashblockheight", zmq::ZmqTopic::HashBlockHeight),
            ("zmqpubchainreorg", zmq::ZmqTopic::ChainReorg),
            ("zmqpubcheckedblock", zmq::ZmqTopic::CheckedBlock),
            ("zmqpubfluxnodelistdelta", zmq::ZmqTopic::FluxnodeListDelta),
            ("zmqpubfluxnodestatus", zmq::ZmqTopic::FluxnodeStatus),
        ] {
            if !zmq_config.endpoints.contains_key(&topic) {
                if let Some(value) = conf.get(key).and_then(|v| v.last()) {
                    zmq_config.set(topic, value.clone());
                }
            }
        }

        #[cfg(feature = "operator")]
        if !ssp_relay_url_set {
            if let Some(raw) = conf.get("ssprelay").and_then(|v| v.last()) {
                let trimmed = raw.trim().trim_end_matches('/');
                if !trimmed.is_empty() {
                    ssp_relay_url = trimmed.to_string();
                }
            }
        }
        #[cfg(feature = "operator")]
        if !ssp_relay_server_set {
            if let Some(raw) = conf.get("ssprelayserver").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<SocketAddr>().map_err(|_| {
                        format!(
                            "invalid ssprelayserver '{trimmed}' in {} (expected host:port)",
                            conf_file.display()
                        )
                    })?;
                    ssp_relay_server = Some(parsed);
                }
            }
        }
        #[cfg(feature = "operator")]
        if !fusion_api_url_set {
            if let Some(raw) = conf.get("fusionapi").and_then(|v| v.last()) {
                let trimmed = raw.trim().trim_end_matches('/');
                if !trimmed.is_empty() {
                    fusion::validate_fusion_api_url(trimmed).map_err(|err| {
                        format!(
                            "invalid fusionapi '{trimmed}' in {}: {err}",
                            conf_file.display()
                        )
                    })?;
                    fusion_api_url = trimmed.to_string();
                }
            }
        }
        if !electrum_addr_set {
            if let Some(raw) = conf.get("electrumaddr").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<SocketAddr>().map_err(|_| {
                        format!(
                            "invalid electrumaddr '{trimmed}' in {} (expected host:port)",
                            conf_file.display()
                        )
                    })?;
                    electrum_addr = Some(parsed);
                }
            }
        }
        if !esplora_addr_set {
            if let Some(raw) = conf.get("esploraaddr").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<SocketAddr>().map_err(|_| {
                        format!(
                            "invalid esploraaddr '{trimmed}' in {} (expected host:port)",
                            conf_file.display()
                        )
                    })?;
                    esplora_addr = Some(parsed);
                }
            }
        }
        if !esplora_enabled_set {
            if let Some(values) = conf.get("esplora") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => esplora_enabled = v,
                        None => {
                            return Err(format!(
                                "invalid esplora value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }
        #[cfg(feature = "operator")]
        if let Some(values) = conf.get("watchfluxnode") {
            for raw in values {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed = watchtower::WatchTarget::parse(trimmed)
                    .map_err(|err| {
                        format!(
                            "invalid watchfluxnode '{trimmed}' in {}: {err}",
                            conf_file.display()
                        )
                    })?
                    .with_source(watchtower::WatchTargetSource::Config);
                let key = parsed.canonical_key();
                if watchtower_target_keys.insert(key) {
                    watchtower_targets.push(parsed);
                }
            }
        }
        #[cfg(feature = "operator")]
        if !watchtower_webhook_url_set {
            if let Some(raw) = conf.get("watchwebhook").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    watchtower::validate_webhook_url_syntax(trimmed).map_err(|err| {
                        format!(
                            "invalid watchwebhook '{trimmed}' in {}: {err}",
                            conf_file.display()
                        )
                    })?;
                    watchtower_webhook_url = Some(trimmed.to_string());
                }
            }
        }
        #[cfg(feature = "operator")]
        if !watchtower_webhook_format_set {
            if let Some(raw) = conf.get("watchwebhookformat").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    watchtower_webhook_format =
                        watchtower::WebhookFormat::parse(trimmed).map_err(|err| {
                            format!(
                                "invalid watchwebhookformat '{trimmed}' in {}: {err}",
                                conf_file.display()
                            )
                        })?;
                }
            }
        }
        #[cfg(feature = "operator")]
        if !watchtower_confirm_warn_blocks_set {
            if let Some(raw) = conf.get("watchconfirmwarnblocks").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    watchtower_confirm_warn_blocks = trimmed.parse::<u32>().map_err(|_| {
                        format!(
                            "invalid watchconfirmwarnblocks '{trimmed}' in {}",
                            conf_file.display()
                        )
                    })?;
                }
            }
        }

        if !ibd_batch_mb_set {
            if let Some(raw) = conf.get("ibdbatchmb").and_then(|v| v.last()) {
                ibd_batch_mb = raw.parse::<u64>().map_err(|_| {
                    format!("invalid ibdbatchmb '{raw}' in {}", conf_file.display())
                })?;
                ibd_batch_mb_set = true;
            }
        }
        if !rpc_addr_set {
            let mut bind_socket: Option<SocketAddr> = None;
            let mut bind_ip: Option<IpAddr> = None;
            if let Some(values) = conf.get("rpcbind") {
                if let Some(raw) = values.last() {
                    if let Ok(addr) = raw.parse::<SocketAddr>() {
                        bind_socket = Some(addr);
                    } else if let Ok(ip) = raw.parse::<IpAddr>() {
                        bind_ip = Some(ip);
                    } else {
                        return Err(format!(
                            "invalid rpcbind '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }

            let mut port: Option<u16> = None;
            if let Some(values) = conf.get("rpcport") {
                if let Some(raw) = values.last() {
                    port = Some(raw.parse::<u16>().map_err(|_| {
                        format!("invalid rpcport '{raw}' in {}", conf_file.display())
                    })?);
                }
            }

            if let Some(addr) = bind_socket {
                rpc_addr = Some(addr);
            } else if bind_ip.is_some() || port.is_some() {
                let ip = bind_ip.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
                let default_port = default_rpc_addr(network).port();
                rpc_addr = Some(SocketAddr::new(ip, port.unwrap_or(default_port)));
            }
        }

        if !p2p_listen_set {
            if let Some(values) = conf.get("listen") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(value) => p2p_listen = value,
                        None => {
                            return Err(format!(
                                "invalid listen value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !v2_transport_set {
            if let Some(values) = conf.get("v2transport") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(value) => v2_transport = value,
                        None => {
                            return Err(format!(
                                "invalid v2transport value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !v2_only_set {
            if let Some(values) = conf.get("v2only") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(value) => v2_only = value,
                        None => {
                            return Err(format!(
                                "invalid v2only value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !p2p_addr_set {
            if let Some(values) = conf.get("bind") {
                if let Some(raw) = values.last() {
                    p2p_addr = Some(
                        parse_socket_addr_with_default_port(raw, default_port).ok_or_else(
                            || format!("invalid bind '{raw}' in {}", conf_file.display()),
                        )?,
                    );
                    p2p_bind_explicit = true;
                }
            }
            if let Some(values) = conf.get("port") {
                if let Some(raw) = values.last() {
                    let parsed_port = raw
                        .parse::<u16>()
                        .map_err(|_| format!("invalid port '{raw}' in {}", conf_file.display()))?;
                    let ip = p2p_addr
                        .map(|a| a.ip())
                        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                    p2p_addr = Some(SocketAddr::new(ip, parsed_port));
                }
            }
        }

        if !node_mode_set {
            if let Some(raw) = conf
                .get("lite")
                .or_else(|| conf.get("prune"))
                .and_then(|v| v.last())
            {
                match parse_conf_bool(raw) {
                    Some(true) => node_mode = NodeMode::Lite,
                    Some(false) => {}
                    None => {
                        // Also allow C++ numeric `prune=550` (> 0 means pruned/lite)
                        if let Ok(mb) = raw.trim().parse::<u64>() {
                            if mb > 0 {
                                node_mode = NodeMode::Lite;
                            }
                        } else {
                            return Err(format!(
                                "invalid lite/prune value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !proxy_set {
            if let Some(raw) = conf.get("proxy").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<SocketAddr>().map_err(|_| {
                        format!(
                            "invalid proxy '{trimmed}' in {} (expected host:port)",
                            conf_file.display()
                        )
                    })?;
                    proxy = Some(parsed);
                }
            }
        }
        if !tor_set && proxy.is_none() {
            if let Some(raw) = conf.get("tor").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(v) => tor = v,
                    None => {
                        return Err(format!(
                            "invalid tor value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !tor_listen_set {
            if let Some(raw) = conf.get("torlisten").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(v) => tor_listen = v,
                    None => {
                        return Err(format!(
                            "invalid torlisten value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !tor_control_set {
            if let Some(raw) = conf.get("torcontrol").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<SocketAddr>().map_err(|_| {
                        format!(
                            "invalid torcontrol '{trimmed}' in {} (expected host:port)",
                            conf_file.display()
                        )
                    })?;
                    tor_control = Some(parsed);
                }
            }
        }
        if !allow_remote_tor_control_set {
            if let Some(raw) = conf.get("allowremotetorcontrol").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(v) => allow_remote_tor_control = v,
                    None => {
                        return Err(format!(
                            "invalid allowremotetorcontrol value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !tor_allow_null_auth_set {
            if let Some(raw) = conf.get("torallownullauth").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(v) => tor_allow_null_auth = v,
                    None => {
                        return Err(format!(
                            "invalid torallownullauth value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !tor_password_set {
            if let Some(raw) = conf.get("torpassword").and_then(|v| v.last()) {
                if !raw.is_empty() {
                    tor_password = Some(zeroize::Zeroizing::new(raw.clone()));
                }
            }
        }
        if !tor_password_file_set {
            if let Some(raw) = conf.get("torpasswordfile").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    tor_password_file = Some(PathBuf::from(trimmed));
                }
            }
        }
        if !tor_cookie_set {
            if let Some(raw) = conf.get("torcookie").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    tor_cookie = Some(PathBuf::from(trimmed));
                }
            }
        }
        if !allow_non_loopback_in_tor_set {
            if let Some(raw) = conf.get("allownonloopbackintor").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(v) => allow_non_loopback_in_tor = v,
                    None => {
                        return Err(format!(
                            "invalid allownonloopbackintor value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !external_ip_set {
            if let Some(raw) = conf.get("externalip").and_then(|v| v.last()) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let parsed = trimmed.parse::<IpAddr>().map_err(|_| {
                        format!("invalid externalip '{trimmed}' in {}", conf_file.display())
                    })?;
                    if !p2p::is_globally_routable_ip(parsed) {
                        return Err(format!(
                            "invalid externalip '{trimmed}' in {} (must be a globally routable public IP)",
                            conf_file.display()
                        ));
                    }
                    external_ip = Some(parsed);
                }
            }
        }
        #[cfg(feature = "operator")]
        let is_maintenance_cmd = reindex
            || resync
            || reindex_txindex
            || reindex_spentindex
            || reindex_addressindex
            || reindex_timestampindex
            || reindex_blockfilterindex
            || db_info
            || db_integrity
            || snapshot_action.is_some()
            || scan_flatfiles
            || scan_supply
            || scan_fluxnodes
            || debug_fluxnode_payee_script.is_some()
            || debug_fluxnode_payout_height.is_some()
            || debug_fluxnode_payee_candidates.is_some();
        #[cfg(feature = "operator")]
        if !headless_set && !daemon_disabled && !tui_explicit && !is_maintenance_cmd {
            if let Some(raw) = conf.get("daemon").and_then(|v| v.last()) {
                match parse_conf_bool(raw) {
                    Some(true) => {
                        let forward_args: Vec<String> = normalized_for_forward
                            .into_iter()
                            .filter(|a| {
                                a != "-d"
                                    && a != "--daemon"
                                    && a != "--background"
                                    && a != "-daemon"
                                    && !a.starts_with("--daemon=")
                                    && !a.starts_with("-daemon=")
                            })
                            .collect();
                        return Ok(CliAction::Simple(cli::SimpleCommand::BackgroundStart {
                            data_dir,
                            forward_args,
                        }));
                    }
                    Some(false) => {}
                    None => {
                        return Err(format!(
                            "invalid daemon value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }

        if !miner_address_set {
            if let Some(values) = conf.get("mineraddress") {
                if let Some(value) = values.last() {
                    miner_address = Some(value.clone());
                }
            }
        }

        if !tx_confirm_target_set {
            if let Some(values) = conf.get("txconfirmtarget") {
                if let Some(raw) = values.last() {
                    tx_confirm_target = raw.parse::<u32>().map_err(|_| {
                        format!("invalid txconfirmtarget '{raw}' in {}", conf_file.display())
                    })?;
                    if tx_confirm_target == 0 {
                        return Err(format!(
                            "invalid txconfirmtarget '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }

        if profile.is_none() {
            if let Some(values) = conf.get("profile") {
                if let Some(raw) = values.last() {
                    if !raw.eq_ignore_ascii_case("auto") {
                        profile = Some(RunProfile::parse(raw).ok_or_else(|| {
                            format!("invalid profile '{raw}' in {}", conf_file.display())
                        })?);
                    }
                }
            }
        }

        if !db_cache_set {
            if let Some(values) = conf.get("dbcache") {
                if let Some(raw) = values.last() {
                    db_cache_mb = raw.parse::<u64>().map_err(|_| {
                        format!("invalid dbcache '{raw}' in {}", conf_file.display())
                    })?;
                    db_cache_set = true;
                }
            }
        }

        if !mempool_max_mb_set {
            if let Some(values) = conf.get("maxmempool") {
                if let Some(raw) = values.last() {
                    mempool_max_mb = raw.parse::<u64>().map_err(|_| {
                        format!("invalid maxmempool '{raw}' in {}", conf_file.display())
                    })?;
                    mempool_max_mb_set = true;
                }
            }
        }

        if !max_connections_set {
            if let Some(values) = conf.get("maxconnections") {
                if let Some(raw) = values.last() {
                    max_connections = raw.parse::<usize>().map_err(|_| {
                        format!("invalid maxconnections '{raw}' in {}", conf_file.display())
                    })?;
                    if max_connections == 0 {
                        return Err(format!(
                            "invalid maxconnections '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }

        if !min_relay_fee_per_kb_set {
            if let Some(values) = conf.get("minrelaytxfee") {
                if let Some(raw) = values.last() {
                    min_relay_fee_per_kb = parse_fee_rate_per_kb(raw).map_err(|err| {
                        format!(
                            "invalid minrelaytxfee '{raw}' in {}: {err}",
                            conf_file.display()
                        )
                    })?;
                }
            }
        }

        if !limit_free_relay_kb_per_minute_set {
            if let Some(values) = conf.get("limitfreerelay") {
                if let Some(raw) = values.last() {
                    limit_free_relay_kb_per_minute = raw.parse::<u64>().map_err(|_| {
                        format!("invalid limitfreerelay '{raw}' in {}", conf_file.display())
                    })?;
                }
            }
        }

        if !log_level_set {
            if let Some(values) = conf.get("loglevel") {
                if let Some(raw) = values.last() {
                    log_level = logging::Level::parse(raw).ok_or_else(|| {
                        format!("invalid loglevel '{raw}' in {}", conf_file.display())
                    })?;
                    log_level_explicit = true;
                }
            }
        }

        if !log_format_set {
            if let Some(values) = conf.get("logformat") {
                if let Some(raw) = values.last() {
                    log_format = logging::Format::parse(raw).ok_or_else(|| {
                        format!("invalid logformat '{raw}' in {}", conf_file.display())
                    })?;
                }
            }
        }

        if !log_timestamps_set {
            if let Some(values) = conf.get("logtimestamps") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(value) => log_timestamps = value,
                        None => {
                            return Err(format!(
                                "invalid logtimestamps value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !header_lead_set {
            if let Some(values) = conf.get("headerlead") {
                if let Some(raw) = values.last() {
                    header_lead = raw.parse::<i32>().map_err(|_| {
                        format!("invalid headerlead '{raw}' in {}", conf_file.display())
                    })?;
                    if header_lead < 0 {
                        return Err(format!(
                            "invalid headerlead '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                    header_lead_set = true;
                }
            }
        }

        if let Some(values) = conf.get("addnode") {
            for raw in values {
                let node = raw.trim().to_string();
                if !node.is_empty() && addnode_nodes_seen.insert(node.clone()) {
                    addnode_nodes.push(node);
                }
            }
        }

        if let Some(values) = conf.get("assumeutxocheckpoint") {
            for raw in values {
                let spec = raw.trim().to_string();
                if !spec.is_empty() && assumeutxo_checkpoint_seen.insert(spec.clone()) {
                    assumeutxo_checkpoint_specs.push(spec);
                }
            }
        }

        if let Some(values) = conf.get("insightexplorer").or_else(|| conf.get("explorer")) {
            if let Some(raw) = values.last() {
                match parse_conf_bool(raw) {
                    Some(enabled) => {
                        if !index_tx_set {
                            index_tx = enabled;
                        }
                        if !index_spent_set {
                            index_spent = enabled;
                        }
                        if !index_address_set {
                            index_address = enabled;
                        }
                        if !index_timestamp_set {
                            index_timestamp = enabled;
                        }
                        if !block_filter_index_set {
                            block_filter_index = enabled;
                        }
                    }
                    None => {
                        return Err(format!(
                            "invalid insightexplorer value '{raw}' in {}",
                            conf_file.display()
                        ));
                    }
                }
            }
        }
        if !index_tx_set {
            if let Some(values) = conf.get("txindex") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => index_tx = v,
                        None => {
                            return Err(format!(
                                "invalid txindex value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }
        if !index_spent_set {
            if let Some(values) = conf.get("spentindex") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => index_spent = v,
                        None => {
                            return Err(format!(
                                "invalid spentindex value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }
        if !index_address_set {
            if let Some(values) = conf.get("addressindex") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => index_address = v,
                        None => {
                            return Err(format!(
                                "invalid addressindex value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }
        if !index_timestamp_set {
            if let Some(values) = conf.get("timestampindex") {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => index_timestamp = v,
                        None => {
                            return Err(format!(
                                "invalid timestampindex value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }
        if !block_filter_index_set {
            if let Some(values) = conf.get("blockfilterindex") {
                if let Some(raw) = values.last() {
                    if raw.trim().eq_ignore_ascii_case("basic") {
                        block_filter_index = true;
                    } else {
                        match parse_conf_bool(raw) {
                            Some(v) => block_filter_index = v,
                            None => {
                                return Err(format!(
                                    "invalid blockfilterindex value '{raw}' in {}",
                                    conf_file.display()
                                ));
                            }
                        }
                    }
                }
            }
        }
        if !assume_valid_set {
            if let Some(values) = conf.get("assumevalid").or_else(|| conf.get("checkpoints")) {
                if let Some(raw) = values.last() {
                    match parse_conf_bool(raw) {
                        Some(v) => assume_valid_checkpoints = v,
                        None => {
                            return Err(format!(
                                "invalid assumevalid value '{raw}' in {}",
                                conf_file.display()
                            ));
                        }
                    }
                }
            }
        }

        if !active_fluxnode_enabled_set {
            if let Some(values) = conf.get("fluxnode").or_else(|| conf.get("zelnode")) {
                if let Some(raw) = values.last() {
                    if let Some(v) = parse_conf_bool(raw) {
                        active_fluxnode.enabled = v;
                    }
                }
            }
        }
        if active_fluxnode.privkey_wif.is_none() {
            if let Some(values) = conf
                .get("fluxnodeprivkey")
                .or_else(|| conf.get("zelnodeprivkey"))
            {
                if let Some(raw) = values.last() {
                    if !raw.trim().is_empty() {
                        active_fluxnode.privkey_wif =
                            Some(zeroize::Zeroizing::new(raw.trim().to_string()));
                    }
                }
            }
        }
        if active_fluxnode.fluxbench_daemon_path.is_none() {
            if let Some(values) = conf.get("fluxbenchdpath") {
                if let Some(raw) = values.last() {
                    if !raw.trim().is_empty() {
                        active_fluxnode.fluxbench_daemon_path =
                            active_fluxnode::validate_configured_binary_path(
                                Some(Path::new(raw.trim())),
                                "fluxbenchdpath",
                            )?;
                    }
                }
            }
        }
        if active_fluxnode.fluxbench_cli_path.is_none() {
            if let Some(values) = conf.get("fluxbenchclipath") {
                if let Some(raw) = values.last() {
                    if !raw.trim().is_empty() {
                        active_fluxnode.fluxbench_cli_path =
                            active_fluxnode::validate_configured_binary_path(
                                Some(Path::new(raw.trim())),
                                "fluxbenchclipath",
                            )?;
                    }
                }
            }
        }
        if active_fluxnode.outpoint_hash.is_none() {
            if let Some(values) = conf
                .get("fluxnodeoutpoint")
                .or_else(|| conf.get("zelnodeoutpoint"))
            {
                if let Some(raw) = values.last() {
                    if !raw.trim().is_empty() {
                        active_fluxnode.outpoint_hash = Some(raw.trim().to_string());
                    }
                }
            }
        }
        if active_fluxnode.outpoint_index.is_none() {
            if let Some(values) = conf
                .get("fluxnodeindex")
                .or_else(|| conf.get("zelnodeindex"))
            {
                if let Some(raw) = values.last() {
                    let parsed = raw.trim().parse::<u32>().map_err(|_| {
                        format!(
                            "invalid fluxnodeindex value '{raw}' in {}",
                            conf_file.display()
                        )
                    })?;
                    active_fluxnode.outpoint_index = Some(parsed);
                }
            }
        }
        if !active_fluxnode_arcane_set {
            if let Some(values) = conf.get("arcane") {
                if let Some(raw) = values.last() {
                    if let Some(v) = parse_conf_bool(raw) {
                        active_fluxnode.arcane = v;
                    }
                }
            }
        }
        if !active_fluxnode_pon_minter_set {
            if let Some(values) = conf.get("ponminter") {
                if let Some(raw) = values.last() {
                    if let Some(v) = parse_conf_bool(raw) {
                        active_fluxnode.pon_minter = v;
                    }
                }
            }
        }

        let supported_keys = [
            "addnode",
            "addressindex",
            "arcane",
            "assumeutxocheckpoint",
            "assumevalid",
            "bind",
            "blockfilterindex",
            "checkpoints",
            "daemon",
            "datadir",
            "dbcache",
            "experimentalfeatures",
            "explorer",
            "exportdir",
            "externalip",
            "fluxbenchclipath",
            "fluxbenchdpath",
            "fluxnode",
            "fluxnodeindex",
            "fluxnodeoutpoint",
            "fluxnodeprivkey",
            "headerlead",
            "insightexplorer",
            "limitfreerelay",
            "logformat",
            "loglevel",
            "logtimestamps",
            "listen",
            "lite",
            "maxconnections",
            "maxmempool",
            "mineraddress",
            "minrelaytxfee",
            "ponminter",
            "port",
            "profile",
            "proxy",
            "prune",
            "rpcallowip",
            "rpcbind",
            "rpccookiefile",
            "rpcinfofile",
            "rpcpassword",
            "rpcport",
            "rpcuser",
            "regtest",
            "server",
            "spentindex",
            "testnet",
            "timestampindex",
            "tor",
            "torallownullauth",
            "torcontrol",
            "torcookie",
            "torlisten",
            "torpassword",
            "torpasswordfile",
            "allowremotetorcontrol",
            "allownonloopbackintor",
            "txconfirmtarget",
            "txindex",
            "v2only",
            "v2transport",
            "zelnode",
            "zelnodeindex",
            "zelnodeoutpoint",
            "zelnodeprivkey",
            "zmqpubhashblock",
            "zmqpubhashtx",
            "zmqpubrawblock",
            "zmqpubrawtx",
            "zmqpubhashblockheight",
            "zmqpubchainreorg",
            "zmqpubcheckedblock",
            "zmqpubfluxnodelistdelta",
            "zmqpubfluxnodestatus",
            "ssprelay",
            "ssprelayserver",
            "fusionapi",
            "electrumaddr",
            "esploraaddr",
            "esplora",
            "watchfluxnode",
            "watchwebhook",
            "watchwebhookformat",
            "watchconfirmwarnblocks",
            "ibdbatchmb",
        ];
        let mut unsupported: Vec<String> = conf
            .keys()
            .filter(|key| !supported_keys.contains(&key.as_str()))
            .cloned()
            .collect();
        unsupported.sort();
        unsupported_conf_keys = unsupported;
    }

    // Apply CLI --port / --rpc-bind / --rpc-port overrides after network & flux.conf resolution.
    if let Some(port) = p2p_port_cli {
        let ip = p2p_addr
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        p2p_addr = Some(SocketAddr::new(ip, port));
    }
    if rpc_bind_cli.is_some() || rpc_port_cli.is_some() {
        let base = rpc_addr.unwrap_or_else(|| default_rpc_addr(network));
        let ip = rpc_bind_cli.unwrap_or_else(|| base.ip());
        let port = rpc_port_cli.unwrap_or_else(|| base.port());
        rpc_addr = Some(SocketAddr::new(ip, port));
    }
    if tor_listen {
        if tor_set && !tor && proxy.is_none() {
            return Err(format!(
                "--tor-listen requires Tor privacy mode and cannot be combined with --no-tor\n{}",
                usage()
            ));
        }
        if p2p_listen_set && !p2p_listen {
            return Err(format!(
                "--tor-listen requires inbound P2P listening and cannot be combined with --no-p2p-listen\n{}",
                usage()
            ));
        }
        if p2p_bind_explicit && p2p_addr.is_some_and(|a| !a.ip().is_loopback()) {
            return Err(format!(
                "--tor-listen requires a loopback P2P bind address (127.0.0.1); refusing non-loopback bind\n{}",
                usage()
            ));
        }
        if let Some(addr) = p2p_addr {
            p2p_addr = Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                addr.port(),
            ));
        }
        if proxy.is_none() {
            tor = true;
        }
        p2p_listen = true;
    } else if (tor || proxy.is_some()) && !p2p_listen_set {
        p2p_listen = false;
    }
    if let Some(addr) = tor_control {
        tor_control::validate_tor_control_addr(addr, allow_remote_tor_control)?;
    }
    let privacy_mode = tor || proxy.is_some();
    for (flag, addr_opt) in [
        ("--dashboard-addr", dashboard_addr),
        ("--electrum-addr", electrum_addr),
        ("--esplora-addr", esplora_addr),
    ] {
        if let Some(addr) = addr_opt {
            let _ = fluxd_p2p::service::validate_tor_service_bind(
                flag,
                addr,
                privacy_mode,
                allow_non_loopback_in_tor,
            )?;
        }
    }
    let _ =
        zmq::validate_zmq_config_for_privacy(&zmq_config, privacy_mode, allow_non_loopback_in_tor)?;
    if regtest_pon && network != Network::Regtest {
        return Err("--regtest-pon requires --regtest".into());
    }
    if regtest_pon && snapshot_action.is_some() {
        return Err("--regtest-pon is for local block replay only and cannot use snapshots".into());
    }
    if v2_only && !v2_transport {
        return Err(
            "cannot combine --no-v2transport / v2transport=0 with --v2-only / v2only=1".to_string(),
        );
    }

    logging::init(logging::LogConfig {
        level: log_level,
        format: log_format,
        timestamps: log_timestamps,
    });
    if !unsupported_conf_keys.is_empty() {
        log_warn!(
            "Warning: ignoring unsupported keys in {}: {}",
            conf_file.display(),
            unsupported_conf_keys.join(", ")
        );
    }

    let host_ram_mb = detect_host_ram_mb();
    let host_cores = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4);
    let profile_was_auto = profile.is_none();
    let active_profile = profile.unwrap_or_else(|| RunProfile::select_auto(host_ram_mb, node_mode));
    let hw_workers = compute_hardware_workers(host_cores, active_profile);
    {
        macro_rules! set_default {
            ($var:ident, $set:ident, $value:expr) => {
                if !$set {
                    $var = $value;
                }
            };
        }

        match active_profile {
            RunProfile::Low => {
                set_default!(getdata_batch, getdata_batch_set, 64);
                set_default!(block_peers, block_peers_set, 3);
                set_default!(header_peers, header_peers_set, 4);
                set_default!(tx_peers, tx_peers_set, 1);
                set_default!(inflight_per_peer, inflight_per_peer_set, 2);
                set_default!(header_lead, header_lead_set, DEFAULT_HEADER_LEAD);

                set_default!(mempool_max_mb, mempool_max_mb_set, 64);
                set_default!(
                    mempool_persist_interval_secs,
                    mempool_persist_interval_set,
                    0
                );
                set_default!(
                    fee_estimates_persist_interval_secs,
                    fee_estimates_persist_interval_set,
                    0
                );
                set_default!(status_interval_secs, status_interval_set, 30);

                set_default!(db_cache_mb, db_cache_set, 48);
                set_default!(db_write_buffer_mb, db_write_buffer_set, 160);
                set_default!(db_journal_mb, db_journal_set, 320);
                set_default!(db_memtable_mb, db_memtable_set, 16);
                set_default!(
                    db_flush_workers,
                    db_flush_workers_set,
                    hw_workers.db_flush_workers
                );
                set_default!(
                    db_compaction_workers,
                    db_compaction_workers_set,
                    hw_workers.db_compaction_workers
                );

                set_default!(utxo_cache_entries, utxo_cache_entries_set, 40_000);
                set_default!(header_verify_workers, header_verify_workers_set, 0);
                set_default!(verify_workers, verify_workers_set, 0);
                set_default!(verify_queue, verify_queue_set, 0);
                set_default!(shielded_workers, shielded_workers_set, 0);
                set_default!(ibd_batch_mb, ibd_batch_mb_set, 16);
            }
            RunProfile::Default => {
                set_default!(
                    db_flush_workers,
                    db_flush_workers_set,
                    hw_workers.db_flush_workers
                );
                set_default!(
                    db_compaction_workers,
                    db_compaction_workers_set,
                    hw_workers.db_compaction_workers
                );
            }
            RunProfile::High => {
                set_default!(getdata_batch, getdata_batch_set, 256);
                set_default!(block_peers, block_peers_set, 8);
                set_default!(header_peers, header_peers_set, 10);
                set_default!(tx_peers, tx_peers_set, 3);
                set_default!(inflight_per_peer, inflight_per_peer_set, 3);
                set_default!(header_lead, header_lead_set, DEFAULT_HEADER_LEAD);

                set_default!(mempool_max_mb, mempool_max_mb_set, 300);

                set_default!(db_cache_mb, db_cache_set, 384);
                set_default!(db_write_buffer_mb, db_write_buffer_set, 640);
                set_default!(db_journal_mb, db_journal_set, 1280);
                set_default!(db_memtable_mb, db_memtable_set, 64);
                set_default!(
                    db_flush_workers,
                    db_flush_workers_set,
                    hw_workers.db_flush_workers
                );
                set_default!(
                    db_compaction_workers,
                    db_compaction_workers_set,
                    hw_workers.db_compaction_workers
                );

                set_default!(utxo_cache_entries, utxo_cache_entries_set, 350_000);
                set_default!(ibd_batch_mb, ibd_batch_mb_set, 64);
            }
        }

        if profile_was_auto {
            match host_ram_mb {
                Some(ram) => log_info!(
                    "Resource profile: {} (auto-selected for {} MiB host RAM, {} CPU cores, mode={})",
                    active_profile.as_str(),
                    ram,
                    host_cores,
                    node_mode.as_str()
                ),
                None => log_info!(
                    "Resource profile: {} (auto-selected for {} CPU cores, mode={})",
                    active_profile.as_str(),
                    host_cores,
                    node_mode.as_str()
                ),
            }
        } else {
            log_info!(
                "Resource profile: {} ({} CPU cores)",
                active_profile.as_str(),
                host_cores
            );
        }
    }

    if snapshot_background_verify && snapshot_allow_unverified {
        return Err(format!(
            "--allow-unverified-snapshot cannot be combined with --background-verify; AssumeUTXO snapshots require --expected-checksum <sha256> or a matching --assumeutxo-checkpoint\n{}",
            usage()
        ));
    }

    if rpc_user.is_some() ^ rpc_pass.is_some() {
        return Err(format!(
            "rpcuser and rpcpassword must both be set (via CLI or flux.conf)\n{}",
            usage()
        ));
    }
    if rpc_user.as_deref().is_some_and(|u| u.trim().is_empty()) {
        return Err(format!(
            "rpcuser must not be empty (via CLI or flux.conf)\n{}",
            usage()
        ));
    }
    if rpc_pass.as_deref().is_some_and(|p| p.trim().is_empty()) {
        return Err(format!(
            "rpcpassword must not be empty (via CLI or flux.conf)\n{}",
            usage()
        ));
    }

    if let Some(address) = miner_address.as_deref() {
        address_to_script_pubkey(address, network).map_err(|err| {
            let message = match err {
                AddressError::UnknownPrefix => "miner address has invalid prefix",
                _ => "invalid miner address",
            };
            format!("{message} '{address}'\n{}", usage())
        })?;
    }

    let require_standard = require_standard.unwrap_or(network != Network::Regtest);
    let partition_count = fluxd_storage::Column::ALL.len() as u64;
    if !db_memtable_set && db_memtable_mb == 0 {
        db_memtable_mb = DEFAULT_DB_MEMTABLE_MB;
    }
    let memtable_bytes = mb_to_bytes(db_memtable_mb);
    if memtable_bytes > u64::from(u32::MAX) {
        return Err(format!(
            "db memtable too large '{db_memtable_mb}'\n{}",
            usage()
        ));
    }
    let memtable_bytes = memtable_bytes as u32;

    let total_memtable_bytes = FjallOptions {
        memtable_bytes: Some(memtable_bytes),
        ..Default::default()
    }
    .total_memtable_budget_bytes();
    let min_write_buffer_mb = total_memtable_bytes.div_ceil(1024 * 1024).max(1);
    let min_journal_mb = min_write_buffer_mb.saturating_mul(2).max(64);
    if db_write_buffer_mb < min_write_buffer_mb {
        if db_write_buffer_set {
            log_warn!(
                "Warning: --db-write-buffer-mb ({}) is below tuned memtable budget ({} MiB across {} keyspaces); clamping to {}",
                db_write_buffer_mb,
                min_write_buffer_mb,
                partition_count,
                min_write_buffer_mb
            );
        }
        db_write_buffer_mb = min_write_buffer_mb;
    } else if !db_write_buffer_set {
        db_write_buffer_mb = db_write_buffer_mb.max(min_write_buffer_mb);
    }
    if db_journal_mb < min_journal_mb {
        if db_journal_set {
            log_warn!(
                "Warning: --db-journal-mb ({}) is below 2 × tuned memtable budget ({} MiB); clamping to {}",
                db_journal_mb,
                min_journal_mb,
                min_journal_mb
            );
        }
        db_journal_mb = min_journal_mb;
    } else if !db_journal_set {
        db_journal_mb = db_journal_mb.max(min_journal_mb);
    }

    let db_cache_bytes = Some(mb_to_bytes(db_cache_mb));
    let db_write_buffer_bytes = Some(mb_to_bytes(db_write_buffer_mb));
    let db_journal_bytes = Some(mb_to_bytes(db_journal_mb));
    let db_memtable_bytes = Some(memtable_bytes);
    let db_flush_workers = Some(db_flush_workers);
    let db_compaction_workers = Some(db_compaction_workers);

    if tui {
        // Keep INFO logs enabled for the in-memory TUI Live Activity feed and Logs tab
        // (stderr is suppressed automatically while the alternate-screen TUI is active).
        if !log_level_explicit {
            log_level = logging::Level::Info;
        }
        if !status_interval_set {
            status_interval_secs = 0;
        }
    }

    let tui_start_in_setup = tui && !conf_exists;

    let mut assumeutxo_checkpoints = Vec::with_capacity(assumeutxo_checkpoint_specs.len());
    for spec in &assumeutxo_checkpoint_specs {
        let cp = fluxd_chainstate::assumeutxo::parse_checkpoint_spec(network, spec)
            .map_err(|err| format!("invalid --assumeutxo-checkpoint '{spec}': {err}"))?;
        assumeutxo_checkpoints.push(cp);
    }

    #[cfg(feature = "operator")]
    let watchtower_webhook = watchtower_webhook_url.map(|url| watchtower::WebhookConfig {
        url,
        format: watchtower_webhook_format,
    });

    Ok(CliAction::Run(Config {
        backend,
        data_dir,
        #[cfg(feature = "operator")]
        conf_path: conf_file,
        node_mode,
        profile: active_profile,
        network,
        regtest_pon,
        params_dir: params_dir.unwrap_or_else(default_params_dir),
        fetch_params,
        no_fetch_params,
        reindex,
        resync,
        reindex_txindex,
        reindex_spentindex,
        reindex_addressindex,
        reindex_timestampindex,
        reindex_blockfilterindex,
        index_tx,
        index_spent,
        index_address,
        index_timestamp,
        block_filter_index,
        db_info,
        db_info_keys,
        db_integrity,
        snapshot_action,
        snapshot_expected_checksum,
        snapshot_background_verify,
        snapshot_allow_unverified,
        assumeutxo_checkpoints,
        miner_address,
        tx_confirm_target,
        scan_flatfiles,
        scan_supply,
        scan_fluxnodes,
        debug_fluxnode_payee_script,
        debug_fluxnode_payout_height,
        debug_fluxnode_payee_candidates,
        check_script,
        assume_valid_checkpoints,
        log_level,
        log_format,
        log_timestamps,
        p2p_listen,
        p2p_addr,
        v2_transport,
        v2_only,
        tor,
        tor_listen,
        tor_control,
        allow_remote_tor_control,
        tor_allow_null_auth,
        tor_password,
        tor_password_file,
        tor_password_from_argv,
        tor_cookie,
        allow_non_loopback_in_tor,
        proxy,
        external_ip,
        rpc_addr,
        rpc_user,
        rpc_pass,
        rpc_cookie_file,
        rpc_info_file,
        export_dir,
        rpc_allow_ips,
        getdata_batch,
        block_peers,
        header_peers,
        header_lead,
        header_peer_addrs,
        addnode_nodes,
        max_connections,
        tx_peers,
        inflight_per_peer,
        require_standard,
        min_relay_fee_per_kb,
        limit_free_relay_kb_per_minute,
        mempool_max_bytes: mb_to_bytes(mempool_max_mb).try_into().unwrap_or(usize::MAX),
        mempool_persist_interval_secs,
        fee_estimates_persist_interval_secs,
        status_interval_secs,
        tui,
        #[cfg(feature = "operator")]
        tui_auto_attach: resolve_tui_auto_attach(
            tui_explicit,
            default_tui,
            tui,
            raw_vec.is_empty(),
            background,
            headless_set,
        ),
        tui_start_in_setup,
        #[cfg(feature = "operator")]
        tui_privacy,
        dashboard_addr,
        electrum_addr,
        esplora_addr,
        esplora_enabled,
        db_cache_bytes,
        db_write_buffer_bytes,
        db_journal_bytes,
        db_memtable_bytes,
        db_flush_workers,
        db_compaction_workers,
        db_fsync_ms,
        utxo_cache_entries,
        header_verify_workers,
        verify_workers,
        verify_queue,
        shielded_workers,
        ibd_batch_mb,
        zmq: zmq_config,
        active_fluxnode,
        #[cfg(feature = "operator")]
        watchtower_targets,
        #[cfg(feature = "operator")]
        watchtower_webhook,
        #[cfg(feature = "operator")]
        watchtower_confirm_warn_blocks,
        #[cfg(feature = "operator")]
        ssp_relay_url,
        #[cfg(feature = "operator")]
        ssp_relay_server,
        #[cfg(feature = "operator")]
        fusion_api_url,
    }))
}

pub(crate) fn load_flux_conf(path: &Path) -> Result<Option<HashMap<String, Vec<String>>>, String> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };

    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for raw_line in contents.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(idx) = line.find('#') {
            line = &line[..idx];
        }
        if let Some(idx) = line.find(';') {
            line = &line[..idx];
        }
        line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (line, "1"),
        };
        if key.is_empty() {
            continue;
        }
        let key = key.to_ascii_lowercase();
        out.entry(key).or_default().push(value.to_string());
    }
    Ok(Some(out))
}

fn parse_conf_bool(value: &str) -> Option<bool> {
    let value = value.trim();
    if value.is_empty() {
        return Some(true);
    }
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn parse_socket_addr_with_default_port(value: &str, default_port: u16) -> Option<SocketAddr> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Some(addr);
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, default_port));
    }
    None
}

pub(crate) fn resolve_node_addrs(value: &str, default_port: u16) -> Vec<SocketAddr> {
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return vec![addr];
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, default_port)];
    }
    // Never pass `.onion` hostnames or any hostname while proxied to OS clearnet DNS.
    let lower = value.to_ascii_lowercase();
    if lower.contains(".onion") || configured_p2p_proxy().is_some() {
        return Vec::new();
    }
    let resolved = if value.rfind(':').is_some() {
        value.to_socket_addrs()
    } else {
        (value, default_port).to_socket_addrs()
    };
    let mut out: Vec<SocketAddr> = match resolved {
        Ok(iter) => iter.collect(),
        Err(_) => Vec::new(),
    };
    out.sort_by_key(|addr| addr.to_string());
    out.dedup();
    out
}

fn mb_to_bytes(mb: u64) -> u64 {
    mb.saturating_mul(1024 * 1024)
}

fn parse_hex_bytes(value: &str) -> Option<Vec<u8>> {
    let mut hex = value.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.len() % 2 == 1 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let mut iter = hex.as_bytes().iter().copied();
    while let (Some(high), Some(low)) = (iter.next(), iter.next()) {
        let high = (high as char).to_digit(16)? as u8;
        let low = (low as char).to_digit(16)? as u8;
        bytes.push(high << 4 | low);
    }
    Some(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(out, "{:02x}", byte);
    }
    out
}

fn outpoint_to_string(outpoint: &OutPoint) -> String {
    format!(
        "{}:{}",
        stats::hash256_to_hex(&outpoint.hash),
        outpoint.index
    )
}

fn parse_fee_rate_per_kb(value: &str) -> Result<i64, String> {
    if value.contains('.') {
        return parse_amount_zat(value);
    }
    value
        .parse::<i64>()
        .map_err(|_| format!("invalid fee rate '{value}'"))
        .and_then(|amount| {
            if amount < 0 {
                return Err("fee rate must be >= 0".to_string());
            }
            Ok(amount)
        })
}

fn parse_amount_zat(value: &str) -> Result<i64, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("amount is empty".to_string());
    }
    if value.starts_with('-') {
        return Err("amount must be >= 0".to_string());
    }

    let (whole, frac) = match value.split_once('.') {
        Some((whole, frac)) => (whole, Some(frac)),
        None => (value, None),
    };
    if whole.is_empty() && frac.is_none() {
        return Err(format!("invalid amount '{value}'"));
    }

    let whole = if whole.is_empty() {
        0i64
    } else {
        whole
            .parse::<i64>()
            .map_err(|_| format!("invalid amount '{value}'"))?
    };
    if whole < 0 {
        return Err("amount must be >= 0".to_string());
    }

    let mut frac_value = 0i64;
    if let Some(frac) = frac {
        if frac.len() > 8 {
            return Err(format!("amount has too many decimal places '{value}'"));
        }
        if !frac.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(format!("invalid amount '{value}'"));
        }
        let mut frac_str = frac.to_string();
        while frac_str.len() < 8 {
            frac_str.push('0');
        }
        frac_value = frac_str
            .parse::<i64>()
            .map_err(|_| format!("invalid amount '{value}'"))?;
    }

    whole
        .checked_mul(COIN)
        .and_then(|whole_zat| whole_zat.checked_add(frac_value))
        .ok_or_else(|| format!("amount out of range '{value}'"))
}

pub(crate) fn default_rpc_addr(network: Network) -> SocketAddr {
    let port = match network {
        Network::Mainnet => 16_124,
        Network::Testnet | Network::Regtest => 26_124,
    };
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn default_p2p_addr(network: Network) -> SocketAddr {
    let port = match network {
        Network::Mainnet => 16_125,
        Network::Testnet | Network::Regtest => 26_125,
    };
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
}

/// Runs synchronous CPU/disk work without stalling Tokio's multi-threaded async reactor.
fn run_blocking_inline<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HardwareWorkerPlan {
    verify_workers: usize,
    shielded_workers: usize,
    header_verify_workers: usize,
    db_flush_workers: usize,
    db_compaction_workers: usize,
}

fn compute_hardware_workers(cores: usize, profile: RunProfile) -> HardwareWorkerPlan {
    let cores = cores.max(1);
    // Reserve 1 core for async P2P/RPC I/O and sequential commit when cores >= 3.
    let compute_cores = if cores >= 3 { cores - 1 } else { cores };
    // Block decode/verify workers and shielded Groth16 workers are complementary
    // (shielded threads sleep at 0% CPU during transparent blocks), so size both
    // from full compute_cores instead of starving verify_workers down to 1 thread.
    let verify_workers = match profile {
        RunProfile::Low => compute_cores.clamp(1, 4),
        RunProfile::Default => compute_cores.clamp(1, 16),
        RunProfile::High => compute_cores.clamp(1, 32),
    };
    let shielded_workers = match profile {
        RunProfile::Low => (compute_cores / 2).clamp(1, 2),
        RunProfile::Default => compute_cores.clamp(1, 8),
        RunProfile::High => compute_cores.clamp(1, 16),
    };
    let header_verify_workers = match profile {
        RunProfile::Low => compute_cores.clamp(1, 4),
        RunProfile::Default => compute_cores.clamp(1, 16),
        RunProfile::High => compute_cores.clamp(1, 32),
    };
    let (db_flush_workers, db_compaction_workers) = match profile {
        RunProfile::Low => (1, (cores / 2).clamp(1, 2)),
        RunProfile::Default => ((cores / 4).clamp(1, 3), (cores / 2).clamp(2, 6)),
        RunProfile::High => ((cores / 3).clamp(2, 4), ((cores * 2) / 3).clamp(3, 8)),
    };
    HardwareWorkerPlan {
        verify_workers,
        shielded_workers,
        header_verify_workers,
        db_flush_workers,
        db_compaction_workers,
    }
}

fn resolve_verify_settings(
    config: &Config,
    getdata_batch: usize,
    inflight_per_peer: usize,
    block_peers: usize,
) -> VerifySettings {
    let cores = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4);
    let plan = compute_hardware_workers(cores, config.profile);
    let shielded_workers = if config.shielded_workers > 0 {
        config.shielded_workers
    } else {
        plan.shielded_workers
    };
    let verify_workers = if config.verify_workers > 0 {
        config.verify_workers
    } else {
        plan.verify_workers
    };
    let inflight = getdata_batch
        .saturating_mul(inflight_per_peer.max(1))
        .saturating_mul(block_peers.max(1));
    let verify_queue = if config.verify_queue > 0 {
        config.verify_queue
    } else {
        inflight.max(64)
    };

    VerifySettings {
        verify_workers,
        verify_queue,
        shielded_workers,
        ibd_batch_bytes: (config.ibd_batch_mb as usize).saturating_mul(1024 * 1024),
    }
}

fn resolve_header_verify_workers(config: &Config) -> usize {
    if config.header_verify_workers > 0 {
        return config.header_verify_workers;
    }
    let cores = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4);
    compute_hardware_workers(cores, config.profile).header_verify_workers
}

#[cfg(not(feature = "operator"))]
fn usage() -> String {
    validator::HELP.into()
}

#[cfg(feature = "operator")]
fn usage() -> String {
    [
        "Usage:",
        "  fluxd [options]",
        "  fluxd <command> [options]",
        "  fluxd-cli [options]",
        "  fluxd-cli <command> [options]",
        "",
        "Commands:",
        "  help            Print this help and exit",
        "  version         Print version and exit",
        "  db-info         Alias for --db-info",
        "  db-info-keys    Alias for --db-info-keys",
        "  db-integrity    Alias for --db-integrity",
        "  scan-flatfiles  Alias for --scan-flatfiles",
        "  scan-supply     Alias for --scan-supply",
        "  scan-fluxnodes  Alias for --scan-fluxnodes",
        "  snapshot export <file>   Export a consensus snapshot (prints file_sha256 for verification)",
        "  snapshot serve           Accept one local authenticated loadtxoutset before first startup",
        "  snapshot import <file> --expected-checksum <sha256> [--background-verify] [--assumeutxo-checkpoint <spec>] [--allow-unverified-snapshot]  Import a snapshot into an empty DB",
        "  snapshot inspect <file>  Inspect snapshot header metadata without modifying DB",
        wallet::recovery::HELP,
        "",
        "Options:",
        "  --help, -h  Print this help and exit",
        "  --version, -V  Print version and exit",
        "  --backend   Storage backend to use (default: fjall)",
        "  --node-mode  Node mode (full|lite) (default: full)",
        "  --lite  Shorthand for --node-mode lite (pruned, minimal indexes)",
        "  --data-dir  Base data directory (default: ./data)",
        "  --conf  Config file path (default: <data-dir>/flux.conf)",
        "  --params-dir    Shielded params directory (default: ~/.zcash-params)",
        "  --expected-checksum <sha256>  Verify full-file SHA-256 (file_sha256 / sha256sum) during `snapshot import` (required by default unless a matching --assumeutxo-checkpoint is configured)",
        "  --background-verify  Activate AssumeUTXO mode on `snapshot import` so startup verifies blocks 0..=snapshot_height in the background",
        "  --allow-unverified-snapshot  Explicitly permit `snapshot import` without --expected-checksum or a matching checkpoint (local/regtest tooling only; refused with --background-verify)",
        "  --assumeutxo-checkpoint <height>:<blockhash>:<file_sha256>[:<state_commitment>]  Pin a trusted AssumeUTXO snapshot checkpoint (repeatable)",
        "  --profile  Apply a preset for sync/DB/worker tuning (low|default|high)",
        "  --log-level  Log verbosity (error|warn|info|debug|trace) (default: info)",
        "  --log-format  Log output format (text|json) (default: text)",
        "  --log-timestamps  Enable timestamps in text logs (default: on)",
        "  --no-log-timestamps  Disable timestamps in text logs",
        "  --fetch-params  Download shielded params into --params-dir",
        "  --reindex  Rebuild db/ indexes from existing flatfiles under --data-dir/blocks (no network)",
        "  --resync  Wipe db/ and blocks/ under --data-dir and restart from genesis",
        "  --reindex-txindex  Rebuild txindex from blocks under --data-dir/blocks",
        "  --reindex-spentindex  Rebuild spent index from blocks under --data-dir/blocks",
        "  --reindex-addressindex  Rebuild address index (outpoints + deltas) from blocks under --data-dir/blocks",
        "  --reindex-timestampindex  Rebuild the logical block timestamp index",
        "  --reindex-blockfilterindex  Rebuild BIP 157/158 compact block filter index from blocks under --data-dir/blocks",
        "  --explorer  Enable all Insight block-explorer indexes (txindex, spentindex, addressindex, timestampindex, blockfilterindex)",
        "  --txindex  Maintain transaction lookup index (off by default, matching C++ fluxd)",
        "  --spentindex  Maintain spent-output index (off by default)",
        "  --addressindex  Maintain address outpoint & delta indexes (off by default)",
        "  --timestampindex  Maintain block timestamp index (off by default)",
        "  --blockfilterindex  Maintain BIP 157/158 basic compact block filters & advertise NODE_COMPACT_FILTERS (off by default)",
        "  --db-info  Print DB/flatfile size breakdown and fjall telemetry, then exit",
        "  --db-info-keys  Like --db-info, but also counts keys/bytes in each DB partition (slow)",
        "  --db-integrity  Check up to 288 local blocks and enabled indexes, reporting skipped checks",
        "  --scan-flatfiles  Scan flatfiles for block index mismatches, then exit",
        "  --scan-supply  Scan blocks in the local DB and print coinbase totals, then exit",
        "  --scan-fluxnodes  Scan fluxnode records in the local DB and print summary stats, then exit",
        "  --debug-fluxnode-payee-script  Scan fluxnode records for a matching payee script, then exit",
        "  --debug-fluxnode-payouts  Print expected deterministic fluxnode payouts at a height, then exit",
        "  --debug-fluxnode-payee-candidates  Print ordered deterministic payee candidates for a tier+height, then exit",
        "  --skip-script  Disable script validation (testing only)",
        "  --verify-all-scripts  Verify transparent scripts below checkpoints too (shielded checks stay enabled in both modes)",
        "  --network   Network selection (default: mainnet)",
        "  --miner-address  Default miner address for getblocktemplate when wallet is not available",
        "  --txconfirmtarget  Fee estimation target in blocks when paytxfee is unset (default: 2)",
        "  --p2p-addr  Bind P2P listener (default: 0.0.0.0:16125 mainnet, 26125 testnet)",
        "  --no-p2p-listen  Disable inbound P2P listener",
        "  --tor  Fail-closed Tor SOCKS5 privacy mode (auto-detects 127.0.0.1:9050/9150)",
        "  --tor-listen  Auto-create a Tor v3 hidden service via ControlPort (implies --tor; loopback P2P bind only)",
        "  --tor-control  Tor ControlPort address (loopback only by default; default: 127.0.0.1:9051)",
        "  --allow-remote-tor-control  Permit non-loopback Tor ControlPort address (use only over trusted tunnels)",
        "  --tor-allow-null-auth  Allow unauthenticated NULL Tor ControlPort auth (opt-in; default: off)",
        "  --tor-password-file  File containing Tor ControlPort HASHEDPASSWORD credential (preferred over --tor-password)",
        "  --tor-password  Tor ControlPort HASHEDPASSWORD credential (prefer --tor-password-file to avoid argv exposure)",
        "  --tor-cookie  Explicit Tor ControlPort SAFECOOKIE file path",
        "  --allow-non-loopback-in-tor  Permit non-loopback --dashboard-addr/--electrum-addr/--esplora-addr under --tor/--proxy",
        "  --proxy  SOCKS5 HOST:PORT for outbound P2P (may negotiate no authentication, use --tor for stream isolation)",
        "  --external-ip  Public IPv4/IPv6 to advertise to clearnet P2P peers",
        "  --v2transport / --no-v2transport  Enable/disable Flux v2 encrypted P2P transport (default: enabled)",
        "  --v2-only  Require Flux v2 encrypted transport for all peers (no v1 cleartext fallback)",
        "  --addnode  Add a manual peer (HOST[:PORT], repeatable)",
        "  --rpc-addr  Bind JSON-RPC server (default: 127.0.0.1:16124 mainnet, 26124 testnet)",
        "  --rpc-user  JSON-RPC basic auth username (required unless cookie exists)",
        "  --rpc-pass  JSON-RPC basic auth password (required unless cookie exists)",
        "  --rpc-allow-ip  Allow JSON-RPC requests from IP/CIDR (repeatable; default: localhost only)",
        "  --getdata-batch  Max blocks per getdata request (default: 128)",
        "  --block-peers  Number of parallel peers for block download (default: 3)",
        "  --maxconnections  Maintain at most N total peer connections (default: 125)",
        "  --header-peers  Number of peers to probe for header sync (default: 4)",
        "  --header-peer  Header peer HOST[:PORT] to pin for header sync (repeatable)",
        "  --header-lead  Target header lead over blocks (default: 0 = unlimited headers-first)",
        "  --tx-peers  Number of relay peers for tx inventory/tx relay (0 disables, default: 2)",
        "  --inflight-per-peer  Concurrent getdata requests per peer (default: 1)",
        "  --minrelaytxfee  Minimum relay fee-rate in zatoshis/kB (default: 100)",
        "  --limitfreerelay  Rate-limit free transactions to N*1000 bytes/min (default: 500)",
        "  --accept-non-standard  Disable standardness checks (default: off on mainnet/testnet)",
        "  --regtest-pon  Match C++ v9.1.0 regtest PoN from block 1 (requires a separate fresh regtest data directory)",
        "  --require-standard  Force standardness checks on regtest (default: off)",
        "  --mempool-max-mb  Mempool max size in MiB (0 disables cap, default: 300)",
        "  --mempool-persist-interval  Persist mempool to disk every N seconds (0 disables, default: 60)",
        "  --fee-estimates-persist-interval  Persist fee estimates every N seconds (0 disables, default: 300)",
        "  --status-interval  Status log interval in seconds (default: 15, 0 disables)",
        "  --tui  Launch terminal UI monitor (default for fluxd; use fluxd-cli for headless)",
        "  --tui-privacy  Start TUI with Privacy Mode enabled (masks balances, addresses, QRs, and home paths)",
        "  --tui-attach  Launch TUI monitor in remote attach mode via http://HOST[:PORT]/stats (default port: 8080)",
        "  --db-cache-mb  Fjall block cache size in MiB (default: 256)",
        "  --db-write-buffer-mb  Fjall max write buffer in MiB (default: 2048)",
        "  --db-journal-mb  Fjall max journaling size in MiB (default: 2048)",
        "  --db-memtable-mb  Fjall partition memtable size in MiB (default: 64)",
        "  --db-flush-workers  Fjall flush worker threads (default: 2)",
        "  --db-compaction-workers  Fjall compaction worker threads (default: 4)",
        "  --db-fsync-ms  Fjall journal sync interval in ms (default each batch, 0 disables automatic sync)",
        "  --utxo-cache-entries  In-memory UTXO entry cache size (0 disables, default: 200000)",
        "  --header-verify-workers  POW header verification threads (0 = auto)",
        "  --verify-workers  Pre-validation worker threads (0 = auto)",
        "  --verify-queue  Pre-validation queue depth (0 = auto)",
        "  --shielded-workers  Shielded verification threads (0 = auto)",
        "  --dashboard-addr  Bind dashboard HTTP server (disabled by default)",
        "  --esplora  Mount Esplora-compatible REST API routes under /esplora/... on the dashboard (disabled by default)",
        "  --electrum-addr  Bind built-in Electrum 1.4 JSON-RPC TCP server (e.g. 127.0.0.1:50001)",
        "  --esplora-addr  Bind standalone Esplora-compatible REST API server (e.g. 127.0.0.1:3000)",
        "  --watch-fluxnode  Watch a FluxNode (<txid>:<vout>, <ip>[:port], <t-addr>, or <label>=<spec>; repeatable)",
        "  --watch-webhook  Webhook URL for FluxNode watchtower alerts (HTTPS required unless loopback; blocked under --tor/--proxy)",
        "  --watch-webhook-format  Watchtower webhook payload format (auto|discord|slack|generic, default: auto)",
        "  --watch-confirm-warn-blocks  Alert when FluxNode confirmation TTL falls below N blocks (default: 60)",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::constants::COINBASE_MATURITY;
    use fluxd_primitives::hash::sha256d;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn genesis_pow_validation_is_allowed() {
        for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
            let params = chain_params(network);
            let block = build_genesis_block(&params).expect("genesis block");
            assert_eq!(
                block.transactions[0].txid().unwrap(),
                fluxd_chainstate::state::GENESIS_COINBASE_TXID
            );
            pow_validation::validate_pow_header(&block.header, 0, &params.consensus)
                .expect("genesis pow validation");
        }
    }

    fn merkle_hash_pair(left: &Hash256, right: &Hash256) -> Hash256 {
        let mut buf = [0u8; 64];
        buf[0..32].copy_from_slice(left);
        buf[32..64].copy_from_slice(right);
        sha256d(&buf)
    }

    pub(super) fn merkle_root(txids: &[Hash256]) -> Hash256 {
        if txids.is_empty() {
            return [0u8; 32];
        }
        let mut layer = txids.to_vec();
        while layer.len() > 1 {
            if layer.len() % 2 == 1 {
                let last = *layer.last().expect("non-empty");
                layer.push(last);
            }
            let mut next = Vec::with_capacity(layer.len().div_ceil(2));
            for pair in layer.chunks(2) {
                next.push(merkle_hash_pair(&pair[0], &pair[1]));
            }
            layer = next;
        }
        layer[0]
    }

    pub(super) fn p2pkh_script(pubkey_hash: [u8; 20]) -> Vec<u8> {
        let mut script = Vec::with_capacity(25);
        script.extend_from_slice(&[0x76, 0xa9, 0x14]);
        script.extend_from_slice(&pubkey_hash);
        script.extend_from_slice(&[0x88, 0xac]);
        script
    }

    pub(super) fn build_coinbase_tx(
        height: i32,
        params: &ChainParams,
        miner_script_pubkey: Vec<u8>,
    ) -> Transaction {
        let miner_value = block_subsidy(height, &params.consensus);
        let exchange_amount = exchange_fund_amount(height, &params.funding);
        let foundation_amount = foundation_fund_amount(height, &params.funding);
        let swap_amount = swap_pool_amount(height as i64, &params.swap_pool);

        let mut vout = Vec::new();
        vout.push(TxOut {
            value: miner_value,
            script_pubkey: miner_script_pubkey,
        });
        if exchange_amount > 0 {
            let script = address_to_script_pubkey(params.funding.exchange_address, params.network)
                .expect("exchange address script");
            vout.push(TxOut {
                value: exchange_amount,
                script_pubkey: script,
            });
        }
        if foundation_amount > 0 {
            let script =
                address_to_script_pubkey(params.funding.foundation_address, params.network)
                    .expect("foundation address script");
            vout.push(TxOut {
                value: foundation_amount,
                script_pubkey: script,
            });
        }
        if swap_amount > 0 {
            let script = address_to_script_pubkey(params.swap_pool.address, params.network)
                .expect("swap pool address script");
            vout.push(TxOut {
                value: swap_amount,
                script_pubkey: script,
            });
        }

        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: {
                    let mut sig = vec![0x04];
                    sig.extend_from_slice(&height.to_le_bytes());
                    sig
                },
                sequence: u32::MAX,
            }],
            vout,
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
        }
    }

    pub(super) fn connect_regtest_block(
        chainstate: &ChainState<impl KeyValueStore>,
        params: &ChainParams,
        height: i32,
        transactions: Vec<Transaction>,
    ) -> Hash256 {
        let tip = chainstate
            .best_block()
            .expect("best block")
            .expect("best block present");
        let tip_entry = chainstate
            .header_entry(&tip.hash)
            .expect("header entry")
            .expect("header entry present");
        let spacing = params.consensus.pow_target_spacing.max(1) as u32;
        let time = tip_entry.time.saturating_add(spacing);
        let bits = chainstate
            .next_work_required_bits(&tip.hash, height, time as i64, &params.consensus)
            .expect("next bits");

        let txids: Vec<Hash256> = transactions
            .iter()
            .map(|tx| tx.txid().expect("txid"))
            .collect();
        let merkle_root = merkle_root(&txids);
        let final_sapling_root = chainstate.sapling_root().expect("sapling root");
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: tip.hash,
            merkle_root,
            final_sapling_root,
            time,
            bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };

        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut header_batch,
                false,
            )
            .expect("insert header");
        chainstate
            .commit_batch(header_batch)
            .expect("commit header");

        let block = Block {
            header,
            transactions,
        };
        let block_bytes = block.consensus_encode().expect("encode block");
        let flags = ValidationFlags::default();
        let batch = chainstate
            .connect_block(
                &block,
                height,
                params,
                &flags,
                true,
                None,
                None,
                Some(block_bytes.as_slice()),
                None,
            )
            .expect("connect block");
        chainstate.commit_batch(batch).expect("commit block");
        block.header.hash()
    }

    fn extend_regtest_chain_to_height(
        chainstate: &ChainState<MemoryStore>,
        params: &ChainParams,
        target_height: i32,
    ) {
        loop {
            let tip = chainstate
                .best_block()
                .expect("best block")
                .expect("best block present");
            if tip.height >= target_height {
                break;
            }
            let height = tip.height + 1;
            let coinbase = build_coinbase_tx(height, params, Vec::new());
            connect_regtest_block(chainstate, params, height, vec![coinbase]);
        }
    }

    #[test]
    fn db_schema_version_missing_on_empty_db_is_initialized() {
        let store = Store::memory();
        let version = ensure_db_schema_version(&store, NodeMode::Full).expect("db schema version");
        assert_eq!(version, DB_SCHEMA_VERSION);
        assert_eq!(
            meta_u32(&store, DB_SCHEMA_VERSION_KEY).expect("meta"),
            Some(DB_SCHEMA_VERSION)
        );
    }

    #[test]
    fn db_schema_version_v2_upgrade_preserves_existing_data_without_resync() {
        for mode in [NodeMode::Full, NodeMode::Lite] {
            let store = Store::memory();
            set_meta_u32(&store, DB_SCHEMA_VERSION_KEY, 2).unwrap();
            store
                .put(fluxd_storage::Column::Utxo, b"key", b"old coin")
                .unwrap();
            assert_eq!(ensure_db_schema_version(&store, mode).unwrap(), 2);
            assert_eq!(meta_u32(&store, DB_SCHEMA_VERSION_KEY).unwrap(), Some(2));
            upgrade_db_schema(&store).unwrap();
            assert_eq!(ensure_db_schema_version(&store, mode).unwrap(), 3);
            assert_eq!(
                store
                    .get(fluxd_storage::Column::Utxo, b"key")
                    .unwrap()
                    .unwrap(),
                b"old coin"
            );
        }
    }

    #[test]
    fn db_schema_version_missing_or_v1_on_nonempty_db_requires_rebuild() {
        let store = Store::memory();
        store
            .put(fluxd_storage::Column::HeaderIndex, b"header", b"entry")
            .expect("put header");
        let err = ensure_db_schema_version(&store, NodeMode::Full)
            .expect_err("unversioned db must fail on v3");
        assert!(err.contains("--reindex"), "got: {err}");

        let lite_err = ensure_db_schema_version(&store, NodeMode::Lite)
            .expect_err("unversioned lite db must advise --resync");
        assert!(lite_err.contains("--resync"), "got: {lite_err}");

        store
            .put(
                fluxd_storage::Column::Meta,
                DB_SCHEMA_VERSION_KEY,
                &1u32.to_le_bytes(),
            )
            .expect("put v1");
        let v1_err = ensure_db_schema_version(&store, NodeMode::Full)
            .expect_err("schema v1 must fail on v3");
        assert!(v1_err.contains("mismatch"), "got: {v1_err}");
    }

    #[test]
    fn index_schema_version_missing_on_empty_column_is_initialized() {
        let store = Store::memory();
        let key = b"test_index_schema_version";
        let expected = 42u32;
        let version = ensure_index_schema_version(
            &store,
            "txindex",
            key,
            expected,
            "--reindex-txindex",
            &[fluxd_storage::Column::TxIndex],
        )
        .expect("index version");
        assert_eq!(version, expected);
        assert_eq!(meta_u32(&store, key).expect("meta"), Some(expected));
    }

    #[test]
    fn index_schema_version_missing_on_nonempty_column_is_initialized_for_v1() {
        let store = Store::memory();
        store
            .put(fluxd_storage::Column::TxIndex, b"txid", b"entry")
            .expect("put txindex entry");
        let key = b"test_index_schema_version_nonempty";
        let version = ensure_index_schema_version(
            &store,
            "txindex",
            key,
            1,
            "--reindex-txindex",
            &[fluxd_storage::Column::TxIndex],
        )
        .expect("index version");
        assert_eq!(version, 1);
        assert_eq!(meta_u32(&store, key).expect("meta"), Some(1));
    }

    #[test]
    fn index_schema_version_missing_on_nonempty_column_errors_for_newer_versions() {
        let store = Store::memory();
        store
            .put(fluxd_storage::Column::TxIndex, b"txid", b"entry")
            .expect("put txindex entry");
        let key = b"test_index_schema_version_nonempty_new";
        let err = ensure_index_schema_version(
            &store,
            "txindex",
            key,
            2,
            "--reindex-txindex",
            &[fluxd_storage::Column::TxIndex],
        )
        .unwrap_err();
        assert!(err.contains("schema version missing"), "{err}");
        assert_eq!(meta_u32(&store, key).expect("meta"), None);
    }

    #[test]
    fn reindex_spentindex_rebuilds_details_from_txindex() {
        struct TempDirGuard {
            path: PathBuf,
        }

        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }

        fn temp_data_dir(prefix: &str) -> PathBuf {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
        }

        let data_dir = temp_data_dir("fluxd-spentindex-test");
        let _guard = TempDirGuard {
            path: data_dir.clone(),
        };
        std::fs::create_dir_all(&data_dir).expect("create data dir");
        let blocks_dir = data_dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).expect("create blocks dir");
        let blocks = FlatFileStore::new(&blocks_dir, 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(&blocks_dir, "undo", 10_000_000).expect("flatfiles");
        let store = Arc::new(MemoryStore::new());
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let params = chain_params(Network::Regtest);
        let flags = ValidationFlags::default();
        let write_lock = Mutex::new(());
        ensure_genesis(&chainstate, &params, &flags, None, &write_lock).expect("genesis");

        let pubkey_hash = [0x11u8; 20];
        let miner_script_pubkey = p2pkh_script(pubkey_hash);
        let height = 1;
        let miner_value = block_subsidy(height, &params.consensus);
        let coinbase = build_coinbase_tx(height, &params, miner_script_pubkey);
        let coinbase_txid = coinbase.txid().expect("coinbase txid");
        connect_regtest_block(&chainstate, &params, height, vec![coinbase]);

        extend_regtest_chain_to_height(&chainstate, &params, COINBASE_MATURITY);

        let spend_height = COINBASE_MATURITY + 1;
        let spend_value = miner_value.saturating_sub(1000);
        let spend_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: coinbase_txid,
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: spend_value,
                script_pubkey: Vec::new(),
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
        let coinbase = build_coinbase_tx(spend_height, &params, Vec::new());
        connect_regtest_block(&chainstate, &params, spend_height, vec![coinbase, spend_tx]);

        let outpoint = OutPoint {
            hash: coinbase_txid,
            index: 0,
        };
        let spent_before = chainstate
            .spent_info(&outpoint)
            .expect("spent info")
            .expect("spent entry");
        let details_before = spent_before.details.expect("details");
        assert_eq!(details_before.satoshis, miner_value);
        assert_eq!(details_before.address_type, 1);
        assert_eq!(details_before.address_hash, pubkey_hash);

        let tip = chainstate.best_block().unwrap().unwrap();
        fluxd_chainstate::index_readiness::IndexCoverage::invalidate(
            chainstate.store(),
            &tip,
            &[SecondaryIndex::Spent],
        )
        .unwrap();
        store
            .delete(
                fluxd_storage::Column::SpentIndex,
                fluxd_chainstate::utxo::outpoint_key_bytes(&outpoint).as_bytes(),
            )
            .unwrap();
        rebuild_spentindex(&chainstate, &write_lock).expect("rebuild spent index");

        let spent_after = chainstate
            .spent_info(&outpoint)
            .expect("spent info")
            .expect("spent entry");
        let details_after = spent_after.details.expect("details");
        assert_eq!(details_after.satoshis, details_before.satoshis);
        assert_eq!(details_after.address_type, details_before.address_type);
        assert_eq!(details_after.address_hash, details_before.address_hash);
    }

    #[test]
    fn reorg_refuses_to_disconnect_on_headers_without_competing_blocks() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let data_dir =
            std::env::temp_dir().join(format!("fluxd-reorg-guard-{}-{nanos}", std::process::id()));
        let blocks_dir = data_dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).expect("create blocks dir");
        let blocks = FlatFileStore::new(&blocks_dir, 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 10_000_000).expect("undo");
        let store = Arc::new(MemoryStore::new());
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let params = chain_params(Network::Regtest);
        let flags = ValidationFlags::default();
        let write_lock = Mutex::new(());

        ensure_genesis(&chainstate, &params, &flags, None, &write_lock).expect("genesis");
        let cb1 = build_coinbase_tx(1, &params, Vec::new());
        connect_regtest_block(&chainstate, &params, 1, vec![cb1]);
        let tip_before = chainstate.best_block().expect("best").expect("tip");
        assert_eq!(tip_before.height, 1);

        // Insert a 2-block header-only competing fork from genesis (higher work, NO block data).
        let genesis_hash = params.consensus.hash_genesis_block;
        let genesis_entry = chainstate
            .header_entry(&genesis_hash)
            .expect("genesis entry")
            .expect("present");
        let fork1 = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: genesis_hash,
            merkle_root: [0xaa; 32],
            final_sapling_root: chainstate.sapling_root().expect("sapling"),
            time: genesis_entry.time.saturating_add(120),
            bits: genesis_entry.bits,
            nonce: [1u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let fork2 = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: fork1.hash(),
            merkle_root: [0xbb; 32],
            final_sapling_root: chainstate.sapling_root().expect("sapling"),
            time: fork1.time.saturating_add(120),
            bits: genesis_entry.bits,
            nonce: [2u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[fork1.clone(), fork2.clone()],
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert fork headers");
        chainstate
            .commit_batch(hbatch)
            .expect("commit fork headers");

        // Must NOT disconnect tip_before because fork block bodies are absent.
        let activation = reorg::Activation {
            chainstate: &chainstate,
            write_lock: &write_lock,
            mempool: &Mutex::new(mempool::Mempool::new(0)),
            fee_estimator: &Mutex::new(fee_estimator::FeeEstimator::new(0)),
            params: &params,
            flags: &flags,
            policy: &mempool::MempoolPolicy::standard(0, false),
        };
        let did_reorg = activation.run(&|| false).expect("reorg check").disconnected;
        assert!(!did_reorg);
        let tip_after = chainstate.best_block().expect("best").expect("tip");
        assert_eq!(tip_after.hash, tip_before.hash);
        assert_eq!(tip_after.height, 1);

        // An unreadable competing body must leave the original valid tip active.
        let mut ubatch = WriteBatch::new();
        chainstate.store_unconnected_block_bytes(&mut ubatch, &fork1.hash(), &[1u8]);
        chainstate.store_unconnected_block_bytes(&mut ubatch, &fork2.hash(), &[2u8]);
        chainstate.commit_batch(ubatch).expect("commit unconnected");

        let did_reorg = activation
            .run(&|| false)
            .expect("reorg with data")
            .disconnected;
        assert!(did_reorg);
        let tip_rewound = chainstate.best_block().expect("best").expect("tip");
        assert_eq!(tip_rewound.hash, tip_before.hash);
        assert_eq!(tip_rewound.height, tip_before.height);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn validate_reindex_allowed_guards_lite_and_pruned_dirs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-reindex-guard-{}-{nanos}",
            std::process::id()
        ));
        let blocks = dir.join("blocks");
        let db = dir.join("db");
        std::fs::create_dir_all(&blocks).expect("blocks");
        std::fs::create_dir_all(&db).expect("db");

        // Lite mode is always refused.
        assert!(validate_reindex_allowed(NodeMode::Lite, &blocks, &db).is_err());

        // Empty blocks dir with existing db is refused.
        assert!(validate_reindex_allowed(NodeMode::Full, &blocks, &db).is_err());

        // Missing data00000.dat (only data00005.dat) is refused.
        std::fs::write(blocks.join("data00005.dat"), b"x").expect("write 5");
        assert!(validate_reindex_allowed(NodeMode::Full, &blocks, &db).is_err());

        // Adding data00000.dat allows full reindex.
        std::fs::write(blocks.join("data00000.dat"), b"x").expect("write 0");
        assert!(validate_reindex_allowed(NodeMode::Full, &blocks, &db).is_ok());

        // Presence of .pruned marker still refuses reindex.
        std::fs::write(blocks.join(".pruned"), b"").expect("write marker");
        assert!(validate_reindex_allowed(NodeMode::Full, &blocks, &db).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn addr_book_epoch_failure_counting_prevents_outage_penalty_spiral() {
        let book = AddrBook::default();
        let peer_a: SocketAddr = "1.2.3.4:16125".parse().unwrap();
        let peer_b: SocketAddr = "5.6.7.8:16125".parse().unwrap();
        book.insert_many(vec![peer_a]);

        // Unknown / unroutable addresses must never be created by record_failure.
        let unroutable: SocketAddr = "0.0.0.0:16125".parse().unwrap();
        book.record_failure(unroutable);
        assert!(!book.entries.lock().unwrap().contains_key(&unroutable));

        // Repeated failures while no peer succeeds stay capped at 1.
        book.record_failure(peer_a);
        book.record_failure(peer_a);
        book.record_failure(peer_a);
        assert_eq!(book.entries.lock().unwrap()[&peer_a].failures, 1);

        // Once another peer succeeds, epoch advances and a new failure counts once more.
        book.record_success_raw(peer_b, 2_000_000, 170020);
        book.record_failure(peer_a);
        book.record_failure(peer_a);
        assert_eq!(book.entries.lock().unwrap()[&peer_a].failures, 2);

        // When peer_a itself succeeds, its failures reset to 0.
        book.record_success_raw(peer_a, 2_000_000, 170020);
        assert_eq!(book.entries.lock().unwrap()[&peer_a].failures, 0);
    }

    #[test]
    fn addr_book_eclipse_hardening_caps_subnet_flood_and_diversifies_sample() {
        let book = AddrBook::default();
        // Attacker attempts to flood 120 addresses from one /16 subnet (11.42.x.y).
        let flood: Vec<SocketAddr> = (0u16..120)
            .map(|i| {
                format!("11.42.{}.{}:16125", (i / 250) + 1, (i % 250) + 1)
                    .parse()
                    .unwrap()
            })
            .collect();
        let inserted = book.insert_many(flood);
        assert_eq!(
            inserted, 64,
            "per-/16 cap must block single-subnet table flood"
        );

        // Add 5 honest peers on distinct /16 subnets.
        let honest: Vec<SocketAddr> = vec![
            "20.1.0.1:16125".parse().unwrap(),
            "30.2.0.1:16125".parse().unwrap(),
            "40.3.0.1:16125".parse().unwrap(),
            "50.4.0.1:16125".parse().unwrap(),
            "60.5.0.1:16125".parse().unwrap(),
        ];
        book.insert_many(honest);

        // Sampling 6 peers must return all 6 distinct /16 netgroups (never 2 from 11.42.0.0/16).
        let sampled = book.sample(6);
        assert_eq!(sampled.len(), 6);
        let distinct_groups: HashSet<u64> = sampled.iter().map(addr_bucket_key).collect();
        assert_eq!(
            distinct_groups.len(),
            6,
            "pass 1 sampling must enforce strict /16 netgroup diversity"
        );
    }

    #[test]
    fn anchor_peers_round_trip_and_remove_file_on_load() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "fluxd-anchors-test-{}-{nanos}.dat",
            std::process::id()
        ));
        let a: SocketAddr = "1.2.3.4:16125".parse().unwrap();
        let b: SocketAddr = "5.6.7.8:16125".parse().unwrap();
        let c: SocketAddr = "9.10.11.12:16125".parse().unwrap();
        save_anchors_file(&path, &[a, b, c]).expect("save anchors");
        assert!(path.exists());

        let loaded = load_and_remove_anchors_file(&path).expect("load anchors");
        assert_eq!(loaded, vec![a, b]);
        assert!(!path.exists(), "anchors.dat must be removed after loading");
    }

    #[cfg(unix)]
    mod durability {
        use super::*;
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};

        fn open(dir: &Path, store: Store) -> (Arc<ChainState<Store>>, watch::Receiver<bool>) {
            let files = |prefix| {
                FlatFileStore::new_with_prefix(dir.join("blocks"), prefix, 512)
                    .unwrap()
                    .with_durability(Arc::clone(store.durability()))
            };
            let blocks = files("data");
            let undo = files("undo");
            // Cover both default inline IBD undo and rollover of undo files.
            let archive = dir.file_name().is_none_or(|name| name != "standard");
            let chain = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
                Arc::new(store),
                blocks,
                undo,
                128,
                ChainStateOptions {
                    prune_undo: !archive,
                    ..ChainStateOptions::standard()
                },
            ));
            let (shutdown, rx) = watch::channel(false);
            configure_durability(&chain, shutdown);
            (chain, rx)
        }

        #[test]
        fn early_return_restores_tip_sync_but_unwinding_aborts_the_batch() {
            for unwind in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (chain, shutdown) = open(dir.path(), Store::memory());
                let lock = Mutex::new(());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _guard = IbdBatchGuard::enter(&chain, &lock, true, 1).unwrap();
                    chain
                        .store()
                        .put(fluxd_storage::Column::Meta, b"tip", b"test")
                        .unwrap();
                    if unwind {
                        panic!("injected panic during IBD");
                    }
                }));
                assert_eq!(result.is_err(), unwind);
                assert_eq!(*shutdown.borrow(), unwind);
                assert_eq!(chain.flatfile_sync_on_append(), !unwind);
                let metrics = chain.store().ibd_overlay_metrics();
                assert_eq!(metrics.active, unwind);
                assert_eq!(metrics.flush_count, u64::from(!unwind));
                assert_eq!(sync_on_shutdown(chain.as_ref(), &lock).is_err(), unwind);
            }
        }

        #[test]
        fn failed_file_sync_stops_threshold_drop_finish_and_shutdown() {
            for exit in ["threshold", "drop", "finish", "shutdown"] {
                let dir = tempfile::tempdir().unwrap();
                let (chain, shutdown) = open(dir.path(), Store::memory());
                let lock = Mutex::new(());
                let mut guard = IbdBatchGuard::enter(&chain, &lock, true, 1).unwrap();
                let params = chain_params(Network::Regtest);
                ensure_genesis(&chain, &params, &ValidationFlags::default(), None, &lock).unwrap();
                assert!(chain.store().ibd_dirty_bytes() > 0);
                let hash = params.consensus.hash_genesis_block;
                assert!(chain.header_entry(&hash).unwrap().is_some());
                chain.utxo_stats().unwrap().unwrap();
                chain.value_pools().unwrap().unwrap();
                chain.sapling_root().unwrap();
                // The fd remains writable but the directory barrier must fail.
                let blocks = dir.path().join("blocks");
                let moved = dir.path().join("moved");
                fs::rename(&blocks, &moved).unwrap();
                match exit {
                    "threshold" => assert!(guard.maybe_flush_threshold().is_err()),
                    "finish" => assert!(guard.flush_and_disable().is_err()),
                    "shutdown" => assert!(sync_on_shutdown(chain.as_ref(), &lock).is_err()),
                    _ => {}
                }
                drop(guard);
                assert!(*shutdown.borrow(), "{exit}");
                assert!(chain.header_entry(&hash).is_err());
                assert!(chain.utxo_stats().is_err());
                assert!(chain.value_pools().is_err());
                assert!(chain.sapling_root().is_err());
                fs::rename(moved, blocks).unwrap();
                assert!(sync_on_shutdown(chain.as_ref(), &lock).is_err());
                assert!(chain.store().sync().is_err());
                let Store::Memory(overlay) = chain.store() else {
                    unreachable!()
                };
                assert!(overlay.is_buffering());
                assert_eq!(overlay.metrics().flush_count, 0);
                assert!(!overlay
                    .inner()
                    .has_prefix(fluxd_storage::Column::BlockIndex, &[])
                    .unwrap());
            }
        }

        fn reopen(dir: &Path) -> Arc<ChainState<Store>> {
            let db = FjallStore::open(dir.join("db")).unwrap();
            open(dir, Store::fjall(db)).0
        }

        fn append(chain: &ChainState<Store>, params: &ChainParams, height: i32) {
            let coinbase = build_coinbase_tx(height, params, Vec::new());
            connect_regtest_block(chain, params, height, vec![coinbase]);
        }

        #[test]
        fn sigkill_restart_at_tip_and_during_ibd() {
            const CHILD: &str = "FLUXD_DURABILITY_CHILD";
            let lock = Mutex::new(());
            let params = chain_params(Network::Regtest);
            if let Some(scratch_name) = std::env::var_os(CHILD) {
                // The parent starts this test binary in its own fresh scratch
                // directory. Never open a pre-existing node or an argument path.
                let cwd = std::env::current_dir().unwrap();
                assert_eq!(cwd.file_name().unwrap(), scratch_name);
                assert_eq!(
                    cwd.parent().unwrap(),
                    std::env::temp_dir().canonicalize().unwrap()
                );
                let mode = fs::read_to_string("crash-point").unwrap();
                assert!(matches!(mode.as_str(), "tip" | "ibd" | "standard"));
                let dir = Path::new(if mode == "standard" {
                    "standard"
                } else {
                    "node"
                });
                fs::create_dir(dir).unwrap();
                let chain = reopen(dir);
                ensure_genesis(&chain, &params, &ValidationFlags::default(), None, &lock).unwrap();
                let mut guard = IbdBatchGuard::enter(&chain, &lock, true, 1).unwrap();
                let last = if mode == "standard" { 60 } else { 12 };
                for height in 1..=last {
                    append(&chain, &params, height);
                    if height == last - 6 {
                        guard.maybe_flush_threshold().unwrap();
                    }
                }
                assert_eq!(chain.store().ibd_overlay_metrics().flush_count, 1);
                if mode == "tip" {
                    guard.flush_and_disable().unwrap();
                    append(&chain, &params, 13);
                } else {
                    assert!(chain.store().ibd_dirty_bytes() > 0);
                }
                File::create_new("ready").unwrap();
                // EOF also releases the child if the parent unexpectedly exits.
                std::io::stdin().read_line(&mut String::new()).unwrap();
                panic!("parent closed pipe without killing child");
            }

            for (mode, expected) in [("ibd", 6), ("tip", 13), ("standard", 54)] {
                let scratch = tempfile::tempdir().unwrap();
                fs::write(scratch.path().join("crash-point"), mode).unwrap();
                let mut child = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "tests::durability::sigkill_restart_at_tip_and_during_ibd",
                    ])
                    .current_dir(scratch.path())
                    .env(CHILD, scratch.path().file_name().unwrap())
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap();
                let started = Instant::now();
                let ready = scratch.path().join("ready");
                while !ready.exists() && started.elapsed() < Duration::from_secs(60) {
                    if let Some(status) = child.try_wait().unwrap() {
                        panic!("regtest child exited before crash point: {status}");
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                // Only the owned, unreaped child handle can be signalled.
                child.kill().unwrap();
                assert_eq!(child.wait().unwrap().signal(), Some(9));
                assert!(ready.exists(), "regtest child timed out");

                let dir = scratch.path().join(if mode == "standard" {
                    "standard"
                } else {
                    "node"
                });
                let chain = reopen(&dir);
                let recovered = chain.recover_flatfiles_on_startup().unwrap();
                if mode == "ibd" {
                    assert!(recovered.block_files_recovered > 0);
                    assert!(recovered.undo_files_recovered > 0);
                }
                assert_eq!(chain.best_block().unwrap().unwrap().height, expected);
                assert!(chain.height_hash(expected + 1).unwrap().is_none());
                for height in 0..=expected {
                    let hash = chain.height_hash(height).unwrap().unwrap();
                    let loc = chain.block_location(&hash).unwrap().unwrap();
                    let block = Block::consensus_decode(&chain.read_block(loc).unwrap()).unwrap();
                    assert_eq!(block.header.hash(), hash);
                    if mode == "standard" && height < expected - 40 {
                        assert!(!chain.has_block_undo(&hash).unwrap());
                    } else if height > 0 {
                        assert!(chain
                            .read_block_undo(&hash, &block.header.prev_block)
                            .unwrap()
                            .is_some());
                    }
                }
                append(&chain, &params, expected + 1);
                sync_on_shutdown(chain.as_ref(), &lock).unwrap();
                drop(chain);
                let chain = reopen(&dir);
                chain.recover_flatfiles_on_startup().unwrap();
                assert_eq!(chain.best_block().unwrap().unwrap().height, expected + 1);
            }
        }
    }

    #[test]
    fn durability_defaults_and_explicit_fsync_overrides_apply_to_all_profiles() {
        let dir = tempfile::tempdir().unwrap();
        for profile in ["auto", "balanced", "fast", "low-ram"] {
            for (argument, expected) in [(None, Some(0)), (Some("0"), None), (Some("75"), Some(75))]
            {
                let mut args = vec![
                    "start",
                    "--data-dir",
                    dir.path().to_str().unwrap(),
                    "--network",
                    "regtest",
                    "--profile",
                    profile,
                ];
                if let Some(ms) = argument {
                    args.extend(["--db-fsync-ms", ms]);
                }
                let action = parse_args_from(args.into_iter().map(String::from), false).unwrap();
                let CliAction::Run(config) = action else {
                    panic!("expected node config");
                };
                assert_eq!(config.db_fsync_ms, expected, "{profile} {argument:?}");
            }
        }
    }

    #[test]
    fn verify_pool_splits_only_bulk_batches_across_workers() {
        let mut settings = VerifySettings {
            verify_workers: 2,
            verify_queue: 32,
            shielded_workers: 1,
            ibd_batch_bytes: 0,
        };
        assert_eq!(settings.tx_schedule(1), TxSchedule::Auto);
        assert_eq!(
            settings.tx_schedule(IBD_BATCH_MIN_BLOCKS - 1),
            TxSchedule::Auto
        );
        assert_eq!(
            settings.tx_schedule(IBD_BATCH_MIN_BLOCKS),
            TxSchedule::Sequential
        );
        settings.verify_workers = 1;
        assert_eq!(settings.tx_schedule(IBD_BATCH_MIN_BLOCKS), TxSchedule::Auto);
    }

    #[test]
    fn verify_pool_preserves_tx_order_merkle_precedence_and_sigop_limit() {
        let params = chain_params(Network::Regtest);
        let mut block = build_genesis_block(&params).unwrap();
        for index in 1..=16 {
            let mut tx = block.transactions[0].clone();
            tx.vin[0].prevout = OutPoint {
                hash: [1; 32],
                index,
            };
            tx.vin[0].script_sig.clear();
            block.transactions.push(tx);
        }
        let commit = |block: &mut Block| {
            let ids: Vec<_> = block
                .transactions
                .iter()
                .map(|tx| tx.txid().unwrap())
                .collect();
            block.header.merkle_root = merkle_root(&ids);
            ids
        };
        let check = |block: &Block, schedule| {
            validate_block_with_schedule(
                block,
                1,
                &params.consensus,
                &ValidationFlags::default(),
                None,
                schedule,
            )
        };
        let expected = commit(&mut block);
        for schedule in [TxSchedule::Auto, TxSchedule::Sequential] {
            assert_eq!(check(&block, schedule).unwrap(), expected);
        }

        block.transactions[16].vout[0].script_pubkey =
            vec![0xac; fluxd_consensus::constants::MAX_BLOCK_SIGOPS as usize + 1];
        commit(&mut block);
        for schedule in [TxSchedule::Auto, TxSchedule::Sequential] {
            assert!(matches!(
                check(&block, schedule),
                Err(ValidationError::InvalidBlock("block sigops limit exceeded"))
            ));
        }

        block.transactions[1].lock_time = 2;
        block.transactions[1].vin[0].sequence = 0;
        block.transactions[2].vout[0].value = -1;
        assert!(matches!(
            check(&block, TxSchedule::Sequential),
            Err(ValidationError::MerkleMismatch)
        ));
        commit(&mut block);
        assert!(matches!(
            check(&block, TxSchedule::Sequential),
            Err(ValidationError::InvalidTransaction(
                "transaction is not final"
            ))
        ));
    }

    #[test]
    fn connect_pending_batches_ibd_writes_via_overlay_and_restores_sync() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-ibd-batch-test-{}-{nanos}",
            std::process::id()
        ));
        let blocks = FlatFileStore::new(dir.join("blocks"), 1024 * 1024).expect("blocks");
        let undo = FlatFileStore::new(dir.join("undo"), 1024 * 1024).expect("undo");
        let store = Arc::new(Store::memory());
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let params = chain_params(Network::Regtest);
        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_shielded: false,
            ..Default::default()
        };
        let genesis = build_genesis_block(&params).expect("genesis block");
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        let init_batch = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                true,
                None,
                None,
                Some(genesis_bytes.as_slice()),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(init_batch).expect("commit genesis");

        // Build 12 sequential regtest blocks and pre-insert their headers.
        let mut prev_hash = chainstate.best_block().unwrap().unwrap().hash;
        let mut prev_time = genesis.header.time;
        let bits = genesis.header.bits;
        let sapling_root = chainstate.sapling_root().expect("sapling root");
        let mut headers = Vec::new();
        let mut pending = VecDeque::new();
        let mut received = HashMap::new();

        for height in 1..=12 {
            let coinbase = build_coinbase_tx(height, &params, Vec::new());
            let txid = coinbase.txid().expect("txid");
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev_hash,
                merkle_root: merkle_root(&[txid]),
                final_sapling_root: sapling_root,
                time: prev_time + 1,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let hash = header.hash();
            prev_hash = hash;
            prev_time = header.time;
            headers.push(header.clone());
            let block = Block {
                header,
                transactions: vec![coinbase],
            };
            let bytes = block.consensus_encode().expect("encode");
            pending.push_back(hash);
            received.insert(
                hash,
                ReceivedBlock {
                    prev_block: block.header.prev_block,
                    bytes,
                },
            );
        }

        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&headers, &params.consensus, &mut header_batch, false)
            .expect("insert headers");
        chainstate
            .commit_batch(header_batch)
            .expect("commit headers");

        let verify_settings = VerifySettings {
            verify_workers: 2,
            verify_queue: 32,
            shielded_workers: 1,
            ibd_batch_bytes: 16 * 1024 * 1024,
        };
        let verify_pool = VerifyPool::new(verify_settings);
        let mempool = Mutex::new(mempool::Mempool::new(1024 * 1024));
        let fee_estimator = Mutex::new(fee_estimator::FeeEstimator::new(1000));
        let metrics = SyncMetrics::default();
        let connect_metrics = ConnectMetrics::default();
        let write_lock = Mutex::new(());
        let (_stop, shutdown) = watch::channel(false);
        let recovery = reorg::Settings {
            policy: Arc::new(mempool::MempoolPolicy::standard(1000, false)),
            shutdown,
        };

        // A missing verifier must fail before draining the pending batch,
        // even when the entire batch is eligible for the script shortcut.
        let mut missing = flags.clone();
        missing.check_shielded = true;
        missing.shielded_params = None;
        missing.assume_valid_checkpoints = true;
        let err = connect_pending(
            &chainstate,
            &mempool,
            &fee_estimator,
            &params,
            &missing,
            &metrics,
            &verify_settings,
            &verify_pool,
            &connect_metrics,
            &write_lock,
            &recovery,
            &mut pending,
            &mut received,
        )
        .unwrap_err();
        assert!(err.contains("shielded verification requires"));
        assert_eq!(received.len(), 12);
        assert_eq!(pending.len(), 12);
        assert_eq!(chainstate.best_block().unwrap().unwrap().height, 0);

        connect_pending(
            &chainstate,
            &mempool,
            &fee_estimator,
            &params,
            &flags,
            &metrics,
            &verify_settings,
            &verify_pool,
            &connect_metrics,
            &write_lock,
            &recovery,
            &mut pending,
            &mut received,
        )
        .expect("connect_pending");

        assert!(pending.is_empty());
        assert_eq!(chainstate.best_block().unwrap().unwrap().height, 12);
        assert!(
            chainstate.flatfile_sync_on_append(),
            "flatfile sync must be restored after IBD batch"
        );
        let ov = store.ibd_overlay_metrics();
        assert!(!ov.active, "overlay buffering must be disabled after batch");
        assert_eq!(ov.dirty_ops, 0, "overlay must be flushed empty");
        assert!(ov.flush_count >= 1, "expected at least one overlay flush");
        assert!(
            ov.total_coalesced_ops > 0,
            "expected Meta/chain-tip ops to coalesce across 12-block batch"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_profile_aliases_and_auto_selection_thresholds() {
        assert_eq!(RunProfile::parse("low"), Some(RunProfile::Low));
        assert_eq!(RunProfile::parse("low-ram"), Some(RunProfile::Low));
        assert_eq!(RunProfile::parse("balanced"), Some(RunProfile::Default));
        assert_eq!(RunProfile::parse("default"), Some(RunProfile::Default));
        assert_eq!(RunProfile::parse("fast"), Some(RunProfile::High));
        assert_eq!(RunProfile::parse("high"), Some(RunProfile::High));
        assert_eq!(RunProfile::parse("unknown"), None);

        // Lite mode always picks low-ram regardless of host RAM.
        assert_eq!(
            RunProfile::select_auto(Some(65_536), NodeMode::Lite),
            RunProfile::Low
        );
        // Full mode scales cleanly by RAM tier.
        assert_eq!(
            RunProfile::select_auto(Some(2_048), NodeMode::Full),
            RunProfile::Low
        );
        assert_eq!(
            RunProfile::select_auto(Some(4_096), NodeMode::Full),
            RunProfile::Low
        );
        assert_eq!(
            RunProfile::select_auto(Some(8_192), NodeMode::Full),
            RunProfile::Default
        );
        assert_eq!(
            RunProfile::select_auto(Some(16_384), NodeMode::Full),
            RunProfile::High
        );
        assert_eq!(
            RunProfile::select_auto(None, NodeMode::Full),
            RunProfile::Default
        );
    }

    #[test]
    #[cfg(feature = "operator")]
    fn simple_cli_subcommands_route_cleanly() {
        assert_eq!(
            resolve_default_data_dir(),
            test_config_root().join(".fluxd-rust")
        );
        let parse = |items: &[&str]| parse_args_from(items.iter().map(|s| s.to_string()), false);

        assert!(matches!(parse(&["--help"]), Ok(CliAction::PrintHelp)));
        assert!(matches!(parse(&["help"]), Ok(CliAction::PrintHelp)));
        assert!(matches!(
            parse(&["--help-all"]),
            Ok(CliAction::PrintAdvancedHelp)
        ));
        assert!(matches!(
            parse(&["help", "--all"]),
            Ok(CliAction::PrintAdvancedHelp)
        ));
        assert!(matches!(parse(&["version"]), Ok(CliAction::PrintVersion)));

        // `start` with --testnet --headless produces Run config cleanly.
        match parse(&["start", "--testnet", "--headless"]).expect("start") {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.network, Network::Testnet);
                assert!(!cfg.tui);
                assert_eq!(cfg.node_mode, NodeMode::Full);
            }
            _ => panic!("expected Run"),
        }

        // `lite` sets Lite mode and low-ram profile automatically.
        match parse(&["lite", "--headless"]).expect("lite") {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.node_mode, NodeMode::Lite);
                assert_eq!(cfg.profile, RunProfile::Low);
            }
            _ => panic!("expected Run"),
        }

        // `start -d` routes to BackgroundStart with -d stripped.
        match parse(&["start", "-d", "--testnet"]).expect("bg start") {
            CliAction::Simple(cli::SimpleCommand::BackgroundStart { forward_args, .. }) => {
                assert_eq!(forward_args, vec!["start", "--testnet"]);
            }
            _ => panic!("expected BackgroundStart"),
        }

        // `tui --attach` attaches directly.
        match parse(&["tui", "--attach", "http://127.0.0.1:8080/stats"]).expect("tui attach") {
            CliAction::TuiAttach { endpoint, .. } => {
                assert_eq!(endpoint, "http://127.0.0.1:8080/stats");
            }
            _ => panic!("expected TuiAttach"),
        }

        // Everyday RPC / utility commands route to SimpleCommand.
        assert!(matches!(
            parse(&["status", "--watch"]),
            Ok(CliAction::Simple(cli::SimpleCommand::Status { opts })) if opts.watch
        ));
        assert!(matches!(
            parse(&["stop"]),
            Ok(CliAction::Simple(cli::SimpleCommand::Stop { .. }))
        ));
        assert!(matches!(
            parse(&["rpc", "getblockhash", "100"]),
            Ok(CliAction::Simple(cli::SimpleCommand::Rpc { method, params, .. }))
                if method == "getblockhash" && params == vec!["100"]
        ));
        assert!(matches!(
            parse(&["doctor", "--testnet"]),
            Ok(CliAction::Simple(cli::SimpleCommand::Doctor {
                network: Network::Testnet,
                ..
            }))
        ));
        assert!(matches!(
            parse(&["completions", "zsh"]),
            Ok(CliAction::Simple(cli::SimpleCommand::Completions { shell })) if shell == "zsh"
        ));

        // Standard full nodes default to explorer indexes OFF and assumevalid ON.
        match parse(&["start", "--headless"]).expect("default start") {
            CliAction::Run(cfg) => {
                assert!(!cfg.index_tx);
                assert!(!cfg.index_spent);
                assert!(!cfg.index_address);
                assert!(!cfg.index_timestamp);
                assert!(!cfg.block_filter_index);
                assert!(!cfg.reindex_blockfilterindex);
                assert!(cfg.assume_valid_checkpoints);
            }
            _ => panic!("expected Run"),
        }

        // `--explorer` opts into all explorer indexes including blockfilterindex.
        match parse(&["start", "--headless", "--explorer"]).expect("explorer start") {
            CliAction::Run(cfg) => {
                assert!(cfg.index_tx);
                assert!(cfg.index_spent);
                assert!(cfg.index_address);
                assert!(cfg.index_timestamp);
                assert!(cfg.block_filter_index);
                assert!(cfg.assume_valid_checkpoints);
            }
            _ => panic!("expected Run"),
        }

        // Granular `--blockfilterindex`, `-blockfilterindex=basic`, and `--reindex-blockfilterindex`.
        match parse(&["start", "--headless", "--blockfilterindex"]).expect("blockfilterindex") {
            CliAction::Run(cfg) => {
                assert!(cfg.block_filter_index);
                assert!(!cfg.index_tx);
                assert!(!cfg.reindex_blockfilterindex);
            }
            _ => panic!("expected Run"),
        }
        match parse(&["-blockfilterindex=basic", "--headless"]).expect("blockfilterindex=basic") {
            CliAction::Run(cfg) => {
                assert!(cfg.block_filter_index);
            }
            _ => panic!("expected Run"),
        }
        match parse(&["start", "--headless", "--reindex-blockfilterindex"])
            .expect("reindex-blockfilterindex")
        {
            CliAction::Run(cfg) => {
                assert!(cfg.reindex_blockfilterindex);
            }
            _ => panic!("expected Run"),
        }

        // Granular `--txindex` + `--verify-all-scripts`.
        match parse(&["start", "--headless", "--txindex", "--verify-all-scripts"])
            .expect("txindex + verify-all-scripts")
        {
            CliAction::Run(cfg) => {
                assert!(cfg.index_tx);
                assert!(!cfg.index_spent);
                assert!(!cfg.index_address);
                assert!(!cfg.index_timestamp);
                assert!(!cfg.assume_valid_checkpoints);
            }
            _ => panic!("expected Run"),
        }

        // C++ `fluxd` single-dash drop-in flags (used by FluxOS / ArcaneOS / systemd).
        let datadir = test_config_root().join("dropin");
        let datadir_arg = format!("-datadir={}", datadir.display());
        match parse(&[
            &datadir_arg,
            "-testnet",
            "-server",
            "-txindex=1",
            "-fluxnode=1",
            "-arcane=1",
            "-ponminter=0",
            "--headless",
        ])
        .expect("cpp single-dash flags")
        {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.data_dir, datadir);
                assert_eq!(cfg.network, Network::Testnet);
                assert!(cfg.index_tx);
                assert!(cfg.active_fluxnode.enabled);
                assert!(cfg.active_fluxnode.arcane);
                assert!(!cfg.active_fluxnode.pon_minter);
            }
            _ => panic!("expected Run"),
        }

        // Fast-sync snapshot subcommands (`export`, `import`, `inspect`).
        match parse(&["snapshot", "export", "/tmp/snap.fluxsnap", "--testnet"])
            .expect("snapshot export")
        {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.network, Network::Testnet);
                assert!(!cfg.tui);
                assert_eq!(
                    cfg.snapshot_action,
                    Some(SnapshotAction::Export(PathBuf::from("/tmp/snap.fluxsnap")))
                );
            }
            _ => panic!("expected Run"),
        }
        match parse(&[
            "snapshot",
            "import",
            "/tmp/snap.fluxsnap",
            "--expected-checksum",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--background-verify",
            "--assumeutxo-checkpoint",
            "42:00000000839a8e6886ab5951d76f411475428afc90947ee320161bbf18eb6048:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ])
        .expect("snapshot import")
        {
            CliAction::Run(cfg) => {
                assert_eq!(
                    cfg.snapshot_action,
                    Some(SnapshotAction::Import(PathBuf::from("/tmp/snap.fluxsnap")))
                );
                assert_eq!(
                    cfg.snapshot_expected_checksum.as_deref(),
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                );
                assert!(cfg.snapshot_background_verify);
                assert_eq!(cfg.assumeutxo_checkpoints.len(), 1);
                assert_eq!(cfg.assumeutxo_checkpoints[0].height, 42);
            }
            _ => panic!("expected Run"),
        }
        assert!(parse(&[
            "snapshot",
            "import",
            "/tmp/snap.fluxsnap",
            "--assumeutxo-checkpoint",
            "bad-spec",
        ])
        .is_err());
        match parse(&["snapshot", "inspect", "/tmp/snap.fluxsnap"]).expect("snapshot inspect") {
            CliAction::SnapshotInspect(path) => {
                assert_eq!(path, PathBuf::from("/tmp/snap.fluxsnap"));
            }
            _ => panic!("expected SnapshotInspect"),
        }
    }

    #[test]
    fn build_locator_uses_exponential_skip_steps_to_genesis() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-locator-skip-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 1024 * 1024).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 1024 * 1024).expect("undo");
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let mut headers = Vec::new();
        let mut hashes = Vec::new();
        let mut prev = [0u8; 32];
        for h in 0u32..40 {
            let hdr = BlockHeader {
                version: fluxd_primitives::block::CURRENT_VERSION,
                prev_block: prev,
                merkle_root: [0x11; 32],
                final_sapling_root: [0u8; 32],
                time: 1_700_000_000 + h * 120,
                bits: GENESIS_REGTEST_BITS,
                nonce: [h as u8; 32],
                solution: vec![0xaa; 32],
                nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
                block_sig: Vec::new(),
            };
            let hash = hdr.hash();
            if h == 0 {
                params.consensus.hash_genesis_block = hash;
                params.consensus.checkpoints.clear();
            }
            prev = hash;
            hashes.push(hash);
            headers.push(hdr);
        }
        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&headers, &params.consensus, &mut batch, false)
            .expect("insert headers");
        chainstate.commit_batch(batch).expect("commit headers");

        let locator = build_locator(&chainstate, &hashes[0]).expect("locator");
        let locator_heights: Vec<usize> = locator
            .iter()
            .map(|h| hashes.iter().position(|x| x == h).expect("known hash"))
            .collect();
        // Top 11 step by 1 (39..=29, matching C++ CChain::GetLocator), then 2, 4, 8, 16, genesis (0).
        assert_eq!(
            locator_heights,
            vec![39, 38, 37, 36, 35, 34, 33, 32, 31, 30, 29, 27, 23, 15, 0]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_download_coordinator_hedges_slow_tail_chunks_and_detects_laggards() {
        // Adaptive chunking keeps chunks nimble across many peers.
        assert_eq!(adaptive_chunk_size(1024, 6, 2, 128), 42);
        assert_eq!(adaptive_chunk_size(64, 6, 2, 128), 16);
        assert_eq!(adaptive_chunk_size(1024, 1, 2, 128), 128);

        // Slow peer detection evicts a 20 KiB/s laggard when median is 4 MiB/s.
        assert!(is_chronically_slow_peer(
            20.0 * 1024.0,
            4.0 * 1024.0 * 1024.0
        ));
        assert!(!is_chronically_slow_peer(
            2.0 * 1024.0 * 1024.0,
            4.0 * 1024.0 * 1024.0
        ));
        assert!(!is_chronically_slow_peer(50.0 * 1024.0, 80.0 * 1024.0));

        // Speculative hedging lets fast peer steal unreceived blocks from slow peer.
        let slow: SocketAddr = "10.0.0.1:16125".parse().unwrap();
        let fast: SocketAddr = "10.0.0.2:16125".parse().unwrap();
        let hashes = vec![[1u8; 32], [2u8; 32], [3u8; 32], [4u8; 32]];
        let mut coord = BlockDownloadCoordinator::new(&hashes, 2, 128, Duration::ZERO);

        let c1 = coord.pop_or_hedge(slow, true).expect("chunk 1 for slow");
        let c2 = coord.pop_or_hedge(fast, true).expect("chunk 2 for fast");
        assert_eq!(c1.len(), 2);
        assert_eq!(c2.len(), 2);

        let dummy_block = |h: Hash256| ReceivedBlock {
            prev_block: h,
            bytes: vec![0u8; 1024],
        };

        // Fast peer finishes chunk 2.
        for h in c2 {
            let (accepted, done) = coord.record_block(fast, h, dummy_block(h));
            assert!(accepted);
            assert!(!done);
        }
        // Slow peer hasn't delivered chunk 1; fast peer hedges it immediately (hedge_delay=0).
        let hedged = coord.pop_or_hedge(fast, true).expect("hedged chunk");
        assert_eq!(hedged.len(), 2);
        // Second hedge on the same chunk must NOT duplicate.
        assert!(coord.pop_or_hedge(fast, true).is_none());

        // Fast peer delivers hedged blocks -> batch completes immediately!
        let (acc1, done1) = coord.record_block(fast, hedged[0], dummy_block(hedged[0]));
        assert!(acc1 && !done1);
        let (acc2, done2) = coord.record_block(fast, hedged[1], dummy_block(hedged[1]));
        assert!(acc2 && done2);
        assert!(coord.is_done());
        assert_eq!(coord.received.len(), 4);
    }

    #[test]
    fn block_download_coordinator_requeues_orphaned_chunks_on_peer_failure() {
        let p1: SocketAddr = "10.0.0.1:16125".parse().unwrap();
        let p2: SocketAddr = "10.0.0.2:16125".parse().unwrap();
        let hash = [9u8; 32];
        let mut coord = BlockDownloadCoordinator::new(&[hash], 1, 128, Duration::from_secs(60));

        // Peer 1 grabs the sole tip block; Peer 2 finds queue empty while Peer 1 is in flight.
        assert_eq!(coord.pop_or_hedge(p1, false), Some(vec![hash]));
        assert!(coord.queue_is_empty());
        assert!(coord.has_in_flight());
        assert!(coord.pop_or_hedge(p2, true).is_none());

        // Peer 1 fails and releases its chunk: hash must be re-queued so Peer 2 immediately
        // picks it up rather than deadlocking with empty queue + empty in_flight.
        coord.release_peer(p1);
        assert!(!coord.is_done());
        assert!(!coord.queue_is_empty());
        assert!(!coord.has_in_flight());
        assert_eq!(coord.pop_or_hedge(p2, true), Some(vec![hash]));

        // Peer 2 delivers the block -> batch completes cleanly.
        let (accepted, done) = coord.record_block(
            p2,
            hash,
            ReceivedBlock {
                prev_block: [0u8; 32],
                bytes: vec![0u8; 64],
            },
        );
        assert!(accepted && done);
        assert!(coord.is_done());
        assert!(!coord.has_in_flight());
    }

    #[test]
    fn sync_peer_selection_randomizes_and_filters_stale_peers() {
        use rand::rngs::StdRng;
        use rand::SeedableRng;

        let tip = 2_300_000;
        let candidates = vec![
            // Attacker claiming an enormously inflated height
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip + 5_000_000,
                remote_services: NODE_NETWORK,
            },
            // Three honest near-tip peers
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip,
                remote_services: NODE_NETWORK,
            },
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip - 2,
                remote_services: NODE_NETWORK,
            },
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip + 1,
                remote_services: NODE_NETWORK,
            },
            // Stale peer far behind tip (must be filtered out)
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip - 500,
                remote_services: NODE_NETWORK,
            },
            // Legacy peer near tip (filtered out when prefer_cmpheaders is true)
            SyncPeerCandidate {
                remote_version: 170_020,
                remote_height: tip + 1,
                remote_services: NODE_NETWORK,
            },
        ];

        let mut rng = StdRng::seed_from_u64(0x5eed_cafe);
        let mut counts = [0usize; 6];
        for _ in 0..400 {
            let idx = select_sync_peer_index_with_rng(&candidates, tip - 5, true, false, &mut rng)
                .expect("selection");
            counts[idx] += 1;
        }
        // Stale and legacy peers must never be picked when eligible cmpheaders peers exist.
        assert_eq!(counts[4], 0);
        assert_eq!(counts[5], 0);
        // Each of the 4 eligible peers (including attacker) must be picked roughly uniformly (~100 each),
        // proving inflated height never wins 100% of selections.
        for c in &counts[0..4] {
            assert!(
                *c >= 60 && *c <= 145,
                "expected roughly uniform selection among eligible peers, got {counts:?}"
            );
        }

        // Two-peer pool with one honest peer and one inflated attacker must keep both eligible.
        let two_peers = vec![
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: tip,
                remote_services: NODE_NETWORK,
            },
            SyncPeerCandidate {
                remote_version: 170_021,
                remote_height: i32::MAX,
                remote_services: NODE_NETWORK,
            },
        ];
        let mut two_counts = [0usize; 2];
        for _ in 0..200 {
            let idx = select_sync_peer_index_with_rng(&two_peers, 0, true, false, &mut rng)
                .expect("selection");
            two_counts[idx] += 1;
        }
        assert!(two_counts[0] >= 70 && two_counts[1] >= 70, "{two_counts:?}");
    }

    #[test]
    fn header_download_state_prunes_committed_entries_and_preserves_tip() {
        let mut pending = HashMap::new();
        for h in 0..10_000i32 {
            let mut hash = [0u8; 32];
            hash[..4].copy_from_slice(&h.to_le_bytes());
            pending.insert(
                hash,
                HeaderEntry {
                    prev_hash: [0u8; 32],
                    skip_hash: [0u8; 32],
                    height: h,
                    chainwork: [0u8; 32],
                    time: h as u32,
                    bits: 0,
                    status: 0,
                },
            );
        }
        let mut tip_hash = [0u8; 32];
        tip_hash[..4].copy_from_slice(&9_999i32.to_le_bytes());
        let mut state = HeaderDownloadState {
            rewind_generation: 0,
            tip_hash,
            tip_height: 9_999,
            pending,
            cache: HeaderValidationCache::default(),
            provisional_compact: Vec::new(),
            provisional_unanchored_pow: 0,
        };

        state.prune_committed(9_000);
        // Heights >= 9000 - 512 (8488) plus tip_hash remain; older committed entries pruned.
        assert!(state.pending.contains_key(&tip_hash));
        assert!(state.pending.len() < 2_000);
        let mut old_hash = [0u8; 32];
        old_hash[..4].copy_from_slice(&100i32.to_le_bytes());
        assert!(!state.pending.contains_key(&old_hash));
    }

    #[test]
    fn header_download_state_holds_unanchored_compact_headers_until_checkpoint() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-compact-provisional-test-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let h0 = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        let h1 = BlockHeader {
            prev_block: hash0,
            time: 1_700_000_120,
            nonce: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();
        let h2 = BlockHeader {
            prev_block: hash1,
            time: 1_700_000_240,
            nonce: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();

        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 2,
                hash: hash2,
            },
        ];

        let mut seed_batch = WriteBatch::new();
        chainstate
            .insert_compact_headers_batch(
                &[CompactBlockHeader::from_header(h0)],
                &params.consensus,
                &mut seed_batch,
            )
            .expect("seed genesis");
        chainstate.commit_batch(seed_batch).expect("commit genesis");

        let mut download_state =
            HeaderDownloadState::new(&chainstate, &params).expect("init download state");

        // Batch 1: height 1 (pre-checkpoint, unanchored). Must be buffered in memory, NOT flushed.
        let batch1 = vec![CompactBlockHeader::from_header(h1)];
        let val1 = chainstate
            .validate_compact_headers_batch(&batch1, &params.consensus, &mut download_state.pending)
            .expect("validate height 1");
        let ready1 = download_state
            .stage_compact_batch(batch1, &val1, &params.consensus)
            .expect("stage height 1");
        assert!(ready1.is_none());
        assert!(download_state.has_provisional_compact());
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash0)
        );

        // Batch 2: height 2 (matches checkpoint 2). Must flush both height 1 and height 2 together!
        let batch2 = vec![CompactBlockHeader::from_header(h2)];
        let val2 = chainstate
            .validate_compact_headers_batch(&batch2, &params.consensus, &mut download_state.pending)
            .expect("validate height 2");
        let ready2 = download_state
            .stage_compact_batch(batch2, &val2, &params.consensus)
            .expect("stage height 2")
            .expect("checkpoint-anchored batch must flush");
        assert!(!download_state.has_provisional_compact());
        assert_eq!(ready2.len(), 2);

        let metrics = HeaderMetrics::default();
        commit_headers_batch(&chainstate, &params, &ready2, 1, &metrics)
            .expect("commit checkpoint-anchored batch");
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash2)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_stalled_header_tip_marks_non_descending_branch_failed_below_checkpoint() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-stall-recovery-test-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let h0 = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        let h1_canon = BlockHeader {
            prev_block: hash0,
            time: 1_700_000_120,
            nonce: [1u8; 32],
            ..h0.clone()
        };
        let hash1_canon = h1_canon.hash();
        let h1_fork = BlockHeader {
            prev_block: hash0,
            time: 1_700_000_130,
            nonce: [2u8; 32],
            ..h0.clone()
        };
        let hash1_fork = h1_fork.hash();
        let h2_fork = BlockHeader {
            prev_block: hash1_fork,
            time: 1_700_000_250,
            nonce: [3u8; 32],
            ..h0.clone()
        };
        let hash2_fork = h2_fork.hash();

        params.consensus.hash_genesis_block = hash0;
        // Latest checkpoint is 1000, strictly above both best_block (1) and best_header (2).
        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 1_000,
                hash: [0xee; 32],
            },
        ];

        // Commit genesis + canonical block 1 as best_block, plus higher-work unfetchable fork (1..=2)
        // as best_header (below latest checkpoint 1000!).
        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h0.clone(), h1_canon.clone()],
                &params.consensus,
                &mut batch,
                false,
            )
            .expect("insert canonical headers");
        chainstate.commit_batch(batch).expect("commit canonical");
        let mut bb_batch = WriteBatch::new();
        bb_batch.put(
            fluxd_storage::Column::Meta,
            b"best_block".to_vec(),
            hash1_canon.to_vec(),
        );
        chainstate.commit_batch(bb_batch).expect("set best_block");

        let mut fork_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h1_fork, h2_fork],
                &params.consensus,
                &mut fork_batch,
                false,
            )
            .expect("insert fork headers");
        chainstate.commit_batch(fork_batch).expect("commit fork");
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash2_fork)
        );

        let write_lock = Mutex::new(());
        let cursor = Arc::new(Mutex::new(
            init_header_cursor(&chainstate, &params).expect("cursor"),
        ));
        let notify = Notify::new();

        let rewound = recover_stalled_header_tip(
            &chainstate,
            &params,
            &write_lock,
            &cursor,
            &notify,
            hash1_fork,
            1,
        )
        .expect("recover stall");
        assert!(rewound);
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash1_canon)
        );
        // Honest full-header competing branches must be rewound with cooldown, NOT permanently
        // marked STATUS_FAILED, so transient Tor/peer stalls cannot brick a valid reorg.
        assert!(!chainstate
            .header_entry(&hash1_fork)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .header_entry(&hash2_fork)
            .unwrap()
            .unwrap()
            .is_failed());
        let cursor_guard = cursor.lock().expect("cursor lock");
        assert_eq!(chainstate.header_rewind_generation(), 1);
        assert!(cursor_guard.is_stalled_root(&hash1_fork));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supervise_paired_tasks_restarts_after_panic_and_shuts_down_on_budget_exhaustion() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let sync_attempts = Arc::new(AtomicUsize::new(0));
        let sync_attempts_clone = Arc::clone(&sync_attempts);

        supervise_paired_tasks(
            |_rx| async { std::future::pending::<Result<(), String>>().await },
            move |_tx| {
                let attempts = Arc::clone(&sync_attempts_clone);
                async move {
                    attempts.fetch_add(1, AtomicOrdering::SeqCst);
                    panic!("simulated header_sync_loop panic");
                }
            },
            2,
            Duration::from_millis(5),
            shutdown_tx,
            shutdown_rx.clone(),
        )
        .await;

        // Initial run + 2 restarts = 3 total attempts, then clean shutdown signal.
        assert_eq!(sync_attempts.load(AtomicOrdering::SeqCst), 3);
        assert!(*shutdown_rx.borrow());
    }

    #[test]
    fn header_batch_try_extend_merges_only_contiguous_matching_kind() {
        let h1 = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: [1u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 100,
            bits: 0x1d00ffff,
            nonce: [0u8; 32],
            solution: vec![1, 2, 3],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let h2 = BlockHeader {
            prev_block: h1.hash(),
            time: 200,
            ..h1.clone()
        };
        let h3_fork = BlockHeader {
            prev_block: [9u8; 32],
            time: 300,
            ..h1.clone()
        };

        let mut b1 = HeaderBatch::Full(vec![h1]);
        assert!(b1.try_extend(HeaderBatch::Full(vec![h2])).is_ok());
        assert_eq!(b1.len(), 2);
        // Fork batch must be rejected and returned intact.
        let rejected = b1
            .try_extend(HeaderBatch::Full(vec![h3_fork]))
            .expect_err("non-contiguous batch must not coalesce");
        assert_eq!(rejected.len(), 1);
        assert_eq!(b1.len(), 2);
    }

    #[test]
    fn hardware_worker_plan_scales_across_core_counts_without_starving_verify() {
        let low_2 = compute_hardware_workers(2, RunProfile::Low);
        assert_eq!(low_2.verify_workers, 2);
        assert_eq!(low_2.header_verify_workers, 2);
        assert_eq!(low_2.shielded_workers, 1);

        // 4-core machine must never starve verify_workers down to 1 thread.
        let def_4 = compute_hardware_workers(4, RunProfile::Default);
        assert_eq!(def_4.verify_workers, 3);
        assert_eq!(def_4.shielded_workers, 3);
        assert_eq!(def_4.header_verify_workers, 3);

        // 16-core High machine utilizes multi-core verification and DB background workers.
        let high_16 = compute_hardware_workers(16, RunProfile::High);
        assert_eq!(high_16.verify_workers, 15);
        assert_eq!(high_16.shielded_workers, 15);
        assert_eq!(high_16.header_verify_workers, 15);
        assert_eq!(high_16.db_flush_workers, 4);
        assert_eq!(high_16.db_compaction_workers, 8);
    }

    #[test]
    fn compact_block_reconstruction_uses_mempool_and_reports_missing_indexes() {
        let mk_tx = |val: i64| Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [val as u8; 32],
                    index: 0,
                },
                script_sig: vec![0x01, val as u8],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: val,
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
        let coinbase = mk_tx(1);
        let tx_known = mk_tx(2);
        let tx_missing = mk_tx(3);
        let block = Block {
            header: BlockHeader {
                version: fluxd_primitives::block::PON_VERSION,
                prev_block: [0x11; 32],
                merkle_root: [0x22; 32],
                final_sapling_root: [0x33; 32],
                time: 1_750_000_000,
                bits: 0x1e0ffff0,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint {
                    hash: [0x44; 32],
                    index: 0,
                },
                block_sig: vec![0x30; 64],
            },
            transactions: vec![coinbase, tx_known.clone(), tx_missing.clone()],
        };
        let cmpct = CompactBlock::from_block(&block, 777).expect("compact block");

        let mk_entry = |tx: Transaction| {
            let txid = tx.txid().expect("txid");
            let raw = tx.consensus_encode().expect("encode");
            let spent_outpoints = tx.vin.iter().map(|i| i.prevout.clone()).collect();
            mempool::MempoolEntry {
                txid,
                tx,
                modified_size: raw.len(),
                sigops: 0,
                raw,
                time: 100,
                height: 10,
                fee: 1000,
                value_in: 10_000,
                priority: 0.0,
                was_clear_at_entry: true,
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints,
                parents: Vec::new(),
            }
        };

        let mut pool = mempool::Mempool::new(1024 * 1024);
        pool.insert(mk_entry(tx_known.clone()))
            .expect("insert known");
        let pool_mutex = Mutex::new(pool);

        // Partial reconstruction finds tx_known in mempool and asks only for index 2.
        match reconstruct_compact_block_from_mempool(&cmpct, &pool_mutex) {
            CompactReconstructStep::Missing { partial, indexes } => {
                assert_eq!(indexes, vec![2]);
                let filled = partial
                    .fill_block(vec![tx_missing.clone()])
                    .expect("fill missing");
                assert_eq!(filled.transactions.len(), 3);
                assert_eq!(filled.header.hash(), block.header.hash());
            }
            _ => panic!("expected Missing with index 2"),
        }

        // Once tx_missing is also in mempool, reconstruction completes with 0 missing txs.
        pool_mutex
            .lock()
            .unwrap()
            .insert(mk_entry(tx_missing))
            .expect("insert missing");
        match reconstruct_compact_block_from_mempool(&cmpct, &pool_mutex) {
            CompactReconstructStep::Complete(reconstructed) => {
                assert_eq!(reconstructed.transactions.len(), 3);
                assert_eq!(reconstructed.header.hash(), block.header.hash());
            }
            _ => panic!("expected Complete compact block reconstruction"),
        }
    }

    #[test]
    fn unsolicited_tip_push_detection_only_matches_small_batches_while_behind() {
        let header = BlockHeader {
            version: fluxd_primitives::block::PON_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0x22; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let single = HeaderBatch::Full(vec![header.clone()]);
        let empty = HeaderBatch::Full(Vec::new());
        let large = HeaderBatch::Full(vec![header; 16]);

        assert!(is_unsolicited_tip_push(true, &single));
        assert!(!is_unsolicited_tip_push(false, &single));
        assert!(!is_unsolicited_tip_push(true, &empty));
        assert!(!is_unsolicited_tip_push(true, &large));
    }

    #[test]
    #[cfg(feature = "operator")]
    fn background_daemon_flag_variants_strip_daemon_from_child_forward_args() {
        for flag in ["-daemon", "-daemon=1", "--daemon", "--daemon=1", "-d"] {
            let action = parse_args_from(
                [flag, "--network", "regtest"].into_iter().map(String::from),
                false,
            )
            .expect("parse daemon args");
            match action {
                CliAction::Simple(cli::SimpleCommand::BackgroundStart { forward_args, .. }) => {
                    assert!(
                        !forward_args.iter().any(|arg| {
                            arg == "-d"
                                || arg == "--daemon"
                                || arg == "-daemon"
                                || arg == "--background"
                                || arg.starts_with("--daemon=")
                                || arg.starts_with("-daemon=")
                        }),
                        "daemon flag {flag} leaked into child forward_args: {forward_args:?}"
                    );
                }
                _ => panic!("expected BackgroundStart for {flag}"),
            }
        }
    }

    #[test]
    fn block_peer_ban_does_not_ban_notfound_and_addr_book_bounds_gossip() {
        assert_eq!(block_peer_ban_secs("peer replied notfound for block"), None);
        assert_eq!(
            block_peer_ban_secs("peer invalid block decode"),
            Some(BLOCK_PEER_BAN_SECS_PROTOCOL)
        );
        assert_eq!(
            block_peer_ban_secs("block peer stalled"),
            Some(BLOCK_PEER_BAN_SECS_TIMEOUT)
        );

        let book = AddrBook::default();
        let mut addrs = Vec::new();
        for i in 1u16..=100 {
            let oct3 = (i / 10) as u8 + 1;
            let oct4 = (i % 10) as u8 + 1;
            addrs.push(SocketAddr::from(([198, 51, oct3, oct4], 16125)));
        }
        let inserted = book.insert_many(addrs.clone());
        assert_eq!(inserted, MAX_GOSSIP_ADDRS_PER_BATCH);
        // Re-inserting already-known addresses must not re-count or refresh them via gossip.
        assert_eq!(book.insert_many(addrs), 0);
    }

    #[test]
    fn external_ip_tracker_requires_distinct_peer_quorum_and_honors_explicit_ip() {
        let mut tracker = ExternalIpTracker::new(Some(16125), None);
        let candidate = IpAddr::V4(Ipv4Addr::new(45, 33, 32, 156));
        assert!(tracker.advertisable_addr().is_none());
        // Non-routable candidates (loopback / RFC1918 / documentation) are ignored.
        tracker.record_observation(
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        );
        tracker.record_observation(
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        );
        tracker.record_observation(
            IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        );
        assert!(tracker.advertisable_addr().is_none());

        // Three peers in the SAME /16 netgroup must NOT reach quorum (Sybil resistance).
        tracker.record_observation(IpAddr::V4(Ipv4Addr::new(45, 33, 1, 1)), candidate);
        tracker.record_observation(IpAddr::V4(Ipv4Addr::new(45, 33, 1, 2)), candidate);
        tracker.record_observation(IpAddr::V4(Ipv4Addr::new(45, 33, 2, 3)), candidate);
        assert!(tracker.advertisable_addr().is_none());

        // Reaching 3 distinct /16 netgroups promotes the candidate.
        tracker.record_observation(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), candidate);
        assert!(tracker.advertisable_addr().is_none());
        tracker.record_observation(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), candidate);
        assert_eq!(
            tracker.advertisable_addr(),
            Some(SocketAddr::new(candidate, 16125))
        );

        let explicit = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));
        let tracker_explicit = ExternalIpTracker::new(Some(16125), Some(explicit));
        assert_eq!(
            tracker_explicit.advertisable_addr(),
            Some(SocketAddr::new(explicit, 16125))
        );

        // Non-routable explicit IP is ignored.
        let tracker_private = ExternalIpTracker::new(
            Some(16125),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))),
        );
        assert!(tracker_private.advertisable_addr().is_none());
    }

    #[test]
    #[cfg(feature = "operator")]
    fn cpp_single_dash_flags_and_flux_conf_parity_work_across_simple_and_daemon_cli() {
        let simple = parse_args_from(
            vec![
                "status".to_string(),
                "-datadir=/tmp/custom-flux".to_string(),
                "-testnet".to_string(),
            ],
            false,
        )
        .expect("simple status with single-dash C++ flags");
        match simple {
            CliAction::Simple(cli::SimpleCommand::Status { opts }) => {
                assert_eq!(opts.data_dir, PathBuf::from("/tmp/custom-flux"));
                assert_eq!(opts.network, Network::Testnet);
            }
            _ => panic!("expected SimpleCommand::Status"),
        }

        // Invalid boolean typo on --tor must fail closed instead of silently falling back to clearnet.
        assert!(
            parse_args_from(vec!["start".to_string(), "--tor=tru".to_string()], false).is_err(),
            "--tor=tru must be rejected"
        );
        // Non-routable --external-ip must be rejected.
        assert!(
            parse_args_from(
                vec!["start".to_string(), "--external-ip=127.0.0.1".to_string()],
                false,
            )
            .is_err(),
            "loopback --external-ip must be rejected"
        );

        // Negative numeric RPC params after method name must never be normalized as flags.
        let rpc_neg = parse_args_from(
            vec![
                "rpc".to_string(),
                "-testnet".to_string(),
                "getblockhash".to_string(),
                "-5".to_string(),
                "-100".to_string(),
            ],
            false,
        )
        .expect("rpc with negative params");
        match rpc_neg {
            CliAction::Simple(cli::SimpleCommand::Rpc { method, params, .. }) => {
                assert_eq!(method, "getblockhash");
                assert_eq!(params, vec!["-5", "-100"]);
            }
            _ => panic!("expected SimpleCommand::Rpc"),
        }

        // flux.conf parity: port, lite, proxy, externalip, daemon
        let dir =
            std::env::temp_dir().join(format!("fluxd-phase2-conf-parity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("flux.conf"),
            "lite=1\nport=26125\nproxy=127.0.0.1:9050\nexternalip=45.33.32.156\ndaemon=1\n",
        )
        .unwrap();

        // Without --headless, daemon=1 triggers BackgroundStart for normal start.
        let bg = parse_args_from(
            vec!["start".to_string(), format!("-datadir={}", dir.display())],
            false,
        )
        .expect("daemon=1 from flux.conf");
        assert!(matches!(
            bg,
            CliAction::Simple(cli::SimpleCommand::BackgroundStart { .. })
        ));

        // Maintenance commands (e.g. db-info) must NOT detach under flux.conf daemon=1.
        let maint = parse_args_from(
            vec!["db-info".to_string(), format!("-datadir={}", dir.display())],
            false,
        )
        .expect("db-info with daemon=1 in flux.conf");
        assert!(
            matches!(maint, CliAction::Run(ref cfg) if cfg.db_info),
            "db-info must run in foreground even when flux.conf sets daemon=1"
        );

        // Explicit --daemon=0 and -prune=0 override flux.conf daemon=1 and lite=1.
        let overridden = parse_args_from(
            vec![
                "start".to_string(),
                format!("-datadir={}", dir.display()),
                "--daemon=0".to_string(),
                "-prune=0".to_string(),
                "--tor=0".to_string(),
            ],
            false,
        )
        .expect("explicit false CLI overrides");
        match overridden {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.node_mode, NodeMode::Full);
                assert!(!cfg.tor);
            }
            _ => panic!("expected CliAction::Run with --daemon=0"),
        }

        // With --headless (child process), daemon=1 does not loop and other keys apply cleanly.
        let run = parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                format!("-datadir={}", dir.display()),
                "-rpcport=26124".to_string(),
                "-rpcbind=127.0.0.1".to_string(),
                "-insightexplorer".to_string(),
            ],
            false,
        )
        .expect("headless run with flux.conf + C++ flags");
        match run {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.node_mode, NodeMode::Lite);
                assert_eq!(cfg.p2p_addr, Some(SocketAddr::from(([0, 0, 0, 0], 26125))));
                assert_eq!(
                    cfg.rpc_addr,
                    Some(SocketAddr::from(([127, 0, 0, 1], 26124)))
                );
                assert_eq!(cfg.proxy, Some(SocketAddr::from(([127, 0, 0, 1], 9050))));
                assert!(
                    !cfg.p2p_listen,
                    "proxy mode must default p2p_listen to false"
                );
                assert_eq!(
                    cfg.external_ip,
                    Some(IpAddr::V4(Ipv4Addr::new(45, 33, 32, 156)))
                );
                assert!(cfg.index_tx && cfg.index_address && cfg.index_spent);
            }
            _ => panic!("expected CliAction::Run"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tor_listen_cli_and_conf_enforce_privacy_invariants() {
        let empty_dir = std::env::temp_dir().join(format!(
            "fluxd-tor-listen-empty-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&empty_dir);
        fs::create_dir_all(&empty_dir).expect("create empty tempdir");
        let empty_dir_arg = format!("--data-dir={}", empty_dir.display());

        // --tor-listen implies --tor and inbound P2P listening.
        let run = parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen".to_string(),
            ],
            false,
        )
        .expect("--tor-listen");
        match run {
            CliAction::Run(cfg) => {
                assert!(cfg.tor_listen);
                assert!(cfg.tor, "--tor-listen must imply --tor");
                assert!(cfg.p2p_listen, "--tor-listen must keep inbound P2P enabled");
                assert_eq!(cfg.tor_control, None);
            }
            _ => panic!("expected CliAction::Run"),
        }

        // --tor-listen with --port normalizes bind IP to 127.0.0.1.
        let with_port = parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen".to_string(),
                "--port=16129".to_string(),
                "--tor-control=127.0.0.1:9151".to_string(),
                "--tor-password=secret".to_string(),
                "--tor-cookie=/tmp/tor.cookie".to_string(),
            ],
            false,
        )
        .expect("--tor-listen with port and control flags");
        match with_port {
            CliAction::Run(cfg) => {
                assert!(cfg.tor_listen && cfg.tor && cfg.p2p_listen);
                assert_eq!(
                    cfg.p2p_addr,
                    Some(SocketAddr::from(([127, 0, 0, 1], 16129)))
                );
                assert_eq!(
                    cfg.tor_control,
                    Some(SocketAddr::from(([127, 0, 0, 1], 9151)))
                );
                assert_eq!(
                    cfg.tor_password.as_deref().map(String::as_str),
                    Some("secret")
                );
                assert_eq!(cfg.tor_cookie, Some(PathBuf::from("/tmp/tor.cookie")));
            }
            _ => panic!("expected CliAction::Run"),
        }

        // Invalid boolean typo, --no-tor conflict, --no-p2p-listen conflict, and non-loopback
        // explicit bind must all fail closed.
        assert!(parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen=tru".to_string(),
            ],
            false
        )
        .is_err());
        assert!(parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen".to_string(),
                "--no-tor".to_string(),
            ],
            false,
        )
        .is_err());
        assert!(parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen".to_string(),
                "--no-p2p-listen".to_string(),
            ],
            false,
        )
        .is_err());
        assert!(parse_args_from(
            vec![
                "start".to_string(),
                empty_dir_arg.clone(),
                "--tor-listen".to_string(),
                "--p2p-addr=0.0.0.0:16125".to_string(),
            ],
            false,
        )
        .is_err());
        let _ = fs::remove_dir_all(&empty_dir);

        // flux.conf torlisten / torcontrol / torpassword / torcookie parity.
        let dir =
            std::env::temp_dir().join(format!("fluxd-tor-listen-conf-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create tempdir");
        fs::write(
            dir.join("flux.conf"),
            "torlisten=1\ntorcontrol=127.0.0.1:9051\ntorpassword=confpass\ntorcookie=/run/tor/control.authcookie\n",
        )
        .unwrap();
        let from_conf = parse_args_from(
            vec!["start".to_string(), format!("--data-dir={}", dir.display())],
            false,
        )
        .expect("torlisten from flux.conf");
        match from_conf {
            CliAction::Run(cfg) => {
                assert!(cfg.tor_listen && cfg.tor && cfg.p2p_listen);
                assert_eq!(
                    cfg.tor_control,
                    Some(SocketAddr::from(([127, 0, 0, 1], 9051)))
                );
                assert_eq!(
                    cfg.tor_password.as_deref().map(String::as_str),
                    Some("confpass")
                );
                assert_eq!(
                    cfg.tor_cookie,
                    Some(PathBuf::from("/run/tor/control.authcookie"))
                );
            }
            _ => panic!("expected CliAction::Run"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_args_tor_control_loopback_and_non_loopback_service_bind_guards() {
        let empty_dir = std::env::temp_dir().join(format!(
            "fluxd-tor-hardening-parse-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&empty_dir);
        fs::create_dir_all(&empty_dir).expect("create tempdir");
        let dir_arg = format!("--data-dir={}", empty_dir.display());

        // 1. Non-loopback --tor-control is refused by default, allowed with --allow-remote-tor-control.
        let remote_err = parse_args_from(
            vec![
                "start".to_string(),
                dir_arg.clone(),
                "--tor-listen".to_string(),
                "--tor-control=192.168.1.50:9051".to_string(),
            ],
            false,
        )
        .err()
        .expect("remote --tor-control must fail closed");
        assert!(remote_err.contains("--allow-remote-tor-control"));

        let remote_ok = parse_args_from(
            vec![
                "start".to_string(),
                dir_arg.clone(),
                "--tor-listen".to_string(),
                "--tor-control=192.168.1.50:9051".to_string(),
                "--allow-remote-tor-control".to_string(),
                "--tor-allow-null-auth".to_string(),
                "--tor-password-file=/run/secrets/tor_pw".to_string(),
            ],
            false,
        )
        .expect("explicit --allow-remote-tor-control must succeed");
        match remote_ok {
            CliAction::Run(cfg) => {
                assert!(cfg.allow_remote_tor_control);
                assert!(cfg.tor_allow_null_auth);
                assert_eq!(
                    cfg.tor_password_file,
                    Some(PathBuf::from("/run/secrets/tor_pw"))
                );
                assert_eq!(cfg.tor_control, Some("192.168.1.50:9051".parse().unwrap()));
            }
            _ => panic!("expected CliAction::Run"),
        }

        #[cfg(feature = "operator")]
        {
            // 2. Non-loopback --dashboard-addr / --electrum-addr / --esplora-addr refused under --tor and --proxy.
            for (privacy_args, bind_flag, bind_addr) in [
                (vec!["--tor"], "--dashboard-addr", "0.0.0.0:8080"),
                (vec!["--tor"], "--electrum-addr", "0.0.0.0:50001"),
                (vec!["--tor"], "--esplora-addr", "0.0.0.0:3000"),
                (
                    vec!["--proxy=127.0.0.1:9050"],
                    "--dashboard-addr",
                    "192.168.1.10:8080",
                ),
                (
                    vec!["--proxy=127.0.0.1:9050"],
                    "--electrum-addr",
                    "192.168.1.10:50001",
                ),
            ] {
                let mut argv = vec!["start".to_string(), dir_arg.clone()];
                argv.extend(privacy_args.iter().map(|s| s.to_string()));
                argv.push(format!("{bind_flag}={bind_addr}"));
                let err = parse_args_from(argv.clone(), false)
                    .err()
                    .expect("non-loopback service bind in Tor/proxy mode must fail closed");
                assert!(
                    err.contains("--allow-non-loopback-in-tor"),
                    "unexpected error for {bind_flag}={bind_addr}: {err}"
                );

                // Explicit override allows starting.
                argv.push("--allow-non-loopback-in-tor".to_string());
                match parse_args_from(argv, false).expect("override must succeed") {
                    CliAction::Run(cfg) => assert!(cfg.allow_non_loopback_in_tor),
                    _ => panic!("expected CliAction::Run"),
                }
            }

            // Loopback binds remain allowed under --tor without override.
            assert!(parse_args_from(
                vec![
                    "start".to_string(),
                    dir_arg.clone(),
                    "--tor".to_string(),
                    "--dashboard-addr=127.0.0.1:8080".to_string(),
                    "--electrum-addr=[::1]:50001".to_string(),
                ],
                false,
            )
            .is_ok());
        }

        // 3. flux.conf keys parity (`allowremotetorcontrol`, `torallownullauth`, `torpasswordfile`, `allownonloopbackintor`).
        let mut contents = String::from("tor=1\ntorcontrol=10.0.0.2:9051\nallowremotetorcontrol=1\ntorallownullauth=1\ntorpasswordfile=/etc/tor/pw\nallownonloopbackintor=1\n");
        if cfg!(feature = "operator") {
            contents.push_str("electrumaddr=0.0.0.0:50001\n");
        }
        fs::write(empty_dir.join("flux.conf"), contents).unwrap();
        match parse_args_from(vec!["start".to_string(), dir_arg], false)
            .expect("flux.conf override keys must parse cleanly")
        {
            CliAction::Run(cfg) => {
                assert!(cfg.allow_remote_tor_control);
                assert!(cfg.tor_allow_null_auth);
                assert!(cfg.allow_non_loopback_in_tor);
                assert_eq!(cfg.tor_password_file, Some(PathBuf::from("/etc/tor/pw")));
                #[cfg(feature = "operator")]
                assert_eq!(cfg.electrum_addr, Some("0.0.0.0:50001".parse().unwrap()));
            }
            _ => panic!("expected CliAction::Run"),
        }
        let _ = fs::remove_dir_all(&empty_dir);
    }

    #[test]
    fn harvest_addrv2_isolates_tor_v3_peers_from_clearnet_addr_book() {
        let addr_book = AddrBook::default();
        let onion_book = tor_control::OnionAddrBook::default();
        let local_pk = [0xaau8; 32];
        let peer_pk = [0xbbu8; 32];

        let payload = p2p::build_tor_v3_addrv2_payload(
            &[(local_pk, 16125), (peer_pk, 16125)],
            NODE_NETWORK,
            1_700_000_000,
        );

        // Clearnet mode (onion_book = None) ignores Tor v3 entries completely.
        let (clearnet_n, onion_n) =
            harvest_addrv2_payload_with_onion(&addr_book, None, None, &payload, 16125);
        assert_eq!((clearnet_n, onion_n), (0, 0));
        assert_eq!(addr_book.len(), 0);
        assert_eq!(onion_book.len(), 0);

        // Tor mode stores only remote Tor v3 peers into OnionAddrBook (skipping self) and
        // never pollutes clearnet AddrBook.
        let (clearnet_n, onion_n) = harvest_addrv2_payload_with_onion(
            &addr_book,
            Some(&onion_book),
            Some(local_pk),
            &payload,
            16125,
        );
        assert_eq!(clearnet_n, 0);
        assert_eq!(onion_n, 1);
        assert_eq!(addr_book.len(), 0);
        assert_eq!(onion_book.len(), 1);
        assert_eq!(onion_book.sample_pubkeys(4, None), vec![(peer_pk, 16125)]);
    }

    #[test]
    fn addr_book_rejects_unroutable_separates_v4_v6_buckets_and_evicts_untried_at_cap() {
        assert!(!is_routable_peer_addr(
            "10.0.0.1:16125".parse().unwrap(),
            16125
        ));
        assert!(!is_routable_peer_addr(
            "192.168.1.5:16125".parse().unwrap(),
            16125
        ));
        assert!(!is_routable_peer_addr(
            "[fc00::1]:16125".parse().unwrap(),
            16125
        ));
        assert!(is_routable_peer_addr(
            "45.33.32.156:16125".parse().unwrap(),
            16125
        ));

        // IPv4 and IPv6 netgroup keys must never collide even when low bits match.
        let v4: SocketAddr = "32.1.0.1:16125".parse().unwrap(); // 0x2001
        let v6: SocketAddr = "[0000:2001::1]:16125".parse().unwrap();
        assert_ne!(addr_bucket_key(&v4), addr_bucket_key(&v6));

        let book = AddrBook::default();
        assert_eq!(
            book.insert_many(vec![
                "10.0.0.1:16125".parse().unwrap(),
                "127.0.0.1:16125".parse().unwrap(),
                "192.168.1.1:16125".parse().unwrap(),
                "[fd00::1]:16125".parse().unwrap(),
            ]),
            0
        );

        // Fill table to ADDR_BOOK_MAX with untried entries plus one proven entry, then verify
        // a newly learned peer can evict an untried entry while preserving the proven peer.
        let proven: SocketAddr = "1.1.1.1:16125".parse().unwrap();
        book.record_success_raw(proven, 3_200_000, 170021);
        {
            let mut guard = book.entries.lock().unwrap();
            let now = unix_now_secs();
            for i in 0..(ADDR_BOOK_MAX - 1) {
                let a = ((i / 250) % 100) as u8 + 11; // 11..=110 (skip 10, 100.64)
                let a = if a == 100 || a == 127 { 111 } else { a };
                let b = ((i / 10) % 250) as u8 + 1;
                let c = (i % 10) as u8 + 1;
                let d = ((i / 25000) % 250) as u8 + 1;
                let addr = SocketAddr::from(([a, b, c, d], 16125));
                guard.insert(
                    addr,
                    AddrBookEntry {
                        last_seen: now,
                        failures: 1,
                        ..Default::default()
                    },
                );
            }
            assert_eq!(guard.len(), ADDR_BOOK_MAX);
        }
        let fresh: SocketAddr = "8.8.8.8:16125".parse().unwrap();
        assert_eq!(book.insert_many(vec![fresh]), 1);
        let guard = book.entries.lock().unwrap();
        assert_eq!(guard.len(), ADDR_BOOK_MAX);
        assert!(guard.contains_key(&fresh));
        assert!(guard.contains_key(&proven));
    }

    #[test]
    #[cfg(feature = "operator")]
    fn electrum_and_esplora_addr_cli_and_conf_parsing() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-electrum-conf-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let conf_path = dir.join("flux.conf");
        fs::write(
            &conf_path,
            "electrumaddr=127.0.0.1:50001\nesploraaddr=127.0.0.1:3000\n",
        )
        .unwrap();

        let action = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "--headless".to_string(),
            ],
            false,
        )
        .expect("parse conf");
        let CliAction::Run(cfg) = action else {
            panic!("expected Run");
        };
        assert_eq!(cfg.electrum_addr, Some("127.0.0.1:50001".parse().unwrap()));
        assert_eq!(cfg.esplora_addr, Some("127.0.0.1:3000".parse().unwrap()));
        assert!(!cfg.esplora_enabled);

        // CLI overrides flux.conf.
        let action2 = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "--electrum-addr".to_string(),
                "127.0.0.1:50002".to_string(),
                "--esplora-addr=127.0.0.1:3001".to_string(),
                "--esplora".to_string(),
                "--headless".to_string(),
            ],
            false,
        )
        .expect("parse cli override");
        let CliAction::Run(cfg2) = action2 else {
            panic!("expected Run");
        };
        assert_eq!(cfg2.electrum_addr, Some("127.0.0.1:50002".parse().unwrap()));
        assert_eq!(cfg2.esplora_addr, Some("127.0.0.1:3001".parse().unwrap()));
        assert!(cfg2.esplora_enabled);

        // `esplora=1` in flux.conf opts in; CLI `--no-esplora` / `-esplora=0` overrides it back off.
        fs::write(&conf_path, "esplora=1\n").unwrap();
        let action3 = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "--headless".to_string(),
            ],
            false,
        )
        .expect("parse esplora=1 conf");
        let CliAction::Run(cfg3) = action3 else {
            panic!("expected Run");
        };
        assert!(cfg3.esplora_enabled);

        let action4 = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.display().to_string(),
                "-esplora=0".to_string(),
                "--headless".to_string(),
            ],
            false,
        )
        .expect("parse -esplora=0 override");
        let CliAction::Run(cfg4) = action4 else {
            panic!("expected Run");
        };
        assert!(!cfg4.esplora_enabled);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blockfilterindex_conf_parsing_and_existing_db_schema_compatibility() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fluxd-bf-conf-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let conf_path = dir.join("flux.conf");
        fs::write(&conf_path, "blockfilterindex=1\n").expect("write conf");

        let args = [
            "start",
            "--headless",
            "--data-dir",
            dir.to_str().unwrap(),
            "--conf",
            conf_path.to_str().unwrap(),
        ];
        match parse_args_from(args.iter().map(|s| s.to_string()), false).expect("parse conf=1") {
            CliAction::Run(cfg) => assert!(cfg.block_filter_index),
            _ => panic!("expected Run"),
        }

        // CLI `-blockfilterindex=0` overrides `blockfilterindex=1` in flux.conf.
        let args_off = [
            "start",
            "--headless",
            "--data-dir",
            dir.to_str().unwrap(),
            "--conf",
            conf_path.to_str().unwrap(),
            "-blockfilterindex=0",
        ];
        match parse_args_from(args_off.iter().map(|s| s.to_string()), false)
            .expect("parse cli override 0")
        {
            CliAction::Run(cfg) => assert!(!cfg.block_filter_index),
            _ => panic!("expected Run"),
        }

        // `blockfilterindex=basic` in flux.conf is also accepted.
        fs::write(&conf_path, "blockfilterindex=basic\n").expect("write conf basic");
        match parse_args_from(args.iter().map(|s| s.to_string()), false).expect("parse conf=basic")
        {
            CliAction::Run(cfg) => assert!(cfg.block_filter_index),
            _ => panic!("expected Run"),
        }

        // Existing DB with the current schema and no blockfilterindex_version opens seamlessly
        // without schema error or version bump.
        let store = Store::Memory(WriteOverlayStore::new(MemoryStore::new()));
        set_meta_u32(&store, DB_SCHEMA_VERSION_KEY, DB_SCHEMA_VERSION).expect("set db schema");
        assert_eq!(
            ensure_db_schema_version(&store, NodeMode::Full).expect("db schema"),
            DB_SCHEMA_VERSION
        );
        ensure_secondary_index_versions(&store, ChainStateOptions::standard())
            .expect("secondary index versions");
        assert_eq!(
            meta_u32(&store, BLOCKFILTERINDEX_VERSION_KEY).expect("bf version"),
            Some(BLOCKFILTERINDEX_VERSION)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "operator")]
    fn watchtower_cli_and_flux_conf_flags_parse_and_validate() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-watchtower-conf-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let txid = "bb".repeat(32);
        fs::write(
            dir.join("flux.conf"),
            format!(
                "watchfluxnode=eu-stratus={txid}:0\n\
                 watchfluxnode=198.51.100.42:16125\n\
                 watchwebhook=https://discord.com/api/webhooks/123/secret\n\
                 watchwebhookformat=discord\n\
                 watchconfirmwarnblocks=90\n"
            ),
        )
        .expect("write conf");

        let action = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.to_string_lossy().to_string(),
                "--watch-fluxnode".to_string(),
                "us-cumulus=203.0.113.7".to_string(),
                "--watch-confirm-warn-blocks".to_string(),
                "45".to_string(),
            ],
            false,
        )
        .expect("parse watchtower config");
        let CliAction::Run(cfg) = action else {
            panic!("expected Run action");
        };
        assert_eq!(cfg.watchtower_targets.len(), 3);
        assert_eq!(cfg.watchtower_confirm_warn_blocks, 45);
        let webhook = cfg.watchtower_webhook.expect("webhook parsed");
        assert_eq!(webhook.format, watchtower::WebhookFormat::Discord);

        // Plaintext non-loopback HTTP webhook must be rejected immediately at parse time.
        let bad = parse_args_from(
            vec![
                "--data-dir".to_string(),
                dir.to_string_lossy().to_string(),
                "--watch-webhook".to_string(),
                "http://example.com/hook".to_string(),
            ],
            false,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn v2transport_cli_and_flux_conf_flags_work_and_default_enabled() {
        let empty_dir =
            std::env::temp_dir().join(format!("fluxd-flux_v2-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&empty_dir);
        fs::create_dir_all(&empty_dir).unwrap();
        let datadir_arg = format!("-datadir={}", empty_dir.display());

        // Enabled by default (`v2_transport = true`, `v2_only = false`).
        let default_run = parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                datadir_arg.clone(),
            ],
            false,
        )
        .expect("default start");
        match default_run {
            CliAction::Run(cfg) => {
                assert!(cfg.v2_transport, "v2transport should default to true");
                assert!(!cfg.v2_only, "v2_only should default to false");
            }
            _ => panic!("expected CliAction::Run"),
        }

        // CLI disable via --no-v2transport and --v2transport=0.
        for flag in ["--no-v2transport", "--v2transport=0", "-v2transport=0"] {
            let run = parse_args_from(
                vec![
                    "start".to_string(),
                    "--headless".to_string(),
                    datadir_arg.clone(),
                    flag.to_string(),
                ],
                false,
            )
            .expect("disable v2transport");
            match run {
                CliAction::Run(cfg) => assert!(!cfg.v2_transport, "failed for {flag}"),
                _ => panic!("expected CliAction::Run"),
            }
        }

        // Strict --v2-only works and conflicts with --no-v2transport.
        let strict = parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                datadir_arg.clone(),
                "--v2-only".to_string(),
            ],
            false,
        )
        .expect("v2-only");
        match strict {
            CliAction::Run(cfg) => {
                assert!(cfg.v2_transport);
                assert!(cfg.v2_only);
            }
            _ => panic!("expected CliAction::Run"),
        }
        assert!(parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                datadir_arg,
                "--no-v2transport".to_string(),
                "--v2-only".to_string(),
            ],
            false,
        )
        .is_err());
        let _ = fs::remove_dir_all(&empty_dir);

        // flux.conf parity: v2transport=0 overridden by CLI --v2transport=1.
        let dir = std::env::temp_dir().join(format!("fluxd-flux_v2-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("flux.conf"), "v2transport=0\n").unwrap();

        let from_conf = parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                format!("-datadir={}", dir.display()),
            ],
            false,
        )
        .expect("conf v2transport=0");
        match from_conf {
            CliAction::Run(cfg) => assert!(!cfg.v2_transport),
            _ => panic!("expected CliAction::Run"),
        }

        let cli_override = parse_args_from(
            vec![
                "start".to_string(),
                "--headless".to_string(),
                format!("-datadir={}", dir.display()),
                "--v2transport=1".to_string(),
            ],
            false,
        )
        .expect("cli override v2transport=1");
        match cli_override {
            CliAction::Run(cfg) => assert!(cfg.v2_transport),
            _ => panic!("expected CliAction::Run"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "operator")]
    fn bare_fluxd_rust_tui_auto_attach_and_loopback_probe_guard() {
        // Bare `fluxd-rust` in an interactive TTY enables TUI auto-attach.
        assert!(resolve_tui_auto_attach(
            false, true, true, true, false, false
        ));
        // Explicit `--tui` always enables auto-attach.
        assert!(resolve_tui_auto_attach(
            true, false, true, false, false, false
        ));
        // Passing flags, `--headless`, `-d`, or non-TTY stdout disables implicit auto-attach.
        assert!(!resolve_tui_auto_attach(
            false, true, true, false, false, false
        ));
        assert!(!resolve_tui_auto_attach(
            false, true, true, true, true, false
        ));
        assert!(!resolve_tui_auto_attach(
            false, true, true, true, false, true
        ));
        assert!(!resolve_tui_auto_attach(
            false, true, false, true, false, false
        ));

        // Local dashboard discovery must never probe routable non-loopback IPs.
        assert_eq!(
            normalize_local_dashboard_probe_addr("127.0.0.1:18080".parse().unwrap()),
            Some("127.0.0.1:18080".parse().unwrap())
        );
        assert_eq!(
            normalize_local_dashboard_probe_addr("[::1]:18080".parse().unwrap()),
            Some("[::1]:18080".parse().unwrap())
        );
        assert_eq!(
            normalize_local_dashboard_probe_addr("0.0.0.0:18080".parse().unwrap()),
            Some("127.0.0.1:18080".parse().unwrap())
        );
        assert_eq!(
            normalize_local_dashboard_probe_addr("[::]:18080".parse().unwrap()),
            Some("[::1]:18080".parse().unwrap())
        );
        assert_eq!(
            normalize_local_dashboard_probe_addr("198.51.100.10:18080".parse().unwrap()),
            None
        );
    }

    #[test]
    #[cfg(feature = "operator")]
    fn auto_attach_requires_live_lock_and_verified_dashboard_token_d_l11() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluxd-auto-attach-d-l11-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create dir");
        let token = Arc::new(generate_dashboard_attach_token());
        assert_eq!(token.len(), 64);

        // Start a real local dashboard server bound to an ephemeral loopback port with `token`.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (addr, shutdown_tx, srv_handle) = rt.block_on(async {
            let store = Arc::new(MemoryStore::new());
            let blocks = FlatFileStore::new(&dir, 1024 * 1024).expect("blocks");
            let undo = FlatFileStore::new_with_prefix(&dir, "undo", 1024 * 1024).expect("undo");
            let chainstate = Arc::new(ChainState::new(store, blocks, undo));
            let mempool = Arc::new(Mutex::new(mempool::Mempool::new(1024 * 1024)));
            let params = Arc::new(chain_params(Network::Regtest));
            let flags = ValidationFlags::default();
            let mempool_policy = Arc::new(mempool::MempoolPolicy::standard(100, false));
            let mempool_metrics = Arc::new(stats::MempoolMetrics::default());
            let fee_estimator = Arc::new(Mutex::new(fee_estimator::FeeEstimator::new(100)));
            let (tx_announce, _) = tokio::sync::broadcast::channel(8);
            let (block_announce, _) = tokio::sync::broadcast::channel(8);
            let esplora_ctx = Arc::new(electrum::ElectrumContext {
                chainstate: Arc::clone(&chainstate),
                mempool: Arc::clone(&mempool),
                mempool_policy,
                mempool_metrics: Arc::clone(&mempool_metrics),
                fee_estimator,
                mempool_flags: flags,
                chain_params: Arc::clone(&params),
                tx_announce,
                block_announce,
                header_cp_cache: Arc::new(electrum::HeaderCheckpointCache::default()),
                touched_cache: Arc::new(electrum::TouchedScripthashCache::default()),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("local_addr");
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let srv = tokio::spawn(dashboard::serve_dashboard_with_listener(
                listener,
                chainstate,
                Arc::new(Store::memory()),
                Arc::new(stats::SyncMetrics::default()),
                Arc::new(stats::HeaderMetrics::default()),
                Arc::new(fluxd_chainstate::validation::ValidationMetrics::default()),
                Arc::new(fluxd_chainstate::metrics::ConnectMetrics::default()),
                mempool,
                mempool_metrics,
                Arc::new(NetTotals::default()),
                Arc::new(PeerRegistry::default()),
                Network::Regtest,
                Backend::Memory,
                Instant::now(),
                esplora_ctx,
                false,
                Some(Arc::clone(&token)),
                shutdown_rx,
            ));
            (addr, shutdown_tx, srv)
        });

        let addr_path = dir.join(DASHBOARD_ADDR_FILE_NAME);
        let token_path = dir.join(DASHBOARD_TOKEN_FILE_NAME);
        private_file::write_private_file_atomic(&addr_path, format!("{addr}\n").as_bytes())
            .expect("write addr");
        private_file::write_private_file_atomic(
            &token_path,
            format!("{}\n", token.as_str()).as_bytes(),
        )
        .expect("write token");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "dashboard.token must be 0600");
        }

        // Run the async server on a background thread while executing blocking probes.
        let srv_thread = std::thread::spawn(move || {
            let _ = rt.block_on(srv_handle);
        });

        // 1. Without a live data-dir lock, auto-attach MUST return None even with valid token.
        assert_eq!(
            discover_local_dashboard_addr(&dir, Some(addr)),
            None,
            "unlocked data dir must never auto-attach"
        );

        // 2. Acquire the live data-dir lock.
        let lock_guard = lock_data_dir(&dir).expect("lock data dir");
        assert!(is_data_dir_locked(&dir));

        // 3. With live lock + matching token, auto-attach succeeds (both explicit and addr-file).
        assert_eq!(discover_local_dashboard_addr(&dir, Some(addr)), Some(addr));
        assert_eq!(discover_local_dashboard_addr(&dir, None), Some(addr));

        // 4. With wrong token, auto-attach MUST fail.
        private_file::write_private_file_atomic(&token_path, b"deadbeef\n")
            .expect("write wrong token");
        assert_eq!(
            discover_local_dashboard_addr(&dir, Some(addr)),
            None,
            "mismatched token must refuse auto-attach"
        );

        // 5. With missing token file, auto-attach MUST fail.
        fs::remove_file(&token_path).expect("remove token");
        assert_eq!(
            discover_local_dashboard_addr(&dir, Some(addr)),
            None,
            "missing token file must refuse auto-attach"
        );

        // 6. Guard removes both dashboard.addr and dashboard.token on clean shutdown drop.
        private_file::write_private_file_atomic(
            &token_path,
            format!("{}\n", token.as_str()).as_bytes(),
        )
        .expect("rewrite token");
        {
            let _guard = DashboardFilesGuard {
                addr_path: addr_path.clone(),
                token_path: token_path.clone(),
            };
        }
        assert!(!addr_path.exists());
        assert!(!token_path.exists());

        drop(lock_guard);
        let _ = shutdown_tx.send(true);
        let _ = srv_thread.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "operator")]
    fn tui_attach_tor_policy_fails_closed_on_conf_errors_and_malformed_proxy_d_l12() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluxd-tui-attach-d-l12-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create dir");
        let conf = dir.join("flux.conf");

        // 1. Missing flux.conf -> clearnet allowed (None).
        assert_eq!(
            resolve_tui_attach_proxy(&conf, None, false, false, false),
            None
        );

        // 2. Valid clearnet flux.conf -> None.
        fs::write(&conf, "mainnet=1\nmaxconnections=64\n").unwrap();
        assert_eq!(
            resolve_tui_attach_proxy(&conf, None, false, false, false),
            None
        );

        // 3. Valid proxy= in flux.conf -> returns parsed proxy.
        fs::write(&conf, "proxy=127.0.0.1:9150\n").unwrap();
        assert_eq!(
            resolve_tui_attach_proxy(&conf, None, false, false, false),
            Some("127.0.0.1:9150".parse().unwrap())
        );

        // 4. Malformed proxy= in flux.conf -> fails closed (privacy mode active).
        fs::write(&conf, "proxy=not-a-valid-socket\n").unwrap();
        assert!(
            resolve_tui_attach_proxy(&conf, None, false, false, false).is_some(),
            "malformed proxy= must fail closed"
        );

        // 5. Malformed tor= in flux.conf -> fails closed.
        fs::write(&conf, "tor=maybe\n").unwrap();
        assert!(
            resolve_tui_attach_proxy(&conf, None, false, false, false).is_some(),
            "malformed tor= must fail closed"
        );

        // 6. Unreadable / invalid UTF-8 flux.conf -> fails closed.
        fs::write(&conf, [0xffu8, 0xfe, 0xfd]).unwrap();
        assert!(
            resolve_tui_attach_proxy(&conf, None, false, false, false).is_some(),
            "invalid UTF-8 flux.conf must fail closed"
        );
        // End-to-end parse_args_from with --tui-attach and invalid flux.conf carries fail-closed proxy.
        let action = parse_args_from(
            vec![
                "--datadir".to_string(),
                dir.display().to_string(),
                "--tui-attach".to_string(),
                "http://198.51.100.20:18080".to_string(),
                "--tui-privacy".to_string(),
            ],
            false,
        )
        .expect("parse attach args");
        match action {
            CliAction::TuiAttach {
                proxy, tui_privacy, ..
            } => {
                assert!(
                    proxy.is_some(),
                    "corrupt flux.conf must engage fail-closed proxy policy for --tui-attach"
                );
                assert!(
                    tui_privacy,
                    "--tui-privacy flag must propagate to TuiAttach"
                );
            }
            _ => panic!("expected CliAction::TuiAttach"),
        }

        // 7. Directory at flux.conf path (read error) -> fails closed.
        fs::remove_file(&conf).unwrap();
        fs::create_dir(&conf).unwrap();
        assert!(
            resolve_tui_attach_proxy(&conf, None, false, false, false).is_some(),
            "unreadable flux.conf directory must fail closed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_zmq_privacy_bind_guard_rejects_wildcard_and_allows_loopback() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-cli-zmq-privacy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        // Wildcard ZMQ bind must be refused under --tor.
        let err = parse_args_from(
            vec![
                "--datadir".to_string(),
                dir.display().to_string(),
                "--tor".to_string(),
                "--zmqpubhashblock=tcp://*:28332".to_string(),
                "--headless".to_string(),
            ],
            false,
        )
        .err()
        .expect("wildcard ZMQ bind must fail under --tor");
        assert!(err.contains("non-loopback") || err.contains("wildcard"));

        // Loopback literal ZMQ bind succeeds under --tor.
        let ok = parse_args_from(
            vec![
                "--datadir".to_string(),
                dir.display().to_string(),
                "--tor".to_string(),
                "--zmqpubhashblock=tcp://127.0.0.1:28332".to_string(),
                "--headless".to_string(),
            ],
            false,
        );
        assert!(ok.is_ok(), "loopback ZMQ bind under --tor must succeed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_allow_unverified_snapshot_parses_and_rejects_background_verify() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-cli-snap-unverified-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");

        let ok_action = parse_args_from(
            vec![
                "snapshot".to_string(),
                "import".to_string(),
                dir.join("snap.bin").display().to_string(),
                "--datadir".to_string(),
                dir.display().to_string(),
                "--allow-unverified-snapshot".to_string(),
            ],
            false,
        )
        .expect("parse --allow-unverified-snapshot");
        match ok_action {
            CliAction::Run(cfg) => {
                assert!(cfg.snapshot_allow_unverified);
                assert!(!cfg.snapshot_background_verify);
            }
            _ => panic!("expected CliAction::Run"),
        }

        let err = parse_args_from(
            vec![
                "snapshot".to_string(),
                "import".to_string(),
                dir.join("snap.bin").display().to_string(),
                "--datadir".to_string(),
                dir.display().to_string(),
                "--background-verify".to_string(),
                "--allow-unverified-snapshot".to_string(),
            ],
            false,
        )
        .err()
        .expect("--allow-unverified-snapshot + --background-verify must fail");
        assert!(
            err.contains("cannot be combined"),
            "unexpected error message: {err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn addr_book_scores_only_verified_handshakes_and_bounds_record_attempt() {
        let now = 1_750_000_000u64;
        // Untrusted gossip claiming NODE_NETWORK | NODE_FLUX_V2 must not receive verified bonus.
        let unverified_gossip = AddrBookEntry {
            last_seen: now,
            last_success: 0,
            last_failure: 0,
            last_attempt: 0,
            successes: 0,
            failures: 0,
            last_failure_epoch: 0,
            last_height: 2_300_000,
            last_version: 170_021,
            last_services: NODE_NETWORK | NODE_FLUX_V2,
            last_rtt_ms: 0,
        };
        let unverified_plain = AddrBookEntry {
            last_services: 0,
            last_height: 0,
            last_version: 0,
            ..unverified_gossip
        };
        assert_eq!(
            addr_score(&unverified_gossip, now, 2_200_000),
            addr_score(&unverified_plain, now, 2_200_000),
            "unverified gossiped services/version must not inflate addr_score"
        );

        // Once verified via handshake (last_success > 0), NODE_NETWORK and v170021 boost score.
        let verified = AddrBookEntry {
            last_success: now,
            successes: 1,
            ..unverified_gossip
        };
        assert!(
            addr_score(&verified, now, 2_200_000) > addr_score(&unverified_gossip, now, 2_200_000)
        );

        // record_attempt must never grow AddrBook past ADDR_BOOK_MAX.
        let book = AddrBook::default();
        for i in 0..(ADDR_BOOK_MAX + 64) {
            let a = 45u8;
            let b = ((i >> 8) & 0xff) as u8;
            let c = (i & 0xff) as u8;
            let addr = SocketAddr::from(([a, b, c, 1], 16125));
            book.record_attempt(addr);
        }
        assert!(
            book.len() <= ADDR_BOOK_MAX,
            "record_attempt grew AddrBook to {} > {}",
            book.len(),
            ADDR_BOOK_MAX
        );
    }

    #[test]
    fn reload_mempool_raw_txs_accepts_child_before_parent_via_multipass() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-mempool-reload-order-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let params = chain_params(Network::Regtest);
        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: false,
            check_shielded: false,
            ..ValidationFlags::default()
        };
        let write_lock = Mutex::new(());
        ensure_genesis(&chainstate, &params, &flags, None, &write_lock).expect("genesis");

        // Seed a spendable mature OP_TRUE UTXO in chainstate.
        let funding_txid = [0x33u8; 32];
        let funding_outpoint = fluxd_primitives::outpoint::OutPoint {
            hash: funding_txid,
            index: 0,
        };
        let mut batch = fluxd_storage::WriteBatch::new();
        let coin = fluxd_chainstate::utxo::UtxoEntry {
            value: 100_000,
            script_pubkey: vec![0x51], // OP_TRUE
            height: 0,
            tx_version: None,
            is_coinbase: false,
        };
        batch.put(
            fluxd_storage::Column::Utxo,
            fluxd_chainstate::utxo::OutPointKey::new(&funding_outpoint).as_bytes(),
            coin.encode(),
        );
        chainstate.commit_batch(batch).expect("seed utxo");

        let parent_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![fluxd_primitives::transaction::TxIn {
                prevout: funding_outpoint,
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![fluxd_primitives::transaction::TxOut {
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
        let parent_txid = parent_tx.txid().expect("parent txid");
        let parent_raw = parent_tx.consensus_encode().expect("parent raw");

        let child_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![fluxd_primitives::transaction::TxIn {
                prevout: fluxd_primitives::outpoint::OutPoint {
                    hash: parent_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![fluxd_primitives::transaction::TxOut {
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
        let child_txid = child_tx.txid().expect("child txid");
        let child_raw = child_tx.consensus_encode().expect("child raw");

        // Feed child BEFORE parent (as in legacy txid-sorted mempool.dat files).
        let policy = mempool::MempoolPolicy::standard(1_000, false);
        let mempool = Mutex::new(mempool::Mempool::new(10 * 1024 * 1024));
        let fee_estimator = Mutex::new(fee_estimator::FeeEstimator::new(1_000));
        let (accepted, rejected, evicted, _evicted_bytes) = reload_mempool_raw_txs(
            &chainstate,
            &params,
            &flags,
            &policy,
            &mempool,
            &fee_estimator,
            vec![child_raw, parent_raw],
        );
        assert_eq!(accepted, 2, "both parent and child must reload cleanly");
        assert_eq!(rejected, 0);
        assert_eq!(evicted, 0);
        let guard = mempool.lock().unwrap();
        assert!(guard.contains(&parent_txid));
        assert!(guard.contains(&child_txid));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_stored_unconnected_blocks_respects_3_way_failure_class() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::{ChainState, ChainStateOptions};
        use fluxd_consensus::rewards::block_subsidy;
        use fluxd_primitives::block::{Block, BlockHeader};
        use fluxd_primitives::outpoint::OutPoint;
        use fluxd_primitives::transaction::{SpendDescription, Transaction, TxIn, TxOut};
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::WriteBatch;

        let dir = std::env::temp_dir().join(format!("fluxd-unconnected-m3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");

        let make_cb = |height: i32, value: i64| -> Transaction {
            Transaction {
                f_overwintered: false,
                version: 1,
                version_group_id: 0,
                vin: vec![TxIn {
                    prevout: OutPoint::null(),
                    script_sig: vec![0x50 + (height.max(1) as u8), 0x00],
                    sequence: u32::MAX,
                }],
                vout: vec![TxOut {
                    value,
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
            }
        };

        let setup_chain = |label: &str, activate_sapling_h1: bool| {
            let sub = dir.join(label);
            fs::create_dir_all(&sub).expect("sub dir");
            let store = Arc::new(MemoryStore::new());
            let cs = ChainState::new_with_utxo_cache_capacity_and_options(
                store,
                FlatFileStore::new(sub.join("blocks"), 1024 * 1024).expect("blocks"),
                FlatFileStore::new_with_prefix(sub.join("undo"), "undo", 1024 * 1024)
                    .expect("undo"),
                1024,
                ChainStateOptions::standard(),
            );
            let mut params = chain_params(Network::Regtest);
            params.consensus.checkpoints.clear();
            for upgrade in &mut params.consensus.upgrades {
                upgrade.activation_height = 100_000;
            }
            if activate_sapling_h1 {
                params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height = 1;
                params.consensus.upgrades[UpgradeIndex::Kamiooka.as_usize()].activation_height = 1;
            }
            let flags = ValidationFlags {
                check_pow: false,
                check_pon: false,
                check_script: false,
                check_shielded: false,
                ..Default::default()
            };
            let cb0 = make_cb(0, block_subsidy(0, &params.consensus));
            let txid0 = cb0.txid().expect("txid0");
            let genesis = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: [0u8; 32],
                    merkle_root: txid0,
                    final_sapling_root: [0u8; 32],
                    time: params.consensus.genesis_time,
                    bits: 0x207f_ffff,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                transactions: vec![cb0],
            };
            let h0 = genesis.header.hash();
            params.consensus.hash_genesis_block = h0;
            let raw0 = genesis.consensus_encode().expect("raw0");
            let mut hb0 = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hb0,
                false,
            )
            .expect("hdr0");
            cs.commit_batch(hb0).expect("commit hdr0");
            let conn0 = cs
                .connect_block(
                    &genesis,
                    0,
                    &params,
                    &flags,
                    false,
                    None,
                    None,
                    Some(&raw0),
                    None,
                )
                .expect("connect0");
            cs.commit_batch(conn0).expect("commit0");
            (cs, params, genesis)
        };

        let write_lock = Mutex::new(());
        let mempool = Mutex::new(mempool::Mempool::new(1024 * 1024));
        let fee_estimator = Mutex::new(fee_estimator::FeeEstimator::new(1_000));

        // 1. LocalError (Shielded::MissingParams): MUST NOT mark header failed and MUST keep stored bytes.
        {
            let (cs, params, genesis) = setup_chain("local-error", true);
            let h0 = genesis.header.hash();
            let cb1 = Transaction {
                f_overwintered: true,
                version: 4,
                version_group_id: 0x892f_2085,
                ..make_cb(1, block_subsidy(1, &params.consensus))
            };
            let sapling_tx = Transaction {
                f_overwintered: true,
                version: 4,
                version_group_id: 0x892f_2085,
                vin: Vec::new(),
                vout: vec![TxOut {
                    value: 1_000,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
                expiry_height: 0,
                value_balance: 1_000,
                shielded_spends: vec![SpendDescription {
                    cv: [0u8; 32],
                    anchor: [0u8; 32],
                    nullifier: [0x22; 32],
                    rk: [0u8; 32],
                    zkproof: [0u8; 192],
                    spend_auth_sig: [0u8; 64],
                }],
                shielded_outputs: Vec::new(),
                join_splits: Vec::new(),
                join_split_pub_key: [0u8; 32],
                join_split_sig: [0u8; 64],
                binding_sig: [0u8; 64],
                fluxnode: None,
            };
            let mut combined = [0u8; 64];
            combined[..32].copy_from_slice(&cb1.txid().unwrap());
            combined[32..].copy_from_slice(&sapling_tx.txid().unwrap());
            let merkle = fluxd_primitives::hash::sha256d(&combined);
            let time1 = genesis.header.time + 150;
            let bits1 = cs
                .next_work_required_bits(&h0, 1, time1 as i64, &params.consensus)
                .unwrap();
            let block1 = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: h0,
                    merkle_root: merkle,
                    final_sapling_root: [0u8; 32],
                    time: time1,
                    bits: bits1,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                transactions: vec![cb1, sapling_tx],
            };
            let h1 = block1.header.hash();
            let raw1 = block1.consensus_encode().unwrap();
            let mut batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&block1.header),
                &params.consensus,
                &mut batch,
                false,
            )
            .unwrap();
            cs.store_unconnected_block_bytes(&mut batch, &h1, &raw1);
            cs.commit_batch(batch).unwrap();

            // check_shielded = true with shielded_params = None -> Shielded(MissingParams) -> LocalError!
            let flags = ValidationFlags {
                check_pow: false,
                check_pon: false,
                check_script: false,
                check_shielded: true,
                assume_valid_checkpoints: false,
                shielded_params: None,
                metrics: None,
            };
            let res = reorg::Activation {
                chainstate: &cs,
                write_lock: &write_lock,
                mempool: &mempool,
                fee_estimator: &fee_estimator,
                params: &params,
                flags: &flags,
                policy: &mempool::MempoolPolicy::standard(0, false),
            }
            .run(&|| false);
            assert!(res.is_err(), "LocalError must propagate as Err");
            assert!(
                !cs.header_entry(&h1).unwrap().unwrap().is_failed(),
                "LocalError (MissingParams) must NEVER poison valid header hash"
            );
            assert!(
                cs.unconnected_block_bytes(&h1).unwrap().is_some(),
                "LocalError must preserve stored unconnected block bytes for retry"
            );
        }

        // 2. NonCommitted (MerkleMismatch): MUST NOT mark header failed, DOES drop corrupted bytes.
        {
            let (cs, params, genesis) = setup_chain("non-committed", false);
            let h0 = genesis.header.hash();
            let cb1 = make_cb(1, block_subsidy(1, &params.consensus));
            let time1 = genesis.header.time + 150;
            let bits1 = cs
                .next_work_required_bits(&h0, 1, time1 as i64, &params.consensus)
                .unwrap();
            let real_header = BlockHeader {
                version: 4,
                prev_block: h0,
                merkle_root: cb1.txid().unwrap(),
                final_sapling_root: [0u8; 32],
                time: time1,
                bits: bits1,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let h1 = real_header.hash();
            let stripped_block = Block {
                header: real_header.clone(),
                transactions: vec![make_cb(1, 1)], // mismatched merkle root
            };
            let raw_stripped = stripped_block.consensus_encode().unwrap();
            let mut batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&real_header),
                &params.consensus,
                &mut batch,
                false,
            )
            .unwrap();
            cs.store_unconnected_block_bytes(&mut batch, &h1, &raw_stripped);
            cs.commit_batch(batch).unwrap();

            let flags = ValidationFlags {
                check_pow: false,
                check_pon: false,
                check_script: false,
                check_shielded: false,
                ..Default::default()
            };
            reorg::Activation {
                chainstate: &cs,
                write_lock: &write_lock,
                mempool: &mempool,
                fee_estimator: &fee_estimator,
                params: &params,
                flags: &flags,
                policy: &mempool::MempoolPolicy::standard(0, false),
            }
            .run(&|| false)
            .expect("NonCommitted handled cleanly");
            assert!(
                !cs.header_entry(&h1).unwrap().unwrap().is_failed(),
                "NonCommitted MerkleMismatch must NOT poison valid header hash"
            );
            assert!(
                cs.unconnected_block_bytes(&h1).unwrap().is_none(),
                "NonCommitted bad body must be dropped from UnconnectedBlock"
            );
        }

        // 3. ConsensusInvalid (coinbase overpays subsidy at height 3): MUST mark header failed.
        {
            let (cs, params, genesis) = setup_chain("consensus-invalid", false);
            let flags = ValidationFlags {
                check_pow: false,
                check_pon: false,
                check_script: false,
                check_shielded: false,
                ..Default::default()
            };
            let mut prev_hash = genesis.header.hash();
            let mut prev_time = genesis.header.time;
            for h in 1..=2 {
                let cb = make_cb(h, block_subsidy(h, &params.consensus));
                let time = prev_time + 150;
                let bits = cs
                    .next_work_required_bits(&prev_hash, h, time as i64, &params.consensus)
                    .unwrap();
                let block = Block {
                    header: BlockHeader {
                        version: 4,
                        prev_block: prev_hash,
                        merkle_root: cb.txid().unwrap(),
                        final_sapling_root: [0u8; 32],
                        time,
                        bits,
                        nonce: [0u8; 32],
                        solution: Vec::new(),
                        nodes_collateral: OutPoint::null(),
                        block_sig: Vec::new(),
                    },
                    transactions: vec![cb],
                };
                let raw = block.consensus_encode().unwrap();
                let mut hb = WriteBatch::new();
                cs.insert_headers_batch_with_pow(
                    std::slice::from_ref(&block.header),
                    &params.consensus,
                    &mut hb,
                    false,
                )
                .unwrap();
                cs.commit_batch(hb).unwrap();
                let conn = cs
                    .connect_block(
                        &block,
                        h,
                        &params,
                        &flags,
                        false,
                        None,
                        None,
                        Some(&raw),
                        None,
                    )
                    .unwrap();
                cs.commit_batch(conn).unwrap();
                prev_hash = block.header.hash();
                prev_time = time;
            }

            let bad_cb3 = make_cb(3, block_subsidy(3, &params.consensus) + 100_000_000);
            let time3 = prev_time + 150;
            let bits3 = cs
                .next_work_required_bits(&prev_hash, 3, time3 as i64, &params.consensus)
                .unwrap();
            let bad_block3 = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: prev_hash,
                    merkle_root: bad_cb3.txid().unwrap(),
                    final_sapling_root: [0u8; 32],
                    time: time3,
                    bits: bits3,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                transactions: vec![bad_cb3],
            };
            let h3 = bad_block3.header.hash();
            let raw3 = bad_block3.consensus_encode().unwrap();
            let mut batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&bad_block3.header),
                &params.consensus,
                &mut batch,
                false,
            )
            .unwrap();
            cs.store_unconnected_block_bytes(&mut batch, &h3, &raw3);
            cs.commit_batch(batch).unwrap();

            reorg::Activation {
                chainstate: &cs,
                write_lock: &write_lock,
                mempool: &mempool,
                fee_estimator: &fee_estimator,
                params: &params,
                flags: &flags,
                policy: &mempool::MempoolPolicy::standard(0, false),
            }
            .run(&|| false)
            .expect("ConsensusInvalid handled cleanly");
            assert!(
                cs.header_entry(&h3).unwrap().unwrap().is_failed(),
                "ConsensusInvalid coinbase inflation MUST mark header STATUS_FAILED"
            );
            assert!(
                cs.unconnected_block_bytes(&h3).unwrap().is_none(),
                "ConsensusInvalid block bytes must be removed"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn datadir_pointer_ignores_cwd_and_rpc_auth_rejects_empty_credentials_m21_d_l3_m22() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("fluxd-m21-dl3-m22-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create dir");

        // M21: pointer candidate list must never contain CWD ./fluxd.datadir.
        if let Ok(cwd) = std::env::current_dir() {
            let cwd_pointer = cwd.join(DATADIR_POINTER_FILE_NAME);
            let candidates = default_datadir_pointer_candidates();
            assert!(
                !candidates.iter().any(|p| p == &cwd_pointer),
                "default datadir pointer candidates must never include CWD pointer"
            );
        }

        // M21: regular pointer file owned by current UID pointing to owned target resolves;
        // symlink pointer files are rejected.
        let target_dir = dir.join("custom-data");
        fs::create_dir_all(&target_dir).expect("create target dir");
        let pointer_file = dir.join(DATADIR_POINTER_FILE_NAME);
        fs::write(&pointer_file, format!("{}\n", target_dir.display())).expect("write pointer");
        assert_eq!(
            read_datadir_pointer(&pointer_file),
            Some(target_dir.clone())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_pointer = dir.join("link.datadir");
            symlink(&pointer_file, &link_pointer).expect("symlink pointer");
            assert_eq!(
                read_datadir_pointer(&link_pointer),
                None,
                "symlink datadir pointer must be rejected"
            );
            let link_target = dir.join("symlink-target");
            symlink(&target_dir, &link_target).expect("symlink target");
            fs::write(&pointer_file, format!("{}\n", link_target.display()))
                .expect("write symlink target pointer");
            assert_eq!(
                read_datadir_pointer(&pointer_file),
                None,
                "pointer resolving to symlink target must be rejected"
            );
        }

        #[cfg(feature = "operator")]
        {
            // D-L3: empty rpcuser= or rpcpassword= in flux.conf or CLI must be rejected at startup.
            let conf = dir.join("flux.conf");
            fs::write(&conf, "rpcuser=\nrpcpassword=secret\n").expect("write empty user conf");
            let err = match parse_args_from(
                vec!["--datadir".to_string(), dir.display().to_string()],
                false,
            ) {
                Err(err) => err,
                Ok(_) => panic!("empty rpcuser= must fail"),
            };
            assert!(err.contains("rpcuser must not be empty"), "err={err}");

            fs::write(&conf, "rpcuser=alice\nrpcpassword=   \n").expect("write empty pass conf");
            let err = match parse_args_from(
                vec!["--datadir".to_string(), dir.display().to_string()],
                false,
            ) {
                Err(err) => err,
                Ok(_) => panic!("empty rpcpassword= must fail"),
            };
            assert!(err.contains("rpcpassword must not be empty"), "err={err}");

            // CLI empty credentials also rejected.
            fs::write(&conf, "mainnet=1\n").expect("write clean conf");
            let err = match parse_args_from(
                vec![
                    "--datadir".to_string(),
                    dir.display().to_string(),
                    "--rpc-user".to_string(),
                    "alice".to_string(),
                    "--rpc-pass".to_string(),
                    "".to_string(),
                ],
                false,
            ) {
                Err(err) => err,
                Ok(_) => panic!("empty --rpc-pass must fail"),
            };
            assert!(err.contains("rpcpassword must not be empty"), "err={err}");

            // M22: exportdir= in flux.conf and --export-dir on CLI parse cleanly.
            let export_path = dir.join("exports");
            fs::write(&conf, format!("exportdir={}\n", export_path.display()))
                .expect("write exportdir conf");
            let action = parse_args_from(
                vec!["--datadir".to_string(), dir.display().to_string()],
                false,
            )
            .expect("parse exportdir conf");
            match action {
                CliAction::Run(cfg) => assert_eq!(cfg.export_dir, Some(export_path.clone())),
                _ => panic!("expected CliAction::Run"),
            }

            let cli_export = dir.join("cli-exports");
            let action = parse_args_from(
                vec![
                    "--datadir".to_string(),
                    dir.display().to_string(),
                    "--export-dir".to_string(),
                    cli_export.display().to_string(),
                ],
                false,
            )
            .expect("parse --export-dir");
            match action {
                CliAction::Run(cfg) => assert_eq!(cfg.export_dir, Some(cli_export)),
                _ => panic!("expected CliAction::Run"),
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_header_forged_intermediate_hash_recovers_via_purge_and_honest_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-h2-compact-recover-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let mk_pow = |prev: Hash256, time: u32, nonce: u8| BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: prev,
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time,
            bits: 0x200f_0f0f,
            nonce: [nonce; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let h0 = mk_pow([0u8; 32], 1_700_000_000, 0);
        let hash0 = h0.hash();
        let h1 = mk_pow(hash0, 1_700_000_120, 1);
        let hash1 = h1.hash();
        let h2 = mk_pow(hash1, 1_700_000_240, 2);
        let hash2 = h2.hash();
        let h3 = mk_pow(hash2, 1_700_000_360, 3);
        let hash3 = h3.hash();
        let h4 = mk_pow(hash3, 1_700_000_480, 4);
        let hash4 = h4.hash();

        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 4,
                hash: hash4,
            },
        ];

        let mut seed = WriteBatch::new();
        chainstate
            .insert_compact_headers_batch(
                &[CompactBlockHeader::from_header(h0.clone())],
                &params.consensus,
                &mut seed,
            )
            .expect("seed genesis");
        chainstate.commit_batch(seed).expect("commit genesis");

        // Malicious peer forges intermediate height 2 hash while ending at real checkpoint hash4.
        let phantom: Hash256 = [0x66; 32];
        let mut c2_forged = CompactBlockHeader::from_header(h2.clone());
        c2_forged.hash_block = phantom;
        let mut h3_relinked = h3.clone();
        h3_relinked.prev_block = phantom;
        let c3_forged = CompactBlockHeader {
            header: h3_relinked,
            hash_block: hash3,
        };
        let attacker_batch = vec![
            CompactBlockHeader::from_header(h1.clone()),
            c2_forged,
            c3_forged,
            CompactBlockHeader::from_header(h4.clone()),
        ];

        let mut dl = HeaderDownloadState::new(&chainstate, &params).expect("dl");
        let validated = chainstate
            .validate_compact_headers_batch(&attacker_batch, &params.consensus, &mut dl.pending)
            .expect("validate forged");
        let ready = dl
            .stage_compact_batch(attacker_batch, &validated, &params.consensus)
            .expect("stage")
            .expect("anchored");
        let metrics = HeaderMetrics::default();
        commit_headers_batch(&chainstate, &params, &ready, 1, &metrics).expect("commit forged");
        // A claimed checkpoint on a network without a segment commitment
        // cannot authorize the transparent script shortcut, even for its prefix.
        assert!(!chainstate
            .is_checkpoint_ancestor(&hash1, 1, &params.consensus)
            .unwrap());
        assert!(!chainstate
            .is_checkpoint_ancestor(&hash4, 4, &params.consensus)
            .unwrap());

        let mut bb = WriteBatch::new();
        bb.put(
            fluxd_storage::Column::Meta,
            b"best_block".to_vec(),
            hash1.to_vec(),
        );
        chainstate.commit_batch(bb).expect("set best block");

        // 1. Even BEFORE purging (after a simple rewind), an honest compact batch MUST overwrite
        //    conflicting blockless compact entries and repair height 2 -> hash2.
        chainstate.set_best_header(&hash1).expect("rewind");
        let honest_batch = vec![
            CompactBlockHeader::from_header(h2.clone()),
            CompactBlockHeader::from_header(h3.clone()),
            CompactBlockHeader::from_header(h4.clone()),
        ];
        let mut dl_honest = HeaderDownloadState::new(&chainstate, &params).expect("dl honest");
        let honest_val = chainstate
            .validate_compact_headers_batch(
                &honest_batch,
                &params.consensus,
                &mut dl_honest.pending,
            )
            .expect("honest compact batch must overwrite conflicting blockless compact entries");
        assert_eq!(honest_val.len(), 3);
        let mut wb = WriteBatch::new();
        chainstate
            .insert_compact_headers_batch(&honest_batch, &params.consensus, &mut wb)
            .expect("insert honest repair batch");
        chainstate.commit_batch(wb).expect("commit honest repair");
        assert_eq!(
            chainstate.header_ancestor_hash(&hash4, 2).expect("anc"),
            Some(hash2)
        );

        // 2. Also verify stall recovery purges blockless compact entries on a checkpoint-anchored
        //    stall and rewinds best_header back to best_block so fresh peers can redownload.
        let write_lock = Mutex::new(());
        let cursor = Arc::new(Mutex::new(
            init_header_cursor(&chainstate, &params).expect("cursor"),
        ));
        let notify = Notify::new();
        let recovered = recover_stalled_header_tip(
            &chainstate,
            &params,
            &write_lock,
            &cursor,
            &notify,
            hash2,
            3,
        )
        .expect("recover call");
        assert!(
            recovered,
            "stall on blockless compact entry must trigger purge + rewind even when anchored"
        );
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash1)
        );
        assert!(
            chainstate.header_entry(&hash2).expect("entry").is_none(),
            "blockless compact entry at height 2 must be purged"
        );
        assert!(
            chainstate.header_entry(&hash4).expect("entry").is_none(),
            "blockless compact entry at checkpoint height 4 must be purged for clean re-sync"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stall_recovery_does_not_poison_honest_reorg_and_full_headers_reject_failed_parent() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-m1-reorg-safe-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let mk_pow = |prev: Hash256, time: u32, nonce: u8| BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: prev,
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time,
            bits: 0x200f_0f0f,
            nonce: [nonce; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let h0 = mk_pow([0u8; 32], 1_700_000_000, 0);
        let hash0 = h0.hash();
        let h1_a = mk_pow(hash0, 1_700_000_120, 1);
        let hash1_a = h1_a.hash();
        let h1_b = mk_pow(hash0, 1_700_000_130, 2);
        let hash1_b = h1_b.hash();
        let h2_b = mk_pow(hash1_b, 1_700_000_250, 3);
        let hash2_b = h2_b.hash();
        let h3_b = mk_pow(hash2_b, 1_700_000_370, 4);

        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: hash0,
        }];

        let mut b1 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[h0, h1_a], &params.consensus, &mut b1, false)
            .expect("insert A");
        chainstate.commit_batch(b1).expect("commit A");
        let mut bb = WriteBatch::new();
        bb.put(
            fluxd_storage::Column::Meta,
            b"best_block".to_vec(),
            hash1_a.to_vec(),
        );
        chainstate.commit_batch(bb).expect("set best_block A1");

        let mut b2 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h1_b.clone(), h2_b.clone()],
                &params.consensus,
                &mut b2,
                false,
            )
            .expect("insert B");
        chainstate.commit_batch(b2).expect("commit B");

        let write_lock = Mutex::new(());
        let cursor = Arc::new(Mutex::new(
            init_header_cursor(&chainstate, &params).expect("cursor"),
        ));
        let notify = Notify::new();
        let rewound = recover_stalled_header_tip(
            &chainstate,
            &params,
            &write_lock,
            &cursor,
            &notify,
            hash1_b,
            1,
        )
        .expect("recover");
        assert!(rewound);
        // Branch B must NOT be permanently marked STATUS_FAILED; honest redelivery must still succeed.
        assert!(!chainstate
            .header_entry(&hash1_b)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .header_entry(&hash2_b)
            .unwrap()
            .unwrap()
            .is_failed());
        let mut redeliver = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[h1_b, h2_b], &params.consensus, &mut redeliver, false)
            .expect("redelivery of honest branch B must succeed");
        chainstate
            .commit_batch(redeliver)
            .expect("commit redeliver");

        // Separately, once a header IS legitimately marked STATUS_FAILED, full-header validation
        // and insertion must both reject any child extending it.
        let mut fail_wb = WriteBatch::new();
        chainstate
            .mark_header_failed(&mut fail_wb, &hash2_b)
            .expect("mark failed");
        chainstate.commit_batch(fail_wb).expect("commit fail");
        let mut child_wb = WriteBatch::new();
        let child_err = chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&h3_b),
                &params.consensus,
                &mut child_wb,
                false,
            )
            .expect_err("full-header insert must reject child of failed parent");
        assert!(matches!(
            child_err,
            ChainStateError::InvalidHeader("parent header marked invalid")
        ));
        let mut pending = HashMap::new();
        let mut cache = HeaderValidationCache::default();
        let val_err = chainstate
            .validate_headers_batch_with_cache(
                &[h3_b],
                &params.consensus,
                &mut pending,
                false,
                &mut cache,
            )
            .expect_err("full-header validate must reject child of failed parent");
        assert!(matches!(
            val_err,
            ChainStateError::InvalidHeader("parent header marked invalid")
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
