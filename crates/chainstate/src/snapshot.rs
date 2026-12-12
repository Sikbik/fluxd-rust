//! Engine-independent, streaming, checksummed fast-sync state snapshots (`FLUXSNAP` v2, reads v1).
//!
//! Exports a point-in-time consistent view (`KeyValueStore::snapshot()`) of all consensus state
//! needed for immediate tip sync without replaying historical blocks:
//! - Header chain (`HeaderIndex`, `HeightIndex`, `BlockHeader`)
//! - UTXO set (`Utxo`)
//! - Shielded anchors & nullifiers (`AnchorSprout`, `AnchorSapling`, `NullifierSprout`, `NullifierSapling`)
//! - Deterministic FluxNode list (`Fluxnode`, `FluxnodeKey`, `FluxnodeDelegates`)
//! - Consensus metadata (`sprout_tree`, `sapling_tree`, `utxo_stats_v1`, `value_pools_v1`)
//!
//! On import, entries stream into bounded `WriteBatch` commits (constant low RAM even for multi-GB
//! UTXO sets), and `best_header` / `best_block` are written ONLY AFTER the trailing streaming
//! SHA-256d checksum verifies cleanly.

use std::collections::HashMap;
use std::fmt;
use std::io::{BufReader, BufWriter, Read, Write};

use fluxd_consensus::params::{chain_params, ChainParams, Network};
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_primitives::block::BlockHeader;
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch};
use primitive_types::U256;
use sha2::{Digest, Sha256};

use crate::state::{ChainState, ChainStateError};

pub const SNAPSHOT_MAGIC: [u8; 8] = *b"FLUXSNAP";
/// V2 permits per-coin transaction version suffixes. V1 imports remain supported.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 2;
pub const META_SNAPSHOT_IMPORTED_HEIGHT_KEY: &[u8] = b"snapshot_imported_height";
const META_SNAPSHOT_IMPORTED_HASH_KEY: &[u8] = b"snapshot_imported_hash";
pub const META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY: &[u8] = b"snapshot_import_in_progress";

const META_BEST_HEADER_KEY: &[u8] = b"best_header";
const META_BEST_BLOCK_KEY: &[u8] = b"best_block";

const MAX_SNAP_KEY_LEN: usize = 4 * 1024;
const MAX_SNAP_VAL_LEN: usize = 16 * 1024 * 1024;
const IMPORT_BATCH_RECORDS: usize = 10_000;
const IMPORT_BATCH_MAX_BYTES: usize = 32 * 1024 * 1024;
const IO_BUF_CAPACITY: usize = 256 * 1024;

/// Consensus `Column::Meta` keys exported inside section tag 12 (tip keys are written atomically
/// only after the snapshot checksum passes on import).
const SNAPSHOT_META_KEYS: [&[u8]; 4] = [
    b"sprout_tree",
    b"sapling_tree",
    b"utxo_stats_v1",
    b"value_pools_v1",
];

const SNAPSHOT_COLUMNS: [(u8, Column); 11] = [
    (1, Column::HeaderIndex),
    (2, Column::HeightIndex),
    (3, Column::BlockHeader),
    (4, Column::Utxo),
    (5, Column::AnchorSprout),
    (6, Column::AnchorSapling),
    (7, Column::NullifierSprout),
    (8, Column::NullifierSapling),
    (9, Column::Fluxnode),
    (10, Column::FluxnodeKey),
    (11, Column::FluxnodeDelegates),
];

const META_SECTION_TAG: u8 = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotSummary {
    pub migrated_genesis: bool,
    pub network: Network,
    pub height: i32,
    pub block_hash: Hash256,
    pub chainwork: [u8; 32],
    pub total_records: u64,
    pub utxo_records: u64,
    pub fluxnode_records: u64,
    pub header_records: u64,
    pub checksum: Hash256,
    pub file_sha256: Hash256,
}

#[derive(Debug)]
pub enum SnapshotError {
    Io(std::io::Error),
    ChainState(ChainStateError),
    InvalidFormat(String),
    Corrupt(String),
    NetworkMismatch {
        expected: Network,
        found: Network,
    },
    ChecksumMismatch {
        expected: Hash256,
        actual: Hash256,
    },
    CheckpointMismatch {
        height: i32,
        expected: Hash256,
        actual: Option<Hash256>,
    },
    UnauthenticatedSnapshot(String),
    IncompleteImport,
    NonEmptyDatabase,
    NoTipToExport,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SnapshotError::Io(err) => write!(f, "snapshot I/O error: {err}"),
            SnapshotError::ChainState(err) => write!(f, "snapshot chainstate error: {err}"),
            SnapshotError::InvalidFormat(msg) => write!(f, "invalid snapshot format: {msg}"),
            SnapshotError::Corrupt(msg) => write!(f, "corrupt snapshot: {msg}"),
            SnapshotError::NetworkMismatch { expected, found } => {
                write!(
                    f,
                    "snapshot network mismatch: expected {expected:?}, found {found:?}"
                )
            }
            SnapshotError::ChecksumMismatch { expected, actual } => {
                write!(
                    f,
                    "snapshot checksum mismatch: expected {}, actual {} (corrupt, truncated, or unverified file; if an import started, remove ONLY `db/` and `blocks/` before retrying)",
                    format_sha256_hex(expected),
                    format_sha256_hex(actual)
                )
            }
            SnapshotError::CheckpointMismatch {
                height,
                expected,
                actual,
            } => {
                let expected_hex = format_display_hash(expected);
                match actual {
                    Some(actual_hash) => write!(
                        f,
                        "snapshot checkpoint mismatch at height {height}: expected {expected_hex}, found {}",
                        format_display_hash(actual_hash)
                    ),
                    None => write!(
                        f,
                        "snapshot checkpoint missing at height {height}: expected {expected_hex}"
                    ),
                }
            }
            SnapshotError::UnauthenticatedSnapshot(msg) => {
                write!(f, "refusing unauthenticated snapshot import: {msg}")
            }
            SnapshotError::IncompleteImport => write!(
                f,
                "previous snapshot import did not complete cleanly (snapshot_import_in_progress marker is still set; delete ONLY the chain database directories `db/` and `blocks/` and re-import — preserve `wallet.dat`, `pq_vault.json`, `ssp_vault.json`, and `flux.conf`)"
            ),
            SnapshotError::NonEmptyDatabase => write!(
                f,
                "cannot import snapshot into non-empty database (use a fresh data directory)"
            ),
            SnapshotError::NoTipToExport => {
                write!(f, "cannot export snapshot: database has no synced tip")
            }
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<std::io::Error> for SnapshotError {
    fn from(err: std::io::Error) -> Self {
        SnapshotError::Io(err)
    }
}

impl From<ChainStateError> for SnapshotError {
    fn from(err: ChainStateError) -> Self {
        SnapshotError::ChainState(err)
    }
}

impl From<StoreError> for SnapshotError {
    fn from(err: StoreError) -> Self {
        SnapshotError::ChainState(ChainStateError::Store(err))
    }
}

fn network_to_u8(network: Network) -> u8 {
    match network {
        Network::Mainnet => 0,
        Network::Testnet => 1,
        Network::Regtest => 2,
    }
}

fn network_from_u8(byte: u8) -> Result<Network, SnapshotError> {
    match byte {
        0 => Ok(Network::Mainnet),
        1 => Ok(Network::Testnet),
        2 => Ok(Network::Regtest),
        other => Err(SnapshotError::InvalidFormat(format!(
            "unknown network id {other}"
        ))),
    }
}

fn column_for_tag(tag: u8) -> Result<Column, SnapshotError> {
    for &(t, col) in &SNAPSHOT_COLUMNS {
        if t == tag {
            return Ok(col);
        }
    }
    if tag == META_SECTION_TAG {
        return Ok(Column::Meta);
    }
    Err(SnapshotError::InvalidFormat(format!(
        "unknown snapshot section tag {tag}"
    )))
}

struct HashingWriter<W: Write> {
    inner: BufWriter<W>,
    hasher: Sha256,
    file_hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            inner: BufWriter::with_capacity(IO_BUF_CAPACITY, writer),
            hasher: Sha256::new(),
            file_hasher: Sha256::new(),
        }
    }

    fn write_hashed(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        self.hasher.update(bytes);
        self.file_hasher.update(bytes);
        self.inner.write_all(bytes)?;
        Ok(())
    }

    fn write_u8(&mut self, v: u8) -> Result<(), SnapshotError> {
        self.write_hashed(&[v])
    }

    fn write_u32(&mut self, v: u32) -> Result<(), SnapshotError> {
        self.write_hashed(&v.to_le_bytes())
    }

    fn write_i32(&mut self, v: i32) -> Result<(), SnapshotError> {
        self.write_hashed(&v.to_le_bytes())
    }

    fn write_u64(&mut self, v: u64) -> Result<(), SnapshotError> {
        self.write_hashed(&v.to_le_bytes())
    }

    fn finalize_and_write_checksum(mut self) -> Result<(Hash256, Hash256), SnapshotError> {
        let first = self.hasher.finalize();
        let second = Sha256::digest(first);
        let mut checksum = [0u8; 32];
        checksum.copy_from_slice(&second);
        self.file_hasher.update(checksum);
        self.inner.write_all(&checksum)?;
        self.inner.flush()?;
        let file_digest = self.file_hasher.finalize();
        let mut file_sha256 = [0u8; 32];
        file_sha256.copy_from_slice(&file_digest);
        Ok((checksum, file_sha256))
    }
}

struct HashingReader<R: Read> {
    inner: BufReader<R>,
    hasher: Sha256,
    file_hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    fn new(reader: R) -> Self {
        Self {
            inner: BufReader::with_capacity(IO_BUF_CAPACITY, reader),
            hasher: Sha256::new(),
            file_hasher: Sha256::new(),
        }
    }

