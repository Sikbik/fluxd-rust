//! Background-verified AssumeUTXO state activation and trustless historical validation.
//!
//! Enables fast startup from an authenticated `FLUXSNAP` v1 snapshot while an isolated
//! background chainstate replays and validates every block from genesis (`0..=snapshot_height`)
//! with full consensus rules (PoW/PoN, scripts, FluxNode state, and shielded proofs).
//!
//! At activation time, [`compute_state_commitment`] computes a deterministic streaming SHA-256
//! digest over all sorted consensus snapshot columns (`Utxo`, `Fluxnode`, `FluxnodeKey`,
//! `FluxnodeDelegates`, `AnchorSprout`, `AnchorSapling`, `NullifierSprout`, `NullifierSapling`)
//! and canonical consensus metadata keys (`sprout_tree`, `sapling_tree`, `utxo_stats_v1`,
//! `value_pools_v1`), bound to `(height, best_block_hash)` under the V2 domain tag, and persists
//! an [`AssumeUtxoState`] record under `Column::Meta` (`b"assumeutxo_state_v1"`). Because the live
//! node continues advancing past `snapshot_height`, [`BackgroundChainValidator`] compares its
//! freshly validated shadow store's state commitment at `snapshot_height` bit-for-bit against the
//! persisted snapshot commitment:
//! - On an exact match of both block hash and state commitment, status transitions to
//!   [`AssumeUtxoStatus::Verified`].
//! - On a genuine consensus validation failure, block hash divergence, or state commitment
//!   mismatch, status transitions to [`AssumeUtxoStatus::Mismatch`] and triggers fail-closed
//!   operator alerts and shutdown.
//! - On transient storage, flatfile, or lock errors, validation returns
//!   [`AssumeUtxoError::TransientIo`] so the background runner retries with backoff instead of
//!   falsely marking the snapshot mismatched.

use std::fmt;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_consensus::params::{ChainParams, Network};
use fluxd_consensus::Hash256;
use fluxd_log::{log_error, log_info};
use fluxd_primitives::block::Block;
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch};
use sha2::{Digest, Sha256};

use crate::index::ChainIndex;
use crate::snapshot::{
    check_snapshot_import_complete, format_sha256_hex, SnapshotError, SnapshotSummary,
    META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY, SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC,
};
use crate::state::{ChainState, ChainStateError};
use crate::validation::ValidationFlags;

/// Key inside `Column::Meta` storing the persisted [`AssumeUtxoState`] record.
pub const META_ASSUMEUTXO_STATE_KEY: &[u8] = b"assumeutxo_state_v1";

const META_BEST_HEADER_KEY: &[u8] = b"best_header";
const META_BEST_BLOCK_KEY: &[u8] = b"best_block";

const STATE_COMMITMENT_DOMAIN: &[u8] = b"FLUXD-ASSUMEUTXO-STATE-COMMIT-V2";
const STATE_ENCODING_MAGIC: [u8; 4] = *b"AUXO";
const STATE_ENCODING_VERSION: u8 = 1;
const MAX_MISMATCH_REASON_LEN: usize = 4096;
const DEFAULT_PERSIST_INTERVAL: u32 = 100;

/// Fixed prefix size of a `FLUXSNAP` v1 header:
/// magic (8) + version (4) + network (1) + height (4) + block_hash (32) + chainwork (32).
const SNAPSHOT_HEADER_PREFIX_LEN: usize = 8 + 4 + 1 + 4 + 32 + 32;

const COMMITMENT_COLUMNS: [(u8, Column); 8] = [
    (1, Column::Utxo),
    (2, Column::Fluxnode),
    (3, Column::FluxnodeKey),
    (4, Column::FluxnodeDelegates),
    (5, Column::AnchorSprout),
    (6, Column::AnchorSapling),
    (7, Column::NullifierSprout),
    (8, Column::NullifierSapling),
];

const COMMITMENT_META_SECTION_TAG: u8 = 9;
const COMMITMENT_META_KEYS: [&[u8]; 4] = [
    b"sprout_tree",
    b"sapling_tree",
    b"utxo_stats_v1",
    b"value_pools_v1",
];

/// Pinned AssumeUTXO snapshot checkpoint for a specific network and block height.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssumeUtxoCheckpoint {
    pub network: Network,
    pub height: i32,
    pub block_hash: Hash256,
    pub file_sha256: Hash256,
    pub state_commitment: Option<Hash256>,
}

/// Verification lifecycle state for an activated AssumeUTXO snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssumeUtxoStatus {
    /// Snapshot is active at the tip while historical genesis-to-snapshot validation runs.
    ActiveValidating,
    /// Full genesis-to-snapshot validation matched both block hash and state commitment bit-for-bit.
    Verified,
    /// Background validation detected a consensus failure, block hash mismatch, or state divergence.
    Mismatch(String),
}

impl AssumeUtxoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AssumeUtxoStatus::ActiveValidating => "active_validating",
            AssumeUtxoStatus::Verified => "verified",
            AssumeUtxoStatus::Mismatch(_) => "mismatch",
        }
    }

    pub fn is_verified(&self) -> bool {
        matches!(self, AssumeUtxoStatus::Verified)
    }

    pub fn is_validating(&self) -> bool {
        matches!(self, AssumeUtxoStatus::ActiveValidating)
    }

    pub fn is_mismatch(&self) -> bool {
        matches!(self, AssumeUtxoStatus::Mismatch(_))
    }

    pub fn mismatch_reason(&self) -> Option<&str> {
        match self {
            AssumeUtxoStatus::Mismatch(reason) => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// Persistent AssumeUTXO metadata stored under `Column::Meta` (`b"assumeutxo_state_v1"`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssumeUtxoState {
    pub snapshot_height: i32,
    pub snapshot_block_hash: Hash256,
    pub snapshot_file_sha256: Hash256,
    pub snapshot_state_commitment: Hash256,
    pub background_validated_height: i32,
    pub status: AssumeUtxoStatus,
    pub started_at_unix: u64,
    pub verified_at_unix: Option<u64>,
}

impl AssumeUtxoState {
    /// Returns background validation progress in `[0.0, 1.0]`.
    pub fn progress(&self) -> f64 {
        if self.status.is_verified() {
            return 1.0;
        }
        if self.snapshot_height <= 0 {
            return 0.0;
        }
        (f64::from(self.background_validated_height.max(0)) / f64::from(self.snapshot_height))
            .clamp(0.0, 1.0)
    }

    /// Encodes the state into a versioned tagged binary representation.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(140);
        out.extend_from_slice(&STATE_ENCODING_MAGIC);
        out.push(STATE_ENCODING_VERSION);
        out.extend_from_slice(&self.snapshot_height.to_le_bytes());
        out.extend_from_slice(&self.snapshot_block_hash);
        out.extend_from_slice(&self.snapshot_file_sha256);
        out.extend_from_slice(&self.snapshot_state_commitment);
        out.extend_from_slice(&self.background_validated_height.to_le_bytes());
        out.extend_from_slice(&self.started_at_unix.to_le_bytes());
        match self.verified_at_unix {
            Some(ts) => {
                out.push(1);
                out.extend_from_slice(&ts.to_le_bytes());
            }
            None => out.push(0),
        }
        match &self.status {
            AssumeUtxoStatus::ActiveValidating => out.push(0),
            AssumeUtxoStatus::Verified => out.push(1),
            AssumeUtxoStatus::Mismatch(reason) => {
                out.push(2);
                let bytes = reason.as_bytes();
                let clamped = &bytes[..bytes.len().min(MAX_MISMATCH_REASON_LEN)];
                let valid = match std::str::from_utf8(clamped) {
                    Ok(s) => s.as_bytes(),
                    Err(err) => &clamped[..err.valid_up_to()],
                };
                out.extend_from_slice(&(valid.len() as u32).to_le_bytes());
                out.extend_from_slice(valid);
            }
        }
        out
    }

    /// Decodes a state record produced by [`AssumeUtxoState::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, AssumeUtxoError> {
        fn read_exact<'a>(
            buf: &'a [u8],
            pos: &mut usize,
            len: usize,
        ) -> Result<&'a [u8], AssumeUtxoError> {
            let end = pos.checked_add(len).ok_or_else(|| {
                AssumeUtxoError::InvalidState("state buffer overflow".to_string())
            })?;
            if end > buf.len() {
                return Err(AssumeUtxoError::InvalidState(
                    "truncated assumeutxo state record".to_string(),
                ));
            }
            let slice = &buf[*pos..end];
            *pos = end;
            Ok(slice)
        }

        let mut cursor = 0usize;

        let magic = read_exact(bytes, &mut cursor, 4)?;
        if magic != STATE_ENCODING_MAGIC {
            return Err(AssumeUtxoError::InvalidState(
                "invalid assumeutxo state magic".to_string(),
            ));
        }
        let version = read_exact(bytes, &mut cursor, 1)?[0];
        if version != STATE_ENCODING_VERSION {
            return Err(AssumeUtxoError::InvalidState(format!(
                "unsupported assumeutxo state version {version}"
            )));
        }

        let snapshot_height =
            i32::from_le_bytes(read_exact(bytes, &mut cursor, 4)?.try_into().expect("i32"));
        let mut snapshot_block_hash = [0u8; 32];
        snapshot_block_hash.copy_from_slice(read_exact(bytes, &mut cursor, 32)?);
        let mut snapshot_file_sha256 = [0u8; 32];
        snapshot_file_sha256.copy_from_slice(read_exact(bytes, &mut cursor, 32)?);
        let mut snapshot_state_commitment = [0u8; 32];
        snapshot_state_commitment.copy_from_slice(read_exact(bytes, &mut cursor, 32)?);
        let background_validated_height =
            i32::from_le_bytes(read_exact(bytes, &mut cursor, 4)?.try_into().expect("i32"));
        let started_at_unix =
            u64::from_le_bytes(read_exact(bytes, &mut cursor, 8)?.try_into().expect("u64"));

        let verified_flag = read_exact(bytes, &mut cursor, 1)?[0];
        let verified_at_unix = match verified_flag {
            0 => None,
            1 => Some(u64::from_le_bytes(
                read_exact(bytes, &mut cursor, 8)?.try_into().expect("u64"),
            )),
            other => {
                return Err(AssumeUtxoError::InvalidState(format!(
                    "invalid verified_at_unix flag {other}"
                )));
            }
        };

        let status_tag = read_exact(bytes, &mut cursor, 1)?[0];
        let status = match status_tag {
            0 => AssumeUtxoStatus::ActiveValidating,
            1 => AssumeUtxoStatus::Verified,
            2 => {
                let reason_len =
                    u32::from_le_bytes(read_exact(bytes, &mut cursor, 4)?.try_into().expect("u32"))
                        as usize;
                if reason_len > MAX_MISMATCH_REASON_LEN {
                    return Err(AssumeUtxoError::InvalidState(format!(
                        "mismatch reason length {reason_len} exceeds limit"
                    )));
                }
                let reason_bytes = read_exact(bytes, &mut cursor, reason_len)?;
                let reason = String::from_utf8(reason_bytes.to_vec()).map_err(|_| {
                    AssumeUtxoError::InvalidState("invalid UTF-8 in mismatch reason".to_string())
                })?;
                AssumeUtxoStatus::Mismatch(reason)
            }
            other => {
                return Err(AssumeUtxoError::InvalidState(format!(
                    "unknown assumeutxo status tag {other}"
                )));
            }
        };

        if cursor != bytes.len() {
            return Err(AssumeUtxoError::InvalidState(
                "trailing bytes in assumeutxo state record".to_string(),
            ));
        }

        Ok(Self {
            snapshot_height,
            snapshot_block_hash,
            snapshot_file_sha256,
            snapshot_state_commitment,
            background_validated_height,
            status,
            started_at_unix,
            verified_at_unix,
        })
    }
}

