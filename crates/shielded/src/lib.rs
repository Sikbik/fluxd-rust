mod params;
mod sprout;
mod verify;

use std::fmt;

#[cfg(feature = "fetch-params")]
pub use params::fetch_params;
pub use params::{
    default_params_dir, load_embedded_params, load_params, load_proving_params, sapling_prover,
    sprout_param_path, ParamPaths, SaplingProver,
};
pub use sprout::{
    dummy_auth_path, dummy_joinsplit_input, joinsplit_hsig, prove_joinsplit, sprout_proving_key,
    JoinSplitKeypair, SproutEncryptedNote, SproutError, SproutJoinSplitInput,
    SproutJoinSplitOutput, SproutJoinSplitResult, SproutNote, SproutNotePlaintext,
    SproutPaymentAddress, SproutSpendingKey, ZCNoteDecryption, ZCNoteEncryption,
    SPROUT_ENCRYPTED_NOTE_SIZE, SPROUT_WITNESS_PATH_SIZE, ZC_NOTEPLAINTEXT_SIZE,
};
pub use verify::{verify_transaction, ShieldedParams};

#[derive(Debug)]
pub enum ShieldedError {
    Io(std::io::Error),
    MissingParams(String),
    InvalidParams(String),
    Download(String),
    Sighash(String),
    InvalidTransaction(&'static str),
    UnsupportedProof(&'static str),
}

impl fmt::Display for ShieldedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShieldedError::Io(err) => write!(f, "{err}"),
            ShieldedError::MissingParams(message) => write!(f, "{message}"),
            ShieldedError::InvalidParams(message) => write!(f, "{message}"),
            ShieldedError::Download(message) => write!(f, "{message}"),
            ShieldedError::Sighash(message) => write!(f, "{message}"),
            ShieldedError::InvalidTransaction(message) => write!(f, "{message}"),
            ShieldedError::UnsupportedProof(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ShieldedError {}

impl From<std::io::Error> for ShieldedError {
    fn from(err: std::io::Error) -> Self {
        ShieldedError::Io(err)
    }
}