    fn read_hashed(&mut self, buf: &mut [u8]) -> Result<(), SnapshotError> {
        self.inner.read_exact(buf)?;
        self.hasher.update(&*buf);
        self.file_hasher.update(&*buf);
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        let mut b = [0u8; 1];
        self.read_hashed(&mut b)?;
        Ok(b[0])
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        let mut b = [0u8; 4];
        self.read_hashed(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_i32(&mut self) -> Result<i32, SnapshotError> {
        let mut b = [0u8; 4];
        self.read_hashed(&mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        let mut b = [0u8; 8];
        self.read_hashed(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn verify_trailing_checksum(mut self) -> Result<(Hash256, Hash256), SnapshotError> {
        let first = self.hasher.finalize();
        let second = Sha256::digest(first);
        let mut expected = [0u8; 32];
        expected.copy_from_slice(&second);

        let mut actual = [0u8; 32];
        self.inner.read_exact(&mut actual)?;
        self.file_hasher.update(actual);
        if !constant_time_eq_32(&actual, &expected) {
            return Err(SnapshotError::ChecksumMismatch { expected, actual });
        }
        // Reject trailing garbage after the checksum.
        let mut extra = [0u8; 1];
        if self.inner.read(&mut extra)? != 0 {
            return Err(SnapshotError::InvalidFormat(
                "unexpected trailing bytes after snapshot checksum".to_string(),
            ));
        }
        let file_digest = self.file_hasher.finalize();
        let mut file_sha256 = [0u8; 32];
        file_sha256.copy_from_slice(&file_digest);
        Ok((expected, file_sha256))
    }
}

fn format_display_hash(hash: &Hash256) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in hash.iter().rev() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Formats a 32-byte SHA-256 digest in natural forward byte order (matching `sha256sum` and
/// `parse_sha256_hex`).
pub fn format_sha256_hex(hash: &Hash256) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in hash {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn parse_sha256_hex(input: &str) -> Result<Hash256, SnapshotError> {
    let mut hex = input.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SnapshotError::InvalidFormat(
            "invalid expected SHA-256 checksum (expected 64 hex characters)".to_string(),
        ));
    }
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let pair = &hex[idx * 2..idx * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).map_err(|_| {
            SnapshotError::InvalidFormat(
                "invalid expected SHA-256 checksum (non-hex character)".to_string(),
            )
        })?;
    }
    Ok(out)
}

#[inline(never)]
fn constant_time_eq_32(a: &Hash256, b: &Hash256) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

/// Verifies the imported header chain by walking strictly along `prev_hash` (never trusting
/// `entry.skip_hash`) from `tip_hash` down to height 0, then drops any off-chain header entries
/// not on the verified active chain and recomputes every active header's `skip_hash` pointer
/// from the verified active chain:
/// - Every compiled checkpoint at or below `tip_height` must match both `HeightIndex` and the
///   genuine `prev_hash` ancestry chain.
/// - Every header strictly above the latest compiled checkpoint (or all headers when no checkpoint
///   exists at or below `tip_height`) must have a raw `Column::BlockHeader` entry whose decoded
///   hash, `prev_block`, `time`, `bits`, and PON/PoW version match `HeaderIndex` and `HeightIndex`.
/// - Every header along the chain must have contiguous height, non-failed status, valid difficulty
///   bounds, and exact non-overflowing monotonic `chainwork` (rejecting impossible values like
///   `[0xff; 32]`).
/// - All off-chain `HeaderIndex`, `BlockHeader`, and out-of-range `HeightIndex` entries are
///   removed, and every active `HeaderIndex` entry gets its canonical `skip_hash` recomputed from
///   the verified `0..=tip_height` chain.
fn verify_imported_header_chain<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    tip_hash: Hash256,
    tip_height: i32,
    tip_chainwork: [u8; 32],
) -> Result<(), SnapshotError> {
    if tip_chainwork == [0xff; 32] || tip_chainwork == [0u8; 32] {
        return Err(SnapshotError::Corrupt(
            "impossible or overflowing tip chainwork in snapshot".to_string(),
        ));
    }

    let tip_entry = chainstate.header_entry(&tip_hash)?.ok_or_else(|| {
        SnapshotError::InvalidFormat("tip header missing from imported snapshot".to_string())
    })?;
    if tip_entry.height != tip_height || tip_entry.chainwork != tip_chainwork {
        return Err(SnapshotError::InvalidFormat(
            "imported tip metadata does not match header entry".to_string(),
        ));
    }
    if chainstate.height_hash(tip_height)? != Some(tip_hash) {
        return Err(SnapshotError::InvalidFormat(
            "imported height index at tip does not match tip hash".to_string(),
        ));
    }

    let mut checkpoints_by_height: HashMap<i32, Hash256> = HashMap::new();
    for cp in &params.consensus.checkpoints {
        if cp.height > tip_height {
            continue;
        }
        if cp.height < 0 {
            continue;
        }
        if cp.height == tip_height && cp.hash != tip_hash {
            return Err(SnapshotError::CheckpointMismatch {
                height: cp.height,
                expected: cp.hash,
                actual: Some(tip_hash),
            });
        }
        let height_hash = chainstate.height_hash(cp.height)?;
        if height_hash != Some(cp.hash) {
            return Err(SnapshotError::CheckpointMismatch {
                height: cp.height,
                expected: cp.hash,
                actual: height_hash,
            });
        }
        let Some(cp_entry) = chainstate.header_entry(&cp.hash)? else {
            return Err(SnapshotError::CheckpointMismatch {
                height: cp.height,
                expected: cp.hash,
                actual: None,
            });
        };
        if cp_entry.height != cp.height {
            return Err(SnapshotError::CheckpointMismatch {
                height: cp.height,
                expected: cp.hash,
                actual: Some(cp.hash),
            });
        }
        checkpoints_by_height.insert(cp.height, cp.hash);
    }

    let latest_checkpoint_height = checkpoints_by_height.keys().copied().max();
    let pow_limit = U256::from_little_endian(&params.consensus.pow_limit);
    let chain_len = usize::try_from(tip_height)
        .ok()
        .and_then(|h| h.checked_add(1))
        .ok_or_else(|| SnapshotError::InvalidFormat("snapshot tip height overflow".to_string()))?;
    let mut active_hashes: Vec<Hash256> = vec![[0u8; 32]; chain_len];

    let mut current_hash = tip_hash;
    let mut entry = tip_entry;
    let mut expected_height = tip_height;

    loop {
        if entry.height != expected_height {
            return Err(SnapshotError::Corrupt(format!(
                "corrupt header height in snapshot at height {expected_height}: found {}",
                entry.height
            )));
        }
        if entry.is_failed() {
            return Err(SnapshotError::Corrupt(format!(
                "imported snapshot active header marked failed at height {expected_height}"
            )));
        }
        if entry.chainwork == [0xff; 32] {
            return Err(SnapshotError::Corrupt(format!(
                "impossible chainwork [0xff; 32] in snapshot header at height {expected_height}"
            )));
        }

        active_hashes[expected_height as usize] = current_hash;

        if let Some(&cp_hash) = checkpoints_by_height.get(&expected_height) {
            if current_hash != cp_hash {
                return Err(SnapshotError::CheckpointMismatch {
                    height: expected_height,
                    expected: cp_hash,
                    actual: Some(current_hash),
                });
            }
        }

        let pon_active = network_upgrade_active(
            expected_height,
            &params.consensus.upgrades,
            UpgradeIndex::Pon,
        );
        let above_latest_checkpoint =
            latest_checkpoint_height.is_none_or(|cp_h| expected_height > cp_h);

        let indexed_hash = chainstate.height_hash(expected_height)?;
        if let Some(h) = indexed_hash {
            if h != current_hash {
                return Err(SnapshotError::Corrupt(format!(
                    "height index mismatch at height {expected_height}"
                )));
            }
        } else if above_latest_checkpoint {
            return Err(SnapshotError::Corrupt(format!(
                "height index mismatch above checkpoint at height {expected_height}"
            )));
        }

        if above_latest_checkpoint {
            let raw_header = chainstate
                .store()
                .get(Column::BlockHeader, &current_hash)?
                .ok_or_else(|| {
                    SnapshotError::Corrupt(format!(
                        "missing raw block header above checkpoint at height {expected_height}"
                    ))
                })?;
            let decoded = BlockHeader::consensus_decode(&raw_header).map_err(|err| {
                SnapshotError::Corrupt(format!(
                    "invalid raw block header at height {expected_height}: {err}"
                ))
            })?;
            if decoded.hash() != current_hash {
                return Err(SnapshotError::Corrupt(format!(
                    "block header hash mismatch at height {expected_height}"
                )));
            }
            if decoded.prev_block != entry.prev_hash {
                return Err(SnapshotError::Corrupt(format!(
                    "block header prev_block mismatch at height {expected_height}"
                )));
            }
            if decoded.time != entry.time || decoded.bits != entry.bits {
                return Err(SnapshotError::Corrupt(format!(
                    "block header metadata mismatch at height {expected_height}"
                )));
            }
            if decoded.is_pon() != pon_active {
                return Err(SnapshotError::Corrupt(format!(
                    "block header version disagrees with PON activation at height {expected_height}"
                )));
            }
        }

        let step_work = if pon_active {
            U256::from(1u64 << 40)
        } else {
            let target = fluxd_pow::difficulty::compact_to_u256(entry.bits).map_err(|_| {
                SnapshotError::Corrupt(format!(
                    "invalid difficulty bits in snapshot header at height {expected_height}"
                ))
            })?;
            if target.is_zero() || (params.network != Network::Regtest && target > pow_limit) {
                return Err(SnapshotError::Corrupt(format!(
                    "difficulty target out of bounds in snapshot header at height {expected_height}"
                )));
            }
            fluxd_pow::difficulty::block_proof(entry.bits).map_err(|_| {
                SnapshotError::Corrupt(format!(
                    "invalid block proof in snapshot header at height {expected_height}"
                ))
            })?
        };

        if expected_height == 0 {
            if entry.prev_hash != [0u8; 32] {
                return Err(SnapshotError::Corrupt(
                    "genesis header in snapshot has non-zero prev_hash".to_string(),
                ));
            }
            if entry.chainwork_value() != step_work {
                return Err(SnapshotError::Corrupt(
                    "forged genesis chainwork in snapshot".to_string(),
                ));
            }
            break;
        }

        if entry.prev_hash == [0u8; 32] {
            return Err(SnapshotError::Corrupt(format!(
                "non-genesis snapshot header at height {expected_height} has null prev_hash"
            )));
        }

        let prev_hash = entry.prev_hash;
        let prev_height = expected_height - 1;
        let Some(prev_entry) = chainstate.header_entry(&prev_hash)? else {
            if let Some(&cp_hash) = checkpoints_by_height.get(&prev_height) {
                return Err(SnapshotError::CheckpointMismatch {
                    height: prev_height,
                    expected: cp_hash,
                    actual: None,
                });
            }
            return Err(SnapshotError::Corrupt(format!(
                "missing parent header in snapshot at height {prev_height}"
            )));
        };
        if prev_entry.height != prev_height {
            return Err(SnapshotError::Corrupt(format!(
                "non-monotonic parent height in snapshot at height {expected_height}: expected {prev_height}, got {}",
                prev_entry.height
            )));
        }

        let expected_chainwork = prev_entry
            .chainwork_value()
            .checked_add(step_work)
            .ok_or_else(|| {
                SnapshotError::Corrupt(format!(
                    "chainwork overflow in snapshot header at height {expected_height}"
                ))
            })?;
        if entry.chainwork_value() != expected_chainwork {
            return Err(SnapshotError::Corrupt(format!(
                "forged or non-monotonic chainwork in snapshot header at height {expected_height}"
            )));
        }

        current_hash = prev_hash;
        entry = prev_entry;
        expected_height = prev_height;
    }

    // Normalize header tables against the verified active chain:
    // 1. Drop every off-chain or malformed HeaderIndex entry (and any matching BlockHeader).
    // 2. Recompute canonical `skip_hash` pointers for every active header from `active_hashes`.
    // 3. Drop any off-chain BlockHeader entries and any out-of-range HeightIndex entries, and
    //    ensure HeightIndex[0..=tip_height] is complete.
    let snap = chainstate.store().snapshot();
    let mut norm_batch = WriteBatch::new();
    let mut norm_bytes: usize = 0;
    let mut norm_err: Option<SnapshotError> = None;

    let flush_norm = |batch: &mut WriteBatch, bytes: &mut usize| -> Result<(), SnapshotError> {
        if batch.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(batch);
        *bytes = 0;
        chainstate.commit_batch(pending)?;
        Ok(())
    };

    {
        let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
            if norm_err.is_some() {
                return Ok(());
            }
            let Ok(hash): Result<Hash256, _> = k.try_into() else {
                norm_batch.delete(Column::HeaderIndex, k);
                norm_bytes = norm_bytes.saturating_add(k.len());
                if norm_batch.len() >= IMPORT_BATCH_RECORDS || norm_bytes >= IMPORT_BATCH_MAX_BYTES
                {
                    if let Err(err) = flush_norm(&mut norm_batch, &mut norm_bytes) {
                        norm_err = Some(err);
                    }
                }
                return Ok(());
            };
            let decoded = crate::index::decode_header_entry(v);
            let on_active = decoded.as_ref().ok().is_some_and(|ent| {
                usize::try_from(ent.height)
                    .ok()
                    .and_then(|h| active_hashes.get(h))
                    .is_some_and(|exp| *exp == hash)
            });
            if !on_active {
                norm_batch.delete(Column::HeaderIndex, hash);
                norm_batch.delete(Column::BlockHeader, hash);
                norm_bytes = norm_bytes.saturating_add(64);
            } else if let Ok(mut ent) = decoded {
                let expected_skip = if ent.height == 0 {
                    [0u8; 32]
                } else {
                    let skip_h = crate::state::get_skip_height(ent.height);
                    active_hashes[skip_h as usize]
                };
                if ent.skip_hash != expected_skip {
                    ent.skip_hash = expected_skip;
                    let encoded = crate::index::encode_header_entry(&ent);
                    norm_bytes = norm_bytes.saturating_add(32 + encoded.len());
                    norm_batch.put(Column::HeaderIndex, hash, encoded);
                }
            }
            if norm_batch.len() >= IMPORT_BATCH_RECORDS || norm_bytes >= IMPORT_BATCH_MAX_BYTES {
                if let Err(err) = flush_norm(&mut norm_batch, &mut norm_bytes) {
                    norm_err = Some(err);
                }
            }
            Ok(())
        };
        snap.for_each_prefix(Column::HeaderIndex, &[], &mut visitor)?;
        if let Some(err) = norm_err.take() {
            return Err(err);
        }
    }

    {
        let mut visitor = |k: &[u8], _v: &[u8]| -> Result<(), StoreError> {
            if norm_err.is_some() {
                return Ok(());
            }
            let keep = if let Ok(hash) = TryInto::<Hash256>::try_into(k) {
                match snap.get(Column::HeaderIndex, &hash)? {
                    Some(raw_entry) => crate::index::decode_header_entry(&raw_entry)
                        .ok()
                        .and_then(|ent| {
                            usize::try_from(ent.height)
                                .ok()
                                .and_then(|h| active_hashes.get(h))
                                .map(|exp| *exp == hash)
                        })
                        .unwrap_or(false),
                    None => false,
                }
            } else {
                false
            };
            if !keep {
                norm_batch.delete(Column::BlockHeader, k);
                norm_bytes = norm_bytes.saturating_add(k.len());
                if norm_batch.len() >= IMPORT_BATCH_RECORDS || norm_bytes >= IMPORT_BATCH_MAX_BYTES
                {
                    if let Err(err) = flush_norm(&mut norm_batch, &mut norm_bytes) {
                        norm_err = Some(err);
                    }
                }
            }
            Ok(())
        };
        snap.for_each_prefix(Column::BlockHeader, &[], &mut visitor)?;
        if let Some(err) = norm_err.take() {
            return Err(err);
        }
    }

    {
        let mut visitor = |k: &[u8], _v: &[u8]| -> Result<(), StoreError> {
            if norm_err.is_some() {
                return Ok(());
            }
            let in_range = k.len() == 4 && {
                let h = i32::from_le_bytes(k.try_into().expect("i32"));
                (0..=tip_height).contains(&h)
            };
            if !in_range {
                norm_batch.delete(Column::HeightIndex, k);
                norm_bytes = norm_bytes.saturating_add(k.len());
                if norm_batch.len() >= IMPORT_BATCH_RECORDS || norm_bytes >= IMPORT_BATCH_MAX_BYTES
                {
                    if let Err(err) = flush_norm(&mut norm_batch, &mut norm_bytes) {
                        norm_err = Some(err);
                    }
                }
            }
            Ok(())
        };
        snap.for_each_prefix(Column::HeightIndex, &[], &mut visitor)?;
        if let Some(err) = norm_err.take() {
            return Err(err);
        }
    }

    for (idx, active_hash) in active_hashes.iter().enumerate() {
        let h_key = crate::index::height_key(idx as i32);
        if snap.get(Column::HeightIndex, &h_key)?.as_deref() != Some(active_hash.as_slice()) {
            norm_batch.put(Column::HeightIndex, h_key, *active_hash);
            norm_bytes = norm_bytes.saturating_add(36);
            if norm_batch.len() >= IMPORT_BATCH_RECORDS || norm_bytes >= IMPORT_BATCH_MAX_BYTES {
                flush_norm(&mut norm_batch, &mut norm_bytes)?;
            }
        }
    }

    flush_norm(&mut norm_batch, &mut norm_bytes)?;
    Ok(())
}

/// Imports a consensus snapshot into an empty `ChainState`, optionally verifying the full-file
/// streaming SHA-256 checksum in a single pass in constant time before verifying headers or
/// publishing tip pointers.
pub fn import_snapshot_with_checksum<S: KeyValueStore, R: Read>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    reader: R,
    expected_checksum: Option<&str>,
) -> Result<SnapshotSummary, SnapshotError> {
    chainstate.import_snapshot_with_checksum(params, reader, expected_checksum)
}

/// Checks that no previous snapshot import was interrupted mid-flight.
///
/// If a prior `import_snapshot` failed or crashed after beginning store mutations,
/// `META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY` remains set in `Column::Meta` and startup
/// must refuse to open the partially-imported database.
pub fn check_snapshot_import_complete<S: KeyValueStore>(store: &S) -> Result<(), SnapshotError> {
    if store
        .get(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY)?
        .is_some()
    {
        return Err(SnapshotError::IncompleteImport);
    }
    Ok(())
}

impl<S: KeyValueStore> ChainState<S> {
    /// Verifies that no previous snapshot import on this `ChainState`'s backing store was
    /// interrupted before checksum/checkpoint verification completed.
    pub fn check_snapshot_import_complete(&self) -> Result<(), SnapshotError> {
        check_snapshot_import_complete(self.store())
    }

