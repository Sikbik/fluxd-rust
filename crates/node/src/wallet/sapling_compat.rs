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

// v17 regtest archive from 67e5290. Three wallet notes sit between two
// filler leaves. The archive holds only viewing keys and scan state.
#[test]
fn legacy_wallet_preserves_sapling_witnesses_when_keys_are_imported() {
    use base64::Engine;
    use sapling_crypto::value::NoteValue;

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("sapling_legacy_wallet.json")).unwrap();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(fixture["v17_watch_only"].as_str().unwrap())
        .unwrap();
    let root: [u8; 32] = bytes(&fixture["root"]);
    let addresses: [[u8; 43]; 3] = std::array::from_fn(|i| bytes(&fixture["addresses"][i]));
    let dir = tempfile::tempdir().unwrap();
    write_private_file_new(&dir.path().join(WALLET_FILE_NAME), &raw).unwrap();
    let open = || Wallet::load_or_create(dir.path(), Network::Regtest).unwrap();
    let check = |w: &Wallet| {
        assert_eq!(w.sapling_scan_height(), 101);
        assert_eq!(w.sapling_next_position, 5);
        assert_eq!(w.sapling_tree.size(), 5);
        assert_eq!(w.sapling_tree.root().to_bytes(), root);
        assert_eq!(w.sapling_note_count(), 3);
        assert_eq!(w.sapling_witnesses.len(), 3);
        for (i, (id, record)) in w.sapling_notes.iter().enumerate() {
            let value = [1_234_567, 2_345_678, 3_456_789][i];
            assert_eq!(record.address, addresses[i]);
            assert_eq!(record.value, value);
            assert_eq!(record.position, i as u64 + 1);
            let recipient = PaymentAddress::from_bytes(&record.address).unwrap();
            let note = recipient.create_note(
                NoteValue::from_raw(value as u64),
                record.rseed.unwrap().to_rseed().unwrap(),
            );
            let path = w.sapling_witnesses[id].path().unwrap();
            assert_eq!(u64::from(path.position()), record.position);
            assert_eq!(
                path.root(SaplingNode::from_cmu(&note.cmu())).to_bytes(),
                root
            );
            let key = w
                .sapling_extfvk_for_address(&record.address)
                .unwrap()
                .unwrap();
            let view = sapling_crypto::zip32::ExtendedFullViewingKey::read(&key[..]).unwrap();
            assert_eq!(
                note.nf(view.fvk().vk.nk(), record.position).0,
                record.nullifier
            );
        }
    };

    let mut wallet = open();
    assert_eq!(wallet.sapling_viewing_addresses_bytes().unwrap(), addresses);
    assert!(wallet.sapling_addresses_bytes().unwrap().is_empty());
    check(&wallet);

    let phrase = "abandon ".repeat(23) + "art";
    let hd = HdMasterSeed::from_mnemonic(&phrase, "").unwrap();
    let imported = ExtendedSpendingKey::master(&[42; 32]).unwrap();
    assert!(wallet
        .import_sapling_extsk(*hd.derive_sapling_extsk(0).unwrap())
        .unwrap());
    assert!(wallet.import_sapling_extsk(imported.to_bytes()).unwrap());
    drop(wallet);

    let reloaded = open();
    assert_eq!(reloaded.sapling_addresses_bytes().unwrap(), addresses[..2]);
    assert_eq!(
        reloaded.sapling_viewing_addresses_bytes().unwrap(),
        addresses[2..]
    );
    assert!(
        reloaded.sapling_extsk_for_address(&addresses[0]).unwrap()
            == Some(*hd.derive_sapling_extsk(0).unwrap())
    );
    assert!(
        reloaded.sapling_extsk_for_address(&addresses[1]).unwrap() == Some(imported.to_bytes())
    );
    assert!(reloaded
        .sapling_extsk_for_address(&addresses[2])
        .unwrap()
        .is_none());
    check(&reloaded);
}