/// Outcome of validating a historical block in [`BackgroundChainValidator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackgroundStepOutcome {
    /// Block validated cleanly; more blocks remain before reaching `snapshot_height`.
    Validated { height: i32, target_height: i32 },
    /// Reached `snapshot_height` and confirmed exact block hash and UTXO/FluxNode state match.
    Verified {
        height: i32,
        block_hash: Hash256,
        state_commitment: Hash256,
    },
    /// Detected a consensus failure, block hash divergence, or state commitment mismatch.
    Mismatch(String),
}

#[derive(Debug)]
pub enum AssumeUtxoError {
    Snapshot(SnapshotError),
    ChainState(ChainStateError),
    Store(StoreError),
    InvalidCheckpoint(String),
    UnauthenticatedSnapshot(String),
    CheckpointMismatch(String),
    InvalidState(String),
    AlreadyFinished(AssumeUtxoStatus),
    BlockRejected {
        height: i32,
        non_poisoning: bool,
        message: String,
    },
    /// Retryable storage, flatfile, or lock error that must not be classified as a consensus mismatch.
    TransientIo {
        height: Option<i32>,
        message: String,
    },
}

impl AssumeUtxoError {
    /// Returns `true` when the error represents a transient storage/I/O or lock failure
    /// that should be retried with backoff rather than treated as a permanent snapshot mismatch.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            AssumeUtxoError::TransientIo { .. }
                | AssumeUtxoError::Store(_)
                | AssumeUtxoError::ChainState(
                    ChainStateError::Store(_) | ChainStateError::FlatFile(_)
                )
        )
    }
}

impl fmt::Display for AssumeUtxoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AssumeUtxoError::Snapshot(err) => write!(f, "{err}"),
            AssumeUtxoError::ChainState(err) => write!(f, "chainstate error: {err}"),
            AssumeUtxoError::Store(err) => write!(f, "storage error: {err}"),
            AssumeUtxoError::InvalidCheckpoint(msg) => {
                write!(f, "invalid AssumeUTXO checkpoint: {msg}")
            }
            AssumeUtxoError::UnauthenticatedSnapshot(msg) => {
                write!(f, "refusing unauthenticated AssumeUTXO snapshot: {msg}")
            }
            AssumeUtxoError::CheckpointMismatch(msg) => {
                write!(f, "AssumeUTXO checkpoint mismatch: {msg}")
            }
            AssumeUtxoError::InvalidState(msg) => write!(f, "invalid AssumeUTXO state: {msg}"),
            AssumeUtxoError::AlreadyFinished(status) => {
                write!(
                    f,
                    "AssumeUTXO background validation already finished with status {}",
                    status.as_str()
                )
            }
            AssumeUtxoError::BlockRejected {
                height,
                non_poisoning,
                message,
            } => write!(
                f,
                "background validation rejected block at height {height} (non_poisoning={non_poisoning}): {message}"
            ),
            AssumeUtxoError::TransientIo { height, message } => match height {
                Some(h) => write!(
                    f,
                    "transient storage/I/O error during AssumeUTXO validation at height {h}: {message}"
                ),
                None => write!(
                    f,
                    "transient storage/I/O error during AssumeUTXO validation: {message}"
                ),
            },
        }
    }
}

impl std::error::Error for AssumeUtxoError {}

impl From<SnapshotError> for AssumeUtxoError {
    fn from(err: SnapshotError) -> Self {
        AssumeUtxoError::Snapshot(err)
    }
}

impl From<ChainStateError> for AssumeUtxoError {
    fn from(err: ChainStateError) -> Self {
        AssumeUtxoError::ChainState(err)
    }
}

impl From<StoreError> for AssumeUtxoError {
    fn from(err: StoreError) -> Self {
        AssumeUtxoError::Store(err)
    }
}

/// Formats a 32-byte block hash in reversed display order (matching RPC `getblockhash`).
pub fn format_block_hash_hex(hash: &Hash256) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in hash.iter().rev() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn parse_exact_hex32(input: &str, label: &str, reverse: bool) -> Result<Hash256, AssumeUtxoError> {
    let mut hex = input.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AssumeUtxoError::InvalidCheckpoint(format!(
            "invalid {label} (expected 64 hex characters)"
        )));
    }
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let pair = &hex[idx * 2..idx * 2 + 2];
        *slot = u8::from_str_radix(pair, 16)
            .map_err(|_| AssumeUtxoError::InvalidCheckpoint(format!("invalid hex in {label}")))?;
    }
    if reverse {
        out.reverse();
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

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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

/// Parses an operator checkpoint spec of the form:
/// `<height>:<blockhash>:<file_sha256>[:<state_commitment>]`
///
/// - `height`: non-negative block height.
/// - `blockhash`: 64-char display-order block hash hex (same format as `getblockhash`).
/// - `file_sha256`: 64-char forward-order SHA-256 hex (same format as `sha256sum` / `file_sha256`).
/// - `state_commitment`: optional 64-char forward-order SHA-256 hex from [`compute_state_commitment`].
pub fn parse_checkpoint_spec(
    network: Network,
    spec: &str,
) -> Result<AssumeUtxoCheckpoint, AssumeUtxoError> {
    let trimmed = spec.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(AssumeUtxoError::InvalidCheckpoint(
            "expected format <height>:<blockhash>:<file_sha256>[:<state_commitment>]".to_string(),
        ));
    }

    let height: i32 = parts[0].trim().parse().map_err(|_| {
        AssumeUtxoError::InvalidCheckpoint(format!("invalid checkpoint height '{}'", parts[0]))
    })?;
    if height < 0 {
        return Err(AssumeUtxoError::InvalidCheckpoint(
            "checkpoint height must be non-negative".to_string(),
        ));
    }

    let block_hash = parse_exact_hex32(parts[1], "blockhash", true)?;
    let file_sha256 = parse_exact_hex32(parts[2], "file_sha256", false)?;
    let state_commitment = if let Some(raw_commitment) = parts.get(3) {
        Some(parse_exact_hex32(
            raw_commitment,
            "state_commitment",
            false,
        )?)
    } else {
        None
    };

    Ok(AssumeUtxoCheckpoint {
        network,
        height,
        block_hash,
        file_sha256,
        state_commitment,
    })
}

/// Formats an [`AssumeUtxoCheckpoint`] back into its canonical CLI/config spec string.
pub fn format_checkpoint_spec(cp: &AssumeUtxoCheckpoint) -> String {
    let base = format!(
        "{}:{}:{}",
        cp.height,
        format_block_hash_hex(&cp.block_hash),
        format_sha256_hex(&cp.file_sha256)
    );
    match &cp.state_commitment {
        Some(commitment) => format!("{base}:{}", format_sha256_hex(commitment)),
        None => base,
    }
}

/// Returns compiled-in AssumeUTXO snapshot checkpoints for `network`.
pub fn builtin_checkpoints(_network: Network) -> &'static [AssumeUtxoCheckpoint] {
    &[]
}

/// Looks up a matching checkpoint for `(network, height, block_hash)`, preferring operator-supplied
/// `custom` checkpoints before built-in checkpoints.
pub fn find_checkpoint<'a>(
    network: Network,
    height: i32,
    block_hash: &Hash256,
    custom: &'a [AssumeUtxoCheckpoint],
) -> Option<&'a AssumeUtxoCheckpoint> {
    custom
        .iter()
        .chain(builtin_checkpoints(network).iter())
        .find(|cp| cp.network == network && cp.height == height && cp.block_hash == *block_hash)
}

/// Computes a deterministic streaming SHA-256 V2 state commitment over all sorted consensus
/// snapshot columns (`Utxo`, `Fluxnode`, `FluxnodeKey`, `FluxnodeDelegates`, `AnchorSprout`,
/// `AnchorSapling`, `NullifierSprout`, `NullifierSapling`) and canonical consensus `Column::Meta`
/// keys (`sprout_tree`, `sapling_tree`, `utxo_stats_v1`, `value_pools_v1`), bound to
/// `(height, best_block_hash)`.
///
/// Uses a point-in-time consistent [`ReadSnapshot`](fluxd_storage::ReadSnapshot) and enforces
/// strictly increasing lexicographical key order within each column. Each consensus meta key is
/// hashed with its key length, key bytes, explicit presence flag (`0` missing vs `1` present),
/// and value length + bytes so missing and empty values are unambiguous.
pub fn compute_state_commitment<S: KeyValueStore>(
    store: &S,
    height: i32,
    best_block_hash: Hash256,
) -> Result<Hash256, AssumeUtxoError> {
    let snap = store.snapshot();
    let mut hasher = Sha256::new();
    hasher.update(STATE_COMMITMENT_DOMAIN);
    hasher.update(height.to_le_bytes());
    hasher.update(best_block_hash);

    for &(tag, column) in &COMMITMENT_COLUMNS {
        hasher.update([tag]);
        let mut count: u64 = 0;
        let mut prev_key: Option<Vec<u8>> = None;
        let mut order_err: Option<String> = None;

        let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
            if order_err.is_some() {
                return Ok(());
            }
            if let Some(prev) = prev_key.as_ref() {
                if k <= prev.as_slice() {
                    order_err = Some(format!(
                        "non-monotonic key order while hashing {:?} state commitment",
                        column
                    ));
                    return Ok(());
                }
            }
            hasher.update((k.len() as u32).to_le_bytes());
            hasher.update(k);
            hasher.update((v.len() as u32).to_le_bytes());
            hasher.update(v);
            count = count.saturating_add(1);
            match prev_key.as_mut() {
                Some(buf) => {
                    buf.clear();
                    buf.extend_from_slice(k);
                }
                None => prev_key = Some(k.to_vec()),
            }
            Ok(())
        };

        snap.for_each_prefix(column, &[], &mut visitor)?;
        if let Some(msg) = order_err {
            return Err(AssumeUtxoError::InvalidState(msg));
        }
        hasher.update(count.to_le_bytes());
    }

    hasher.update([COMMITMENT_META_SECTION_TAG]);
    hasher.update((COMMITMENT_META_KEYS.len() as u64).to_le_bytes());
    for meta_key in COMMITMENT_META_KEYS {
        hasher.update((meta_key.len() as u32).to_le_bytes());
        hasher.update(meta_key);
        match snap.get(Column::Meta, meta_key)? {
            Some(val) => {
                hasher.update([1u8]);
                hasher.update((val.len() as u32).to_le_bytes());
                hasher.update(&val);
            }
            None => {
                hasher.update([0u8]);
            }
        }
    }

    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Loads the persisted [`AssumeUtxoState`] from `Column::Meta`, if present.
