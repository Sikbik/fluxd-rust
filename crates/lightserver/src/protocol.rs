use fluxd_consensus::Hash256;
use fluxd_primitives::hash::{scripthash_from_script_pubkey, sha256d_chunks};
use serde_json::Value;

/// HTTP response returned by the Esplora route handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EsploraResponse {
    pub status: &'static str,
    pub content_type: &'static str,
    pub body: String,
}

impl EsploraResponse {
    pub fn ok_text(body: impl Into<String>) -> Self {
        Self {
            status: "200 OK",
            content_type: "text/plain; charset=utf-8",
            body: body.into(),
        }
    }

    pub fn ok_json(value: &Value) -> Self {
        match serde_json::to_string(value) {
            Ok(body) => Self {
                status: "200 OK",
                content_type: "application/json",
                body,
            },
            Err(err) => Self::internal_error(format!("json encode failed: {err}")),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: "400 Bad Request",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: "404 Not Found",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn method_not_allowed(message: impl Into<String>) -> Self {
        Self {
            status: "405 Method Not Allowed",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self {
            status: "413 Payload Too Large",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self {
            status: "429 Too Many Requests",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: "503 Service Unavailable",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self {
            status: "500 Internal Server Error",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }
}

/// Computes the lowercase 64-character Electrum scripthash hex string for `script`.
pub fn scripthash_hex_from_script_pubkey(script: &[u8]) -> String {
    encode_hex(&scripthash_from_script_pubkey(script))
}

/// Converts an Electrum wire-order scripthash (`reversed(sha256(spk))`) back into the
/// internal `sha256(spk)` key used by `Column::AddressOutpoint` and `Column::AddressDelta`.
pub fn index_key_from_scripthash(scripthash: &[u8; 32]) -> Hash256 {
    let mut key = *scripthash;
    key.reverse();
    key
}

/// Parses a strict 64-hex-character Electrum scripthash into its 32-byte representation.
pub fn parse_electrum_scripthash(input: &str) -> Result<[u8; 32], String> {
    let bytes = decode_strict_32_hex(input).ok_or_else(|| "invalid scripthash".to_string())?;
    Ok(bytes)
}

/// Parses a strict 64-hex-character big-endian display hash (txid/block hash) into
/// internal little-endian `Hash256`.
pub fn parse_strict_hash256(input: &str) -> Result<Hash256, String> {
    let mut bytes = decode_strict_32_hex(input).ok_or_else(|| "invalid hash".to_string())?;
    bytes.reverse();
    Ok(bytes)
}

fn decode_strict_32_hex(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 || !input.is_ascii() {
        return None;
    }
    let raw = input.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(raw[idx * 2])?;
        let lo = hex_nibble(raw[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub use fluxd_primitives::hash::hex_encode as encode_hex;

pub fn decode_hex(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    fluxd_primitives::hash::hex_decode(trimmed).ok()
}

/// Computes the Bitcoin/Flux SHA-256d merkle proof branch and root for leaf index `pos`.
pub fn compute_merkle_branch(hashes: &[Hash256], pos: usize) -> Option<(Vec<Hash256>, Hash256)> {
    if hashes.is_empty() || pos >= hashes.len() {
        return None;
    }
    let mut level = hashes.to_vec();
    let mut idx = pos;
    let mut branch = Vec::new();
    while level.len() > 1 {
        if !level.len().is_multiple_of(2) {
            if let Some(&last) = level.last() {
                level.push(last);
            }
        }
        branch.push(level[idx ^ 1]);
        let mut next = Vec::with_capacity(level.len() / 2);
        for [left, right] in level.as_chunks::<2>().0 {
            next.push(sha256d_chunks(&[left, right]));
        }
        level = next;
        idx /= 2;
    }
    Some((branch, level[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_primitives::hash::sha256;
    #[test]
    fn electrum_scripthash_matches_protocol_test_vectors() {
        // Satoshi genesis P2PKH scriptPubKey (1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa).
        let genesis_p2pkh =
            decode_hex("76a91462e907b15cbf27d5425399ebf6f0fb50ebb88f1888ac").expect("decode p2pkh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&genesis_p2pkh),
            "8b01df4e368ea28f8dc0423bcf7a4923e3a12d307c875e47a0cfbf90b5c39161"
        );

        // Standard ElectrumX documentation P2PKH vector.
        let doc_p2pkh = decode_hex("76a91412ab8dc588ca9d5787dde7eb29569da63c3a238c88ac")
            .expect("decode doc p2pkh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&doc_p2pkh),
            "d71ed039e053a393120487d7526b4416c00f38cbaf43716de918b435c629112c"
        );

        // Standard P2SH scriptPubKey (OP_HASH160 <20 zero bytes> OP_EQUAL).
        let p2sh_zeros =
            decode_hex("a914000000000000000000000000000000000000000087").expect("decode p2sh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&p2sh_zeros),
            "b9901801e6435ab955aaa1951eb893427b547122992a2348b953ad414bc7ad7f"
        );

        // Round-trip from Electrum scripthash back to AddressIndex internal sha256 key.
        let sh = scripthash_from_script_pubkey(&genesis_p2pkh);
        assert_eq!(index_key_from_scripthash(&sh), sha256(&genesis_p2pkh));
    }

    #[test]
    fn merkle_branch_verifies_for_odd_and_even_tx_counts() {
        for count in [1usize, 2, 3, 4, 5, 7] {
            let leaves: Vec<Hash256> = (0..count).map(|i| sha256(&[i as u8])).collect();
            for pos in 0..count {
                let (branch, root) = compute_merkle_branch(&leaves, pos).expect("merkle branch");
                let mut cur = leaves[pos];
                let mut idx = pos;
                for sibling in &branch {
                    cur = if idx.is_multiple_of(2) {
                        sha256d_chunks(&[&cur, sibling])
                    } else {
                        sha256d_chunks(&[sibling, &cur])
                    };
                    idx /= 2;
                }
                assert_eq!(cur, root, "mismatch for count={count}, pos={pos}");
            }
        }
    }
}