#[test]
fn sapling_import_preserves_issued_diversifiers_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Wallet::load_or_create(dir.path(), Network::Regtest).unwrap();
    let mut wallet = open();
    let key = wallet
        .hd_seed
        .as_ref()
        .unwrap()
        .derive_sapling_extsk(0)
        .unwrap();
    let view = sapling_extfvk_from_extsk(&key).unwrap();
    let dfvk = sapling_crypto::zip32::ExtendedFullViewingKey::read(view.as_slice())
        .unwrap()
        .to_diversifiable_full_viewing_key();
    // Emulate an older watch-only file with issued addresses on both sides
    // of a carry. The wallet stores the 88-bit position in little-endian order.
    for (stop, first_import) in [(256u32, true), (512, false)] {
        assert!(wallet.import_sapling_extfvk(view).unwrap());
        let stop = DiversifierIndex::from(stop);
        wallet.sapling_viewing_keys[0].next_diversifier_index = *stop.as_bytes();
        wallet.save().unwrap();
        drop(wallet);
        wallet = open();
        let issued = wallet.sapling_viewing_addresses_bytes().unwrap();
        assert!(issued.len() > 1);
        let previous = wallet.sapling_addresses_bytes().unwrap();
        let path = wallet.path.clone();
        wallet.path = path.join("not-a-directory");
        assert!(wallet.import_sapling_extsk(*key).is_err());
        wallet.path = path;
        assert_eq!(wallet.sapling_viewing_addresses_bytes().unwrap(), issued);
        assert_eq!(wallet.sapling_addresses_bytes().unwrap(), previous);
        assert_eq!(wallet.import_sapling_extsk(*key).unwrap(), first_import);
        drop(wallet);
        wallet = open();
        assert!(wallet.sapling_viewing_addresses_bytes().unwrap().is_empty());
        let spendable = wallet.sapling_addresses_bytes().unwrap();
        assert_eq!(spendable.len(), issued.len());
        assert_eq!(spendable, issued);
        let next = wallet.generate_new_sapling_address_bytes().unwrap();
        assert_eq!(next, dfvk.find_address(stop).unwrap().1.to_bytes());
        assert!(!issued.contains(&next));
    }
}

#[test]
fn sapling_hd_materialization_promotes_watched_account_before_issuing() {
    for import_unrelated in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let open = || Wallet::load_or_create(dir.path(), Network::Regtest).unwrap();
        let mut wallet = open();
        let seed = wallet.hd_seed.as_ref().unwrap();
        let view = sapling_extfvk_from_extsk(&seed.derive_sapling_extsk(0).unwrap()).unwrap();
        let other = seed.derive_sapling_extsk(1).unwrap();
        let separate = sapling_extfvk_from_extsk(&seed.derive_sapling_extsk(2).unwrap()).unwrap();
        let dfvk = sapling_crypto::zip32::ExtendedFullViewingKey::read(view.as_slice())
            .unwrap()
            .to_diversifiable_full_viewing_key();
        let stop = DiversifierIndex::from(256u32);
        let expected = dfvk.find_address(stop).unwrap().1.to_bytes();
        assert!(wallet.import_sapling_extfvk(view).unwrap());
        wallet.sapling_viewing_keys[0].next_diversifier_index = *stop.as_bytes();
        let issued = wallet.sapling_viewing_addresses_bytes().unwrap();
        assert!(wallet.import_sapling_extfvk(separate).unwrap());
        drop(wallet);
        let mut wallet = open();
        let original = wallet.path.clone();
        wallet.path = original.join("not-a-directory");
        if import_unrelated {
            assert!(wallet.import_sapling_extsk(*other).is_err());
        } else {
            assert!(wallet.generate_new_sapling_address_bytes().is_err());
        }
        assert!(wallet.sapling_keys.is_empty());
        assert_eq!(wallet.sapling_viewing_keys.len(), 2);
        assert_eq!(
            wallet.sapling_viewing_keys[0].next_diversifier_index,
            *stop.as_bytes()
        );
        wallet.path = original;
        if import_unrelated {
            assert!(wallet.import_sapling_extsk(*other).unwrap());
            drop(wallet);
            wallet = open();
            assert_eq!(
                wallet.sapling_keys[0].next_diversifier_index,
                *stop.as_bytes()
            );
        }
        let next = wallet.generate_new_sapling_address_bytes().unwrap();
        assert_eq!(next, expected);
        assert!(!issued.contains(&next));
        drop(wallet);
        let mut wallet = open();
        assert_eq!(wallet.sapling_viewing_keys.len(), 1);
        assert_eq!(wallet.sapling_viewing_keys[0].extfvk, separate);
        assert_eq!(wallet.sapling_keys[0].extfvk, view);
        assert_eq!(
            wallet
                .sapling_keys
                .iter()
                .filter(|k| k.extfvk == view)
                .count(),
            1
        );
        assert!(wallet
            .sapling_addresses_bytes()
            .unwrap()
            .starts_with(&issued));
        let following = wallet.generate_new_sapling_address_bytes().unwrap();
        assert_ne!(following, next);
        assert!(!issued.contains(&following));
    }
}

