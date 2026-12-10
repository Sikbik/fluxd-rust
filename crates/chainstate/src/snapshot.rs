//! Engine-independent, streaming, checksummed fast-sync state snapshots (`FLUXSNAP` v1).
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

use std::fmt;
use std::io::{BufReader, BufWriter, Read, Write};

use fluxd_consensus::params::{chain_params, ChainParams, Network};
use fluxd_consensus::Hash256;
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch};
use sha2::{Digest, Sha256};

use crate::state::{ChainState, ChainStateError};

pub const SNAPSHOT_MAGIC: [u8; 8] = *b"FLUXSNAP";
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
pub const META_SNAPSHOT_IMPORTED_HEIGHT_KEY: &[u8] = b"snapshot_imported_height";
pub const META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY: &[u8] = b"snapshot_import_in_progress";

const META_BEST_HEADER_KEY: &[u8] = b"best_header";
const META_BEST_BLOCK_KEY: &[u8] = b"best_block";

const MAX_SNAP_KEY_LEN: usize = 4 * 1024;
const MAX_SNAP_VAL_LEN: usize = 16 * 1024 * 1024;
const IMPORT_BATCH_RECORDS: usize = 10_000;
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
    pub network: Network,
    pub height: i32,
    pub block_hash: Hash256,
    pub chainwork: [u8; 32],
    pub total_records: u64,
    pub utxo_records: u64,
    pub fluxnode_records: u64,
    pub header_records: u64,
    pub checksum: Hash256,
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
            SnapshotError::ChecksumMismatch { .. } => {
                write!(f, "snapshot checksum mismatch (corrupt or truncated file)")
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
}

impl<W: Write> HashingWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            inner: BufWriter::with_capacity(IO_BUF_CAPACITY, writer),
            hasher: Sha256::new(),
        }
    }

    fn write_hashed(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        self.hasher.update(bytes);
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

    fn finalize_and_write_checksum(mut self) -> Result<Hash256, SnapshotError> {
        let first = self.hasher.finalize();
        let second = Sha256::digest(first);
        let mut checksum = [0u8; 32];
        checksum.copy_from_slice(&second);
        self.inner.write_all(&checksum)?;
        self.inner.flush()?;
        Ok(checksum)
    }
}

struct HashingReader<R: Read> {
    inner: BufReader<R>,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    fn new(reader: R) -> Self {
        Self {
            inner: BufReader::with_capacity(IO_BUF_CAPACITY, reader),
            hasher: Sha256::new(),
        }
    }

