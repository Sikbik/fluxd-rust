//! Wallet compatibility vectors generated with sapling-crypto 0.5.0 and
//! zcash_note_encryption 0.4.2, before the proof library upgrade. The two notes
//! use account 719, value 1,234,567, position 347, a repeated 0x34 memo and
//! ChaCha20Rng seeded with [0x5a; 32]. These are note fields, not proofs.

use super::*;
use crate::hd_wallet::HD_SCHEME_BIP39_V1;
use fluxd_primitives::hash::{hex_decode, sha256};
use fluxd_primitives::transaction::{
    OutputDescription, GROTH_PROOF_SIZE, SAPLING_OUT_CIPHERTEXT_SIZE,
};

fn bytes<const N: usize>(value: &serde_json::Value) -> [u8; N] {
    hex_decode(value.as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

#[test]
fn old_sapling_notes_recover_the_same_address_memo_and_nullifier() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("sapling_legacy_notes.json")).unwrap();
    let seed = std::array::from_fn(|i| i as u8);
    let hd = HdMasterSeed::from_parts(HD_SCHEME_BIP39_V1, vec![0; 32], seed, false).unwrap();
    let key = hd.derive_sapling_extsk(719).unwrap();
    assert_eq!(sha256(&key[..]), bytes(&vectors["spending_key_sha256"]));
    let sk = ExtendedSpendingKey::from_bytes(&key[..]).ok().unwrap();
    #[allow(deprecated)]
    let viewing = sk.to_extended_full_viewing_key();
    let scan_key = SaplingScanKey {
        ivk: PreparedIncomingViewingKey::new(&viewing.fvk().vk.ivk()),
        nk: *viewing.fvk().vk.nk(),
    };
    let address = bytes(&vectors["address"]);
    let mut before = [0; 32];
    before[..8].copy_from_slice(&1234u64.to_le_bytes());
    for (name, expected_seed) in [
        ("before_zip212", SaplingRseedBytes::BeforeZip212(before)),
        ("after_zip212", SaplingRseedBytes::AfterZip212([77; 32])),
    ] {
        let fixture = &vectors[name];
        let output = OutputDescription {
            cm: bytes(&fixture["commitment"]),
            ephemeral_key: bytes(&fixture["ephemeral_key"]),
            enc_ciphertext: bytes(&fixture["ciphertext"]),
            cv: [0; 32],
            out_ciphertext: [0; SAPLING_OUT_CIPHERTEXT_SIZE],
            zkproof: [0; GROTH_PROOF_SIZE],
        };
        let (note, recipient, memo) = decrypt_sapling_note(&scan_key.ivk, &output).unwrap();
        assert_eq!(recipient.to_bytes(), address);
        assert_eq!(note.cmu().to_bytes(), output.cm);
        assert_eq!(memo, [0x34; 512]);
        let parsed = SaplingOutput::parse(&output).unwrap();
        let record =
            scan_sapling_output(std::slice::from_ref(&scan_key), &parsed, 347, 990).unwrap();
        assert_eq!(record.address, address);
        assert_eq!(record.value, 1_234_567);
        assert_eq!(record.nullifier, bytes(&fixture["nullifier"]));
        assert_eq!(record.rseed, Some(expected_seed));
    }
}