    /// The last height supplied as state and headers, without a local block body.
    /// Older imports only recorded the height. Cross-check the active index in both formats.
    pub fn snapshot_base(&self) -> Result<Option<(i32, Hash256)>, ChainStateError> {
        let height = self
            .store()
            .get(Column::Meta, META_SNAPSHOT_IMPORTED_HEIGHT_KEY)?;
        let recorded = self
            .store()
            .get(Column::Meta, META_SNAPSHOT_IMPORTED_HASH_KEY)?;
        let Some(bytes) = height else {
            if recorded.is_some() {
                return Err(ChainStateError::CorruptIndex("missing snapshot height"));
            }
            return Ok(None);
        };
        let height = i32::from_le_bytes(
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| ChainStateError::CorruptIndex("invalid snapshot height"))?,
        );
        let hash = self
            .height_hash(height)?
            .ok_or(ChainStateError::CorruptIndex(
                "missing snapshot height index",
            ))?;
        if height < 0 || recorded.as_deref().is_some_and(|r| r != hash) {
            return Err(ChainStateError::CorruptIndex("snapshot base hash mismatch"));
        }
        Ok(Some((height, hash)))
    }

    pub(crate) fn validate_snapshot_base(&self) -> Result<Option<Hash256>, ChainStateError> {
        self.check_snapshot_import_complete()
            .map_err(|_| ChainStateError::CorruptIndex("incomplete snapshot import"))?;
        let Some((height, hash)) = self.snapshot_base()? else {
            return Ok(None);
        };
        let entry = self
            .header_entry(&hash)?
            .ok_or(ChainStateError::MissingHeader)?;
        let tip = self.best_block()?.ok_or(ChainStateError::MissingHeader)?;
        let raw = self
            .store()
            .get(Column::BlockHeader, &hash)?
            .ok_or(ChainStateError::MissingHeader)?;
        let header = BlockHeader::consensus_decode(&raw)
            .map_err(|_| ChainStateError::CorruptIndex("invalid snapshot base header"))?;
        if entry.height != height
            || entry.is_failed()
            || !entry.has_header()
            || header.hash() != hash
            || header.prev_block != entry.prev_hash
            || header.bits != entry.bits
            || header.time != entry.time
            || tip.height < height
            || self.header_ancestor_hash(&tip.hash, height)? != Some(hash)
        {
            return Err(ChainStateError::CorruptIndex("invalid snapshot base"));
        }
        if let Some(state) = self
            .assumeutxo_state()
            .map_err(|_| ChainStateError::CorruptIndex("invalid AssumeUTXO state"))?
        {
            if state.snapshot_height != height || state.snapshot_block_hash != hash {
                return Err(ChainStateError::CorruptIndex("AssumeUTXO base mismatch"));
            }
        }
        Ok(Some(hash))
    }

    /// Streams a consistent point-in-time consensus snapshot to `writer`.
    pub fn export_snapshot<W: Write>(
        &self,
        network: Network,
        writer: W,
    ) -> Result<SnapshotSummary, SnapshotError> {
        check_snapshot_import_complete(self.store())?;
        let snap = self.store().snapshot();

        let best_block_bytes = snap
            .get(Column::Meta, META_BEST_BLOCK_KEY)?
            .ok_or(SnapshotError::NoTipToExport)?;
        let tip_hash: Hash256 = best_block_bytes
            .as_slice()
            .try_into()
            .map_err(|_| SnapshotError::InvalidFormat("corrupt best_block hash".to_string()))?;
        let header_bytes = snap
            .get(Column::HeaderIndex, &tip_hash)?
            .ok_or(SnapshotError::NoTipToExport)?;
        let tip_entry = crate::index::decode_header_entry(&header_bytes)
            .map_err(|err| SnapshotError::InvalidFormat(format!("corrupt tip header: {err}")))?;

        let mut hw = HashingWriter::new(writer);
        hw.write_hashed(&SNAPSHOT_MAGIC)?;
        hw.write_u32(SNAPSHOT_FORMAT_VERSION)?;
        hw.write_u8(network_to_u8(network))?;
        hw.write_i32(tip_entry.height)?;
        hw.write_hashed(&tip_hash)?;
        hw.write_hashed(&tip_entry.chainwork)?;
        let section_count = (SNAPSHOT_COLUMNS.len() + 1) as u32;
        hw.write_u32(section_count)?;

        let mut total_records: u64 = 0;
        let mut utxo_records: u64 = 0;
        let mut fluxnode_records: u64 = 0;
        let mut header_records: u64 = 0;

        for &(tag, column) in &SNAPSHOT_COLUMNS {
            hw.write_u8(tag)?;
            let mut write_err: Option<SnapshotError> = None;
            let mut section_count_local: u64 = 0;
            let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
                if write_err.is_some() {
                    return Ok(());
                }
                if k.is_empty() || k.len() > MAX_SNAP_KEY_LEN || v.len() > MAX_SNAP_VAL_LEN {
                    write_err = Some(SnapshotError::InvalidFormat(format!(
                        "record out of bounds in {:?}: key={} val={}",
                        column,
                        k.len(),
                        v.len()
                    )));
                    return Ok(());
                }
                let res = (|| -> Result<(), SnapshotError> {
                    hw.write_u32(k.len() as u32)?;
                    hw.write_u32(v.len() as u32)?;
                    hw.write_hashed(k)?;
                    hw.write_hashed(v)?;
                    Ok(())
                })();
                if let Err(err) = res {
                    write_err = Some(err);
                    return Ok(());
                }
                section_count_local = section_count_local.saturating_add(1);
                Ok(())
            };
            snap.for_each_prefix(column, &[], &mut visitor)?;
            if let Some(err) = write_err {
                return Err(err);
            }
            // End-of-section sentinel (key_len = 0).
            hw.write_u32(0)?;
            total_records = total_records.saturating_add(section_count_local);
            match column {
                Column::Utxo => utxo_records = section_count_local,
                Column::Fluxnode => fluxnode_records = section_count_local,
                Column::HeaderIndex => header_records = section_count_local,
                _ => {}
            }
        }

        // Section 12: consensus Meta entries (excluding best_header / best_block).
        // Materialize canonical empty shielded trees if absent on pre-shielded DBs so every
        // exported snapshot carries all 4 mandatory consensus Meta keys.
        hw.write_u8(META_SECTION_TAG)?;
        for meta_key in SNAPSHOT_META_KEYS {
            let val = match snap.get(Column::Meta, meta_key)? {
                Some(val) => Some(val),
                None if meta_key == b"sprout_tree" => Some(
                    crate::shielded::sprout_tree_to_bytes(&crate::shielded::empty_sprout_tree())
                        .map_err(|err| {
                            SnapshotError::Corrupt(format!(
                                "failed to encode empty sprout tree: {err}"
                            ))
                        })?,
                ),
                None if meta_key == b"sapling_tree" => Some(
                    crate::shielded::sapling_tree_to_bytes(&crate::shielded::empty_sapling_tree())
                        .map_err(|err| {
                            SnapshotError::Corrupt(format!(
                                "failed to encode empty sapling tree: {err}"
                            ))
                        })?,
                ),
                None => None,
            };
            if let Some(val) = val {
                hw.write_u32(meta_key.len() as u32)?;
                hw.write_u32(val.len() as u32)?;
                hw.write_hashed(meta_key)?;
                hw.write_hashed(&val)?;
                total_records = total_records.saturating_add(1);
            }
        }
        hw.write_u32(0)?;

        hw.write_u64(total_records)?;
        let (checksum, file_sha256) = hw.finalize_and_write_checksum()?;

