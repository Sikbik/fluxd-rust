use fluxd_consensus::params::Network;
use fluxd_primitives::hash::{hash256_to_hex, hex_decode};
use fluxd_primitives::transaction::{SproutProof, Transaction};
use fluxd_shielded::{
    joinsplit_hsig, load_embedded_params, load_params, verify_transaction, SproutNote,
    SproutNotePlaintext,
};

#[derive(Debug, serde::Deserialize)]
struct VerifyVector {
    name: String,
    txid: String,
    branch_id: u32,
    tx_hex: String,
}

fn vectors() -> Vec<VerifyVector> {
    // The Groth16 JoinSplit is TX_READ_WRITE from zcash_primitives 0.26.4,
    // Zcash testnet block 280003 under the Sapling branch ID.
    serde_json::from_str(include_str!("vectors/verify_transaction.json")).unwrap()
}

#[test]
fn shielded_transactions_round_trip_with_known_txids() {
    let mut saw_sapling = false;
    let mut saw_sprout = false;
    for row in vectors() {
        let bytes = hex_decode(&row.tx_hex).unwrap();
        let tx = Transaction::consensus_decode(&bytes).unwrap();
        assert_ne!(row.branch_id, 0, "{}", row.name);
        assert_eq!(tx.consensus_encode().unwrap(), bytes, "{}", row.name);
        assert_eq!(
            hash256_to_hex(&tx.txid().unwrap()),
            row.txid,
            "{}",
            row.name
        );
        saw_sapling |= !tx.shielded_spends.is_empty() && !tx.shielded_outputs.is_empty();
        saw_sprout |= tx
            .join_splits
            .iter()
            .any(|js| matches!(js.proof, SproutProof::Groth(_)));
    }
    assert!(saw_sapling, "missing Sapling spend and output");
    assert!(saw_sprout, "missing Groth16 JoinSplit");
}

#[test]
fn verify_vectors_pass_shielded_checks() {
    let params = load_embedded_params().expect("load embedded verifying keys");
    for row in vectors() {
        let tx_bytes = hex_decode(&row.tx_hex).expect("decode tx hex");
        let tx = Transaction::consensus_decode(&tx_bytes).expect("decode tx");
        verify_transaction(&tx, row.branch_id, &params)
            .unwrap_or_else(|err| panic!("{}: {err}", row.name));
    }
}

#[test]
fn sprout_commitment_and_plaintext_use_little_endian_value() {
    // SproutNote::cm in src/flux/Note.cpp commits to 0xb0, a_pk, value, rho and r.
    let note = SproutNote {
        a_pk: [0x11; 32],
        value: 1_945_813,
        rho: [0x22; 32],
        r: [0x33; 32],
    };
    assert_eq!(
        hash256_to_hex(&note.cm()),
        "79c3127cda12f0a47a44dde77e54f4d6d750ed912164b6bd156ec27d0c98f5e7"
    );
    let plaintext = SproutNotePlaintext::new(note, std::array::from_fn(|i| i as u8));
    let bytes = plaintext.to_bytes();
    assert_eq!(&bytes[..9], &[0, 0xd5, 0xb0, 0x1d, 0, 0, 0, 0, 0]);
    assert_eq!(&bytes[9..41], &note.rho);
    assert_eq!(&bytes[41..73], &note.r);
    assert_eq!(&bytes[73..], &plaintext.memo);
    assert_eq!(SproutNotePlaintext::from_bytes(&bytes).unwrap(), plaintext);
}

#[test]
fn joinsplit_hsig_matches_cpp_vectors() {
    // src/gtest/test_joinsplit.cpp, joinsplit.h_sig, in uint256 display order.
    let ascending = std::array::from_fn(|i| i as u8);
    for ([seed, nf1, nf2, key], expected) in [
        (
            [[b'a'; 32], [b'b'; 32], [b'c'; 32], [b'd'; 32]],
            "a8cba69f1fa329c055756b4af900f8a00b61e44f4cb8a1824ceb58b90a5b8113",
        ),
        (
            [[0; 32]; 4],
            "697322276b5dd93b12fb1fcbd2144b2960f24c73aac6c6a0811447be1e7f1e19",
        ),
        (
            [[0xff; 32]; 4],
            "4961048919f0ca79d49c9378c36a91a8767060001f4212fe6f7d426f3ccf9f32",
        ),
        (
            [ascending; 4],
            "b61110ec162693bc3d9ca7fb0eec3afd2e278e2f41394b3ff11d7cb761ad4b27",
        ),
    ] {
        assert_eq!(
            hash256_to_hex(&joinsplit_hsig(&seed, &[nf1, nf2], &key)),
            expected
        );
    }
}

#[test]
fn verify_vectors_use_embedded_keys_even_when_on_disk_params_are_tampered() {
    let dir = std::env::temp_dir().join(format!(
        "fluxd-shielded-tampered-vectors-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp params dir");
    for name in [
        "sapling-spend.params",
        "sapling-output.params",
        "sprout-groth16.params",
    ] {
        std::fs::write(dir.join(name), b"tampered-params-payload").expect("write tampered file");
    }

    let params = load_params(&dir, Network::Mainnet).expect("load embedded shielded params");
    for row in vectors() {
        let tx_bytes = hex_decode(&row.tx_hex).expect("decode tx hex");
        let tx = Transaction::consensus_decode(&tx_bytes).expect("decode tx");
        verify_transaction(&tx, row.branch_id, &params)
            .expect("consensus verification must use embedded verifying keys");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