pub fn load_assumeutxo_state<S: KeyValueStore>(
    store: &S,
) -> Result<Option<AssumeUtxoState>, AssumeUtxoError> {
    let Some(bytes) = store.get(Column::Meta, META_ASSUMEUTXO_STATE_KEY)? else {
        return Ok(None);
    };
    AssumeUtxoState::decode(&bytes).map(Some)
}

/// Durably persists `state` into `Column::Meta` under [`META_ASSUMEUTXO_STATE_KEY`].
pub fn save_assumeutxo_state<S: KeyValueStore>(
    store: &S,
    state: &AssumeUtxoState,
) -> Result<(), AssumeUtxoError> {
    let mut batch = WriteBatch::new();
    batch.put(Column::Meta, META_ASSUMEUTXO_STATE_KEY, state.encode());
    store.write_batch(&batch)?;
    store.sync()?;
    Ok(())
}

/// Returns trustless validation flags derived from `base` with `assume_valid_checkpoints = false`
/// and `check_script = true` so background genesis-to-snapshot validation always checks every
/// script and shielded proof regardless of `--skip-script`.
pub fn trustless_validation_flags(base: &ValidationFlags) -> ValidationFlags {
    let mut flags = base.clone();
    flags.assume_valid_checkpoints = false;
    flags.check_script = true;
    flags
}

/// Activates an authenticated `FLUXSNAP` v1 snapshot into an empty [`ChainState`] and persists an
/// initial [`AssumeUtxoState`] with [`AssumeUtxoStatus::ActiveValidating`].
///
/// Refuses unauthenticated snapshots unless either `expected_checksum` is explicitly provided or a
/// matching checkpoint (in `checkpoints` or built-in checkpoints) authenticates the snapshot's
/// full-file SHA-256 in a single pass before any tip pointer is published.
pub fn activate_assumeutxo_snapshot<S: KeyValueStore, R: Read>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    mut reader: R,
    expected_checksum: Option<&str>,
    checkpoints: &[AssumeUtxoCheckpoint],
) -> Result<(SnapshotSummary, AssumeUtxoState), AssumeUtxoError> {
    let expected_sha256 = expected_checksum
        .map(|raw| parse_exact_hex32(raw, "expected_checksum", false))
        .transpose()?;

    check_snapshot_import_complete(chainstate.store())?;
    if chainstate.best_block()?.is_some() || chainstate.best_header()?.is_some() {
        return Err(AssumeUtxoError::Snapshot(SnapshotError::NonEmptyDatabase));
    }
    if load_assumeutxo_state(chainstate.store())?.is_some() {
        return Err(AssumeUtxoError::InvalidState(
            "AssumeUTXO state already exists in this database".to_string(),
        ));
    }

    // Read the fixed 81-byte FLUXSNAP v1 header prefix before touching the store so we can
    // authenticate against pinned checkpoints and refuse unauthenticated imports without leaving
    // half-written database state.
    let mut header_prefix = [0u8; SNAPSHOT_HEADER_PREFIX_LEN];
    reader
        .read_exact(&mut header_prefix)
        .map_err(SnapshotError::Io)?;

    if header_prefix[0..8] != SNAPSHOT_MAGIC {
        return Err(AssumeUtxoError::Snapshot(SnapshotError::InvalidFormat(
            "invalid snapshot magic (expected FLUXSNAP)".to_string(),
        )));
    }
    let version = u32::from_le_bytes(header_prefix[8..12].try_into().expect("u32"));
    if version != SNAPSHOT_FORMAT_VERSION {
        return Err(AssumeUtxoError::Snapshot(SnapshotError::InvalidFormat(
            format!(
                "unsupported snapshot format version {version} (expected {SNAPSHOT_FORMAT_VERSION})"
            ),
        )));
    }
    let found_network = network_from_u8(header_prefix[12])?;
    if found_network != params.network {
        return Err(AssumeUtxoError::Snapshot(SnapshotError::NetworkMismatch {
            expected: params.network,
            found: found_network,
        }));
    }
    let tip_height = i32::from_le_bytes(header_prefix[13..17].try_into().expect("i32"));
    if tip_height < 0 {
        return Err(AssumeUtxoError::Snapshot(SnapshotError::InvalidFormat(
            "negative snapshot tip height".to_string(),
        )));
    }
    let mut tip_hash = [0u8; 32];
    tip_hash.copy_from_slice(&header_prefix[17..49]);

    let all_checkpoints = || {
        checkpoints
            .iter()
            .chain(builtin_checkpoints(params.network).iter())
            .filter(|cp| cp.network == params.network)
    };

    // Enforce consistency with any pinned checkpoint at this height or file SHA-256.
    for cp in all_checkpoints() {
        if cp.height == tip_height && cp.block_hash != tip_hash {
            return Err(AssumeUtxoError::CheckpointMismatch(format!(
                "snapshot block hash at height {tip_height} does not match pinned checkpoint (expected {}, found {})",
                format_block_hash_hex(&cp.block_hash),
                format_block_hash_hex(&tip_hash)
            )));
        }
        if let Some(exp) = expected_sha256 {
            if constant_time_eq_32(&cp.file_sha256, &exp)
                && (cp.height != tip_height || cp.block_hash != tip_hash)
            {
                return Err(AssumeUtxoError::CheckpointMismatch(format!(
                    "expected checksum matches pinned checkpoint at height {}, but snapshot header claims height {} ({})",
                    cp.height,
                    tip_height,
                    format_block_hash_hex(&tip_hash)
                )));
            }
        }
    }

    let matched_checkpoint = find_checkpoint(params.network, tip_height, &tip_hash, checkpoints);
    let required_file_sha256 = match (expected_sha256, matched_checkpoint) {
        (Some(exp), Some(cp)) => {
            if !constant_time_eq_32(&exp, &cp.file_sha256) {
                return Err(AssumeUtxoError::CheckpointMismatch(format!(
                    "expected checksum {} disagrees with pinned checkpoint checksum {} at height {tip_height}",
                    format_sha256_hex(&exp),
                    format_sha256_hex(&cp.file_sha256)
                )));
            }
            exp
        }
        (Some(exp), None) => exp,
        (None, Some(cp)) => cp.file_sha256,
        (None, None) => {
            return Err(AssumeUtxoError::UnauthenticatedSnapshot(format!(
                "pass --expected-checksum <sha256> or a matching --assumeutxo-checkpoint for height {tip_height} ({})",
                format_block_hash_hex(&tip_hash)
            )));
        }
    };

    let expected_hex = format_sha256_hex(&required_file_sha256);
    let stream = Cursor::new(header_prefix).chain(reader);
    let summary = chainstate.import_snapshot_with_checksum(params, stream, Some(&expected_hex))?;

    let snapshot_state_commitment =
        compute_state_commitment(chainstate.store(), summary.height, summary.block_hash)?;

    if let Some(cp) = matched_checkpoint {
        if let Some(expected_commitment) = cp.state_commitment {
            if !constant_time_eq_32(&snapshot_state_commitment, &expected_commitment) {
                // Roll back tip publication and reinstate the incomplete-import guard so the
                // node cannot boot on a snapshot that violated a pinned state commitment.
                let mut rollback = WriteBatch::new();
                rollback.delete(Column::Meta, META_BEST_HEADER_KEY);
                rollback.delete(Column::Meta, META_BEST_BLOCK_KEY);
                rollback.put(Column::Meta, META_SNAPSHOT_IMPORT_IN_PROGRESS_KEY, b"1");
                let _ = chainstate.commit_batch(rollback);
                let _ = chainstate.store().sync();
                return Err(AssumeUtxoError::CheckpointMismatch(format!(
                    "imported state commitment {} does not match pinned checkpoint commitment {} at height {}",
                    format_sha256_hex(&snapshot_state_commitment),
                    format_sha256_hex(&expected_commitment),
                    summary.height
                )));
            }
        }
    }

    let state = AssumeUtxoState {
        snapshot_height: summary.height,
        snapshot_block_hash: summary.block_hash,
        snapshot_file_sha256: summary.file_sha256,
        snapshot_state_commitment,
        background_validated_height: 0,
        status: AssumeUtxoStatus::ActiveValidating,
        started_at_unix: now_unix_secs(),
        verified_at_unix: None,
    };
    save_assumeutxo_state(chainstate.store(), &state)?;

    Ok((summary, state))
}

/// Sequential genesis-to-snapshot background validator running in an isolated shadow `ChainState`.
pub struct BackgroundChainValidator<P: KeyValueStore, V: KeyValueStore> {
    primary_store: Arc<P>,
    shadow: ChainState<V>,
    params: ChainParams,
    flags: ValidationFlags,
    state: AssumeUtxoState,
    persist_interval: u32,
    blocks_since_persist: u32,
    write_lock: Option<Arc<Mutex<()>>>,
}

impl<P: KeyValueStore, V: KeyValueStore> BackgroundChainValidator<P, V> {
    /// Creates a background validator targeting `state.snapshot_height`.
    ///
    /// Always forces `flags.assume_valid_checkpoints = false` so scripts and shielded proofs are
    /// verified trustlessly from genesis.
    pub fn new(
        primary_store: Arc<P>,
        shadow: ChainState<V>,
        params: ChainParams,
        flags: ValidationFlags,
        state: AssumeUtxoState,
    ) -> Result<Self, AssumeUtxoError> {
        if !state.status.is_validating() {
            return Err(AssumeUtxoError::AlreadyFinished(state.status));
        }
        Ok(Self {
            primary_store,
            shadow,
            params,
            flags: trustless_validation_flags(&flags),
            state,
            persist_interval: DEFAULT_PERSIST_INTERVAL,
            blocks_since_persist: 0,
            write_lock: None,
        })
    }

    /// Configures how many validated blocks occur between durable `AssumeUtxoState` updates.
    pub fn with_persist_interval(mut self, interval: u32) -> Self {
        self.persist_interval = interval.max(1);
        self
    }

    /// Configures an optional mutex acquired whenever persisting `AssumeUtxoState` to
    /// `primary_store` (prevents racing buffered write overlays in live daemons).
    pub fn with_write_lock(mut self, lock: Arc<Mutex<()>>) -> Self {
        self.write_lock = Some(lock);
        self
    }

    pub fn state(&self) -> &AssumeUtxoState {
        &self.state
    }

    pub fn shadow_chainstate(&self) -> &ChainState<V> {
        &self.shadow
    }

    /// Returns the next historical block height required by the shadow chainstate (`0` before
    /// genesis is connected).
    pub fn next_height(&self) -> Result<i32, AssumeUtxoError> {
        match self
            .shadow
            .best_block()
            .map_err(|err| map_shadow_io_err(None, err))?
        {
            None => Ok(0),
            Some(tip) => Ok(tip.height.saturating_add(1)),
        }
    }

