//! UTXO set logic backed by the storage trait.

use fluxd_primitives::encoding::{DecodeError, Decoder, Encoder};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch};

pub const OUTPOINT_KEY_LEN: usize = 36;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UtxoEntry {
    pub value: i64,
    pub script_pubkey: Vec<u8>,
    pub height: u32,
    pub is_coinbase: bool,
    /// Optional RPC metadata. A v1 coin or undo record has no version suffix.
    pub tx_version: Option<i32>,
}

impl UtxoEntry {
    pub fn encode(&self) -> Vec<u8> {
        let mut encoder = Encoder::with_capacity(self.script_pubkey.len() + 17);
        encoder.write_i64_le(self.value);
        encoder.write_var_bytes(&self.script_pubkey);
        encoder.write_u32_le(self.height);
        encoder.write_u8(u8::from(self.is_coinbase));
        // V2 leaves the v1 consensus fields intact. Common versions cost one
        // extra byte. Old readers reject the suffix instead of silently
        // treating a non-coinbase output as subject to maturity rules.
        match self.tx_version {
            None => {}
            Some(version @ 1..=126) => encoder.write_u8(0x80 | version as u8),
            Some(version) => {
                encoder.write_u8(0xff);
                encoder.write_i32_le(version);
            }
        }
        encoder.into_inner()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let value = decoder.read_i64_le()?;
        let script_pubkey = decoder.read_var_bytes()?;
        let height = decoder.read_u32_le()?;
        let (is_coinbase, tx_version) =
            Self::decode_tail(&bytes[bytes.len() - decoder.remaining()..])?;
        Ok(Self {
            value,
            script_pubkey,
            height,
            is_coinbase,
            tx_version,
        })
    }

    fn decode_tail(bytes: &[u8]) -> Result<(bool, Option<i32>), DecodeError> {
        let (&flag, suffix) = bytes.split_first().ok_or(DecodeError::UnexpectedEof)?;
        if flag > 1 {
            return Err(DecodeError::InvalidData("invalid UTXO coinbase flag"));
        }
        let version = match suffix {
            [] => None,
            [tag @ 0x81..=0xfe] => Some(i32::from(tag & 0x7f)),
            [0xff, a, b, c, d] => {
                let version = i32::from_le_bytes([*a, *b, *c, *d]);
                if (1..=126).contains(&version) {
                    return Err(DecodeError::InvalidData("noncanonical UTXO version"));
                }
                Some(version)
            }
            _ => return Err(DecodeError::InvalidData("invalid UTXO version")),
        };
        Ok((flag != 0, version))
    }

    /// Consensus commitments exclude optional transaction version metadata.
    /// This keeps old and new databases comparable without rewriting coins.
    pub(crate) fn consensus_bytes(bytes: &[u8]) -> Result<&[u8], DecodeError> {
        let script = Self::script_range(bytes)?;
        Ok(&bytes[..script.end + 5])
    }

    fn script_range(bytes: &[u8]) -> Result<std::ops::Range<usize>, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        decoder.read_i64_le()?;
        let len = decoder.read_varint()? as usize;
        let start = bytes.len() - decoder.remaining();
        let end = start.checked_add(len).ok_or(DecodeError::SizeTooLarge)?;
        let tail = end.checked_add(4).ok_or(DecodeError::SizeTooLarge)?;
        Self::decode_tail(bytes.get(tail..).ok_or(DecodeError::UnexpectedEof)?)?;
        Ok(start..end)
    }

    /// Zero-allocation script lookup for both coin encodings.
    pub fn encoded_script_pubkey(bytes: &[u8]) -> Option<&[u8]> {
        Some(&bytes[Self::script_range(bytes).ok()?])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct OutPointKey([u8; OUTPOINT_KEY_LEN]);

impl OutPointKey {
    pub fn new(outpoint: &OutPoint) -> Self {
        let mut bytes = [0u8; OUTPOINT_KEY_LEN];
        bytes[..32].copy_from_slice(&outpoint.hash);
        bytes[32..].copy_from_slice(&outpoint.index.to_le_bytes());
        Self(bytes)
    }

    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != OUTPOINT_KEY_LEN {
            return None;
        }
        let mut out = [0u8; OUTPOINT_KEY_LEN];
        out.copy_from_slice(bytes);
        Some(Self(out))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn to_outpoint(&self) -> OutPoint {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&self.0[..32]);
        let index = u32::from_le_bytes([self.0[32], self.0[33], self.0[34], self.0[35]]);
        OutPoint { hash, index }
    }
}

pub fn outpoint_key(outpoint: &OutPoint) -> Vec<u8> {
    OutPointKey::new(outpoint).0.to_vec()
}

pub fn outpoint_key_bytes(outpoint: &OutPoint) -> OutPointKey {
    OutPointKey::new(outpoint)
}

pub struct UtxoSet<S> {
    store: S,
}

impl<S> UtxoSet<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }
}

impl<S: KeyValueStore> UtxoSet<S> {
    pub fn get(&self, outpoint: &OutPoint) -> Result<Option<UtxoEntry>, StoreError> {
        let key = outpoint_key_bytes(outpoint);
        match self.store.get(Column::Utxo, key.as_bytes())? {
            Some(bytes) => Ok(Some(
                UtxoEntry::decode(&bytes).map_err(|err| StoreError::Backend(err.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    pub fn put(&self, batch: &mut WriteBatch, outpoint: &OutPoint, entry: &UtxoEntry) {
        let key = outpoint_key_bytes(outpoint);
        batch.put(Column::Utxo, key.as_bytes(), entry.encode());
    }

    pub fn delete(&self, batch: &mut WriteBatch, outpoint: &OutPoint) {
        let key = outpoint_key_bytes(outpoint);
        batch.delete(Column::Utxo, key.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_and_v2_coins_have_the_same_consensus_bytes() {
        for size in [0, 25, 252, 253, 65_536] {
            let mut entry = UtxoEntry {
                value: 12,
                height: 7,
                script_pubkey: vec![0x51; size],
                is_coinbase: false,
                tx_version: None,
            };
            let legacy = entry.encode();
            assert_eq!(UtxoEntry::decode(&legacy).unwrap(), entry);
            for version in [1, 4, 126, 127, 255, 0, -1, i32::MAX] {
                entry.tx_version = Some(version);
                let bytes = entry.encode();
                assert_eq!(UtxoEntry::consensus_bytes(&bytes).unwrap(), legacy);
                assert_eq!(
                    UtxoEntry::encoded_script_pubkey(&bytes).unwrap(),
                    entry.script_pubkey
                );
                assert_eq!(UtxoEntry::decode(&bytes).unwrap(), entry);
            }
            for suffix in [&[0x80][..], &[0xff], &[0xff, 4, 0, 0, 0], &[0x81, 1]] {
                let mut bad = legacy.clone();
                bad.extend_from_slice(suffix);
                assert!(UtxoEntry::encoded_script_pubkey(&bad).is_none());
                assert!(UtxoEntry::decode(&bad).is_err());
            }
            let mut invalid = legacy;
            *invalid.last_mut().unwrap() = 2;
            assert!(UtxoEntry::decode(&invalid).is_err());
        }
    }
}
