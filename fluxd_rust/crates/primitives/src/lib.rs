//! Core block/transaction types and consensus serialization.

pub mod address;
pub mod block;
pub mod compact_block;
pub mod encoding;
pub mod hash;
pub mod merkleblock;
pub mod outpoint;
pub mod transaction;

pub use address::{
    address_to_script_pubkey, script_pubkey_to_address, secret_key_to_wif, wif_to_secret_key,
    AddressError,
};
pub use block::{Block, BlockHeader, CompactBlockHeader};
pub use compact_block::{
    siphash24_uint256, BlockTransactions, BlockTransactionsRequest, CompactBlock,
    CompactBlockStatus, PartiallyDownloadedBlock, PrefilledTransaction,
};
pub use hash::{sha256, sha256d};
pub use merkleblock::{MerkleBlock, PartialMerkleTree};
pub use outpoint::OutPoint;
pub use transaction::{
    JoinSplit, OutputDescription, SpendDescription, SproutProof, Transaction,
    TransactionDecodeError, TransactionEncodeError, TxIn, TxOut,
};