    /// Looks up the expected historical block hash at `height` from the primary store's imported
    /// `HeightIndex`.
    pub fn expected_block_hash(&self, height: i32) -> Result<Option<Hash256>, AssumeUtxoError> {
        let index = ChainIndex::new(Arc::clone(&self.primary_store));
        index
            .height_hash(height)
            .map_err(|err| AssumeUtxoError::TransientIo {
                height: Some(height),
                message: format!("failed to read height index: {err}"),
            })
    }

    /// Durably flushes the current `AssumeUtxoState` progress to `primary_store`.
    pub fn flush_progress(&mut self) -> Result<(), AssumeUtxoError> {
        self.persist_state()?;
        self.blocks_since_persist = 0;
        Ok(())
    }

    /// Transitions the validator into a durable `Mismatch` state when background validation stalls
    /// beyond its no-progress deadline (for example when a forged snapshot references unfetchable
    /// or missing historical blocks).
    pub fn record_stall_mismatch(
        &mut self,
        reason: String,
    ) -> Result<BackgroundStepOutcome, AssumeUtxoError> {
        self.record_mismatch(reason)
    }

    /// If the shadow store has already connected blocks through `snapshot_height` (for example
    /// after resuming from a crash right before finalization), runs the final block-hash and state
    /// commitment comparison immediately.
    pub fn finalize_if_complete(
        &mut self,
    ) -> Result<Option<BackgroundStepOutcome>, AssumeUtxoError> {
        if !self.state.status.is_validating() {
            return Err(AssumeUtxoError::AlreadyFinished(self.state.status.clone()));
        }
        let Some(tip) = self
            .shadow
            .best_block()
            .map_err(|err| map_shadow_io_err(Some(self.state.snapshot_height), err))?
        else {
            return Ok(None);
        };
        if tip.height < self.state.snapshot_height {
            return Ok(None);
        }
        self.state.background_validated_height = self.state.snapshot_height;
        self.finalize_at_snapshot_height(tip.hash).map(Some)
    }

    /// Validates and connects the next historical block (`0..=snapshot_height`) inside the
    /// isolated shadow chainstate.
    ///
    /// When `snapshot_height` is reached, computes the shadow store's state commitment and
    /// compares both block hash and commitment bit-for-bit against the imported snapshot.
    pub fn validate_next_block(
        &mut self,
        block: &Block,
        block_bytes: Option<&[u8]>,
    ) -> Result<BackgroundStepOutcome, AssumeUtxoError> {
        if !self.state.status.is_validating() {
            return Err(AssumeUtxoError::AlreadyFinished(self.state.status.clone()));
        }

        let expected_height = self.next_height()?;
        if expected_height > self.state.snapshot_height {
            let tip = self
                .shadow
                .best_block()
                .map_err(|err| map_shadow_io_err(Some(self.state.snapshot_height), err))?
                .ok_or_else(|| {
                    AssumeUtxoError::InvalidState(
                        "shadow chainstate missing tip after reaching snapshot height".to_string(),
                    )
                })?;
            return self.finalize_at_snapshot_height(tip.hash);
        }

        let block_hash = block.header.hash();
        if !self.flags.check_pow
            && self
                .shadow
                .header_entry(&block_hash)
                .map_err(|err| map_shadow_io_err(Some(expected_height), err))?
                .is_none()
        {
            let mut hdr_batch = WriteBatch::new();
            self.shadow
                .insert_headers_batch_with_pow(
                    std::slice::from_ref(&block.header),
                    &self.params.consensus,
                    &mut hdr_batch,
                    false,
                )
                .map_err(|err| map_shadow_io_err(Some(expected_height), err))?;
            self.shadow
                .commit_batch(hdr_batch)
                .map_err(|err| map_shadow_io_err(Some(expected_height), err))?;
        }
        let batch = match self.shadow.connect_block(
            block,
            expected_height,
            &self.params,
            &self.flags,
            false,
            None,
            None,
            block_bytes,
            None,
        ) {
            Ok(batch) => batch,
            Err(err) => {
                // Storage, flatfile, cache/lock, and local index errors are retryable I/O
                // failures and must NEVER be classified as permanent snapshot mismatches.
                if is_transient_chainstate_error(&err) {
                    return Err(AssumeUtxoError::TransientIo {
                        height: Some(expected_height),
                        message: err.to_string(),
                    });
                }
                if err.is_non_poisoning_block_error() {
                    return Err(AssumeUtxoError::BlockRejected {
                        height: expected_height,
                        non_poisoning: true,
                        message: err.to_string(),
                    });
                }
                if is_genuine_consensus_mismatch_error(&err) {
                    let matches_expected_header = self
                        .expected_block_hash(expected_height)?
                        .is_some_and(|expected| expected == block_hash);
                    if matches_expected_header {
                        let reason = format!(
                            "consensus validation failed for snapshot ancestor block at height {expected_height} ({}): {err}",
                            format_block_hash_hex(&block_hash)
                        );
                        return self.record_mismatch(reason);
                    }
                }
                return Err(AssumeUtxoError::BlockRejected {
                    height: expected_height,
                    non_poisoning: false,
                    message: err.to_string(),
                });
            }
        };

        self.shadow
            .commit_batch(batch)
            .map_err(|err| map_shadow_io_err(Some(expected_height), err))?;
        self.state.background_validated_height = expected_height;

        if expected_height == self.state.snapshot_height {
            return self.finalize_at_snapshot_height(block_hash);
        }

        self.blocks_since_persist = self.blocks_since_persist.saturating_add(1);
        if self.blocks_since_persist >= self.persist_interval {
            self.persist_state()?;
            self.blocks_since_persist = 0;
        }

        Ok(BackgroundStepOutcome::Validated {
            height: expected_height,
            target_height: self.state.snapshot_height,
        })
    }

    /// Convenience helper to validate an ordered sequence of blocks until completion or end of
    /// iterator.
    pub fn validate_blocks<'a, I>(
        &mut self,
        blocks: I,
    ) -> Result<BackgroundStepOutcome, AssumeUtxoError>
    where
        I: IntoIterator<Item = &'a Block>,
    {
        let mut last = BackgroundStepOutcome::Validated {
            height: self.state.background_validated_height,
            target_height: self.state.snapshot_height,
        };
        for block in blocks {
            last = self.validate_next_block(block, None)?;
            if matches!(
                last,
                BackgroundStepOutcome::Verified { .. } | BackgroundStepOutcome::Mismatch(_)
            ) {
                return Ok(last);
            }
        }
        self.flush_progress()?;
        Ok(last)
    }

    fn finalize_at_snapshot_height(
        &mut self,
        actual_block_hash: Hash256,
    ) -> Result<BackgroundStepOutcome, AssumeUtxoError> {
        if actual_block_hash != self.state.snapshot_block_hash {
            let reason = format!(
                "block hash mismatch at snapshot height {}: expected {}, computed {}",
                self.state.snapshot_height,
                format_block_hash_hex(&self.state.snapshot_block_hash),
                format_block_hash_hex(&actual_block_hash)
            );
            return self.record_mismatch(reason);
        }

        let actual_commitment = compute_state_commitment(
            self.shadow.store(),
            self.state.snapshot_height,
            actual_block_hash,
        )
        .map_err(|err| match err {
            AssumeUtxoError::Store(store_err) => AssumeUtxoError::TransientIo {
                height: Some(self.state.snapshot_height),
                message: store_err.to_string(),
            },
            other => other,
        })?;
        if !constant_time_eq_32(&actual_commitment, &self.state.snapshot_state_commitment) {
            let reason = format!(
                "state commitment mismatch at snapshot height {}: expected {}, computed {}",
                self.state.snapshot_height,
                format_sha256_hex(&self.state.snapshot_state_commitment),
                format_sha256_hex(&actual_commitment)
            );
            return self.record_mismatch(reason);
        }

        let mut verified_state = self.state.clone();
        verified_state.status = AssumeUtxoStatus::Verified;
        verified_state.verified_at_unix = Some(now_unix_secs());
        self.persist_state_record(&verified_state)?;
        self.state = verified_state;
        self.blocks_since_persist = 0;

        log_info!(
            "=== AssumeUTXO VERIFIED: full trustless validation 0..={} matched snapshot bit-for-bit (block {}, commitment {}) ===",
            self.state.snapshot_height,
            format_block_hash_hex(&actual_block_hash),
            format_sha256_hex(&actual_commitment)
        );

        Ok(BackgroundStepOutcome::Verified {
            height: self.state.snapshot_height,
            block_hash: actual_block_hash,
            state_commitment: actual_commitment,
        })
    }

    fn record_mismatch(
        &mut self,
        reason: String,
    ) -> Result<BackgroundStepOutcome, AssumeUtxoError> {
        self.state.status = AssumeUtxoStatus::Mismatch(reason.clone());
        self.state.verified_at_unix = None;
        if let Err(err) = self.persist_state() {
            log_error!(
                "!!! CONSENSUS ALERT: AssumeUTXO background verification FAILED at height {}: {} (also failed to persist Mismatch state: {}) !!!",
                self.state.snapshot_height,
                reason,
                err
            );
        } else {
            log_error!(
                "!!! CONSENSUS ALERT: AssumeUTXO background verification FAILED at height {}: {} !!!",
                self.state.snapshot_height,
                reason
            );
        }
        self.blocks_since_persist = 0;

        Ok(BackgroundStepOutcome::Mismatch(reason))
    }

    fn persist_state(&self) -> Result<(), AssumeUtxoError> {
        self.persist_state_record(&self.state)
    }

    fn persist_state_record(&self, state: &AssumeUtxoState) -> Result<(), AssumeUtxoError> {
        let height = Some(state.background_validated_height);
        let res = if let Some(lock) = &self.write_lock {
            let _guard = lock.lock().map_err(|_| AssumeUtxoError::TransientIo {
                height,
                message: "write lock poisoned".to_string(),
            })?;
            save_assumeutxo_state(self.primary_store.as_ref(), state)
        } else {
            save_assumeutxo_state(self.primary_store.as_ref(), state)
        };
        res.map_err(|err| match err {
            AssumeUtxoError::Store(store_err) => AssumeUtxoError::TransientIo {
                height,
                message: store_err.to_string(),
            },
            other => other,
        })
    }
}

fn is_transient_chainstate_error(err: &ChainStateError) -> bool {
    matches!(
        err,
        ChainStateError::Store(_)
            | ChainStateError::FlatFile(_)
            | ChainStateError::CorruptIndex(_)
            | ChainStateError::MissingHeader
    )
}

fn is_genuine_consensus_mismatch_error(err: &ChainStateError) -> bool {
    matches!(
        err,
        ChainStateError::Validation(_)
            | ChainStateError::MissingInput
            | ChainStateError::ValueOutOfRange
    )
}

fn map_shadow_io_err(height: Option<i32>, err: ChainStateError) -> AssumeUtxoError {
    if is_transient_chainstate_error(&err) {
        AssumeUtxoError::TransientIo {
            height,
            message: err.to_string(),
        }
    } else {
        AssumeUtxoError::ChainState(err)
    }
}