    fn read_hashed(&mut self, buf: &mut [u8]) -> Result<(), SnapshotError> {
        self.inner.read_exact(buf)?;
        self.hasher.update(buf);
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

    fn verify_trailing_checksum(mut self) -> Result<Hash256, SnapshotError> {
        let first = self.hasher.finalize();
        let second = Sha256::digest(first);
        let mut expected = [0u8; 32];
        expected.copy_from_slice(&second);

        let mut actual = [0u8; 32];
        self.inner.read_exact(&mut actual)?;
        if actual != expected {
            return Err(SnapshotError::ChecksumMismatch { expected, actual });
        }
        // Reject trailing garbage after the checksum.
        let mut extra = [0u8; 1];
        if self.inner.read(&mut extra)? != 0 {
            return Err(SnapshotError::InvalidFormat(
                "unexpected trailing bytes after snapshot checksum".to_string(),
            ));
        }
        Ok(expected)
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

fn invert_lowest_one(value: i32) -> i32 {
    value & value.saturating_sub(1)
}

fn get_skip_height(height: i32) -> i32 {
    if height < 2 {
        0
    } else if (height & 1) != 0 {
        invert_lowest_one(invert_lowest_one(height - 1)) + 1
    } else {
        invert_lowest_one(height)
    }
}

/// Walks the imported header ancestry from `start_hash` down to `target_height` with strict
/// height monotonicity validation so cyclic or corrupted snapshot headers cannot hang verification.
fn verified_ancestor_hash<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    start_hash: &Hash256,
    target_height: i32,
) -> Result<Option<Hash256>, SnapshotError> {
    if target_height < 0 {
        return Ok(None);
    }
    let Some(mut entry) = chainstate.header_entry(start_hash)? else {
        return Ok(None);
    };
    let mut current_hash = *start_hash;
    let mut current_height = entry.height;
    if target_height > current_height {
        return Ok(None);
    }
    while current_height > target_height {
        let skip_height = get_skip_height(current_height);
        let (next_hash, expected_height) =
            if entry.skip_hash != [0u8; 32] && skip_height >= target_height {
                (entry.skip_hash, skip_height)
            } else {
                (entry.prev_hash, current_height - 1)
            };
        let Some(next_entry) = chainstate.header_entry(&next_hash)? else {
            return Ok(None);
        };
        if next_entry.height != expected_height {
            return Err(SnapshotError::InvalidFormat(format!(
                "corrupt header ancestry in snapshot at height {current_height}: expected {expected_height}, got {}",
                next_entry.height
            )));
        }
        current_hash = next_hash;
        current_height = next_entry.height;
        entry = next_entry;
    }
    Ok(Some(current_hash))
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
        hw.write_u8(META_SECTION_TAG)?;
        for meta_key in SNAPSHOT_META_KEYS {
            if let Some(val) = snap.get(Column::Meta, meta_key)? {
                hw.write_u32(meta_key.len() as u32)?;
                hw.write_u32(val.len() as u32)?;
                hw.write_hashed(meta_key)?;
                hw.write_hashed(&val)?;
                total_records = total_records.saturating_add(1);
            }
        }
        hw.write_u32(0)?;

        hw.write_u64(total_records)?;
        let checksum = hw.finalize_and_write_checksum()?;

        Ok(SnapshotSummary {
            network,
            height: tip_entry.height,
            block_hash: tip_hash,
            chainwork: tip_entry.chainwork,
            total_records,
            utxo_records,
            fluxnode_records,
            header_records,
            checksum,
        })
    }

    /// Streams a consensus snapshot from `reader` into an empty `ChainState`, committing in
    /// bounded chunks, verifying trailing SHA-256d checksum and compiled consensus checkpoints
    /// for `expected_network`, and clearing the `IN_PROGRESS` marker + publishing `best_header` /
    /// `best_block` ONLY AFTER all checks succeed.
    pub fn import_snapshot<R: Read>(
        &self,
        expected_network: Network,
        reader: R,
    ) -> Result<SnapshotSummary, SnapshotError> {
        let params = chain_params(expected_network);
        self.import_snapshot_with_params(&params, reader)
    }

    /// Streams a consensus snapshot from `reader` into an empty `ChainState`, validating against
    /// `params.network` and `params.consensus.checkpoints`.
    pub fn import_snapshot_with_params<R: Read>(
        &self,
        params: &ChainParams,
        reader: R,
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
        if version != SNAPSHOT_FORMAT_VERSION {
            return Err(SnapshotError::InvalidFormat(format!(
                "unsupported snapshot format version {version} (expected {SNAPSHOT_FORMAT_VERSION})"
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
            self.store().sync()?;
        }

        let mut batch = WriteBatch::new();
        let mut seen_section_mask: u32 = 0;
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

                // Never allow a snapshot Meta section to inject tip pointers or reserved import markers.
                if column == Column::Meta
                    && (key_buf.as_slice() == META_BEST_HEADER_KEY
                        || key_buf.as_slice() == META_BEST_BLOCK_KEY
                        || key_buf.as_slice() == META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY
                        || key_buf.as_slice() == META_SNAPSHOT_IMPORTED_HEIGHT_KEY)
                {
                    return Err(SnapshotError::InvalidFormat(
                        "unexpected reserved metadata key inside Meta section".to_string(),
                    ));
                }

                batch.put(column, key_buf.as_slice(), val_buf.as_slice());
                total_records = total_records.saturating_add(1);
                match column {
                    Column::Utxo => utxo_records = utxo_records.saturating_add(1),
                    Column::Fluxnode => fluxnode_records = fluxnode_records.saturating_add(1),
                    Column::HeaderIndex => header_records = header_records.saturating_add(1),
                    _ => {}
                }

                if batch.len() >= IMPORT_BATCH_RECORDS {
                    self.commit_batch(batch)?;
                    batch = WriteBatch::new();
                }
            }
        }

        let declared_records = hr.read_u64()?;
        if declared_records != total_records {
            return Err(SnapshotError::InvalidFormat(format!(
                "record count mismatch: header/trailer declared {declared_records}, read {total_records}"
            )));
        }

        // Verify full streaming SHA-256d checksum BEFORE flushing final tip state or clearing IN_PROGRESS.
        let checksum = hr.verify_trailing_checksum()?;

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

        // Commit remaining payload records while keeping tip pointers unpublished and IN_PROGRESS set
        // so we can verify the imported tip header and every consensus checkpoint before finalizing.
        if !batch.is_empty() {
            self.commit_batch(batch)?;
        }

        // Verify that the imported tip header exists and matches declared height, chainwork, and HeightIndex.
        let tip_header = self.header_entry(&tip_hash)?.ok_or_else(|| {
            SnapshotError::InvalidFormat("tip header missing from imported snapshot".to_string())
        })?;
        if tip_header.height != tip_height || tip_header.chainwork != tip_chainwork {
            return Err(SnapshotError::InvalidFormat(
                "imported tip metadata does not match header entry".to_string(),
            ));
        }
        if self.height_hash(tip_height)? != Some(tip_hash) {
            return Err(SnapshotError::InvalidFormat(
                "imported height index at tip does not match tip hash".to_string(),
            ));
        }

        // Verify every compiled consensus checkpoint at or below `tip_height` against both the
        // imported HeightIndex/HeaderIndex and `tip_hash`'s verified header ancestry.
        for cp in &params.consensus.checkpoints {
            if cp.height > tip_height {
                continue;
            }
            if cp.height == tip_height && cp.hash != tip_hash {
                return Err(SnapshotError::CheckpointMismatch {
                    height: cp.height,
                    expected: cp.hash,
                    actual: Some(tip_hash),
                });
            }
            let height_hash = self.height_hash(cp.height)?;
            if height_hash != Some(cp.hash) {
                return Err(SnapshotError::CheckpointMismatch {
                    height: cp.height,
                    expected: cp.hash,
                    actual: height_hash,
                });
            }
            let Some(cp_entry) = self.header_entry(&cp.hash)? else {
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
            let ancestor = verified_ancestor_hash(self, &tip_hash, cp.height)?;
            if ancestor != Some(cp.hash) {
                return Err(SnapshotError::CheckpointMismatch {
                    height: cp.height,
                    expected: cp.hash,
                    actual: ancestor,
                });
            }
        }

        // Atomically publish tip pointers + snapshot height marker AND clear IN_PROGRESS ONLY AFTER
        // checksum verification, tip verification, and all consensus checkpoint checks succeeded.
        let mut finalize_batch = WriteBatch::new();
        finalize_batch.put(Column::Meta, META_BEST_HEADER_KEY, tip_hash);
        finalize_batch.put(Column::Meta, META_BEST_BLOCK_KEY, tip_hash);
        finalize_batch.put(
            Column::Meta,
            META_SNAPSHOT_IMPORTED_HEIGHT_KEY,
            tip_height.to_le_bytes().to_vec(),
        );
        finalize_batch.delete(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY);
        self.commit_batch(finalize_batch)?;
        self.store().sync()?;

        Ok(SnapshotSummary {
            network: expected_network,
            height: tip_height,
            block_hash: tip_hash,
            chainwork: tip_chainwork,
            total_records,
            utxo_records,
            fluxnode_records,
            header_records,
            checksum,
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
        if version != SNAPSHOT_FORMAT_VERSION {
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

        let imported = dst
            .import_snapshot_with_params(&params, Cursor::new(&buf))
            .expect("import snapshot");
        assert_eq!(imported, exported);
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

        let tip2 = dst.best_block().expect("tip2").unwrap();
        assert_eq!(tip2.height, 2);
        assert_eq!(tip2.hash, block2.header.hash());
    }

    #[test]
    fn snapshot_import_rejects_corrupted_bytes_and_network_mismatch() {
        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        src.export_snapshot(Network::Regtest, &mut buf)
            .expect("export");

        // 1. Network mismatch rejected before writing anything or setting IN_PROGRESS.
        let dst_dir = tempfile::tempdir().expect("dst");
        let dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let err = dst
            .import_snapshot(Network::Mainnet, Cursor::new(&buf))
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
            .import_snapshot_with_params(&params, Cursor::new(&corrupted))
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
            .import_snapshot_with_params(&params, Cursor::new(&buf))
            .unwrap_err();
        assert!(matches!(err, SnapshotError::NonEmptyDatabase));
    }

    #[test]
    fn snapshot_import_in_progress_marker_detects_interrupted_and_clears_on_success() {
        let (src, params, _block1, _src_dir) = setup_chain_with_blocks();
        let mut buf = Vec::new();
        src.export_snapshot(Network::Regtest, &mut buf)
            .expect("export");

        // 1. Interrupted / truncated stream mid-import leaves IN_PROGRESS set and blocks reuse.
        let truncated_dir = tempfile::tempdir().expect("truncated dst");
        let truncated_dst = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(truncated_dir.path().join("blocks"), 1024 * 1024).unwrap(),
            FlatFileStore::new(truncated_dir.path().join("undo"), 1024 * 1024).unwrap(),
        );
        let truncated = &buf[..buf.len() / 2];
        let err = truncated_dst
            .import_snapshot_with_params(&params, Cursor::new(truncated))
            .unwrap_err();
        assert!(matches!(err, SnapshotError::Io(_)), "unexpected err: {err}");
        assert!(truncated_dst.best_block().unwrap().is_none());
        assert!(matches!(
            check_snapshot_import_complete(truncated_dst.store()),
            Err(SnapshotError::IncompleteImport)
        ));
        // Attempting another import on the dirty store must also fail with IncompleteImport.
        let reuse_err = truncated_dst
            .import_snapshot_with_params(&params, Cursor::new(&buf))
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
            .import_snapshot_with_params(&params, Cursor::new(&bad_cksum))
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
            .import_snapshot_with_params(&params, Cursor::new(&buf))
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
        src.export_snapshot(Network::Regtest, &mut buf)
            .expect("export");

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
            .import_snapshot_with_params(&matching_params, Cursor::new(&buf))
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
            .import_snapshot_with_params(&bad_cp0_params, Cursor::new(&buf))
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
            .import_snapshot_with_params(&bad_cp1_params, Cursor::new(&buf))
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
            .import_snapshot(Network::Regtest, Cursor::new(&buf))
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
            .import_snapshot_with_params(&params, Cursor::new(&missing_utxo_bytes))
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
            .import_snapshot_with_params(&params, Cursor::new(&duplicate_hdr_bytes))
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
}
