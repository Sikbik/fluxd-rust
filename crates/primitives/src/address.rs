//! Base58 address decoding and script construction.

use fluxd_consensus::Network;
use zeroize::Zeroizing;

#[derive(Debug)]
pub enum AddressError {
    InvalidLength,
    InvalidCharacter,
    InvalidChecksum,
    UnknownPrefix,
}

pub fn address_to_script_pubkey(address: &str, network: Network) -> Result<Vec<u8>, AddressError> {
    let payload = base58check_decode(address)?;
    let (pubkey_prefix, script_prefix) = network_prefixes(network);

    if payload.starts_with(pubkey_prefix) {
        let hash = &payload[pubkey_prefix.len()..];
        if hash.len() != 20 {
            return Err(AddressError::InvalidLength);
        }
        return Ok(p2pkh_script(hash));
    }
    if payload.starts_with(script_prefix) {
        let hash = &payload[script_prefix.len()..];
        if hash.len() != 20 {
            return Err(AddressError::InvalidLength);
        }
        return Ok(p2sh_script(hash));
    }

    Err(AddressError::UnknownPrefix)
}

pub fn script_pubkey_to_address(script: &[u8], network: Network) -> Option<String> {
    let (pubkey_prefix, script_prefix) = network_prefixes(network);
    if is_p2pkh(script) {
        let hash = &script[3..23];
        let mut payload = Vec::with_capacity(pubkey_prefix.len() + hash.len());
        payload.extend_from_slice(pubkey_prefix);
        payload.extend_from_slice(hash);
        return Some(base58check_encode(&payload));
    }
    if is_p2sh(script) {
        let hash = &script[2..22];
        let mut payload = Vec::with_capacity(script_prefix.len() + hash.len());
        payload.extend_from_slice(script_prefix);
        payload.extend_from_slice(hash);
        return Some(base58check_encode(&payload));
    }
    None
}

pub fn secret_key_to_wif(secret: &[u8; 32], network: Network, compressed: bool) -> String {
    let prefix = match network {
        Network::Mainnet => 0x80,
        Network::Testnet | Network::Regtest => 0xEF,
    };
    let mut payload = Zeroizing::new(Vec::with_capacity(
        1 + secret.len() + usize::from(compressed),
    ));
    payload.push(prefix);
    payload.extend_from_slice(secret);
    if compressed {
        payload.push(0x01);
    }
    base58check_encode(&payload)
}

pub fn wif_to_secret_key(wif: &str, network: Network) -> Result<([u8; 32], bool), AddressError> {
    let payload = base58check_decode(wif)?;
    if payload.is_empty() {
        return Err(AddressError::InvalidLength);
    }

    let expected_prefix = match network {
        Network::Mainnet => 0x80,
        Network::Testnet | Network::Regtest => 0xEF,
    };
    if payload[0] != expected_prefix {
        return Err(AddressError::UnknownPrefix);
    }

    if payload.len() == 33 {
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&payload[1..33]);
        return Ok((secret, false));
    }

    if payload.len() == 34 && payload[33] == 0x01 {
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&payload[1..33]);
        return Ok((secret, true));
    }

    Err(AddressError::InvalidLength)
}

fn network_prefixes(network: Network) -> (&'static [u8], &'static [u8]) {
    match network {
        Network::Mainnet => (&[0x1C, 0xB8], &[0x1C, 0xBD]),
        Network::Testnet | Network::Regtest => (&[0x1D, 0x25], &[0x1C, 0xBA]),
    }
}

fn p2pkh_script(hash: &[u8]) -> Vec<u8> {
    const OP_DUP: u8 = 0x76;
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUALVERIFY: u8 = 0x88;
    const OP_CHECKSIG: u8 = 0xac;

    let mut script = Vec::with_capacity(25);
    script.push(OP_DUP);
    script.push(OP_HASH160);
    script.push(0x14);
    script.extend_from_slice(hash);
    script.push(OP_EQUALVERIFY);
    script.push(OP_CHECKSIG);
    script
}

fn p2sh_script(hash: &[u8]) -> Vec<u8> {
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUAL: u8 = 0x87;

    let mut script = Vec::with_capacity(23);
    script.push(OP_HASH160);
    script.push(0x14);
    script.extend_from_slice(hash);
    script.push(OP_EQUAL);
    script
}

fn is_p2pkh(script: &[u8]) -> bool {
    script.len() == 25
        && script[0] == 0x76
        && script[1] == 0xa9
        && script[2] == 0x14
        && script[23] == 0x88
        && script[24] == 0xac
}

fn is_p2sh(script: &[u8]) -> bool {
    script.len() == 23 && script[0] == 0xa9 && script[1] == 0x14 && script[22] == 0x87
}

/// Decode the entire payload, including its prefix. Callers validate their own network and length.
pub fn base58check_decode(input: &str) -> Result<Zeroizing<Vec<u8>>, AddressError> {
    use bs58::decode::Error;

    // WIF and Sprout keys can leave partial bytes even when decoding fails.
    let mut payload = Zeroizing::new(Vec::new());
    bs58::decode(input)
        .with_check(None)
        .onto(&mut *payload)
        .map_err(|err| match err {
            Error::InvalidCharacter { .. } | Error::NonAsciiCharacter { .. } => {
                AddressError::InvalidCharacter
            }
            Error::InvalidChecksum { .. } => AddressError::InvalidChecksum,
            _ => AddressError::InvalidLength,
        })?;
    Ok(payload)
}

pub fn base58check_encode(payload: &[u8]) -> String {
    bs58::encode(payload).with_check().into_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wif_rejects_invalid_secret_lengths_and_compression_flag() {
        for len in [32, 34, 35] {
            let payload = vec![0x80; len];
            assert!(matches!(
                wif_to_secret_key(&base58check_encode(&payload), Network::Mainnet),
                Err(AddressError::InvalidLength)
            ));
        }
    }

    #[test]
    fn base58check_preserves_address_prefix_length_and_checksum_errors() {
        for (address, script) in [
            (
                "t1Hsc1LR8yKnbbe3twRp88p6vFfC5t7DLbs",
                p2pkh_script(&[0; 20]),
            ),
            ("t3JZcvsuaXE6ygokL4XUiZSTrQBUoPYFnXJ", p2sh_script(&[0; 20])),
        ] {
            assert_eq!(
                script_pubkey_to_address(&script, Network::Mainnet).as_deref(),
                Some(address)
            );
            assert_eq!(
                address_to_script_pubkey(address, Network::Mainnet).unwrap(),
                script
            );
            assert!(matches!(
                address_to_script_pubkey(address, Network::Regtest),
                Err(AddressError::UnknownPrefix)
            ));
        }
        for len in [19, 21] {
            let mut payload = vec![0x1c, 0xb8];
            payload.resize(2 + len, 0);
            assert!(matches!(
                address_to_script_pubkey(&base58check_encode(&payload), Network::Mainnet),
                Err(AddressError::InvalidLength)
            ));
        }
        assert!(matches!(
            base58check_decode("111"),
            Err(AddressError::InvalidLength)
        ));
        assert!(matches!(
            base58check_decode("1111"),
            Err(AddressError::InvalidChecksum)
        ));
        for bad in ["0", "1I", "O", "l", "é", " 111", "111\n"] {
            assert!(matches!(
                base58check_decode(bad),
                Err(AddressError::InvalidCharacter)
            ));
        }
    }
}