#[test]
fn sapling_hd_activation_keeps_the_larger_issued_range() {
    // 257 starts with 0x01 and 512 with 0x00 in the on-disk representation.
    // Both paths must compare their numeric positions across a byte carry.
    for (spending, watching) in [(257u32, 512u32), (512, 257)] {
        for import_unrelated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let open = || Wallet::load_or_create(dir.path(), Network::Regtest).unwrap();
            let mut wallet = open();
            let other = wallet
                .hd_seed
                .as_ref()
                .unwrap()
                .derive_sapling_extsk(1)
                .unwrap();
            wallet.generate_new_sapling_address_bytes().unwrap();
            let view = wallet.sapling_keys[0].extfvk;
            let dfvk = sapling_crypto::zip32::ExtendedFullViewingKey::read(view.as_slice())
                .unwrap()
                .to_diversifiable_full_viewing_key();
            wallet.sapling_keys[0].next_diversifier_index =
                *DiversifierIndex::from(spending).as_bytes();
            assert!(wallet.import_sapling_extfvk(view).unwrap());
            wallet.sapling_viewing_keys[0].next_diversifier_index =
                *DiversifierIndex::from(watching).as_bytes();
            wallet.save().unwrap();
            drop(wallet);
            let mut wallet = open();
            let stop = DiversifierIndex::from(spending.max(watching));
            if import_unrelated {
                assert!(wallet.import_sapling_extsk(*other).unwrap());
                drop(wallet);
                wallet = open();
                assert_eq!(
                    wallet.sapling_keys[0].next_diversifier_index,
                    *stop.as_bytes()
                );
            }
            let next = wallet.generate_new_sapling_address_bytes().unwrap();
            assert_eq!(next, dfvk.find_address(stop).unwrap().1.to_bytes());
            drop(wallet);
            let wallet = open();
            assert!(wallet.sapling_viewing_keys.is_empty());
            assert_eq!(wallet.sapling_keys[0].extfvk, view);
            assert_eq!(
                wallet
                    .sapling_keys
                    .iter()
                    .filter(|k| k.extfvk == view)
                    .count(),
                1
            );
            assert!(DiversifierIndex::from(wallet.sapling_keys[0].next_diversifier_index) > stop);
        }
    }
}

#[test]
fn exhausted_sapling_watch_range_leaves_account_lists_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let mut wallet = Wallet::load_or_create(dir.path(), Network::Regtest).unwrap();
    let secret = wallet
        .hd_seed
        .as_ref()
        .unwrap()
        .derive_sapling_extsk(0)
        .unwrap();
    let view = sapling_extfvk_from_extsk(&secret).unwrap();
    assert!(wallet.import_sapling_extfvk(view).unwrap());
    wallet.sapling_viewing_keys[0].next_diversifier_index = [0xff; 11];
    let revision = wallet.revision;
    assert!(wallet.generate_new_sapling_address_bytes().is_err());
    assert_eq!(wallet.revision, revision);
    assert!(wallet.sapling_keys.is_empty());
    assert_eq!(wallet.sapling_viewing_keys.len(), 1);
    assert_eq!(wallet.sapling_viewing_keys[0].extfvk, view);
    assert_eq!(
        wallet.sapling_viewing_keys[0].next_diversifier_index,
        [0xff; 11]
    );
}