        Ok(SnapshotSummary {
            migrated_genesis: false,
            network,
            height: tip_entry.height,
            block_hash: tip_hash,
            chainwork: tip_entry.chainwork,
            total_records,
            utxo_records,
            fluxnode_records,
            header_records,
            checksum,
            file_sha256,
        })
    }

    /// Streams a consensus snapshot from `reader` into an empty `ChainState`, verifying the
    /// required full-file SHA-256 `expected_checksum`, trailing SHA-256d checksum, and compiled
    /// consensus checkpoints for `expected_network`, and clearing the `IN_PROGRESS` marker +
    /// publishing `best_header` / `best_block` ONLY AFTER all checks succeed.
    pub fn import_snapshot<R: Read>(
        &self,
        expected_network: Network,
        reader: R,
        expected_checksum: &str,
    ) -> Result<SnapshotSummary, SnapshotError> {
        let params = chain_params(expected_network);
        self.import_snapshot_with_params(&params, reader, expected_checksum)
    }

    /// Streams a consensus snapshot from `reader` into an empty `ChainState`, verifying the
    /// required full-file SHA-256 `expected_checksum` and validating against `params.network`
    /// and `params.consensus.checkpoints`.
    pub fn import_snapshot_with_params<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
        expected_checksum: &str,
    ) -> Result<SnapshotSummary, SnapshotError> {
        self.import_snapshot_with_checksum(params, reader, Some(expected_checksum))
    }

    /// Explicitly imports a snapshot WITHOUT authenticating the full-file SHA-256 checksum
    /// (for regtest or trusted manual operator tooling only). Still verifies trailing integrity
    /// checksum, mandatory consensus sections/meta keys, header chainwork, and compiled
    /// consensus checkpoints.
    pub fn import_snapshot_unverified<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
    ) -> Result<SnapshotSummary, SnapshotError> {
        self.import_snapshot_stream(params, reader, None)
    }

    /// Streams a consensus snapshot from `reader` into an empty `ChainState` in a single pass,
    /// validating against `params.network` and `params.consensus.checkpoints`. Refuses imports
    /// when `expected_checksum` is `None` (`SnapshotError::UnauthenticatedSnapshot`); callers
    /// that explicitly opt into unverified local/regtest imports must call
    /// [`ChainState::import_snapshot_unverified`].
    pub fn import_snapshot_with_checksum<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
        expected_checksum: Option<&str>,
    ) -> Result<SnapshotSummary, SnapshotError> {
        let Some(raw_checksum) = expected_checksum else {
            return Err(SnapshotError::UnauthenticatedSnapshot(
                "pass --expected-checksum <sha256> or a matching --assumeutxo-checkpoint (or --allow-unverified-snapshot for trusted local/regtest tooling)"
                    .to_string(),
            ));
        };
        let expected_file_sha256 = parse_sha256_hex(raw_checksum)?;
        self.import_snapshot_stream(params, reader, Some(expected_file_sha256))
    }

    fn import_snapshot_stream<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
        expected_file_sha256: Option<Hash256>,
    ) -> Result<SnapshotSummary, SnapshotError> {
        let summary = self.import_snapshot_staged(params, reader, expected_file_sha256)?;
        let finalize_batch = Self::snapshot_publish_tip_batch(&summary);
        self.commit_batch(finalize_batch)?;
        self.sync()?;
        Ok(summary)
    }

    /// Builds the atomic `WriteBatch` that publishes snapshot tip pointers and clears
    /// `META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY`.
    pub(crate) fn snapshot_publish_tip_batch(summary: &SnapshotSummary) -> WriteBatch {
        let mut finalize_batch = WriteBatch::new();
        finalize_batch.put(Column::Meta, META_BEST_HEADER_KEY, summary.block_hash);
        finalize_batch.put(Column::Meta, META_BEST_BLOCK_KEY, summary.block_hash);
        // Snapshots contain no optional index history, even at a matching tip.
        finalize_batch.delete(Column::Meta, crate::index_readiness::COVERAGE_KEY);
        finalize_batch.put(
            Column::Meta,
            META_SNAPSHOT_IMPORTED_HASH_KEY,
            summary.block_hash,
        );
        finalize_batch.put(
            Column::Meta,
            META_SNAPSHOT_IMPORTED_HEIGHT_KEY,
            summary.height.to_le_bytes().to_vec(),
        );
        finalize_batch.delete(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY);
        finalize_batch
    }

    /// Stages a snapshot import: validates format, checksums, mandatory sections and consensus
    /// metadata keys, and header chainwork/checkpoints, normalizes headers, and commits payload
    /// records while keeping `META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY` set and tip pointers
    /// unpublished so callers (such as AssumeUTXO activation) can atomically commit tip pointers,
    /// auxiliary metadata, and clear `IN_PROGRESS` in one single `WriteBatch`.
    pub(crate) fn import_snapshot_staged<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
        expected_file_sha256: Option<Hash256>,
    ) -> Result<SnapshotSummary, SnapshotError> {
        let expected_network = params.network;
        check_snapshot_import_complete(self.store())?;
        if self.best_block()?.is_some() || self.best_header()?.is_some() {
            return Err(SnapshotError::NonEmptyDatabase);
        }

        let mut hr = HashingReader::new(reader);

        let mut magic = [0u8; 8];
        hr.read_hashed(&mut magic)?;
        if magic != SNAPSHOT_MAGIC {
            return Err(SnapshotError::InvalidFormat(
                "invalid snapshot magic (expected FLUXSNAP)".to_string(),
            ));
        }

        let version = hr.read_u32()?;
        if !(1..=SNAPSHOT_FORMAT_VERSION).contains(&version) {
            return Err(SnapshotError::InvalidFormat(format!(
                "unsupported snapshot format version {version} (expected 1 through {SNAPSHOT_FORMAT_VERSION})"
            )));
        }

        let found_network = network_from_u8(hr.read_u8()?)?;
        if found_network != expected_network {
            return Err(SnapshotError::NetworkMismatch {
                expected: expected_network,
                found: found_network,
            });
        }

        let tip_height = hr.read_i32()?;
        if tip_height < 0 {
            return Err(SnapshotError::InvalidFormat(
                "negative snapshot tip height".to_string(),
            ));
        }
        let mut tip_hash = [0u8; 32];
        hr.read_hashed(&mut tip_hash)?;
        let mut tip_chainwork = [0u8; 32];
        hr.read_hashed(&mut tip_chainwork)?;
        if tip_chainwork == [0xff; 32] || tip_chainwork == [0u8; 32] {
            return Err(SnapshotError::Corrupt(
                "impossible or overflowing tip chainwork in snapshot".to_string(),
            ));
        }

        // Reject an obvious tip-height checkpoint mismatch before mutating the store.
        for cp in &params.consensus.checkpoints {
            if cp.height == tip_height && cp.hash != tip_hash {
                return Err(SnapshotError::CheckpointMismatch {
                    height: cp.height,
                    expected: cp.hash,
                    actual: Some(tip_hash),
                });
            }
        }

        let section_count = hr.read_u32()?;
        if section_count == 0 || section_count > 32 {
            return Err(SnapshotError::InvalidFormat(format!(
                "invalid section count {section_count}"
            )));
        }

        // Persist the IN_PROGRESS marker durably BEFORE starting any snapshot mutations.
        // If the process crashes or checksum/checkpoint verification fails, this marker
        // remains set so `check_snapshot_import_complete` rejects the half-imported store.
        {
            let mut marker_batch = WriteBatch::new();
            marker_batch.put(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY, b"1");
            self.commit_batch(marker_batch)?;
            self.sync()?;
        }

        let mut batch = WriteBatch::new();
        let mut batch_bytes: usize = 0;
        let mut seen_section_mask: u32 = 0;
        let mut seen_meta_mask: u8 = 0;
        let mut total_records: u64 = 0;
        let mut utxo_records: u64 = 0;
        let mut fluxnode_records: u64 = 0;
        let mut header_records: u64 = 0;
        let mut key_buf: Vec<u8> = Vec::new();
        let mut val_buf: Vec<u8> = Vec::new();

        for _ in 0..section_count {
            let tag = hr.read_u8()?;
            let column = column_for_tag(tag)?;
            let tag_bit = 1u32 << tag;
            if (seen_section_mask & tag_bit) != 0 {
                return Err(SnapshotError::Corrupt(format!(
                    "duplicate snapshot section tag {tag} ({column:?})"
                )));
            }
            seen_section_mask |= tag_bit;

            loop {
                let key_len = hr.read_u32()? as usize;
                if key_len == 0 {
                    break;
                }
                if key_len > MAX_SNAP_KEY_LEN {
                    return Err(SnapshotError::InvalidFormat(format!(
                        "snapshot key exceeds limit: {key_len}"
                    )));
                }
                let val_len = hr.read_u32()? as usize;
                if val_len > MAX_SNAP_VAL_LEN {
                    return Err(SnapshotError::InvalidFormat(format!(
                        "snapshot value exceeds limit: {val_len}"
                    )));
                }

                key_buf.resize(key_len, 0);
                hr.read_hashed(&mut key_buf)?;
                val_buf.resize(val_len, 0);
                hr.read_hashed(&mut val_buf)?;

                if column == Column::Utxo {
                    let canonical =
                        crate::utxo::UtxoEntry::consensus_bytes(&val_buf).map_err(|e| {
                            SnapshotError::Corrupt(format!("invalid snapshot coin: {e}"))
                        })?;
                    if key_len != crate::utxo::OUTPOINT_KEY_LEN
                        || (version == 1 && canonical.len() != val_len)
                    {
                        return Err(SnapshotError::Corrupt(
                            "invalid outpoint or v1 coin encoding".into(),
                        ));
                    }
                }

                // Strict allowlist for section 12 (Column::Meta): reject any key outside
                // SNAPSHOT_META_KEYS and reject duplicate keys so snapshots cannot inject
                // tip pointers, import markers, flatfile cursors, or ambiguous metadata.
                if column == Column::Meta {
                    let Some(meta_idx) = SNAPSHOT_META_KEYS
                        .iter()
                        .position(|allowed| *allowed == key_buf.as_slice())
                    else {
                        return Err(SnapshotError::InvalidFormat(
                            "unexpected metadata key inside Meta section".to_string(),
                        ));
                    };
                    let meta_bit = 1u8 << meta_idx;
                    if (seen_meta_mask & meta_bit) != 0 {
                        return Err(SnapshotError::Corrupt(format!(
                            "duplicate snapshot metadata key '{}'",
                            String::from_utf8_lossy(SNAPSHOT_META_KEYS[meta_idx])
                        )));
                    }
                    seen_meta_mask |= meta_bit;
                }

                batch.put(column, key_buf.as_slice(), val_buf.as_slice());
                batch_bytes = batch_bytes.saturating_add(key_len).saturating_add(val_len);
                total_records = total_records.saturating_add(1);
                match column {
                    Column::Utxo => utxo_records = utxo_records.saturating_add(1),
                    Column::Fluxnode => fluxnode_records = fluxnode_records.saturating_add(1),
                    Column::HeaderIndex => header_records = header_records.saturating_add(1),
                    _ => {}
                }

                if batch.len() >= IMPORT_BATCH_RECORDS || batch_bytes >= IMPORT_BATCH_MAX_BYTES {
                    self.commit_batch(batch)?;
                    batch = WriteBatch::new();
                    batch_bytes = 0;
                }
            }
        }

        let declared_records = hr.read_u64()?;
        if declared_records != total_records {
            return Err(SnapshotError::InvalidFormat(format!(
                "record count mismatch: header/trailer declared {declared_records}, read {total_records}"
            )));
        }

        // Verify full streaming SHA-256d trailing checksum and optional single-pass full-file
        // SHA-256 BEFORE verifying headers, flushing final tip state, or clearing IN_PROGRESS.
        let (checksum, file_sha256) = hr.verify_trailing_checksum()?;
        if let Some(expected) = expected_file_sha256 {
            if !constant_time_eq_32(&file_sha256, &expected) {
                return Err(SnapshotError::ChecksumMismatch {
                    expected,
                    actual: file_sha256,
                });
            }
        }

        // Verify every mandatory v1 consensus section appeared exactly once before finalizing
        // or clearing IN_PROGRESS.
        for (tag, column) in SNAPSHOT_COLUMNS
            .iter()
            .copied()
            .chain(std::iter::once((META_SECTION_TAG, Column::Meta)))
        {
            if (seen_section_mask & (1u32 << tag)) == 0 {
                return Err(SnapshotError::Corrupt(format!(
                    "missing mandatory snapshot section tag {tag} ({column:?})"
                )));
            }
        }

        // Verify all 4 mandatory consensus Meta keys appeared before finalizing.
        for (idx, meta_key) in SNAPSHOT_META_KEYS.iter().enumerate() {
            if (seen_meta_mask & (1u8 << idx)) == 0 {
                return Err(SnapshotError::Corrupt(format!(
                    "missing mandatory snapshot metadata key '{}'",
                    String::from_utf8_lossy(meta_key)
                )));
            }
        }

        // Commit remaining payload records while keeping tip pointers unpublished and IN_PROGRESS set
        // so we can verify the imported header chain and every consensus checkpoint before finalizing.
        if !batch.is_empty() {
            self.commit_batch(batch)?;
        }

        verify_imported_header_chain(self, params, tip_hash, tip_height, tip_chainwork)?;
        // The supplied checksum still covers the original wire bytes. Normalize
        // the old genesis row while the import is durably marked incomplete.
        let migrated_genesis = self.migrate_genesis_utxo()?;
        if migrated_genesis {
            utxo_records = utxo_records
                .checked_sub(1)
                .ok_or_else(|| SnapshotError::Corrupt("invalid genesis coin count".to_string()))?;
        }

        Ok(SnapshotSummary {
            migrated_genesis,
            network: expected_network,
            height: tip_height,
            block_hash: tip_hash,
            chainwork: tip_chainwork,
            total_records,
            utxo_records,
            fluxnode_records,
            header_records,
            checksum,
            file_sha256,
        })
    }

    /// Reads the header metadata of a snapshot stream without modifying any database state.
    pub fn inspect_snapshot_header<R: Read>(
        reader: R,
    ) -> Result<(Network, i32, Hash256), SnapshotError> {
        let mut hr = HashingReader::new(reader);
        let mut magic = [0u8; 8];
        hr.read_hashed(&mut magic)?;
        if magic != SNAPSHOT_MAGIC {
            return Err(SnapshotError::InvalidFormat(
                "invalid snapshot magic (expected FLUXSNAP)".to_string(),
            ));
        }
        let version = hr.read_u32()?;
        if !(1..=SNAPSHOT_FORMAT_VERSION).contains(&version) {
            return Err(SnapshotError::InvalidFormat(format!(
                "unsupported snapshot format version {version}"
            )));
        }
        let network = network_from_u8(hr.read_u8()?)?;
        let tip_height = hr.read_i32()?;
        let mut tip_hash = [0u8; 32];
        hr.read_hashed(&mut tip_hash)?;
        Ok((network, tip_height, tip_hash))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use fluxd_consensus::params::{chain_params, Checkpoint, Network};
    use fluxd_consensus::rewards::block_subsidy;
    use fluxd_consensus::upgrades::UpgradeIndex;
    use fluxd_fluxnode::storage::{dedupe_key, FluxnodeRecord, FluxnodeStatus};
    use fluxd_primitives::block::{Block, BlockHeader};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::{Column, WriteBatch};

    use super::*;
    use crate::flatfiles::FlatFileStore;
    use crate::utxo::OutPointKey;
    use crate::validation::ValidationFlags;

    fn make_coinbase(height: i32, value: i64, script_pubkey: Vec<u8>) -> Transaction {
        let mut script_sig = Vec::new();
        if height == 0 {
            script_sig.extend_from_slice(&[0x00, 0x00]);
        } else if (1..=16).contains(&height) {
            script_sig.push(0x50 + height as u8);
            script_sig.push(0x00);
        } else {
            let bytes = height.to_le_bytes();
            let len = bytes
                .iter()
                .rposition(|&b| b != 0)
                .map(|i| i + 1)
                .unwrap_or(1);
            script_sig.push(len as u8);
            script_sig.extend_from_slice(&bytes[..len]);
            script_sig.push(0x00);
        }
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig,
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value,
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
        }
    }

    fn setup_chain_with_blocks() -> (
        ChainState<MemoryStore>,
        fluxd_consensus::params::ChainParams,
        Block,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks");
        let undo = FlatFileStore::new(dir.path().join("undo"), 1024 * 1024).expect("undo");
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        // Keep blocks simple pre-Overwinter/pre-PON for unit test.
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100_000;

        let cb0 = make_coinbase(0, block_subsidy(0, &params.consensus), vec![0x51]);
        let txid0 = cb0.txid().expect("txid0");
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: txid0,
                final_sapling_root: [0u8; 32],
                time: params.consensus.genesis_time as u32,
                bits: 0x207f_ffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb0],
        };
        let hash0 = genesis.header.hash();
        let bytes0 = genesis.consensus_encode().expect("enc0");
        params.consensus.hash_genesis_block = hash0;

        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };

        let mut b0 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut b0,
                false,
            )
            .expect("hdr0");
        chainstate.commit_batch(b0).expect("commit hdr0");
        let cb = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&bytes0),
                None,
            )
            .expect("connect0");
        chainstate.commit_batch(cb).expect("commit0");

        // Connect block 1.
        let cb1 = make_coinbase(1, block_subsidy(1, &params.consensus), vec![0x52]);
        let txid1 = cb1.txid().expect("txid1");
        let time1 = genesis.header.time + 150;
        let bits1 = chainstate
            .next_work_required_bits(&hash0, 1, time1 as i64, &params.consensus)
            .expect("bits1");
        let block1 = Block {
            header: BlockHeader {
                version: 4,
                prev_block: hash0,
                merkle_root: txid1,
                final_sapling_root: [0u8; 32],
                time: time1,
                bits: bits1,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb1],
        };
        let bytes1 = block1.consensus_encode().expect("enc1");
        let mut b1 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&block1.header),
                &params.consensus,
                &mut b1,
                false,
            )
            .expect("hdr1");
        chainstate.commit_batch(b1).expect("commit hdr1");
        let cb = chainstate
            .connect_block(
                &block1,
                1,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&bytes1),
                None,
            )
            .expect("connect1");
        chainstate.commit_batch(cb).expect("commit1");

        // Seed a deterministic FluxNode record + key to verify FluxNode snapshot parity.
        let collateral = OutPoint {
            hash: [0xaa; 32],
            index: 1,
        };
        let pubkey = vec![0x02; 33];
        let key_id = dedupe_key(&pubkey);
        let rec = FluxnodeRecord {
            collateral: collateral.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 2,
            start_height: 1,
            confirmed_height: 1,
            last_confirmed_height: 1,
            last_paid_height: 0,
            collateral_value: 12_500 * 100_000_000,
            operator_pubkey: key_id,
            collateral_pubkey: Some(key_id),
            p2sh_script: None,
            delegates: None,
            ip: "203.0.113.10:16125".to_string(),
            ip_raw: None,
        };
        let mut fn_batch = WriteBatch::new();
        fn_batch.put(Column::FluxnodeKey, key_id.0, pubkey);
        fn_batch.put(
            Column::Fluxnode,
            OutPointKey::new(&collateral).as_bytes(),
            rec.encode(),
        );
        chainstate.commit_batch(fn_batch).expect("commit fn");

        (chainstate, params, block1, dir)
    }

    #[test]
    fn snapshot_v1_coins_remain_readable_after_upgrade() {
        let (src, params, _, _dir) = setup_chain_with_blocks();
        let mut batch = WriteBatch::new();
        for (key, value) in src.store().scan_prefix(Column::Utxo, &[]).unwrap() {
            let v1 = crate::utxo::UtxoEntry::consensus_bytes(&value).unwrap();
            batch.put(Column::Utxo, key, v1);
        }
        src.commit_batch(batch).unwrap();
        let mut bytes = Vec::new();
        src.export_snapshot(Network::Regtest, &mut bytes).unwrap();
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        let end = bytes.len() - 32;
        let digest = Sha256::digest(Sha256::digest(&bytes[..end]));
        bytes[end..].copy_from_slice(&digest);

        let dir = tempfile::tempdir().unwrap();
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 1024 * 1024).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 1024 * 1024).unwrap(),
        );
        let summary = dst
            .import_snapshot_unverified(&params, bytes.as_slice())
            .unwrap();
        assert_eq!(summary.utxo_records, 2);
        assert_eq!(dst.utxo_set_info().unwrap().txouts, 2);
    }

    #[test]
    fn snapshot_roundtrip_preserves_state_and_allows_connecting_next_block() {
        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut buf)
            .expect("export snapshot");
        assert_eq!(exported.height, 1);
        assert_eq!(exported.block_hash, block1.header.hash());
        assert_eq!(exported.utxo_records, 2);
        assert_eq!(exported.fluxnode_records, 1);
        assert_eq!(exported.header_records, 2);

        // Import into a brand new empty ChainState.
        let dst_dir = tempfile::tempdir().expect("dst tempdir");
        let dst_store = Arc::new(MemoryStore::new());
        let dst_blocks =
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).expect("dst blocks");
        let dst_undo =
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).expect("dst undo");
        let dst = ChainState::new(dst_store, dst_blocks, dst_undo);

        // Even a leftover marker for this exact tip cannot authenticate indexes
        // on a database populated by the snapshot.
        use crate::index_readiness::{IndexCoverage, COVERAGE_KEY};
        let marker = src
            .store()
            .get(Column::Meta, COVERAGE_KEY)
            .unwrap()
            .unwrap();
        dst.store()
            .put(Column::Meta, COVERAGE_KEY, &marker)
            .unwrap();
        let imported = dst
            .import_snapshot_with_params(
                &params,
                Cursor::new(&buf),
                &format_sha256_hex(&exported.file_sha256),
            )
            .expect("import snapshot");
        assert_eq!(dst.active_indexes().unwrap(), IndexCoverage::default());
        assert!(dst
            .store()
            .get(Column::Meta, COVERAGE_KEY)
            .unwrap()
            .is_none());
        assert_eq!(imported, exported);
        dst.recover_flatfiles_on_startup()
            .expect("snapshot base has no local block files");
        let mut mismatch = WriteBatch::new();
        mismatch.put(Column::Meta, META_SNAPSHOT_IMPORTED_HASH_KEY, [0xff; 32]);
        dst.commit_batch(mismatch).unwrap();
        assert!(dst.recover_flatfiles_on_startup().is_err());
        let mut legacy = WriteBatch::new();
        legacy.delete(Column::Meta, META_SNAPSHOT_IMPORTED_HASH_KEY);
        dst.commit_batch(legacy).unwrap();
        dst.recover_flatfiles_on_startup()
            .expect("legacy import with height only");
        let mut restore = WriteBatch::new();
        restore.put(
            Column::Meta,
            META_SNAPSHOT_IMPORTED_HASH_KEY,
            imported.block_hash,
        );
        dst.commit_batch(restore).unwrap();
        assert!(check_snapshot_import_complete(dst.store()).is_ok());
        assert!(dst.check_snapshot_import_complete().is_ok());
        assert!(dst
            .store()
            .get(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY)
            .expect("meta read")
            .is_none());

        // Verify tip, UTXO stats, value pools, and FluxNode records match identically.
        assert_eq!(
            dst.best_block().expect("tip").unwrap().hash,
            src.best_block().expect("tip").unwrap().hash
        );
        assert_eq!(
            dst.utxo_stats_or_compute().expect("dst stats"),
            src.utxo_stats_or_compute().expect("src stats")
        );
        assert_eq!(
            dst.value_pools_or_compute().expect("dst pools"),
            src.value_pools_or_compute().expect("src pools")
        );
        assert_eq!(
            dst.fluxnode_records().expect("dst fn"),
            src.fluxnode_records().expect("src fn")
        );

        // Connect block 2 directly on top of the snapshot-imported ChainState!
        let hash1 = block1.header.hash();
        let cb2 = make_coinbase(2, block_subsidy(2, &params.consensus), vec![0x53]);
        let txid2 = cb2.txid().expect("txid2");
        let time2 = block1.header.time + 150;
        let bits2 = dst
            .next_work_required_bits(&hash1, 2, time2 as i64, &params.consensus)
            .expect("bits2");
        let block2 = Block {
            header: BlockHeader {
                version: 4,
                prev_block: hash1,
                merkle_root: txid2,
                final_sapling_root: [0u8; 32],
                time: time2,
                bits: bits2,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb2],
        };
        let bytes2 = block2.consensus_encode().expect("enc2");
        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut b2 = WriteBatch::new();
        dst.insert_headers_batch_with_pow(
            std::slice::from_ref(&block2.header),
            &params.consensus,
            &mut b2,
            false,
        )
        .expect("hdr2");
        dst.commit_batch(b2).expect("commit hdr2");
        let conn2 = dst
            .connect_block(
                &block2,
                2,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&bytes2),
                None,
            )
            .expect("connect2 on imported snapshot");
        dst.commit_batch(conn2).expect("commit2");

        assert_eq!(dst.active_indexes().unwrap(), IndexCoverage::default());
        let tip2 = dst.best_block().expect("tip2").unwrap();
        assert_eq!(tip2.height, 2);
        assert_eq!(tip2.hash, block2.header.hash());
        dst.recover_flatfiles_on_startup()
            .expect("locally appended block");
        let mut damage = WriteBatch::new();
        damage.delete(Column::BlockIndex, tip2.hash);
        dst.commit_batch(damage).unwrap();
        assert!(dst.recover_flatfiles_on_startup().is_err());
    }

    #[test]
    fn snapshot_import_rejects_corrupted_bytes_and_network_mismatch() {
        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut buf)
            .expect("export");
        let sha_hex = format_sha256_hex(&exported.file_sha256);

        // 1. Network mismatch rejected before writing anything or setting IN_PROGRESS.
        let dst_dir = tempfile::tempdir().expect("dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dst
            .import_snapshot(Network::Mainnet, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(err, SnapshotError::NetworkMismatch { .. }));
        assert!(dst.best_block().unwrap().is_none());
        assert!(check_snapshot_import_complete(dst.store()).is_ok());

        // 2. Flip 1 bit in the middle of the snapshot payload -> checksum fails, tip stays unset,
        //    AND IN_PROGRESS marker stays set so startup refuses the partially-mutated store.
        let mut corrupted = buf.clone();
        let mid = corrupted.len() / 2;
        corrupted[mid] ^= 0x01;
        let err = dst
            .import_snapshot_unverified(&params, Cursor::new(&corrupted))
            .unwrap_err();
        assert!(
            matches!(
                err,
                SnapshotError::ChecksumMismatch { .. }
                    | SnapshotError::InvalidFormat(_)
                    | SnapshotError::Corrupt(_)
            ),
            "unexpected error: {err}"
        );
        assert!(
            dst.best_block().unwrap().is_none(),
            "corrupted import must never publish best_block"
        );
        assert!(
            matches!(
                check_snapshot_import_complete(dst.store()),
                Err(SnapshotError::IncompleteImport)
            ),
            "corrupted import must leave IN_PROGRESS marker set"
        );

        // 3. Refusing non-empty database.
        let err = src
            .import_snapshot_with_params(&params, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(err, SnapshotError::NonEmptyDatabase));
    }

    #[test]
    fn snapshot_import_in_progress_marker_detects_interrupted_and_clears_on_success() {
        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut buf)
            .expect("export");
        let sha_hex = format_sha256_hex(&exported.file_sha256);

        // 1. Interrupted / truncated stream mid-import leaves IN_PROGRESS set and blocks reuse.
        let truncated_dir = tempfile::tempdir().expect("truncated dst");
        let truncated_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(truncated_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(truncated_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let truncated = &buf[..buf.len() / 2];
        let err = truncated_dst
            .import_snapshot_unverified(&params, Cursor::new(truncated))
            .unwrap_err();
        assert!(matches!(err, SnapshotError::Io(_)), "unexpected err: {err}");
        assert!(truncated_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(truncated_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));
        // Attempting another import on the dirty store must also fail with IncompleteImport.
        let reuse_err = truncated_dst
            .import_snapshot_with_params(&params, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(reuse_err, SnapshotError::IncompleteImport));

        // 2. Corrupted trailing checksum leaves IN_PROGRESS set and tip unpublished.
        let bad_cksum_dir = tempfile::tempdir().expect("bad checksum dst");
        let bad_cksum_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(bad_cksum_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(bad_cksum_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let mut bad_cksum = buf.clone();
        *bad_cksum.last_mut().expect("checksum byte") ^= 0x80;
        let err = bad_cksum_dst
            .import_snapshot_unverified(&params, Cursor::new(&bad_cksum))
            .unwrap_err();
        assert!(matches!(err, SnapshotError::ChecksumMismatch { .. }));
        assert!(bad_cksum_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(bad_cksum_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));

        // 3. Valid snapshot import clears IN_PROGRESS and passes check_snapshot_import_complete.
        let ok_dir = tempfile::tempdir().expect("ok dst");
        let ok_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(ok_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(ok_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        ok_dst
            .import_snapshot_with_params(&params, Cursor::new(&buf), &sha_hex)
            .expect("valid snapshot import");
        assert!(check_snapshot_import_complete(ok_dst.store()).is_ok());
        assert!(ok_dst.check_snapshot_import_complete().is_ok());
        assert!(ok_dst
            .store()
            .get(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY)
            .expect("meta read")
            .is_none());
    }

    #[test]
    fn snapshot_import_verifies_consensus_checkpoints() {
        let (src, base_params, block1, _src_dir) = setup_chain_with_blocks();
        let genesis_hash = base_params.consensus.hash_genesis_block;
        let tip_hash = block1.header.hash();

        let mut buf = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut buf)
            .expect("export");
        let sha_hex = format_sha256_hex(&exported.file_sha256);

        // 1. Matching checkpoints at height 0, tip height 1, and a future checkpoint at height 100 pass.
        let mut matching_params = base_params.clone();
        matching_params.consensus.checkpoints = vec![
            Checkpoint {
                height: 0,
                hash: genesis_hash,
            },
            Checkpoint {
                height: 1,
                hash: tip_hash,
            },
            Checkpoint {
                height: 100,
                hash: [0xee; 32],
            },
        ];
        let ok_dir = tempfile::tempdir().expect("ok cp dst");
        let ok_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(ok_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(ok_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        ok_dst
            .import_snapshot_with_params(&matching_params, Cursor::new(&buf), &sha_hex)
            .expect("matching checkpoints succeed");
        assert!(check_snapshot_import_complete(ok_dst.store()).is_ok());

        // 2. Mismatched checkpoint below tip (height 0) is rejected, leaves tip unset & IN_PROGRESS set.
        let mut bad_cp0_params = base_params.clone();
        bad_cp0_params.consensus.checkpoints = vec![Checkpoint {
            height: 0,
            hash: [0x11; 32],
        }];
        let bad0_dir = tempfile::tempdir().expect("bad cp0 dst");
        let bad0_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(bad0_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(bad0_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = bad0_dst
            .import_snapshot_with_params(&bad_cp0_params, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(
            err,
            SnapshotError::CheckpointMismatch {
                height: 0,
                actual: Some(found),
                ..
            } if found == genesis_hash
        ));
        assert!(bad0_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(bad0_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));

        // 3. Mismatched checkpoint at tip height (height 1) is rejected before publishing tip.
        let mut bad_cp1_params = base_params.clone();
        bad_cp1_params.consensus.checkpoints = vec![Checkpoint {
            height: 1,
            hash: [0x22; 32],
        }];
        let bad1_dir = tempfile::tempdir().expect("bad cp1 dst");
        let bad1_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(bad1_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(bad1_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = bad1_dst
            .import_snapshot_with_params(&bad_cp1_params, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(
            err,
            SnapshotError::CheckpointMismatch {
                height: 1,
                actual: Some(found),
                ..
            } if found == tip_hash
        ));
        assert!(bad1_dst.best_block().unwrap().is_none());

        // 4. Default `import_snapshot(Network::Regtest, ...)` enforces compiled Regtest genesis checkpoint.
        let default_dir = tempfile::tempdir().expect("default regtest dst");
        let default_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(default_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(default_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = default_dst
            .import_snapshot(Network::Regtest, Cursor::new(&buf), &sha_hex)
            .unwrap_err();
        assert!(matches!(
            err,
            SnapshotError::CheckpointMismatch { height: 0, .. }
        ));
        assert!(default_dst.best_block().unwrap().is_none());
    }

    #[test]
    fn snapshot_incomplete_import_message_preserves_wallet_and_rejects_missing_or_duplicate_sections(
    ) {
        // 1. Recovery guidance must ONLY instruct removing chain DB dirs (`db/` and `blocks/`)
        //    and explicitly preserve wallet/vault/config files.
        let msg = SnapshotError::IncompleteImport.to_string();
        assert!(msg.contains("db/"), "missing db/ guidance: {msg}");
        assert!(msg.contains("blocks/"), "missing blocks/ guidance: {msg}");
        assert!(
            msg.contains("wallet.dat"),
            "missing wallet.dat preservation warning: {msg}"
        );
        assert!(
            msg.contains("pq_vault.json"),
            "missing pq_vault.json preservation warning: {msg}"
        );
        assert!(
            msg.contains("ssp_vault.json"),
            "missing ssp_vault.json preservation warning: {msg}"
        );
        assert!(
            msg.contains("flux.conf"),
            "missing flux.conf preservation warning: {msg}"
        );
        assert!(
            !msg.contains("wipe the data directory"),
            "must never instruct wiping the entire data directory: {msg}"
        );

        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();

        let build_snapshot_with_tags = |tags: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            let mut hw = HashingWriter::new(&mut out);
            hw.write_hashed(&SNAPSHOT_MAGIC).unwrap();
            hw.write_u32(SNAPSHOT_FORMAT_VERSION).unwrap();
            hw.write_u8(network_to_u8(Network::Regtest)).unwrap();
            hw.write_i32(tip_entry.height).unwrap();
            hw.write_hashed(&tip_hash).unwrap();
            hw.write_hashed(&tip_entry.chainwork).unwrap();
            hw.write_u32(tags.len() as u32).unwrap();
            for &tag in tags {
                hw.write_u8(tag).unwrap();
                hw.write_u32(0).unwrap();
            }
            hw.write_u64(0).unwrap();
            hw.finalize_and_write_checksum().unwrap();
            out
        };

        // 2. Snapshot omitting mandatory Utxo section (tag 4) must fail with SnapshotError::Corrupt
        //    and leave IN_PROGRESS set.
        let missing_utxo_bytes = build_snapshot_with_tags(&[1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12]);
        let missing_dir = tempfile::tempdir().expect("missing section dst");
        let missing_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(missing_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(missing_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = missing_dst
            .import_snapshot_unverified(&params, Cursor::new(&missing_utxo_bytes))
            .unwrap_err();
        match err {
            SnapshotError::Corrupt(detail) => {
                assert!(
                    detail.contains("missing mandatory") && detail.contains("Utxo"),
                    "unexpected corrupt detail: {detail}"
                );
            }
            other => panic!("expected SnapshotError::Corrupt, got {other}"),
        }
        assert!(missing_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(missing_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));

        // 3. Snapshot with duplicate HeaderIndex section (tag 1) must fail with SnapshotError::Corrupt
        //    and leave IN_PROGRESS set.
        let duplicate_hdr_bytes =
            build_snapshot_with_tags(&[1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let dup_dir = tempfile::tempdir().expect("dup section dst");
        let dup_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dup_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dup_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dup_dst
            .import_snapshot_unverified(&params, Cursor::new(&duplicate_hdr_bytes))
            .unwrap_err();
        match err {
            SnapshotError::Corrupt(detail) => {
                assert!(
                    detail.contains("duplicate") && detail.contains("HeaderIndex"),
                    "unexpected corrupt detail: {detail}"
                );
            }
            other => panic!("expected SnapshotError::Corrupt, got {other}"),
        }
        assert!(dup_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(dup_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));
    }

    fn build_custom_snapshot(
        network: Network,
        tip_height: i32,
        tip_hash: Hash256,
        tip_chainwork: [u8; 32],
        sections: &[(u8, Vec<(Vec<u8>, Vec<u8>)>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut hw = HashingWriter::new(&mut out);
        hw.write_hashed(&SNAPSHOT_MAGIC).unwrap();
        hw.write_u32(SNAPSHOT_FORMAT_VERSION).unwrap();
        hw.write_u8(network_to_u8(network)).unwrap();
        hw.write_i32(tip_height).unwrap();
        hw.write_hashed(&tip_hash).unwrap();
        hw.write_hashed(&tip_chainwork).unwrap();
        hw.write_u32(sections.len() as u32).unwrap();
        let mut total_records = 0u64;
        for (tag, entries) in sections {
            hw.write_u8(*tag).unwrap();
            for (k, v) in entries {
                hw.write_u32(k.len() as u32).unwrap();
                hw.write_u32(v.len() as u32).unwrap();
                hw.write_hashed(k).unwrap();
                hw.write_hashed(v).unwrap();
                total_records += 1;
            }
            hw.write_u32(0).unwrap();
        }
        hw.write_u64(total_records).unwrap();
        hw.finalize_and_write_checksum().unwrap();
        out
    }

    fn encode_test_header_entry(entry: &crate::index::HeaderEntry) -> Vec<u8> {
        let mut enc = fluxd_primitives::encoding::Encoder::new();
        enc.write_hash_le(&entry.prev_hash);
        enc.write_i32_le(entry.height);
        enc.write_u32_le(entry.time);
        enc.write_u32_le(entry.bits);
        enc.write_bytes(&entry.chainwork);
        enc.write_u8(entry.status);
        enc.write_hash_le(&entry.skip_hash);
        enc.into_inner()
    }

    #[test]
    fn snapshot_import_enforces_strict_meta_key_allowlist() {
        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();

        let mut sections: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| (tag, src.store().scan_prefix(col, &[]).unwrap()))
            .collect();
        sections.push((
            META_SECTION_TAG,
            vec![(b"block_files_last_file".to_vec(), b"999".to_vec())],
        ));

        let bad_meta_snap = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            tip_entry.chainwork,
            &sections,
        );

        let dst_dir = tempfile::tempdir().expect("meta dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dst
            .import_snapshot_unverified(&params, Cursor::new(&bad_meta_snap))
            .unwrap_err();
        assert!(
            matches!(err, SnapshotError::InvalidFormat(ref msg) if msg.contains("unexpected metadata key")),
            "expected InvalidFormat for unknown Meta key, got {err}"
        );
        assert!(dst.best_block().unwrap().is_none());
    }

    #[test]
    fn snapshot_import_rejects_tampered_skip_hash_and_forged_chainwork() {
        let (src, base_params, block1, _src_dir) = setup_chain_with_blocks();
        let genesis_hash = base_params.consensus.hash_genesis_block;
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();

        let valid_meta_rows = || -> Vec<(Vec<u8>, Vec<u8>)> {
            SNAPSHOT_META_KEYS
                .iter()
                .map(|&k| {
                    (
                        k.to_vec(),
                        src.store()
                            .get(Column::Meta, k)
                            .unwrap()
                            .expect("src meta key present"),
                    )
                })
                .collect()
        };

        // 1. Fake `[0xff; 32]` chainwork in snapshot header & HeaderIndex must be rejected.
        let mut fake_work_entry = tip_entry.clone();
        fake_work_entry.chainwork = [0xff; 32];
        let mut sections_ff: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| {
                let mut rows = src.store().scan_prefix(col, &[]).unwrap();
                if col == Column::HeaderIndex {
                    for (k, v) in &mut rows {
                        if k.as_slice() == tip_hash.as_slice() {
                            *v = encode_test_header_entry(&fake_work_entry);
                        }
                    }
                }
                (tag, rows)
            })
            .collect();
        sections_ff.push((META_SECTION_TAG, valid_meta_rows()));

        let snap_ff = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            [0xff; 32],
            &sections_ff,
        );
        let ff_dir = tempfile::tempdir().expect("ff dst");
        let ff_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(ff_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(ff_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = ff_dst
            .import_snapshot_unverified(&base_params, Cursor::new(&snap_ff))
            .unwrap_err();
        assert!(
            matches!(err, SnapshotError::Corrupt(_)),
            "expected Corrupt for [0xff; 32] chainwork, got {err}"
        );
        assert!(ff_dst.best_block().unwrap().is_none());

        // 2. Non-overflowing forged chainwork (real + 1) must also be rejected.
        let forged_work = (tip_entry.chainwork_value() + U256::from(1u64)).to_big_endian();
        let mut forged_entry = tip_entry.clone();
        forged_entry.chainwork = forged_work;
        let mut sections_plus1: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| {
                let mut rows = src.store().scan_prefix(col, &[]).unwrap();
                if col == Column::HeaderIndex {
                    for (k, v) in &mut rows {
                        if k.as_slice() == tip_hash.as_slice() {
                            *v = encode_test_header_entry(&forged_entry);
                        }
                    }
                }
                (tag, rows)
            })
            .collect();
        sections_plus1.push((META_SECTION_TAG, valid_meta_rows()));
        let snap_plus1 = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            forged_work,
            &sections_plus1,
        );
        let p1_dir = tempfile::tempdir().expect("p1 dst");
        let p1_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(p1_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(p1_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = p1_dst
            .import_snapshot_unverified(&base_params, Cursor::new(&snap_plus1))
            .unwrap_err();
        assert!(
            matches!(err, SnapshotError::Corrupt(_)),
            "expected Corrupt for forged chainwork, got {err}"
        );
        assert!(p1_dst.best_block().unwrap().is_none());

        // 3. Tampered `skip_hash` attempting to bypass checkpoint at height 0:
        //    Build a 3-block fake chain (heights 0..=2) with a DIFFERENT genesis `fake_h0`,
        //    keep `HeightIndex[0] = genesis_hash` and `HeaderIndex[genesis_hash]`, and set
        //    `fake_h2.skip_hash = genesis_hash`. Because verification walks `prev_hash` strictly
        //    (never `skip_hash`), it MUST reject this forged chain.
        let bits = 0x207f_ffffu32;
        let step_work = fluxd_pow::difficulty::block_proof(bits).unwrap();
        let fake_h0 = BlockHeader {
            version: 4,
            prev_block: [0u8; 32],
            merkle_root: [0x99; 32],
            final_sapling_root: [0u8; 32],
            time: base_params.consensus.genesis_time + 1,
            bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let fake_hash0 = fake_h0.hash();
        assert_ne!(fake_hash0, genesis_hash);
        let fake_h1 = BlockHeader {
            prev_block: fake_hash0,
            time: fake_h0.time + 150,
            merkle_root: [0x9a; 32],
            ..fake_h0.clone()
        };
        let fake_hash1 = fake_h1.hash();
        let fake_h2 = BlockHeader {
            prev_block: fake_hash1,
            time: fake_h1.time + 150,
            merkle_root: [0x9b; 32],
            ..fake_h0.clone()
        };
        let fake_hash2 = fake_h2.hash();

        let real_genesis_entry = src.header_entry(&genesis_hash).unwrap().unwrap();
        let fake_entry0 = crate::index::HeaderEntry {
            prev_hash: [0u8; 32],
            skip_hash: [0u8; 32],
            height: 0,
            time: fake_h0.time,
            bits,
            chainwork: step_work.to_big_endian(),
            status: crate::index::status_with_header(0),
        };
        let fake_entry1 = crate::index::HeaderEntry {
            prev_hash: fake_hash0,
            skip_hash: fake_hash0,
            height: 1,
            time: fake_h1.time,
            bits,
            chainwork: (step_work + step_work).to_big_endian(),
            status: crate::index::status_with_header(0),
        };
        let fake_entry2 = crate::index::HeaderEntry {
            prev_hash: fake_hash1,
            // Malicious skip_hash pointing directly to the real checkpoint at height 0!
            skip_hash: genesis_hash,
            height: 2,
            time: fake_h2.time,
            bits,
            chainwork: (step_work + step_work + step_work).to_big_endian(),
            status: crate::index::status_with_header(0),
        };

        let header_index_rows = vec![
            (
                genesis_hash.to_vec(),
                encode_test_header_entry(&real_genesis_entry),
            ),
            (fake_hash0.to_vec(), encode_test_header_entry(&fake_entry0)),
            (fake_hash1.to_vec(), encode_test_header_entry(&fake_entry1)),
            (fake_hash2.to_vec(), encode_test_header_entry(&fake_entry2)),
        ];
        let height_index_rows = vec![
            (crate::index::height_key(0).to_vec(), genesis_hash.to_vec()),
            (crate::index::height_key(1).to_vec(), fake_hash1.to_vec()),
            (crate::index::height_key(2).to_vec(), fake_hash2.to_vec()),
        ];
        let block_header_rows = vec![
            (fake_hash0.to_vec(), fake_h0.consensus_encode()),
            (fake_hash1.to_vec(), fake_h1.consensus_encode()),
            (fake_hash2.to_vec(), fake_h2.consensus_encode()),
        ];
        let mut sections_skip: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| match col {
                Column::HeaderIndex => (tag, header_index_rows.clone()),
                Column::HeightIndex => (tag, height_index_rows.clone()),
                Column::BlockHeader => (tag, block_header_rows.clone()),
                _ => (tag, Vec::new()),
            })
            .collect();
        sections_skip.push((META_SECTION_TAG, valid_meta_rows()));

        let snap_skip = build_custom_snapshot(
            Network::Regtest,
            2,
            fake_hash2,
            fake_entry2.chainwork,
            &sections_skip,
        );

        let mut cp_params = base_params.clone();
        cp_params.consensus.checkpoints = vec![Checkpoint {
            height: 0,
            hash: genesis_hash,
        }];
        let skip_dir = tempfile::tempdir().expect("skip dst");
        let skip_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(skip_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(skip_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = skip_dst
            .import_snapshot_unverified(&cp_params, Cursor::new(&snap_skip))
            .unwrap_err();
        assert!(
            matches!(
                err,
                SnapshotError::CheckpointMismatch {
                    height: 0,
                    expected,
                    actual: Some(found),
                } if expected == genesis_hash && found == fake_hash0
            ),
            "expected CheckpointMismatch catching forged prev_hash chain despite skip_hash, got {err}"
        );
        assert!(skip_dst.best_block().unwrap().is_none());

        // 4. Tampered raw BlockHeader bytes above latest compiled checkpoint must be rejected.
        let mut bad_hdr = block1.header.clone();
        bad_hdr.nonce[0] ^= 0x55;
        assert_ne!(bad_hdr.hash(), tip_hash);
        let mut sections_bad_hdr: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| {
                let mut rows = src.store().scan_prefix(col, &[]).unwrap();
                if col == Column::BlockHeader {
                    for (k, v) in &mut rows {
                        if k.as_slice() == tip_hash.as_slice() {
                            *v = bad_hdr.consensus_encode();
                        }
                    }
                }
                (tag, rows)
            })
            .collect();
        sections_bad_hdr.push((META_SECTION_TAG, valid_meta_rows()));
        let snap_bad_hdr = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            tip_entry.chainwork,
            &sections_bad_hdr,
        );
        let bh_dir = tempfile::tempdir().expect("bad hdr dst");
        let bh_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(bh_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(bh_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = bh_dst
            .import_snapshot_unverified(&cp_params, Cursor::new(&snap_bad_hdr))
            .unwrap_err();
        assert!(
            matches!(err, SnapshotError::Corrupt(ref msg) if msg.contains("hash mismatch")),
            "expected Corrupt for mismatched raw BlockHeader hash, got {err}"
        );
        assert!(bh_dst.best_block().unwrap().is_none());
    }

    #[test]
    fn parse_sha256_hex_rejects_sign_characters_and_non_hex() {
        // `+0` previously slipped through `u8::from_str_radix` as `0`.
        let plus_zero_pairs = "+0".repeat(32);
        assert!(matches!(
            parse_sha256_hex(&plus_zero_pairs),
            Err(SnapshotError::InvalidFormat(_))
        ));

        let mut single_plus = "0".repeat(64);
        single_plus.replace_range(0..1, "+");
        assert!(matches!(
            parse_sha256_hex(&single_plus),
            Err(SnapshotError::InvalidFormat(_))
        ));

        let mut mid_plus = "a".repeat(64);
        mid_plus.replace_range(10..11, "+");
        assert!(matches!(
            parse_sha256_hex(&mid_plus),
            Err(SnapshotError::InvalidFormat(_))
        ));

        let mut minus = "f".repeat(64);
        minus.replace_range(0..1, "-");
        assert!(matches!(
            parse_sha256_hex(&minus),
            Err(SnapshotError::InvalidFormat(_))
        ));

        // Valid lowercase and 0x-prefixed uppercase round-trip through format_sha256_hex.
        let mut expected = [0u8; 32];
        for (i, slot) in expected.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let formatted = format_sha256_hex(&expected);
        assert_eq!(formatted.len(), 64);
        assert_eq!(parse_sha256_hex(&formatted).expect("parse lower"), expected);
        assert_eq!(
            parse_sha256_hex(&format!("0x{}", formatted.to_ascii_uppercase()))
                .expect("parse upper"),
            expected
        );
    }

    #[test]
    fn snapshot_import_with_checksum_verifies_sha256_single_pass() {
        struct NonSeekReader<'a>(&'a [u8]);
        impl Read for NonSeekReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(out.len());
                out[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }

        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut buf)
            .expect("export");

        // `summary.file_sha256` must match plain SHA-256 (`sha256sum`) of the entire exported file.
        let digest = Sha256::digest(&buf);
        let mut expected_sha256 = [0u8; 32];
        expected_sha256.copy_from_slice(&digest);
        assert_eq!(exported.file_sha256, expected_sha256);

        let hex_lower = format_sha256_hex(&exported.file_sha256);
        let hex_upper_prefixed = format!("0x{}", hex_lower.to_ascii_uppercase());

        // 1. Malformed expected checksum hex (including `+0`) must fail UP FRONT before any writes.
        let malformed_dir = tempfile::tempdir().expect("malformed sha dst");
        let malformed_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(malformed_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(malformed_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        for bad_hex in ["not-valid-hex", &"+0".repeat(32)] {
            let err = malformed_dst
                .import_snapshot_with_checksum(&params, NonSeekReader(&buf), Some(bad_hex))
                .unwrap_err();
            assert!(matches!(err, SnapshotError::InvalidFormat(_)));
            assert!(check_snapshot_import_complete(malformed_dst.store()).is_ok());
            assert!(malformed_dst
                .store()
                .scan_prefix(Column::HeaderIndex, &[])
                .unwrap()
                .is_empty());
        }

        // 2. Single-pass mismatching expected SHA-256 fails without publishing best_block /
        //    best_header and leaves IN_PROGRESS set so the partial store cannot be opened.
        let wrong_hex = "00".repeat(32);
        let bad_dir = tempfile::tempdir().expect("bad sha dst");
        let bad_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(bad_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(bad_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err =
            import_snapshot_with_checksum(&bad_dst, &params, NonSeekReader(&buf), Some(&wrong_hex))
                .unwrap_err();
        assert!(matches!(
            err,
            SnapshotError::ChecksumMismatch { expected, actual }
                if expected == [0u8; 32] && actual == exported.file_sha256
        ));
        assert!(bad_dst.best_block().unwrap().is_none());
        assert!(bad_dst.best_header().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(bad_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));

        // 3. Matching expected checksum (both `format_sha256_hex` and 0x-prefixed uppercase)
        //    succeeds in a single non-Seek streaming pass.
        let imported = malformed_dst
            .import_snapshot_with_checksum(&params, NonSeekReader(&buf), Some(&hex_lower))
            .expect("matching lowercase checksum succeeds");
        assert_eq!(imported, exported);
        assert!(check_snapshot_import_complete(malformed_dst.store()).is_ok());

        let upper_dir = tempfile::tempdir().expect("upper sha dst");
        let upper_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(upper_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(upper_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let imported_upper = import_snapshot_with_checksum(
            &upper_dst,
            &params,
            Cursor::new(&buf),
            Some(&hex_upper_prefixed),
        )
        .expect("matching 0x uppercase checksum succeeds");
        assert_eq!(imported_upper, exported);
    }

    #[test]
    fn snapshot_import_drops_offchain_headers_and_recomputes_skip_pointers() {
        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();
        let genesis_hash = params.consensus.hash_genesis_block;

        // Build a 3-block active chain (0..=2) so height 2 has a non-trivial skip_hash, then inject:
        // - an off-chain fork header in HeaderIndex + BlockHeader
        // - an out-of-range HeightIndex entry (height 99)
        // - a tampered self-looping skip_hash on height 2 and wrong skip_hash on height 1
        let cb2 = make_coinbase(2, block_subsidy(2, &params.consensus), vec![0x53]);
        let txid2 = cb2.txid().expect("txid2");
        let time2 = block1.header.time + 150;
        let bits2 = src
            .next_work_required_bits(&tip_hash, 2, time2 as i64, &params.consensus)
            .expect("bits2");
        let block2 = Block {
            header: BlockHeader {
                version: 4,
                prev_block: tip_hash,
                merkle_root: txid2,
                final_sapling_root: [0u8; 32],
                time: time2,
                bits: bits2,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb2],
        };
        let bytes2 = block2.consensus_encode().expect("enc2");
        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut hb2 = WriteBatch::new();
        src.insert_headers_batch_with_pow(
            std::slice::from_ref(&block2.header),
            &params.consensus,
            &mut hb2,
            false,
        )
        .expect("hdr2");
        src.commit_batch(hb2).expect("commit hdr2");
        let conn2 = src
            .connect_block(
                &block2,
                2,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&bytes2),
                None,
            )
            .expect("connect2");
        src.commit_batch(conn2).expect("commit2");

        let hash2 = block2.header.hash();
        let entry2 = src.header_entry(&hash2).unwrap().unwrap();

        let offchain_hdr = BlockHeader {
            version: 4,
            prev_block: genesis_hash,
            merkle_root: [0x77; 32],
            final_sapling_root: [0u8; 32],
            time: block1.header.time + 1,
            bits: block1.header.bits,
            nonce: [0x42; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let offchain_hash = offchain_hdr.hash();
        assert_ne!(offchain_hash, tip_hash);
        let offchain_entry = crate::index::HeaderEntry {
            prev_hash: genesis_hash,
            skip_hash: genesis_hash,
            height: 1,
            time: offchain_hdr.time,
            bits: offchain_hdr.bits,
            chainwork: tip_entry.chainwork,
            status: crate::index::status_with_header(0),
        };

        let mut sections: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| {
                let mut rows = src.store().scan_prefix(col, &[]).unwrap();
                match col {
                    Column::HeaderIndex => {
                        // Corrupt skip_hash on height 1 & height 2 to bogus/self-looping values.
                        for (k, v) in &mut rows {
                            if k.as_slice() == tip_hash.as_slice()
                                || k.as_slice() == hash2.as_slice()
                            {
                                let mut entry = crate::index::decode_header_entry(v).unwrap();
                                entry.skip_hash = hash2; // self-loop / ascending pointer!
                                *v = crate::index::encode_header_entry(&entry);
                            }
                        }
                        rows.push((
                            offchain_hash.to_vec(),
                            crate::index::encode_header_entry(&offchain_entry),
                        ));
                    }
                    Column::BlockHeader => {
                        rows.push((offchain_hash.to_vec(), offchain_hdr.consensus_encode()));
                    }
                    Column::HeightIndex => {
                        rows.push((
                            crate::index::height_key(99).to_vec(),
                            offchain_hash.to_vec(),
                        ));
                    }
                    _ => {}
                }
                (tag, rows)
            })
            .collect();
        let meta_rows: Vec<(Vec<u8>, Vec<u8>)> = SNAPSHOT_META_KEYS
            .iter()
            .map(|key| {
                let val = src.store().get(Column::Meta, key).unwrap().expect("meta");
                (key.to_vec(), val)
            })
            .collect();
        sections.push((META_SECTION_TAG, meta_rows));

        let snap = build_custom_snapshot(Network::Regtest, 2, hash2, entry2.chainwork, &sections);
        let snap_sha = format_sha256_hex(&Sha256::digest(&snap).into());

        let dst_dir = tempfile::tempdir().expect("dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        dst.import_snapshot_with_params(&params, Cursor::new(&snap), &snap_sha)
            .expect("import with off-chain cleanup");

        // Off-chain headers and out-of-range HeightIndex entries must be removed.
        assert!(dst.header_entry(&offchain_hash).unwrap().is_none());
        assert!(dst
            .store()
            .get(Column::BlockHeader, &offchain_hash)
            .unwrap()
            .is_none());
        assert!(dst
            .store()
            .get(Column::HeightIndex, &crate::index::height_key(99))
            .unwrap()
            .is_none());
        assert_eq!(
            dst.store()
                .scan_prefix(Column::HeaderIndex, &[])
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            dst.store()
                .scan_prefix(Column::BlockHeader, &[])
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            dst.store()
                .scan_prefix(Column::HeightIndex, &[])
                .unwrap()
                .len(),
            3
        );

        // Canonical skip_hash pointers must be recomputed from the verified active chain.
        let active = [genesis_hash, tip_hash, hash2];
        for (h, hash) in active.iter().enumerate() {
            let entry = dst.header_entry(hash).unwrap().expect("active header");
            let expected_skip = if h == 0 {
                [0u8; 32]
            } else {
                active[crate::state::get_skip_height(h as i32) as usize]
            };
            assert_eq!(
                entry.skip_hash, expected_skip,
                "skip_hash at height {h} must be recomputed from verified active chain"
            );
        }
    }

    #[test]
    fn snapshot_import_requires_checksum_by_default() {
        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        src.export_snapshot(Network::Regtest, &mut buf)
            .expect("export");

        let dst_dir = tempfile::tempdir().expect("dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dst
            .import_snapshot_with_checksum(&params, Cursor::new(&buf), None)
            .expect_err("None checksum must be rejected by default");
        assert!(
            matches!(err, SnapshotError::UnauthenticatedSnapshot(_)),
            "expected UnauthenticatedSnapshot, got {err:?}"
        );
        // Must fail closed before mutating the store or setting IN_PROGRESS.
        assert!(dst.best_block().unwrap().is_none());
        assert!(check_snapshot_import_complete(dst.store()).is_ok());
        assert!(dst
            .store()
            .scan_prefix(Column::HeaderIndex, &[])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn snapshot_import_requires_all_four_consensus_meta_keys_and_rejects_duplicates() {
        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();

        let base_sections: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| (tag, src.store().scan_prefix(col, &[]).unwrap()))
            .collect();
        let all_meta: Vec<(Vec<u8>, Vec<u8>)> = SNAPSHOT_META_KEYS
            .iter()
            .map(|key| {
                (
                    key.to_vec(),
                    src.store().get(Column::Meta, key).unwrap().expect("meta"),
                )
            })
            .collect();

        // 1. Omitting ANY of the 4 required consensus Meta keys must fail with Corrupt.
        for (omit_idx, omitted_key) in SNAPSHOT_META_KEYS.iter().enumerate() {
            let omitted_name = std::str::from_utf8(omitted_key).unwrap();
            let partial_meta: Vec<(Vec<u8>, Vec<u8>)> = all_meta
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != omit_idx)
                .map(|(_, row)| row.clone())
                .collect();
            let mut sections = base_sections.clone();
            sections.push((META_SECTION_TAG, partial_meta));
            let snap = build_custom_snapshot(
                Network::Regtest,
                tip_entry.height,
                tip_hash,
                tip_entry.chainwork,
                &sections,
            );
            let snap_sha = format_sha256_hex(&Sha256::digest(&snap).into());

            let dst_dir = tempfile::tempdir().expect("dst");
            let dst = ChainState::new(
                Arc::new(MemoryStore::new()),
                FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
                FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
            );
            let err = dst
                .import_snapshot_with_params(&params, Cursor::new(&snap), &snap_sha)
                .expect_err("missing consensus meta key must fail");
            assert!(
                matches!(err, SnapshotError::Corrupt(ref msg) if msg.contains(omitted_name)),
                "omitting {omitted_name} must yield Corrupt mentioning key, got {err:?}"
            );
            assert!(dst.best_block().unwrap().is_none());
        }

        // 2. Duplicate consensus Meta key must fail with Corrupt.
        let mut dup_meta = all_meta.clone();
        dup_meta.push(all_meta[0].clone());
        let mut sections = base_sections;
        sections.push((META_SECTION_TAG, dup_meta));
        let snap = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            tip_entry.chainwork,
            &sections,
        );
        let snap_sha = format_sha256_hex(&Sha256::digest(&snap).into());
        let dst_dir = tempfile::tempdir().expect("dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dst
            .import_snapshot_with_params(&params, Cursor::new(&snap), &snap_sha)
            .expect_err("duplicate meta key must fail");
        assert!(
            matches!(err, SnapshotError::Corrupt(ref msg) if msg.contains("duplicate")),
            "expected duplicate Meta Corrupt error, got {err:?}"
        );
    }

    #[test]
    fn snapshot_import_caps_batches_by_serialized_bytes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct BatchCountingStore {
            inner: MemoryStore,
            utxo_batches: AtomicUsize,
        }

        impl KeyValueStore for BatchCountingStore {
            fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
                self.inner.get(column, key)
            }

            fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
                self.inner.put(column, key, value)
            }

            fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
                self.inner.delete(column, key)
            }

            fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
                if batch.iter().any(|op| {
                    matches!(
                        op,
                        fluxd_storage::WriteOp::Put {
                            column: Column::Utxo,
                            ..
                        }
                    )
                }) {
                    self.utxo_batches.fetch_add(1, Ordering::SeqCst);
                }
                self.inner.write_batch(batch)
            }

            fn scan_prefix(
                &self,
                column: Column,
                prefix: &[u8],
            ) -> Result<fluxd_storage::ScanResult, StoreError> {
                self.inner.scan_prefix(column, prefix)
            }

            fn for_each_prefix<'a>(
                &self,
                column: Column,
                prefix: &[u8],
                visitor: &mut fluxd_storage::PrefixVisitor<'a>,
            ) -> Result<(), StoreError> {
                self.inner.for_each_prefix(column, prefix, visitor)
            }

            fn snapshot(&self) -> Box<dyn fluxd_storage::ReadSnapshot> {
                self.inner.snapshot()
            }

            fn sync(&self) -> Result<(), StoreError> {
                self.inner.sync()
            }
        }

        let (src, params, block1, _src_dir) = setup_chain_with_blocks();
        let tip_hash = block1.header.hash();
        let tip_entry = src.header_entry(&tip_hash).unwrap().unwrap();

        // 5 UTXO rows * 8 MiB = 40 MiB total (> IMPORT_BATCH_MAX_BYTES = 32 MiB, while count 5 <<
        // IMPORT_BATCH_RECORDS = 10_000), forcing at least 2 separate UTXO write batches.
        let big_val = crate::utxo::UtxoEntry {
            value: 0,
            height: 1,
            is_coinbase: false,
            tx_version: Some(1),
            script_pubkey: vec![0xab; 8 * 1024 * 1024],
        }
        .encode();
        let mut sections: Vec<(u8, Vec<(Vec<u8>, Vec<u8>)>)> = SNAPSHOT_COLUMNS
            .iter()
            .map(|&(tag, col)| {
                let mut rows = src.store().scan_prefix(col, &[]).unwrap();
                if col == Column::Utxo {
                    for i in 0u8..5 {
                        let mut key = [0u8; 36];
                        key[0] = 0xf0 + i;
                        rows.push((key.to_vec(), big_val.clone()));
                    }
                }
                (tag, rows)
            })
            .collect();
        let meta_rows: Vec<(Vec<u8>, Vec<u8>)> = SNAPSHOT_META_KEYS
            .iter()
            .map(|key| {
                (
                    key.to_vec(),
                    src.store().get(Column::Meta, key).unwrap().expect("meta"),
                )
            })
            .collect();
        sections.push((META_SECTION_TAG, meta_rows));

        let snap = build_custom_snapshot(
            Network::Regtest,
            tip_entry.height,
            tip_hash,
            tip_entry.chainwork,
            &sections,
        );
        let snap_sha = format_sha256_hex(&Sha256::digest(&snap).into());

        let dst_dir = tempfile::tempdir().expect("dst");
        let counting = Arc::new(BatchCountingStore {
            inner: MemoryStore::new(),
            utxo_batches: AtomicUsize::new(0),
        });
        let dst = ChainState::new(
            Arc::clone(&counting),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        dst.import_snapshot_with_params(&params, Cursor::new(&snap), &snap_sha)
            .expect("byte-capped batch import succeeds");
        assert!(
            counting.utxo_batches.load(Ordering::SeqCst) >= 2,
            "expected >= 2 UTXO batches under 32 MiB byte cap, got {}",
            counting.utxo_batches.load(Ordering::SeqCst)
        );
    }
}