impl<S: KeyValueStore> ChainState<S> {
    /// Loads the persisted [`AssumeUtxoState`] from `Column::Meta`, if present.
    pub fn assumeutxo_state(&self) -> Result<Option<AssumeUtxoState>, AssumeUtxoError> {
        load_assumeutxo_state(self.store())
    }

    /// Returns `Some(reason)` if a persisted AssumeUTXO mismatch exists in `Column::Meta`.
    pub fn assumeutxo_mismatch_reason(&self) -> Result<Option<String>, AssumeUtxoError> {
        Ok(self
            .assumeutxo_state()?
            .and_then(|state| match state.status {
                AssumeUtxoStatus::Mismatch(reason) => Some(reason),
                _ => None,
            }))
    }

    /// Returns `true` if a persisted AssumeUTXO mismatch exists in `Column::Meta`.
    pub fn assumeutxo_mismatch_detected(&self) -> Result<bool, AssumeUtxoError> {
        Ok(self
            .assumeutxo_state()?
            .is_some_and(|state| state.status.is_mismatch()))
    }

    /// Durably persists `state` into `Column::Meta`.
    pub fn save_assumeutxo_state(&self, state: &AssumeUtxoState) -> Result<(), AssumeUtxoError> {
        save_assumeutxo_state(self.store(), state)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use fluxd_consensus::params::{chain_params, ChainParams, Network};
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
    use crate::state::ChainStateOptions;
    use crate::utxo::{OutPointKey, UtxoEntry};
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

    fn make_test_chainstate(
        dir: &std::path::Path,
        options: ChainStateOptions,
    ) -> (Arc<MemoryStore>, ChainState<MemoryStore>) {
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 1024 * 1024).expect("blocks");
        let undo = FlatFileStore::new(dir.join("undo"), 1024 * 1024).expect("undo");
        let cs = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            4096,
            options,
        );
        (store, cs)
    }

    fn build_regtest_chain(
        tip_height: i32,
    ) -> (
        ChainState<MemoryStore>,
        ChainParams,
        Vec<Block>,
        ValidationFlags,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_store, cs) = make_test_chainstate(dir.path(), ChainStateOptions::standard());

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100_000;

        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: true,
            check_shielded: false,
            assume_valid_checkpoints: false,
            shielded_params: None,
            metrics: None,
        };

        let mut blocks = Vec::with_capacity((tip_height + 1) as usize);
        let mut prev_hash = [0u8; 32];
        let mut prev_time = params.consensus.genesis_time;

        for height in 0..=tip_height {
            let script_byte = 0x51u8.wrapping_add((height % 15) as u8);
            let cb = make_coinbase(
                height,
                block_subsidy(height, &params.consensus),
                vec![script_byte],
            );
            let txid = cb.txid().expect("txid");
            let time = if height == 0 {
                prev_time
            } else {
                prev_time + 150
            };
            let bits = if height == 0 {
                0x200f_0f0f
            } else {
                cs.next_work_required_bits(&prev_hash, height, time as i64, &params.consensus)
                    .expect("bits")
            };
            let block = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: prev_hash,
                    merkle_root: txid,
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
            let hash = block.header.hash();
            if height == 0 {
                params.consensus.hash_genesis_block = hash;
            }
            let bytes = block.consensus_encode().expect("encode block");
            let mut hdr_batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&block.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert header");
            cs.commit_batch(hdr_batch).expect("commit header");
            let batch = cs
                .connect_block(
                    &block,
                    height,
                    &params,
                    &flags,
                    false,
                    None,
                    None,
                    Some(&bytes),
                    None,
                )
                .expect("connect block");
            cs.commit_batch(batch).expect("commit block");
            prev_hash = hash;
            prev_time = time;
            blocks.push(block);
        }

        (cs, params, blocks, flags, dir)
    }

    #[test]
    fn checkpoint_spec_parse_and_format_roundtrip_and_validation() {
        let block_hash_hex = "00000000839a8e6886ab5951d76f411475428afc90947ee320161bbf18eb6048";
        let file_sha_hex = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
        let commit_hex = "ffeeddccbbaa00998877665544332211ffeeddccbbaa00998877665544332211";

        let spec3 = format!("123456:{block_hash_hex}:{file_sha_hex}");
        let cp3 = parse_checkpoint_spec(Network::Mainnet, &spec3).expect("parse 3-part");
        assert_eq!(cp3.network, Network::Mainnet);
        assert_eq!(cp3.height, 123456);
        assert_eq!(format_block_hash_hex(&cp3.block_hash), block_hash_hex);
        assert_eq!(format_sha256_hex(&cp3.file_sha256), file_sha_hex);
        assert_eq!(cp3.state_commitment, None);
        assert_eq!(format_checkpoint_spec(&cp3), spec3);

        let spec4 = format!("123456:0x{block_hash_hex}:0X{file_sha_hex}:{commit_hex}");
        let cp4 = parse_checkpoint_spec(Network::Testnet, &spec4).expect("parse 4-part");
        assert_eq!(cp4.network, Network::Testnet);
        assert_eq!(
            cp4.state_commitment
                .as_ref()
                .map(format_sha256_hex)
                .as_deref(),
            Some(commit_hex)
        );
        assert_eq!(
            format_checkpoint_spec(&cp4),
            format!("123456:{block_hash_hex}:{file_sha_hex}:{commit_hex}")
        );

        // Invalid specs must be rejected.
        assert!(parse_checkpoint_spec(Network::Mainnet, "100:abcd").is_err());
        assert!(parse_checkpoint_spec(Network::Mainnet, "-1:00:00").is_err());
        assert!(
            parse_checkpoint_spec(Network::Mainnet, &format!("10:short:{file_sha_hex}")).is_err()
        );
        assert!(parse_checkpoint_spec(
            Network::Mainnet,
            &format!("10:{block_hash_hex}:{file_sha_hex}:zz")
        )
        .is_err());
        assert!(parse_checkpoint_spec(
            Network::Mainnet,
            &format!("10:{block_hash_hex}:{file_sha_hex}:{commit_hex}:extra")
        )
        .is_err());
    }

    #[test]
    fn assumeutxo_state_encoding_and_store_persistence_roundtrip() {
        let store = MemoryStore::new();
        assert_eq!(load_assumeutxo_state(&store).expect("empty"), None);

        let states = [
            AssumeUtxoState {
                snapshot_height: 500,
                snapshot_block_hash: [0x11; 32],
                snapshot_file_sha256: [0x22; 32],
                snapshot_state_commitment: [0x33; 32],
                background_validated_height: 125,
                status: AssumeUtxoStatus::ActiveValidating,
                started_at_unix: 1_700_000_000,
                verified_at_unix: None,
            },
            AssumeUtxoState {
                snapshot_height: 500,
                snapshot_block_hash: [0x11; 32],
                snapshot_file_sha256: [0x22; 32],
                snapshot_state_commitment: [0x33; 32],
                background_validated_height: 500,
                status: AssumeUtxoStatus::Verified,
                started_at_unix: 1_700_000_000,
                verified_at_unix: Some(1_700_000_999),
            },
            AssumeUtxoState {
                snapshot_height: 500,
                snapshot_block_hash: [0x11; 32],
                snapshot_file_sha256: [0x22; 32],
                snapshot_state_commitment: [0x33; 32],
                background_validated_height: 500,
                status: AssumeUtxoStatus::Mismatch("state commitment mismatch".to_string()),
                started_at_unix: 1_700_000_000,
                verified_at_unix: None,
            },
        ];

        for state in &states {
            let encoded = state.encode();
            let decoded = AssumeUtxoState::decode(&encoded).expect("decode");
            assert_eq!(&decoded, state);

            save_assumeutxo_state(&store, state).expect("save");
            let loaded = load_assumeutxo_state(&store)
                .expect("load")
                .expect("present");
            assert_eq!(&loaded, state);
        }

        // Corrupt / trailing / truncated bytes must fail cleanly.
        let mut bad = states[0].encode();
        bad.push(0x00);
        assert!(AssumeUtxoState::decode(&bad).is_err());
        assert!(AssumeUtxoState::decode(&states[0].encode()[..10]).is_err());
        let mut bad_magic = states[0].encode();
        bad_magic[0] = b'X';
        assert!(AssumeUtxoState::decode(&bad_magic).is_err());
    }

    #[test]
    fn assumeutxo_end_to_end_activation_live_tip_and_background_verification() {
        let (src, params, blocks, flags, _src_dir) = build_regtest_chain(5);
        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export snapshot");
        let file_sha256_hex = format_sha256_hex(&exported.file_sha256);

        let dst_dir = tempfile::tempdir().expect("dst dir");
        let (dst_store, dst) = make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());

        // Unauthenticated activation MUST be refused without mutating the store.
        let unauth_err =
            activate_assumeutxo_snapshot(&dst, &params, Cursor::new(&snap_bytes), None, &[])
                .expect_err("must reject unauthenticated snapshot");
        assert!(matches!(
            unauth_err,
            AssumeUtxoError::UnauthenticatedSnapshot(_)
        ));
        assert!(dst.best_block().expect("best").is_none());
        assert!(dst.assumeutxo_state().expect("state").is_none());

        // Authenticated activation succeeds immediately and persists ActiveValidating state.
        let (imported, initial_state) = activate_assumeutxo_snapshot(
            &dst,
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha256_hex),
            &[],
        )
        .expect("activate assumeutxo");
        assert_eq!(imported.height, 5);
        assert_eq!(imported.block_hash, blocks[5].header.hash());
        assert_eq!(initial_state.snapshot_height, 5);
        assert_eq!(initial_state.background_validated_height, 0);
        assert_eq!(initial_state.status, AssumeUtxoStatus::ActiveValidating);
        assert_eq!(initial_state.progress(), 0.0);

        // Primary node can immediately connect live tip block 6 while background validation is pending!
        let cb6 = make_coinbase(6, block_subsidy(6, &params.consensus), vec![0x5a]);
        let txid6 = cb6.txid().expect("txid6");
        let time6 = blocks[5].header.time + 150;
        let bits6 = dst
            .next_work_required_bits(&blocks[5].header.hash(), 6, time6 as i64, &params.consensus)
            .expect("bits6");
        let block6 = Block {
            header: BlockHeader {
                version: 4,
                prev_block: blocks[5].header.hash(),
                merkle_root: txid6,
                final_sapling_root: [0u8; 32],
                time: time6,
                bits: bits6,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb6],
        };
        let bytes6 = block6.consensus_encode().expect("enc6");
        let mut hdr6 = WriteBatch::new();
        dst.insert_headers_batch_with_pow(
            std::slice::from_ref(&block6.header),
            &params.consensus,
            &mut hdr6,
            false,
        )
        .expect("hdr6");
        dst.commit_batch(hdr6).expect("commit hdr6");
        let b6_batch = dst
            .connect_block(
                &block6,
                6,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&bytes6),
                None,
            )
            .expect("connect live block 6");
        dst.commit_batch(b6_batch).expect("commit block 6");
        assert_eq!(dst.best_block().expect("best").expect("tip").height, 6);

        // Run BackgroundChainValidator in an isolated shadow store, simulating a restart after block 2.
        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let (shadow_store, shadow1) =
            make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());

        {
            let loaded = dst.assumeutxo_state().expect("load").expect("state");
            let mut validator = BackgroundChainValidator::new(
                Arc::clone(&dst_store),
                shadow1,
                params.clone(),
                flags.clone(),
                loaded,
            )
            .expect("validator")
            .with_persist_interval(2);

            for (idx, block) in blocks[..=2].iter().enumerate() {
                let outcome = validator
                    .validate_next_block(block, None)
                    .expect("validate prefix");
                assert_eq!(
                    outcome,
                    BackgroundStepOutcome::Validated {
                        height: idx as i32,
                        target_height: 5,
                    }
                );
            }
            validator.flush_progress().expect("flush");
        }

        // Confirm intermediate progress persisted across restart.
        let mid_state = dst.assumeutxo_state().expect("load mid").expect("state");
        assert_eq!(mid_state.status, AssumeUtxoStatus::ActiveValidating);
        assert_eq!(mid_state.background_validated_height, 2);
        assert!((mid_state.progress() - 0.4).abs() < 1e-9);

        // Resume shadow validation from height 3..=5 on the same shadow store.
        let shadow2 = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&shadow_store),
            FlatFileStore::new(shadow_dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new(shadow_dir.path().join("undo"), 1024 * 1024).expect("undo"),
            4096,
            ChainStateOptions::lite(),
        );
        let mut validator = BackgroundChainValidator::new(
            Arc::clone(&dst_store),
            shadow2,
            params.clone(),
            flags.clone(),
            mid_state,
        )
        .expect("resumed validator");
        assert_eq!(validator.next_height().expect("next"), 3);

        let final_outcome = validator
            .validate_blocks(blocks[3..=5].iter())
            .expect("finish validation");
        assert_eq!(
            final_outcome,
            BackgroundStepOutcome::Verified {
                height: 5,
                block_hash: blocks[5].header.hash(),
                state_commitment: initial_state.snapshot_state_commitment,
            }
        );

        let persisted_final = dst.assumeutxo_state().expect("final").expect("state");
        assert_eq!(persisted_final.status, AssumeUtxoStatus::Verified);
        assert_eq!(persisted_final.background_validated_height, 5);
        assert!(persisted_final.verified_at_unix.is_some());
        assert_eq!(persisted_final.progress(), 1.0);
    }

    #[test]
    fn assumeutxo_catches_tampered_utxo_in_snapshot_and_records_mismatch() {
        let (src, params, blocks, flags, _src_dir) = build_regtest_chain(4);

        // Inject a forged UTXO into the snapshot source before exporting, simulating an
        // attacker-crafted snapshot whose file checksum was passed by an unsuspecting operator.
        let forged_outpoint = OutPoint {
            hash: [0xde; 32],
            index: 0,
        };
        let forged_utxo = UtxoEntry {
            value: 1_000_000 * 100_000_000,
            script_pubkey: vec![0x51],
            height: 2,
            is_coinbase: false,
        };
        let mut tamper_batch = WriteBatch::new();
        tamper_batch.put(
            Column::Utxo,
            OutPointKey::new(&forged_outpoint).as_bytes(),
            forged_utxo.encode(),
        );
        src.commit_batch(tamper_batch).expect("inject forged utxo");

        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export tampered snapshot");
        let file_sha256_hex = format_sha256_hex(&exported.file_sha256);

        let dst_dir = tempfile::tempdir().expect("dst dir");
        let (dst_store, dst) = make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());
        let (_summary, state) = activate_assumeutxo_snapshot(
            &dst,
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha256_hex),
            &[],
        )
        .expect("activate tampered snapshot");
        assert_eq!(state.status, AssumeUtxoStatus::ActiveValidating);

        // Background full validation from genesis MUST catch the tampered UTXO bit-for-bit.
        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let (_shadow_store, shadow) =
            make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());
        let mut validator =
            BackgroundChainValidator::new(Arc::clone(&dst_store), shadow, params, flags, state)
                .expect("validator");

        let outcome = validator
            .validate_blocks(blocks.iter())
            .expect("run background validation");
        match outcome {
            BackgroundStepOutcome::Mismatch(reason) => {
                assert!(
                    reason.contains("state commitment mismatch"),
                    "expected commitment mismatch reason, got: {reason}"
                );
            }
            other => panic!("expected Mismatch, got {other:?}"),
        }

        let persisted = dst.assumeutxo_state().expect("load").expect("state");
        assert!(
            matches!(persisted.status, AssumeUtxoStatus::Mismatch(_)),
            "Mismatch status must be persisted durably"
        );
        assert!(persisted.verified_at_unix.is_none());
    }

    #[test]
    fn assumeutxo_catches_tampered_fluxnode_entry_and_pinned_checkpoint_mismatch() {
        let (src, params, blocks, flags, _src_dir) = build_regtest_chain(3);

        // Inject a forged FluxNode record before exporting.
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
        src.commit_batch(fn_batch).expect("inject forged fluxnode");

        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export snapshot");

        // 1. Pinned checkpoint with wrong state_commitment MUST fail activation and roll back tip.
        let bad_cp = AssumeUtxoCheckpoint {
            network: Network::Regtest,
            height: 3,
            block_hash: exported.block_hash,
            file_sha256: exported.file_sha256,
            state_commitment: Some([0x99; 32]),
        };
        let bad_dir = tempfile::tempdir().expect("bad dir");
        let (_bad_store, bad_dst) =
            make_test_chainstate(bad_dir.path(), ChainStateOptions::standard());
        let err = activate_assumeutxo_snapshot(
            &bad_dst,
            &params,
            Cursor::new(&snap_bytes),
            None,
            &[bad_cp],
        )
        .expect_err("wrong pinned commitment must fail");
        assert!(matches!(err, AssumeUtxoError::CheckpointMismatch(_)));
        assert!(bad_dst.best_block().expect("best").is_none());
        assert!(bad_dst.check_snapshot_import_complete().is_err());

        // 2. Authenticate via pinned checkpoint (without --expected-checksum) -> background validator
        //    catches the forged FluxNode record!
        let cp = AssumeUtxoCheckpoint {
            network: Network::Regtest,
            height: 3,
            block_hash: exported.block_hash,
            file_sha256: exported.file_sha256,
            state_commitment: None,
        };
        let dst_dir = tempfile::tempdir().expect("dst dir");
        let (dst_store, dst) = make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());
        let (_summary, state) =
            activate_assumeutxo_snapshot(&dst, &params, Cursor::new(&snap_bytes), None, &[cp])
                .expect("activate via pinned checkpoint");

        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let (_shadow_store, shadow) =
            make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());
        let mut validator =
            BackgroundChainValidator::new(Arc::clone(&dst_store), shadow, params, flags, state)
                .expect("validator");

        let outcome = validator.validate_blocks(blocks.iter()).expect("validate");
        assert!(
            matches!(outcome, BackgroundStepOutcome::Mismatch(_)),
            "forged FluxNode record must trigger Mismatch"
        );
    }

    fn build_shielded_regtest_chain() -> (
        ChainState<MemoryStore>,
        ChainParams,
        Vec<Block>,
        ValidationFlags,
        tempfile::TempDir,
    ) {
        use fluxd_primitives::hash::sha256d;
        use fluxd_primitives::transaction::{
            JoinSplit, OutputDescription, SpendDescription, SproutProof, GROTH_PROOF_SIZE,
            SAPLING_ENC_CIPHERTEXT_SIZE, SAPLING_OUT_CIPHERTEXT_SIZE, SAPLING_VERSION_GROUP_ID,
            ZC_NOTE_CIPHERTEXT_SIZE,
        };

        use crate::shielded::{
            empty_sapling_tree, sapling_empty_root_hash, sapling_node_from_hash, sapling_root_hash,
            sprout_empty_root_hash,
        };

        fn merkle_root_for(txs: &[Transaction]) -> Hash256 {
            let mut hashes: Vec<Hash256> = txs.iter().map(|tx| tx.txid().expect("txid")).collect();
            while hashes.len() > 1 {
                if hashes.len() % 2 == 1 {
                    hashes.push(*hashes.last().expect("non-empty"));
                }
                let mut next = Vec::with_capacity(hashes.len() / 2);
                for pair in hashes.chunks(2) {
                    let mut combined = [0u8; 64];
                    combined[..32].copy_from_slice(&pair[0]);
                    combined[32..].copy_from_slice(&pair[1]);
                    next.push(sha256d(&combined));
                }
                hashes = next;
            }
            hashes[0]
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let (_store, cs) = make_test_chainstate(dir.path(), ChainStateOptions::standard());

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        // Activate Sapling (Acadia) at genesis so Sapling + Sprout transactions are valid.
        params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height = 0;

        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: true,
            check_shielded: false,
            assume_valid_checkpoints: false,
            shielded_params: None,
            metrics: None,
        };

        let make_sapling_coinbase = |height: i32, value: i64, script_byte: u8| -> Transaction {
            let mut cb = make_coinbase(height, value, vec![script_byte]);
            cb.f_overwintered = true;
            cb.version = 4;
            cb.version_group_id = SAPLING_VERSION_GROUP_ID;
            cb
        };

        let mut blocks = Vec::new();
        let mut prev_hash = [0u8; 32];
        let mut prev_time = params.consensus.genesis_time;
        let mut sapling_tree = empty_sapling_tree();
        let mut sapling_root_after_b1 = sapling_empty_root_hash();

        for height in 0..=2 {
            let cb = make_sapling_coinbase(
                height,
                block_subsidy(height, &params.consensus),
                0x51 + height as u8,
            );
            let mut txs = vec![cb];

            if height == 1 {
                let cm = [0x01u8; 32];
                let node = sapling_node_from_hash(&cm).expect("valid sapling cm");
                sapling_tree.append(node).expect("append sapling cm");
                sapling_root_after_b1 = sapling_root_hash(&sapling_tree);

                let shielded_tx = Transaction {
                    f_overwintered: true,
                    version: 4,
                    version_group_id: SAPLING_VERSION_GROUP_ID,
                    vin: Vec::new(),
                    vout: Vec::new(),
                    lock_time: 0,
                    expiry_height: 0,
                    value_balance: 0,
                    shielded_spends: vec![SpendDescription {
                        cv: [0x11; 32],
                        anchor: sapling_empty_root_hash(),
                        nullifier: [0x21; 32],
                        rk: [0x31; 32],
                        zkproof: [0u8; GROTH_PROOF_SIZE],
                        spend_auth_sig: [0u8; 64],
                    }],
                    shielded_outputs: vec![OutputDescription {
                        cv: [0x12; 32],
                        cm,
                        ephemeral_key: [0x41; 32],
                        enc_ciphertext: [0u8; SAPLING_ENC_CIPHERTEXT_SIZE],
                        out_ciphertext: [0u8; SAPLING_OUT_CIPHERTEXT_SIZE],
                        zkproof: [0u8; GROTH_PROOF_SIZE],
                    }],
                    join_splits: vec![JoinSplit {
                        vpub_old: 0,
                        vpub_new: 0,
                        anchor: sprout_empty_root_hash(),
                        nullifiers: [[0x51; 32], [0x52; 32]],
                        commitments: [[0x61; 32], [0x62; 32]],
                        ephemeral_key: [0x71; 32],
                        random_seed: [0x81; 32],
                        macs: [[0x91; 32], [0x92; 32]],
                        proof: SproutProof::Groth([0u8; GROTH_PROOF_SIZE]),
                        ciphertexts: [[0u8; ZC_NOTE_CIPHERTEXT_SIZE]; 2],
                    }],
                    join_split_pub_key: [0u8; 32],
                    join_split_sig: [0u8; 64],
                    binding_sig: [0u8; 64],
                    fluxnode: None,
                };
                txs.push(shielded_tx);
            } else if height == 2 {
                // Spend against the Sapling anchor produced at height 1 and emit a new note.
                let cm2 = [0x02u8; 32];
                let node2 = sapling_node_from_hash(&cm2).expect("valid sapling cm2");
                sapling_tree.append(node2).expect("append sapling cm2");
                let spend_tx = Transaction {
                    f_overwintered: true,
                    version: 4,
                    version_group_id: SAPLING_VERSION_GROUP_ID,
                    vin: Vec::new(),
                    vout: Vec::new(),
                    lock_time: 0,
                    expiry_height: 0,
                    value_balance: 0,
                    shielded_spends: vec![SpendDescription {
                        cv: [0x13; 32],
                        anchor: sapling_root_after_b1,
                        nullifier: [0x22; 32],
                        rk: [0x32; 32],
                        zkproof: [0u8; GROTH_PROOF_SIZE],
                        spend_auth_sig: [0u8; 64],
                    }],
                    shielded_outputs: vec![OutputDescription {
                        cv: [0x14; 32],
                        cm: cm2,
                        ephemeral_key: [0x42; 32],
                        enc_ciphertext: [0u8; SAPLING_ENC_CIPHERTEXT_SIZE],
                        out_ciphertext: [0u8; SAPLING_OUT_CIPHERTEXT_SIZE],
                        zkproof: [0u8; GROTH_PROOF_SIZE],
                    }],
                    join_splits: Vec::new(),
                    join_split_pub_key: [0u8; 32],
                    join_split_sig: [0u8; 64],
                    binding_sig: [0u8; 64],
                    fluxnode: None,
                };
                txs.push(spend_tx);
            }

            let final_sapling_root = sapling_root_hash(&sapling_tree);
            let time = if height == 0 {
                prev_time
            } else {
                prev_time + 150
            };
            let bits = if height == 0 {
                0x200f_0f0f
            } else {
                cs.next_work_required_bits(&prev_hash, height, time as i64, &params.consensus)
                    .expect("bits")
            };
            let block = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: prev_hash,
                    merkle_root: merkle_root_for(&txs),
                    final_sapling_root,
                    time,
                    bits,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                transactions: txs,
            };
            let hash = block.header.hash();
            if height == 0 {
                params.consensus.hash_genesis_block = hash;
            }
            let bytes = block.consensus_encode().expect("encode block");
            let mut hdr_batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&block.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert header");
            cs.commit_batch(hdr_batch).expect("commit header");
            let batch = cs
                .connect_block(
                    &block,
                    height,
                    &params,
                    &flags,
                    false,
                    None,
                    None,
                    Some(&bytes),
                    None,
                )
                .expect("connect shielded block");
            cs.commit_batch(batch).expect("commit shielded block");
            prev_hash = hash;
            prev_time = time;
            blocks.push(block);
        }

        (cs, params, blocks, flags, dir)
    }

    #[test]
    fn assumeutxo_v2_commitment_matches_clean_shielded_replay_and_rejects_v1_domain() {
        let (src, params, blocks, flags, _src_dir) = build_shielded_regtest_chain();
        let tip_height = (blocks.len() - 1) as i32;
        let tip_hash = blocks.last().expect("tip").header.hash();

        // Confirm shielded columns and meta keys are actually populated in source chainstate.
        assert!(!src
            .store()
            .scan_prefix(Column::AnchorSprout, &[])
            .unwrap()
            .is_empty());
        assert!(!src
            .store()
            .scan_prefix(Column::AnchorSapling, &[])
            .unwrap()
            .is_empty());
        assert!(!src
            .store()
            .scan_prefix(Column::NullifierSprout, &[])
            .unwrap()
            .is_empty());
        assert!(!src
            .store()
            .scan_prefix(Column::NullifierSapling, &[])
            .unwrap()
            .is_empty());
        assert!(src
            .store()
            .get(Column::Meta, b"sprout_tree")
            .unwrap()
            .is_some());
        assert!(src
            .store()
            .get(Column::Meta, b"sapling_tree")
            .unwrap()
            .is_some());
        assert!(src
            .store()
            .get(Column::Meta, b"value_pools_v1")
            .unwrap()
            .is_some());

        // Compute legacy V1 partial UTXO+FluxNode commitment and verify V2 rejects it.
        let legacy_v1_commitment = {
            let snap = src.store().snapshot();
            let mut hasher = Sha256::new();
            hasher.update(b"FLUX_ASSUMEUTXO_STATE_V1");
            hasher.update(tip_height.to_le_bytes());
            hasher.update(tip_hash);
            for (tag, col) in [
                (1u8, Column::Utxo),
                (2u8, Column::Fluxnode),
                (3u8, Column::FluxnodeKey),
                (4u8, Column::FluxnodeDelegates),
            ] {
                hasher.update([tag]);
                let mut count = 0u64;
                let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
                    hasher.update((k.len() as u32).to_le_bytes());
                    hasher.update(k);
                    hasher.update((v.len() as u32).to_le_bytes());
                    hasher.update(v);
                    count += 1;
                    Ok(())
                };
                snap.for_each_prefix(col, &[], &mut visitor).unwrap();
                hasher.update(count.to_le_bytes());
            }
            let digest = hasher.finalize();
            let mut out = [0u8; 32];
            out.copy_from_slice(&digest);
            out
        };

        let v2_commitment =
            compute_state_commitment(src.store(), tip_height, tip_hash).expect("v2 commitment");
        assert_ne!(
            v2_commitment, legacy_v1_commitment,
            "V2 commitment must not equal legacy V1 UTXO-only commitment"
        );

        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export shielded snapshot");
        let file_sha_hex = format_sha256_hex(&exported.file_sha256);

        // Pinning the old V1 commitment in a checkpoint must fail V2 activation.
        let v1_cp = AssumeUtxoCheckpoint {
            network: Network::Regtest,
            height: tip_height,
            block_hash: tip_hash,
            file_sha256: exported.file_sha256,
            state_commitment: Some(legacy_v1_commitment),
        };
        let reject_dir = tempfile::tempdir().expect("reject dir");
        let (_reject_store, reject_dst) =
            make_test_chainstate(reject_dir.path(), ChainStateOptions::standard());
        let err = activate_assumeutxo_snapshot(
            &reject_dst,
            &params,
            Cursor::new(&snap_bytes),
            None,
            &[v1_cp],
        )
        .expect_err("legacy V1 commitment must be rejected under V2");
        assert!(matches!(err, AssumeUtxoError::CheckpointMismatch(_)));

        // Clean V2 activation + shadow genesis replay must match bit-for-bit.
        let dst_dir = tempfile::tempdir().expect("dst dir");
        let (dst_store, dst) = make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());
        let (_summary, state) = activate_assumeutxo_snapshot(
            &dst,
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha_hex),
            &[],
        )
        .expect("activate clean shielded snapshot");
        assert_eq!(state.snapshot_state_commitment, v2_commitment);

        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let (_shadow_store, shadow) =
            make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());
        let mut validator =
            BackgroundChainValidator::new(Arc::clone(&dst_store), shadow, params, flags, state)
                .expect("validator");
        let outcome = validator
            .validate_blocks(blocks.iter())
            .expect("validate shielded chain");
        assert_eq!(
            outcome,
            BackgroundStepOutcome::Verified {
                height: tip_height,
                block_hash: tip_hash,
                state_commitment: v2_commitment,
            }
        );
        assert_eq!(
            dst.assumeutxo_state().unwrap().unwrap().status,
            AssumeUtxoStatus::Verified
        );
    }

    #[test]
    fn assumeutxo_v2_commitment_distinguishes_missing_vs_empty_meta_keys() {
        let store_missing = MemoryStore::new();
        let store_empty = MemoryStore::new();
        store_empty
            .put(Column::Meta, b"sapling_tree", &[])
            .expect("put empty sapling_tree");

        let c_missing =
            compute_state_commitment(&store_missing, 10, [0x42; 32]).expect("commit missing");
        let c_empty = compute_state_commitment(&store_empty, 10, [0x42; 32]).expect("commit empty");
        assert_ne!(
            c_missing, c_empty,
            "missing meta key must hash differently from present empty meta key"
        );
    }

    #[test]
    fn assumeutxo_catches_tampering_across_all_shielded_columns_and_meta_keys() {
        enum TamperCase {
            SaplingNullifier,
            SaplingAnchor,
            SproutNullifier,
            SproutAnchor,
            SaplingTreeMeta,
            SproutTreeMeta,
            ValuePoolsMeta,
            UtxoStatsMeta,
        }

        let cases = [
            ("SaplingNullifier", TamperCase::SaplingNullifier),
            ("SaplingAnchor", TamperCase::SaplingAnchor),
            ("SproutNullifier", TamperCase::SproutNullifier),
            ("SproutAnchor", TamperCase::SproutAnchor),
            ("sapling_tree", TamperCase::SaplingTreeMeta),
            ("sprout_tree", TamperCase::SproutTreeMeta),
            ("value_pools_v1", TamperCase::ValuePoolsMeta),
            ("utxo_stats_v1", TamperCase::UtxoStatsMeta),
        ];

        for (label, case) in cases {
            let (src, params, blocks, flags, _src_dir) = build_shielded_regtest_chain();
            let tip_height = (blocks.len() - 1) as i32;
            let tip_hash = blocks.last().expect("tip").header.hash();
            let clean_commitment = compute_state_commitment(src.store(), tip_height, tip_hash)
                .expect("clean commitment");

            let mut tamper = WriteBatch::new();
            match case {
                TamperCase::SaplingNullifier => {
                    tamper.put(Column::NullifierSapling, [0xee; 32], []);
                }
                TamperCase::SaplingAnchor => {
                    tamper.put(Column::AnchorSapling, [0xed; 32], []);
                }
                TamperCase::SproutNullifier => {
                    tamper.put(Column::NullifierSprout, [0xec; 32], []);
                }
                TamperCase::SproutAnchor => {
                    tamper.put(Column::AnchorSprout, [0xeb; 32], vec![0x01, 0x02, 0x03]);
                }
                TamperCase::SaplingTreeMeta => {
                    let forged = crate::shielded::sapling_tree_to_bytes(
                        &crate::shielded::empty_sapling_tree(),
                    )
                    .expect("encode forged sapling_tree");
                    tamper.put(Column::Meta, b"sapling_tree", forged);
                }
                TamperCase::SproutTreeMeta => {
                    let forged = crate::shielded::sprout_tree_to_bytes(
                        &crate::shielded::empty_sprout_tree(),
                    )
                    .expect("encode forged sprout_tree");
                    tamper.put(Column::Meta, b"sprout_tree", forged);
                }
                TamperCase::ValuePoolsMeta => {
                    let mut bytes = src
                        .store()
                        .get(Column::Meta, b"value_pools_v1")
                        .unwrap()
                        .expect("value_pools_v1 present");
                    bytes[0] ^= 0x01;
                    tamper.put(Column::Meta, b"value_pools_v1", bytes);
                }
                TamperCase::UtxoStatsMeta => {
                    let mut bytes = src
                        .store()
                        .get(Column::Meta, b"utxo_stats_v1")
                        .unwrap()
                        .expect("utxo_stats_v1 present");
                    bytes[0] ^= 0x01;
                    tamper.put(Column::Meta, b"utxo_stats_v1", bytes);
                }
            }
            src.commit_batch(tamper).expect("apply tamper");

            let tampered_commitment = compute_state_commitment(src.store(), tip_height, tip_hash)
                .expect("tampered commitment");
            assert_ne!(
                tampered_commitment, clean_commitment,
                "tampering {label} must change V2 state commitment"
            );

            let mut snap_bytes = Vec::new();
            let exported = src
                .export_snapshot(Network::Regtest, &mut snap_bytes)
                .expect("export tampered snapshot");
            let file_sha_hex = format_sha256_hex(&exported.file_sha256);

            let dst_dir = tempfile::tempdir().expect("dst dir");
            let (dst_store, dst) =
                make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());
            let (_summary, state) = activate_assumeutxo_snapshot(
                &dst,
                &params,
                Cursor::new(&snap_bytes),
                Some(&file_sha_hex),
                &[],
            )
            .expect("activate tampered snapshot");

            let shadow_dir = tempfile::tempdir().expect("shadow dir");
            let (_shadow_store, shadow) =
                make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());
            let mut validator =
                BackgroundChainValidator::new(Arc::clone(&dst_store), shadow, params, flags, state)
                    .expect("validator");

            let outcome = validator
                .validate_blocks(blocks.iter())
                .expect("validate tampered snapshot");
            match outcome {
                BackgroundStepOutcome::Mismatch(reason) => {
                    assert!(
                        reason.contains("state commitment mismatch"),
                        "tampering {label} expected commitment mismatch, got: {reason}"
                    );
                }
                other => panic!("tampering {label} must yield Mismatch, got {other:?}"),
            }
            assert!(
                dst.assumeutxo_mismatch_detected().expect("check mismatch"),
                "tampering {label} must persist Mismatch status"
            );
        }
    }

    struct FaultyStore {
        inner: MemoryStore,
        fail_best_block_get_countdown: Mutex<usize>,
        fail_write_batch: std::sync::atomic::AtomicBool,
    }

    impl FaultyStore {
        fn new() -> Self {
            Self {
                inner: MemoryStore::new(),
                fail_best_block_get_countdown: Mutex::new(0),
                fail_write_batch: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl KeyValueStore for FaultyStore {
        fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            if column == Column::Meta && key == META_BEST_BLOCK_KEY {
                let mut countdown = self
                    .fail_best_block_get_countdown
                    .lock()
                    .expect("countdown lock");
                if *countdown > 0 {
                    let prev = *countdown;
                    *countdown -= 1;
                    if prev == 1 {
                        return Err(StoreError::Backend(
                            "simulated transient disk read failure in connect_block".to_string(),
                        ));
                    }
                }
            }
            self.inner.get(column, key)
        }

        fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            self.inner.put(column, key, value)
        }

        fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
            self.inner.delete(column, key)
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

        fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
            if self
                .fail_write_batch
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StoreError::Backend(
                    "simulated transient disk write failure".to_string(),
                ));
            }
            self.inner.write_batch(batch)
        }
    }

    #[test]
    fn assumeutxo_transient_storage_errors_do_not_mark_mismatch_and_retry_cleanly() {
        let (src, params, blocks, flags, _src_dir) = build_regtest_chain(3);
        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export snapshot");
        let file_sha_hex = format_sha256_hex(&exported.file_sha256);

        let dst_dir = tempfile::tempdir().expect("dst dir");
        let primary_store = Arc::new(FaultyStore::new());
        let dst = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&primary_store),
            FlatFileStore::new(dst_dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new(dst_dir.path().join("undo"), 1024 * 1024).expect("undo"),
            4096,
            ChainStateOptions::standard(),
        );
        let (_summary, state) = activate_assumeutxo_snapshot(
            &dst,
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha_hex),
            &[],
        )
        .expect("activate");

        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let shadow_store = Arc::new(FaultyStore::new());
        let shadow = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&shadow_store),
            FlatFileStore::new(shadow_dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new(shadow_dir.path().join("undo"), 1024 * 1024).expect("undo"),
            4096,
            ChainStateOptions::lite(),
        );
        let mut validator = BackgroundChainValidator::new(
            Arc::clone(&primary_store),
            shadow,
            params,
            flags,
            state.clone(),
        )
        .expect("validator");

        // 1. Validate genesis cleanly.
        assert_eq!(
            validator
                .validate_next_block(&blocks[0], None)
                .expect("block 0"),
            BackgroundStepOutcome::Validated {
                height: 0,
                target_height: 3,
            }
        );

        // 2. Inject a transient read failure inside `connect_block` for block 1 (countdown=2
        //    lets `next_height()` read #1 succeed and fails `connect_block()` read #2).
        *shadow_store
            .fail_best_block_get_countdown
            .lock()
            .expect("countdown lock") = 2;
        let err = validator
            .validate_next_block(&blocks[1], None)
            .expect_err("transient shadow connect_block read failure must error");
        assert!(
            matches!(
                err,
                AssumeUtxoError::TransientIo {
                    height: Some(1),
                    ..
                }
            ),
            "expected TransientIo at height 1 from connect_block read error, got {err:?}"
        );
        assert!(err.is_transient());
        assert_eq!(validator.state().status, AssumeUtxoStatus::ActiveValidating);
        assert!(
            !dst.assumeutxo_mismatch_detected().expect("check mismatch"),
            "transient connect_block storage error must NOT mark Mismatch"
        );

        // 3. Inject a transient write failure on shadow store during block 1 commit.
        shadow_store
            .fail_write_batch
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = validator
            .validate_next_block(&blocks[1], None)
            .expect_err("transient shadow write failure must error");
        assert!(
            matches!(
                err,
                AssumeUtxoError::TransientIo {
                    height: Some(1),
                    ..
                }
            ),
            "expected TransientIo at height 1, got {err:?}"
        );
        assert!(err.is_transient());
        assert_eq!(validator.state().status, AssumeUtxoStatus::ActiveValidating);
        assert!(
            !dst.assumeutxo_mismatch_detected().expect("check mismatch"),
            "transient storage error must NOT mark Mismatch"
        );

        // Clear fault and retry block 1 + block 2.
        shadow_store
            .fail_write_batch
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            validator
                .validate_next_block(&blocks[1], None)
                .expect("retry block 1"),
            BackgroundStepOutcome::Validated {
                height: 1,
                target_height: 3,
            }
        );
        assert_eq!(
            validator
                .validate_next_block(&blocks[2], None)
                .expect("block 2"),
            BackgroundStepOutcome::Validated {
                height: 2,
                target_height: 3,
            }
        );

        // 3. Inject a transient write failure on primary store during finalization at block 3.
        primary_store
            .fail_write_batch
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = validator
            .validate_next_block(&blocks[3], None)
            .expect_err("transient primary persist failure must error");
        assert!(err.is_transient());
        assert_eq!(validator.state().status, AssumeUtxoStatus::ActiveValidating);
        assert!(
            !dst.assumeutxo_mismatch_detected().expect("check mismatch"),
            "transient persist failure must NOT mark Mismatch"
        );

        // Clear fault and finalize via finalize_if_complete().
        primary_store
            .fail_write_batch
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let outcome = validator
            .finalize_if_complete()
            .expect("retry finalize")
            .expect("completed");
        assert_eq!(
            outcome,
            BackgroundStepOutcome::Verified {
                height: 3,
                block_hash: blocks[3].header.hash(),
                state_commitment: state.snapshot_state_commitment,
            }
        );
        assert_eq!(
            dst.assumeutxo_state().unwrap().unwrap().status,
            AssumeUtxoStatus::Verified
        );
    }

    #[test]
    fn assumeutxo_genuine_consensus_validation_error_marks_permanent_mismatch() {
        let (src, params, blocks, flags, _src_dir) = build_regtest_chain(3);
        let mut snap_bytes = Vec::new();
        let exported = src
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export snapshot");
        let file_sha_hex = format_sha256_hex(&exported.file_sha256);

        let dst_dir = tempfile::tempdir().expect("dst dir");
        let (dst_store, dst) = make_test_chainstate(dst_dir.path(), ChainStateOptions::standard());
        let (_summary, state) = activate_assumeutxo_snapshot(
            &dst,
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha_hex),
            &[],
        )
        .expect("activate");

        // Build an invalid block at height 3 whose coinbase overpays the block subsidy, and point
        // the primary store's HeightIndex at height 3 to this invalid block hash (simulating a
        // malicious snapshot built on top of an inflation block).
        let bad_cb = make_coinbase(
            3,
            block_subsidy(3, &params.consensus) + 100_000_000,
            vec![0x53],
        );
        let bad_txid = bad_cb.txid().expect("bad txid");
        let bad_block3 = Block {
            header: BlockHeader {
                merkle_root: bad_txid,
                ..blocks[3].header.clone()
            },
            transactions: vec![bad_cb],
        };
        let bad_hash3 = bad_block3.header.hash();
        dst_store
            .put(Column::HeightIndex, &3i32.to_le_bytes(), &bad_hash3)
            .expect("point height 3 at bad ancestor");

        let shadow_dir = tempfile::tempdir().expect("shadow dir");
        let (_shadow_store, shadow) =
            make_test_chainstate(shadow_dir.path(), ChainStateOptions::lite());
        let mut validator =
            BackgroundChainValidator::new(Arc::clone(&dst_store), shadow, params, flags, state)
                .expect("validator");

        for b in &blocks[..3] {
            validator.validate_next_block(b, None).expect("prefix");
        }
        let outcome = validator
            .validate_next_block(&bad_block3, None)
            .expect("genuine validation failure must record Mismatch");
        match outcome {
            BackgroundStepOutcome::Mismatch(reason) => {
                assert!(
                    reason.contains("consensus validation failed")
                        && reason.contains("coinbase pays too much"),
                    "unexpected mismatch reason: {reason}"
                );
            }
            other => panic!("expected Mismatch, got {other:?}"),
        }
        assert!(dst.assumeutxo_mismatch_detected().expect("mismatch flag"));
    }
}
