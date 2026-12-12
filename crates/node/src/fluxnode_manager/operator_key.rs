//! Operator identities are selected at setup. An independent key uses the
//! existing custom-key slot so backups and older readers keep the same key.
use super::*;

pub(crate) const SSP_KEY_ADVICE: &str =
    "SSP compatibility keys share wallet key material. Use a separate operator key for new nodes.";
pub(crate) const CUSTOM_KEY_ADVICE: &str =
    "Back up the wallet bundle. The seed alone cannot restore this operator key.";
pub(super) const CHOOSE: &str =
    "Choose an SSP operator key in Setup. Use generate for a separate key, supply a custom key, or choose ssp-bip48 to keep a compatible identity.";

/// Describe only a key source supported by the observed collateral.
/// A saved fingerprint alone cannot establish ownership during sync.
pub(crate) fn key_source(custom: bool, is_ssp: bool, deterministic: bool) -> &'static str {
    match (custom, is_ssp, deterministic) {
        (true, _, _) => "custom",
        (_, true, true) => "ssp-bip48",
        (_, true, false) => "unconfigured-ssp",
        (_, false, true) => "hd-seed",
        (_, false, false) => "unconfigured",
    }
}

pub(crate) fn key_advice(source: &str) -> Option<&'static str> {
    match source {
        "ssp-bip48" => Some(SSP_KEY_ADVICE),
        "custom" => Some(CUSTOM_KEY_ADVICE),
        "unconfigured-ssp" => Some(CHOOSE),
        _ => None,
    }
}

pub(crate) enum NodeKeyUpdate {
    Keep,
    Generate,
    SspCompatible,
    Clear,
    Import(Zeroizing<String>),
}

pub(super) enum KeyEdit {
    Keep,
    Set(Option<Zeroizing<String>>),
}

impl NodeKeyUpdate {
    pub(super) fn resolve(
        self,
        existing: Option<&ManagedFluxnodeRecord>,
        network: Network,
        is_ssp: bool,
    ) -> Result<KeyEdit, String> {
        let has_custom = existing.is_some_and(|n| n.custom_node_wif.is_some());
        let needs_choice = is_ssp && !existing.is_some_and(|node| node.is_ssp) && !has_custom;
        match self {
            Self::Keep | Self::Clear if needs_choice => Err(CHOOSE.into()),
            Self::Keep => Ok(KeyEdit::Keep),
            Self::Clear => Ok(KeyEdit::Set(None)),
            Self::SspCompatible if !is_ssp => Err("SSP ownership must be confirmed first.".into()),
            Self::Generate | Self::SspCompatible if has_custom => {
                Err("A custom operator key is already saved. No changes made.".into())
            }
            Self::SspCompatible => Ok(KeyEdit::Set(None)),
            Self::Generate => {
                // Generate only on explicit request, under the caller's store lock.
                // Never return the plaintext in the setup response or in logs.
                let mut secret = crate::crypto_rng::generate_secp256k1_secret()?;
                let bytes = Zeroizing::new(secret.secret_bytes());
                secret.non_secure_erase();
                let key = Zeroizing::new(secret_key_to_wif(&bytes, network, true));
                Ok(KeyEdit::Set(Some(key)))
            }
            Self::Import(raw) => {
                let wif = raw.trim();
                let (mut bytes, _) = wif_to_secret_key(wif, network).map_err(|_| {
                    "invalid custom FluxNode private key (expected valid WIF for active network)"
                        .to_string()
                })?;
                let checked = SecretKey::from_slice(&bytes);
                bytes.zeroize();
                let mut key =
                    checked.map_err(|_| "custom FluxNode private key scalar out of range")?;
                key.non_secure_erase();
                Ok(KeyEdit::Set(Some(Zeroizing::new(wif.to_string()))))
            }
        }
    }
}
