use fluxd_consensus::Hash256;
use fluxd_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use fluxd_primitives::hash::sha256d;
use fluxd_primitives::outpoint::OutPoint;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyId(pub Hash256);

pub fn dedupe_key(bytes: &[u8]) -> KeyId {
    KeyId(sha256d(bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum FluxnodeStatus {
    Started = 1,
    DosProtection = 2,
    Confirmed = 3,
}

impl FluxnodeStatus {
    pub fn from_u8(byte: u8) -> Result<Self, DecodeError> {
        match byte {
            1 => Ok(FluxnodeStatus::Started),
            2 => Ok(FluxnodeStatus::DosProtection),
            3 => Ok(FluxnodeStatus::Confirmed),
            _ => Err(DecodeError::InvalidData("invalid fluxnode status")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FluxnodeRecord {
    pub collateral: OutPoint,
    pub status: FluxnodeStatus,
    pub tier: u8,
    pub start_height: u32,
    pub confirmed_height: u32,
    pub last_confirmed_height: u32,
    pub last_paid_height: u32,
    pub collateral_value: i64,
    pub operator_pubkey: KeyId,
    pub collateral_pubkey: Option<KeyId>,
    pub p2sh_script: Option<KeyId>,
    pub delegates: Option<KeyId>,
    pub ip: String,
    pub ip_raw: Option<Vec<u8>>,
}

impl FluxnodeRecord {
    pub fn ip_bytes(&self) -> &[u8] {
        self.ip_raw.as_deref().unwrap_or(self.ip.as_bytes())
    }

    pub fn set_ip_bytes(&mut self, raw: &[u8]) {
        match std::str::from_utf8(raw) {
            Ok(valid) => {
                self.ip = valid.to_string();
                self.ip_raw = None;
            }
            Err(_) => {
                self.ip = String::from_utf8_lossy(raw).into_owned();
                self.ip_raw = Some(raw.to_vec());
            }
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        self.collateral.consensus_encode(&mut encoder);
        encoder.write_u8(self.tier);
        encoder.write_u32_le(self.start_height);
        encoder.write_u32_le(self.last_confirmed_height);
        encoder.write_u32_le(self.last_paid_height);
        encoder.write_bytes(&self.operator_pubkey.0);
        write_optional_key(&mut encoder, self.collateral_pubkey);
        write_optional_key(&mut encoder, self.p2sh_script);
        encoder.write_u32_le(self.confirmed_height);
        encoder.write_i64_le(self.collateral_value);
        encoder.write_var_bytes(self.ip_bytes());
        write_optional_key(&mut encoder, self.delegates);
        encoder.write_u8(self.status as u8);
        encoder.into_inner()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let collateral = OutPoint::consensus_decode(&mut decoder)?;
        let tier = decoder.read_u8()?;
        let start_height = decoder.read_u32_le()?;
        let last_confirmed_height = decoder.read_u32_le()?;
        let last_paid_height = decoder.read_u32_le()?;
        let operator_pubkey = KeyId(decoder.read_fixed::<32>()?);
        let collateral_pubkey = read_optional_key(&mut decoder)?;
        let p2sh_script = read_optional_key(&mut decoder)?;
        let (confirmed_height, collateral_value) = if decoder.is_empty() {
            (
                if last_confirmed_height != start_height {
                    last_confirmed_height
                } else {
                    0
                },
                0,
            )
        } else {
            let confirmed_height = decoder.read_u32_le()?;
            let collateral_value = decoder.read_i64_le()?;
            (confirmed_height, collateral_value)
        };
        let (ip, ip_raw) = if decoder.is_empty() {
            (String::new(), None)
        } else {
            let raw_ip = decoder.read_var_bytes()?;
            match String::from_utf8(raw_ip) {
                Ok(valid) => (valid, None),
                Err(err) => {
                    let raw = err.into_bytes();
                    let lossy = String::from_utf8_lossy(&raw).into_owned();
                    (lossy, Some(raw))
                }
            }
        };
        let delegates = if decoder.is_empty() {
            None
        } else {
            read_optional_key(&mut decoder)?
        };
        let status = if decoder.is_empty() {
            if confirmed_height > 0 {
                FluxnodeStatus::Confirmed
            } else {
                FluxnodeStatus::Started
            }
        } else {
            FluxnodeStatus::from_u8(decoder.read_u8()?)?
        };
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self {
            collateral,
            status,
            tier,
            start_height,
            confirmed_height,
            last_confirmed_height,
            last_paid_height,
            collateral_value,
            operator_pubkey,
            collateral_pubkey,
            p2sh_script,
            delegates,
            ip,
            ip_raw,
        })
    }
}

fn write_optional_key(encoder: &mut Encoder, key: Option<KeyId>) {
    match key {
        Some(key) => {
            encoder.write_u8(1);
            encoder.write_bytes(&key.0);
        }
        None => encoder.write_u8(0),
    }
}

fn read_optional_key(decoder: &mut Decoder) -> Result<Option<KeyId>, DecodeError> {
    let flag = decoder.read_u8()?;
    if flag == 0 {
        Ok(None)
    } else {
        Ok(Some(KeyId(decoder.read_fixed::<32>()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fluxnode_record_round_trips_all_three_statuses() {
        for status in [
            FluxnodeStatus::Started,
            FluxnodeStatus::DosProtection,
            FluxnodeStatus::Confirmed,
        ] {
            let record = FluxnodeRecord {
                collateral: OutPoint {
                    hash: [0xaa; 32],
                    index: 2,
                },
                status,
                tier: 2,
                start_height: 100,
                confirmed_height: if status == FluxnodeStatus::Confirmed {
                    105
                } else {
                    0
                },
                last_confirmed_height: if status == FluxnodeStatus::Confirmed {
                    200
                } else {
                    0
                },
                last_paid_height: 180,
                collateral_value: 1_250_000_000_000,
                operator_pubkey: KeyId([0x11; 32]),
                collateral_pubkey: Some(KeyId([0x22; 32])),
                p2sh_script: None,
                delegates: None,
                ip: "1.2.3.4:16125".to_string(),
                ip_raw: None,
            };
            let encoded = record.encode();
            let decoded = FluxnodeRecord::decode(&encoded).expect("decode");
            assert_eq!(decoded, record);
        }
    }

    #[test]
    fn fluxnode_record_round_trips_non_utf8_ip_raw_losslessly() {
        let raw_ip = b"1.2.3.4:\xff\xfe".to_vec();
        let mut record = FluxnodeRecord {
            collateral: OutPoint {
                hash: [0xbb; 32],
                index: 1,
            },
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 100,
            confirmed_height: 105,
            last_confirmed_height: 105,
            last_paid_height: 0,
            collateral_value: 100_000_000_000,
            operator_pubkey: KeyId([0x33; 32]),
            collateral_pubkey: Some(KeyId([0x44; 32])),
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        record.set_ip_bytes(&raw_ip);
        assert_eq!(record.ip_bytes(), raw_ip.as_slice());
        assert_eq!(record.ip_raw.as_deref(), Some(raw_ip.as_slice()));
        assert_eq!(record.ip, "1.2.3.4:\u{FFFD}\u{FFFD}");

        let encoded = record.encode();
        let decoded = FluxnodeRecord::decode(&encoded).expect("decode non-utf8 ip");
        assert_eq!(decoded, record);
        assert_eq!(decoded.ip_bytes(), raw_ip.as_slice());
        assert_eq!(decoded.ip_raw.as_deref(), Some(raw_ip.as_slice()));

        // Valid UTF-8 clears `ip_raw` and round-trips identically.
        let mut utf8_record = decoded;
        utf8_record.set_ip_bytes(b"1.2.3.4:16125");
        assert_eq!(utf8_record.ip, "1.2.3.4:16125");
        assert_eq!(utf8_record.ip_raw, None);
        assert_eq!(utf8_record.ip_bytes(), b"1.2.3.4:16125");
        let redecoded = FluxnodeRecord::decode(&utf8_record.encode()).expect("decode utf8 ip");
        assert_eq!(redecoded, utf8_record);
    }
}
