use std::collections::HashMap;

use fluxd_chainstate::validation::{check_transaction, ValidationFlags};
use fluxd_consensus::params::consensus_params;
use fluxd_consensus::Network;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{
    verify_script, ScriptFlags, SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY, SCRIPT_VERIFY_CLEANSTACK,
    SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS, SCRIPT_VERIFY_LOW_S, SCRIPT_VERIFY_MINIMALDATA,
    SCRIPT_VERIFY_NONE, SCRIPT_VERIFY_NULLDUMMY, SCRIPT_VERIFY_P2SH, SCRIPT_VERIFY_SIGPUSHONLY,
    SCRIPT_VERIFY_STRICTENC,
};

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2), "odd-length hex: {hex}");
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (pair[1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
    }
    out
}

fn parse_hash_be(hex: &str) -> [u8; 32] {
    let mut bytes = decode_hex(hex);
    assert_eq!(bytes.len(), 32, "hash must be 32 bytes: {hex}");
    bytes.reverse();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

fn serialize_script_num(value: i64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    let neg = value < 0;
    let mut absvalue = value.unsigned_abs();
    let mut result = Vec::with_capacity(9);
    while absvalue > 0 {
        result.push((absvalue & 0xff) as u8);
        absvalue >>= 8;
    }
    if (result[result.len() - 1] & 0x80) != 0 {
        result.push(if neg { 0x80 } else { 0x00 });
    } else if neg {
        let last = result.len() - 1;
        result[last] |= 0x80;
    }
    result
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() < 0x4c {
        out.push(bytes.len() as u8);
    } else if bytes.len() <= 0xff {
        out.push(0x4c);
        out.push(bytes.len() as u8);
    } else if bytes.len() <= 0xffff {
        out.push(0x4d);
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    } else {
        out.push(0x4e);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

fn push_int64(out: &mut Vec<u8>, n: i64) {
    if n == -1 || (1..=16).contains(&n) {
        out.push((n + (0x51 - 1)) as u8);
    } else if n == 0 {
        out.push(0x00);
    } else {
        push_bytes(out, &serialize_script_num(n));
    }
}

fn opcode_by_name(name: &str) -> Option<u8> {
    let stripped = name.strip_prefix("OP_").unwrap_or(name);
    let op = match stripped {
        "RESERVED" => 0x50,
        "NOP" => 0x61,
        "VER" => 0x62,
        "IF" => 0x63,
        "NOTIF" => 0x64,
        "VERIF" => 0x65,
        "VERNOTIF" => 0x66,
        "ELSE" => 0x67,
        "ENDIF" => 0x68,
        "VERIFY" => 0x69,
        "RETURN" => 0x6a,
        "TOALTSTACK" => 0x6b,
        "FROMALTSTACK" => 0x6c,
        "2DROP" => 0x6d,
        "2DUP" => 0x6e,
        "3DUP" => 0x6f,
        "2OVER" => 0x70,
        "2ROT" => 0x71,
        "2SWAP" => 0x72,
        "IFDUP" => 0x73,
        "DEPTH" => 0x74,
        "DROP" => 0x75,
        "DUP" => 0x76,
        "NIP" => 0x77,
        "OVER" => 0x78,
        "PICK" => 0x79,
        "ROLL" => 0x7a,
        "ROT" => 0x7b,
        "SWAP" => 0x7c,
        "TUCK" => 0x7d,
        "CAT" => 0x7e,
        "SUBSTR" => 0x7f,
        "LEFT" => 0x80,
        "RIGHT" => 0x81,
        "SIZE" => 0x82,
        "INVERT" => 0x83,
        "AND" => 0x84,
        "OR" => 0x85,
        "XOR" => 0x86,
        "EQUAL" => 0x87,
        "EQUALVERIFY" => 0x88,
        "RESERVED1" => 0x89,
        "RESERVED2" => 0x8a,
        "1ADD" => 0x8b,
        "1SUB" => 0x8c,
        "2MUL" => 0x8d,
        "2DIV" => 0x8e,
        "NEGATE" => 0x8f,
        "ABS" => 0x90,
        "NOT" => 0x91,
        "0NOTEQUAL" => 0x92,
        "ADD" => 0x93,
        "SUB" => 0x94,
        "MUL" => 0x95,
        "DIV" => 0x96,
        "MOD" => 0x97,
        "LSHIFT" => 0x98,
        "RSHIFT" => 0x99,
        "BOOLAND" => 0x9a,
        "BOOLOR" => 0x9b,
        "NUMEQUAL" => 0x9c,
        "NUMEQUALVERIFY" => 0x9d,
        "NUMNOTEQUAL" => 0x9e,
        "LESSTHAN" => 0x9f,
        "GREATERTHAN" => 0xa0,
        "LESSTHANOREQUAL" => 0xa1,
        "GREATERTHANOREQUAL" => 0xa2,
        "MIN" => 0xa3,
        "MAX" => 0xa4,
        "WITHIN" => 0xa5,
        "RIPEMD160" => 0xa6,
        "SHA1" => 0xa7,
        "SHA256" => 0xa8,
        "HASH160" => 0xa9,
        "HASH256" => 0xaa,
        "CODESEPARATOR" => 0xab,
        "CHECKSIG" => 0xac,
        "CHECKSIGVERIFY" => 0xad,
        "CHECKMULTISIG" => 0xae,
        "CHECKMULTISIGVERIFY" => 0xaf,
        "NOP1" => 0xb0,
        "NOP2" | "CHECKLOCKTIMEVERIFY" => 0xb1,
        "NOP3" => 0xb2,
        "NOP4" => 0xb3,
        "NOP5" => 0xb4,
        "NOP6" => 0xb5,
        "NOP7" => 0xb6,
        "NOP8" => 0xb7,
        "NOP9" => 0xb8,
        "NOP10" => 0xb9,
        _ => return None,
    };
    Some(op)
}

fn parse_script(input: &str) -> Vec<u8> {
    let mut result = Vec::new();
    for word in input.split([' ', '\t', '\n']) {
        if word.is_empty() {
            continue;
        }
        let is_decimal = word.bytes().all(|b| b.is_ascii_digit())
            || (word.starts_with('-')
                && word.len() > 1
                && word.as_bytes()[1..].iter().all(|b| b.is_ascii_digit()));
        if is_decimal {
            let n: i64 = word.parse().expect("decimal int");
            push_int64(&mut result, n);
        } else if let Some(hex) = word.strip_prefix("0x") {
            result.extend_from_slice(&decode_hex(hex));
        } else if word.len() >= 2 && word.starts_with('\'') && word.ends_with('\'') {
            push_bytes(&mut result, &word.as_bytes()[1..word.len() - 1]);
        } else if let Some(op) = opcode_by_name(word) {
            result.push(op);
        } else {
            panic!("unknown script token: {word:?} in {input:?}");
        }
    }
    result
}

fn parse_flags(flags_str: &str) -> ScriptFlags {
    if flags_str.is_empty() {
        return SCRIPT_VERIFY_NONE;
    }
    let mut flags = SCRIPT_VERIFY_NONE;
    for word in flags_str.split(',') {
        match word {
            "NONE" => flags |= SCRIPT_VERIFY_NONE,
            "P2SH" => flags |= SCRIPT_VERIFY_P2SH,
            "STRICTENC" => flags |= SCRIPT_VERIFY_STRICTENC,
            "LOW_S" => flags |= SCRIPT_VERIFY_LOW_S,
            "SIGPUSHONLY" => flags |= SCRIPT_VERIFY_SIGPUSHONLY,
            "MINIMALDATA" => flags |= SCRIPT_VERIFY_MINIMALDATA,
            "NULLDUMMY" => flags |= SCRIPT_VERIFY_NULLDUMMY,
            "DISCOURAGE_UPGRADABLE_NOPS" => flags |= SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS,
            "CLEANSTACK" => flags |= SCRIPT_VERIFY_CLEANSTACK,
            "CHECKLOCKTIMEVERIFY" => flags |= SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY,
            other => panic!("unknown script verify flag: {other:?}"),
        }
    }
    flags
}

fn run_tx_vector_file(json: &str, expect_valid: bool) {
    let rows: Vec<serde_json::Value> = serde_json::from_str(json).expect("parse tx json");
    let params = consensus_params(Network::Mainnet);
    let val_flags = ValidationFlags::default();
    let mut comment = String::new();
    let mut failures = Vec::new();
    let mut exercised = 0usize;

    for (idx, row) in rows.iter().enumerate() {
        let Some(arr) = row.as_array() else {
            continue;
        };
        if arr.len() == 1 {
            comment.push_str("\n# ");
            comment.push_str(&arr[0].to_string());
            continue;
        }
        assert_eq!(arr.len(), 3, "bad tx vector row #{idx}: {row}");

        let inputs = arr[0].as_array().expect("prevouts array");
        let mut prevout_scripts: HashMap<OutPoint, Vec<u8>> = HashMap::new();
        for inp in inputs {
            let parts = inp.as_array().expect("prevout tuple");
            assert_eq!(parts.len(), 3);
            let hash = parse_hash_be(parts[0].as_str().expect("hash str"));
            let index = parts[1].as_i64().expect("vout index") as u32;
            let script_pubkey = parse_script(parts[2].as_str().expect("scriptPubKey str"));
            prevout_scripts.insert(OutPoint { hash, index }, script_pubkey);
        }

        let tx_bytes = decode_hex(arr[1].as_str().expect("tx hex"));
        let tx = Transaction::consensus_decode(&tx_bytes)
            .unwrap_or_else(|e| panic!("failed to decode tx #{idx}: {e} ({comment})"));
        let verify_flags = parse_flags(arr[2].as_str().expect("flags str"));

        let mut ok = check_transaction(&tx, 0, &params, 0, &val_flags).is_ok();
        let mut detail = String::new();
        if !ok {
            detail = format!(
                "check_transaction={:?}",
                check_transaction(&tx, 0, &params, 0, &val_flags)
            );
        }

        if ok {
            for (i, txin) in tx.vin.iter().enumerate() {
                let Some(script_pubkey) = prevout_scripts.get(&txin.prevout) else {
                    panic!("missing prevout for tx #{idx} input {i}: {comment}");
                };
                if let Err(err) =
                    verify_script(&txin.script_sig, script_pubkey, &tx, i, 0, verify_flags, 0)
                {
                    ok = false;
                    detail = format!("input {i} verify_script={err:?}");
                    break;
                }
            }
        }

        if ok != expect_valid {
            failures.push(format!(
                "row #{idx} expect={expect_valid} got={ok} ({detail}) {comment}"
            ));
        }
        exercised += 1;
        comment.clear();
    }

    assert!(exercised > 0, "no tx vectors exercised");
    if !failures.is_empty() {
        let preview = failures.iter().take(25).cloned().collect::<Vec<_>>().join("\n");
        panic!(
            "{} of {} tx vectors failed (expect_valid={expect_valid}):\n{preview}",
            failures.len(),
            exercised
        );
    }
}

#[test]
#[ignore = "Phase 0 baseline gate — un-ignore once pure-Rust interpreter rewrite lands"]
fn cpp_tx_valid_vectors() {
    run_tx_vector_file(include_str!("../../script/tests/vectors/tx_valid.json"), true);
}

#[test]
#[ignore = "Phase 0 baseline gate — un-ignore once pure-Rust interpreter rewrite lands"]
fn cpp_tx_invalid_vectors() {
    run_tx_vector_file(
        include_str!("../../script/tests/vectors/tx_invalid.json"),
        false,
    );
}
