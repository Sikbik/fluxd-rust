use fluxd_consensus::upgrades::{ALL_UPGRADES, NETWORK_UPGRADE_INFO};
use fluxd_primitives::hash::hash160;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
use fluxd_script::interpreter::{
    verify_script, ScriptError, ScriptFlags, BLOCK_SCRIPT_VERIFY_FLAGS,
    SCRIPT_VERIFY_CHECKLOCKTIMEVERIFY, SCRIPT_VERIFY_CLEANSTACK,
    SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS, SCRIPT_VERIFY_LOW_S, SCRIPT_VERIFY_MINIMALDATA,
    SCRIPT_VERIFY_NONE, SCRIPT_VERIFY_NULLDUMMY, SCRIPT_VERIFY_P2SH, SCRIPT_VERIFY_SIGPUSHONLY,
    SCRIPT_VERIFY_STRICTENC, STANDARD_SCRIPT_VERIFY_FLAGS,
};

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

fn decode_hex_pair(hex: &str) -> Vec<u8> {
    assert!(
        hex.len().is_multiple_of(2),
        "odd-length hex literal in script vector: {hex}"
    );
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (pair[1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
    }
    out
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
            let n: i64 = word
                .parse()
                .unwrap_or_else(|_| panic!("invalid integer in script: {word}"));
            push_int64(&mut result, n);
        } else if let Some(hex) = word.strip_prefix("0x") {
            assert!(
                !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid hex token in script: {word}"
            );
            result.extend_from_slice(&decode_hex_pair(hex));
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

fn build_crediting_tx(script_pubkey: &[u8]) -> Transaction {
    Transaction {
        f_overwintered: false,
        version: 1,
        version_group_id: 0,
        vin: vec![TxIn {
            prevout: OutPoint::null(),
            script_sig: vec![0x00, 0x00],
            sequence: u32::MAX,
        }],
        vout: vec![TxOut {
            value: 0,
            script_pubkey: script_pubkey.to_vec(),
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

fn build_spending_tx(script_sig: &[u8], credit_tx: &Transaction) -> Transaction {
    let credit_txid = credit_tx.txid().expect("credit txid");
    Transaction {
        f_overwintered: false,
        version: 1,
        version_group_id: 0,
        vin: vec![TxIn {
            prevout: OutPoint {
                hash: credit_txid,
                index: 0,
            },
            script_sig: script_sig.to_vec(),
            sequence: u32::MAX,
        }],
        vout: vec![TxOut {
            value: 0,
            script_pubkey: Vec::new(),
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

fn run_script_vector_file(json: &str, expect_valid: bool) {
    let rows: Vec<serde_json::Value> = serde_json::from_str(json).expect("parse script json");
    let mut unique_branch_ids: Vec<u32> = ALL_UPGRADES
        .iter()
        .map(|u| NETWORK_UPGRADE_INFO[u.as_usize()].branch_id)
        .collect();
    unique_branch_ids.sort_unstable();
    unique_branch_ids.dedup();

    let mut failures = Vec::new();
    let mut exercised = 0usize;

    for (idx, row) in rows.iter().enumerate() {
        let Some(arr) = row.as_array() else {
            continue;
        };
        if arr.len() < 3 {
            assert_eq!(arr.len(), 1, "bad script vector row #{idx}: {row}");
            continue;
        }
        let script_sig = parse_script(arr[0].as_str().expect("scriptSig str"));
        let script_pubkey = parse_script(arr[1].as_str().expect("scriptPubKey str"));
        let flags = parse_flags(arr[2].as_str().expect("flags str"));

        let credit = build_crediting_tx(&script_pubkey);
        let spend = build_spending_tx(&script_sig, &credit);

        for &branch_id in &unique_branch_ids {
            let res = verify_script(&script_sig, &script_pubkey, &spend, 0, 0, flags, branch_id);
            let ok = res.is_ok();
            if ok != expect_valid {
                failures.push(format!(
                    "row #{idx} branch=0x{branch_id:08x} expect={expect_valid} got={res:?} row={row}"
                ));
                break;
            }
        }
        exercised += 1;
    }

    assert!(exercised > 0, "no script vectors exercised");
    if !failures.is_empty() {
        let preview = failures
            .iter()
            .take(25)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        panic!(
            "{} of {} script vectors failed (expect_valid={expect_valid}):\n{preview}",
            failures.len(),
            exercised
        );
    }
}

#[test]
fn p2sh_lock_time_boundaries_under_block_and_standard_flags() {
    // C++ TransactionSignatureChecker::CheckLockTime splits heights and times at 500,000,000.
    // Timestamps from 2^31 onward require a fifth byte in a positive script number.
    for (lock, tx_lock, expected) in [
        (499_999_999, 499_999_999, Ok(())),
        (499_999_999, 500_000_000, Err(ScriptError::LockTime)),
        (500_000_000, 500_000_000, Ok(())),
        (500_000_000, 500_000_001, Ok(())),
        (0x8000_0000, 0x7fff_ffff, Err(ScriptError::LockTime)),
        (0x8000_0000, 0x8000_0000, Ok(())),
        (u32::MAX, u32::MAX, Ok(())),
    ] {
        let redeem = parse_script(&format!("{lock} CHECKLOCKTIMEVERIFY DROP 1"));
        let mut script = vec![0xa9, 0x14]; // HASH160, push 20 bytes
        script.extend_from_slice(&hash160(&redeem));
        script.push(0x87); // EQUAL
        let mut sig = Vec::new();
        push_bytes(&mut sig, &redeem);
        let mut spend = build_spending_tx(&sig, &build_crediting_tx(&script));
        spend.vin[0].sequence = u32::MAX - 1;
        spend.lock_time = tx_lock;
        for flags in [BLOCK_SCRIPT_VERIFY_FLAGS, STANDARD_SCRIPT_VERIFY_FLAGS] {
            assert_eq!(
                verify_script(&sig, &script, &spend, 0, 0, flags, 0),
                expected,
                "script {lock}, transaction {tx_lock}, flags {flags:#x}"
            );
        }
    }
}

#[test]
fn cpp_script_valid_vectors() {
    run_script_vector_file(include_str!("vectors/script_valid.json"), true);
}

#[test]
fn cpp_script_invalid_vectors() {
    run_script_vector_file(include_str!("vectors/script_invalid.json"), false);
}

#[test]
fn flux_codeseparator_and_disabled_opcodes_in_unexecuted_branches() {
    // C++ fluxd unconditionally disables OP_CODESEPARATOR (0xab) even in unexecuted IF branches,
    // and rejects OP_VERIF (0x65) / OP_VERNOTIF (0x66) even in unexecuted IF branches.
    let cases = [
        (
            "1",
            "CODESEPARATOR 1",
            SCRIPT_VERIFY_P2SH,
            "executed CODESEPARATOR",
        ),
        (
            "0",
            "IF CODESEPARATOR ENDIF 1",
            SCRIPT_VERIFY_P2SH,
            "unexecuted CODESEPARATOR",
        ),
        (
            "0",
            "IF CAT ENDIF 1",
            SCRIPT_VERIFY_P2SH,
            "unexecuted OP_CAT",
        ),
        (
            "0",
            "IF MUL ENDIF 1",
            SCRIPT_VERIFY_P2SH,
            "unexecuted OP_MUL",
        ),
        (
            "0",
            "IF VERIF ENDIF 1",
            SCRIPT_VERIFY_P2SH,
            "unexecuted OP_VERIF",
        ),
        (
            "0",
            "IF VERNOTIF ENDIF 1",
            SCRIPT_VERIFY_P2SH,
            "unexecuted OP_VERNOTIF",
        ),
    ];
    for (sig_s, pk_s, flags, label) in cases {
        let script_sig = parse_script(sig_s);
        let script_pubkey = parse_script(pk_s);
        let credit = build_crediting_tx(&script_pubkey);
        let spend = build_spending_tx(&script_sig, &credit);
        let res = verify_script(&script_sig, &script_pubkey, &spend, 0, 0, flags, 0);
        assert!(res.is_err(), "{label} must fail in Flux, got Ok");
    }
}

#[test]
fn syntactic_der_with_zero_r_pushes_false_instead_of_aborting() {
    // Syntactically valid BIP 66 DER with r=0, s=1 + SIGHASH_ALL (0x01).
    // C++ IsValidSignatureEncoding returns true, then CPubKey::Verify returns false,
    // so `CHECKSIG NOT` must succeed rather than abort with SigEncoding.
    let script_sig = parse_script("0x09 0x300602010002010101");
    let script_pubkey = parse_script(
        "0x21 0x0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798 CHECKSIG NOT",
    );
    let credit = build_crediting_tx(&script_pubkey);
    let spend = build_spending_tx(&script_sig, &credit);
    verify_script(
        &script_sig,
        &script_pubkey,
        &spend,
        0,
        0,
        SCRIPT_VERIFY_P2SH | SCRIPT_VERIFY_STRICTENC | SCRIPT_VERIFY_LOW_S,
        0,
    )
    .expect("syntactic DER with r=0 must evaluate CHECKSIG -> false, NOT -> true");
}
