//! Sapling v4 fields shared by raw transaction and verbose block RPCs.

use fluxd_primitives::transaction::{OutputDescription, SpendDescription, Transaction};
use serde_json::{json, Value};

use super::{amount_to_value, hash256_to_hex, hex_bytes};

pub(super) fn add_fields(entry: &mut Value, tx: &Transaction) {
    entry["valueBalance"] = amount_to_value(tx.value_balance);
    entry["valueBalanceZat"] = tx.value_balance.into();
    entry["vShieldedSpend"] = Value::Array(tx.shielded_spends.iter().map(spend_json).collect());
    entry["vShieldedOutput"] = Value::Array(tx.shielded_outputs.iter().map(output_json).collect());
    if !tx.shielded_spends.is_empty() || !tx.shielded_outputs.is_empty() {
        entry["bindingSig"] = Value::String(hex_bytes(&tx.binding_sig));
    }
}

// C++ uses uint256::GetHex for fixed 256-bit fields and HexStr in wire order
// for proofs, signatures and ciphertexts.
fn spend_json(spend: &SpendDescription) -> Value {
    json!({
        "cv": hash256_to_hex(&spend.cv),
        "anchor": hash256_to_hex(&spend.anchor),
        "nullifier": hash256_to_hex(&spend.nullifier),
        "rk": hash256_to_hex(&spend.rk),
        "proof": hex_bytes(&spend.zkproof),
        "spendAuthSig": hex_bytes(&spend.spend_auth_sig),
    })
}

fn output_json(output: &OutputDescription) -> Value {
    json!({
        "cv": hash256_to_hex(&output.cv),
        "cmu": hash256_to_hex(&output.cm),
        "ephemeralKey": hash256_to_hex(&output.ephemeral_key),
        "encCiphertext": hex_bytes(&output.enc_ciphertext),
        "outCiphertext": hex_bytes(&output.out_ciphertext),
        "proof": hex_bytes(&output.zkproof),
    })
}

#[cfg(test)]
mod tests {
    use fluxd_consensus::params::{chain_params, Network};
    use serde_json::{json, Value};

    use crate::rpc::{hex_bytes, rpc_decoderawtransaction};

    // Decode-only wire fixtures. The byte patterns distinguish fields and byte order.
    fn decode(balance: i64, spends: &str, outputs: &str, binding_sig: &str) -> Value {
        let raw = [
            "0400008085202f89", // Sapling v4
            "0000",             // vin and vout
            "0000000000000000", // lock time and expiry height
            &hex_bytes(&balance.to_le_bytes()),
            spends,
            outputs,
            "00", // JoinSplits
            binding_sig,
        ]
        .concat();
        rpc_decoderawtransaction(vec![Value::String(raw)], &chain_params(Network::Regtest))
            .expect("decode v4")
    }

    #[test]
    fn spend_only() {
        let spends = [
            "01",
            &"0102".repeat(16),
            &"0304".repeat(16),
            &"0506".repeat(16),
            &"0708".repeat(16),
            &"090a".repeat(96),
            &"0b0c".repeat(32),
        ]
        .concat();
        let tx = decode(1, &spends, "00", &"0d0e".repeat(32));
        assert_eq!(tx["valueBalance"], 0.00000001);
        assert_eq!(tx["valueBalanceZat"], 1);
        assert_eq!(
            tx["vShieldedSpend"],
            json!([{
                "cv": "0201".repeat(16),
                "anchor": "0403".repeat(16),
                "nullifier": "0605".repeat(16),
                "rk": "0807".repeat(16),
                "proof": "090a".repeat(96),
                "spendAuthSig": "0b0c".repeat(32),
            }])
        );
        assert_eq!(tx["vShieldedOutput"], json!([]));
        assert_eq!(tx["bindingSig"], "0d0e".repeat(32));
    }

    #[test]
    fn output_only() {
        let outputs = [
            "01",
            &"1011".repeat(16),
            &"1213".repeat(16),
            &"1415".repeat(16),
            &"1617".repeat(290),
            &"1819".repeat(40),
            &"1a1b".repeat(96),
        ]
        .concat();
        let tx = decode(-123_456_789, "00", &outputs, &"1c1d".repeat(32));
        assert_eq!(tx["valueBalance"], -1.23456789);
        assert_eq!(tx["valueBalanceZat"], -123_456_789);
        assert_eq!(tx["vShieldedSpend"], json!([]));
        assert_eq!(
            tx["vShieldedOutput"],
            json!([{
                "cv": "1110".repeat(16),
                "cmu": "1312".repeat(16),
                "ephemeralKey": "1514".repeat(16),
                "encCiphertext": "1617".repeat(290),
                "outCiphertext": "1819".repeat(40),
                "proof": "1a1b".repeat(96),
            }])
        );
        assert_eq!(tx["bindingSig"], "1c1d".repeat(32));
    }

    #[test]
    fn empty_bundle_has_balances_and_arrays_without_binding_signature() {
        let tx = decode(0, "00", "00", "");
        assert_eq!(tx["valueBalance"], 0.0);
        assert_eq!(tx["valueBalanceZat"], 0);
        assert_eq!(tx["vShieldedSpend"], json!([]));
        assert_eq!(tx["vShieldedOutput"], json!([]));
        assert!(tx.get("bindingSig").is_none());
    }
}
