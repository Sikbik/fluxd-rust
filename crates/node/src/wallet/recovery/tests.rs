use super::*;
use crate::pq_timelock::{self, PqTimelockVaultRecord, TimelockSpendBranch};
use crate::pq_vault::{VaultInput, VaultSpend, VaultSpendHint};
use crate::rpc::backup_wallet_with_sidecars;
use fluxd_primitives::address::secret_key_to_wif;
use fluxd_primitives::hash::{hex_decode, hex_encode, sha256};
use fluxd_primitives::outpoint::OutPoint;
use serde_json::{json, Value};
use std::sync::Mutex;
use tempfile::tempdir;

const NETWORK: Network = Network::Regtest;

fn fixture(dir: &Path) -> Mutex<Wallet> {
    let mut wallet = Wallet::load_or_create(dir, NETWORK).unwrap();
    wallet.generate_new_address(true).unwrap();
    Mutex::new(wallet)
}

fn assert_private(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for item in fs::read_dir(dir).unwrap() {
            let entry = item.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            assert_eq!(
                entry.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

fn clawback_fixture() -> PqTimelockVaultRecord {
    let (_, emergency_pk) = pq_timelock::generate_fresh_keypair().unwrap();
    let (hot_sk, hot_pk) = pq_timelock::generate_fresh_keypair().unwrap();
    let emergency = pq_timelock::generate_fresh_preimage().unwrap();
    let hot = pq_timelock::generate_fresh_preimage().unwrap();
    let spec = pq_timelock::build_pq_clawback_vault_with_secrets(
        &emergency_pk,
        sha256(&*emergency),
        Some(*emergency),
        &hot_pk,
        *hot,
        2,
        10,
        NETWORK,
    )
    .unwrap();
    PqTimelockVaultRecord::hot_clawback(
        &spec,
        pq_timelock::encode_secret_key_wif(&hot_sk, NETWORK),
        None,
        2,
    )
}

fn opening_hash(opening: &str) -> [u8; 32] {
    let bytes = Zeroizing::new(hex_decode(opening).unwrap());
    assert_eq!(bytes.len(), 32);
    sha256(&bytes)
}

fn assert_commitments(pq: &PqVaultStore, tl: &PqTimelockVaultStore) {
    assert_eq!(pq.vaults.len(), 2);
    for v in &pq.vaults {
        let script = hex_decode(&v.redeem_script_hex).unwrap();
        let hashes: Vec<_> = v.preimages_hex.iter().map(|s| opening_hash(s)).collect();
        let commitments = match v.kind.as_str() {
            "pq_1of1" => vec![
                crate::pq_vault::parse_pq_vault_redeem_script(&script)
                    .unwrap()
                    .0,
            ],
            "pq_2of2_multisig" => crate::pq_vault::parse_pq_multisig_redeem_script(&script)
                .unwrap()
                .commits
                .to_vec(),
            _ => panic!("unexpected vault kind"),
        };
        assert_eq!(commitments, hashes);
        assert_eq!(
            v.commits_hex,
            hashes.iter().map(|h| hex_encode(h)).collect::<Vec<_>>()
        );
        assert_eq!(
            v.address,
            crate::pq_vault::pq_vault_address(&script, NETWORK).unwrap()
        );
    }
    for v in &tl.vaults {
        let script = hex_decode(&v.redeem_script_hex).unwrap();
        let parsed = pq_timelock::parse_pq_timelock_redeem_script(&script).unwrap();
        assert_eq!(
            v.address,
            crate::pq_vault::pq_vault_address(&script, NETWORK).unwrap()
        );
        assert_eq!(parsed.locktime, v.locktime);
        assert_eq!(hex_encode(&parsed.immediate_commit), v.immediate_commit_hex);
        assert_eq!(hex_encode(&parsed.delayed_commit), v.delayed_commit_hex);
        assert_eq!(
            opening_hash(v.delayed_preimage_hex.as_deref().unwrap()),
            parsed.delayed_commit
        );
        match v.kind {
            pq_timelock::PqTimelockVaultKind::Inheritance => {
                assert!(v.immediate_privkey_wif.is_some());
                assert_eq!(
                    opening_hash(v.immediate_preimage_hex.as_deref().unwrap()),
                    parsed.immediate_commit
                );
            }
            pq_timelock::PqTimelockVaultKind::Clawback => {
                assert!(v.immediate_privkey_wif.is_none() && v.immediate_preimage_hex.is_none());
            }
        }
        let mut key =
            pq_timelock::decode_secret_key_wif(v.delayed_privkey_wif.as_deref().unwrap(), NETWORK)
                .unwrap();
        let derived = secp256k1::PublicKey::from_secret_key(&secp256k1::Secp256k1::new(), &key);
        key.non_secure_erase();
        assert_eq!(derived.serialize(), parsed.delayed_pubkey);
    }
}

#[test]
fn clean_machine_restores_locked_wallet_all_sidecars_and_rotation_history() {
    let export = tempdir().unwrap();
    let clean = tempdir().unwrap();
    let dest = clean.path().join("new-data-dir");
    let passphrase = "synthetic-regtest-passphrase";
    let custom_wif = Zeroizing::new(secret_key_to_wif(&[0x42; 32], NETWORK, true));
    let op = OutPoint {
        hash: [7; 32],
        index: 1,
    };
    let mut expected: BTreeSet<_> = PAYLOADS.into_iter().map(str::to_owned).collect();
    let (
        bundle,
        fingerprint,
        taddr,
        zaddr,
        tkey,
        zkey,
        vault,
        pq_seed,
        openings,
        tl_secrets,
        pairing,
        ssp_seed,
    ) = {
        let source = tempdir().unwrap();
        let dir = source.path();
        let mut w = Wallet::load_or_create(dir, NETWORK).unwrap();
        w.confirm_hd_seed_backup().unwrap();
        let fingerprint = w.hd_fingerprint_hex().unwrap();
        let taddr = w.generate_new_address(true).unwrap();
        let zaddr = w.generate_new_sapling_address_bytes().unwrap();
        let tkey = Zeroizing::new(w.dump_wif_for_address(&taddr).unwrap().unwrap());
        let zkey = Zeroizing::new(w.sapling_extsk_for_address(&zaddr).unwrap().unwrap());
        w.lock_outpoint_with_reason(op.clone(), "regtest-lock")
            .unwrap();

        let mut nodes = FluxnodeManagerStore::default();
        nodes
            .upsert_node(
                &"12".repeat(32),
                0,
                "regtest-node",
                None,
                Some(Some(custom_wif.clone())),
                NETWORK,
                false,
                Some(fingerprint.clone()),
            )
            .unwrap();
        nodes.save_with_wallet(dir, &w).unwrap();

        let mut pq = PqVaultStore::load_or_create_with_wallet(dir, &w).unwrap();
        pq.allocate_deterministic_single(NETWORK, 1).unwrap();
        pq.allocate_deterministic_multisig(NETWORK, 2).unwrap();
        let mut hash_history = VaultSpend {
            attempt_height: Some(40),
            attempted_txid: Some("32".repeat(32)),
            verification_hint: Some(VaultSpendHint {
                txid: "32".repeat(32),
                height: 41,
                block_hash: "51".repeat(32),
                archived: true,
            }),
            inputs: vec![VaultInput {
                txid: "14".repeat(32),
                index: 1,
                height: Some(3),
            }],
            ..Default::default()
        };
        hash_history.expose(None);
        pq.spends.insert(pq.vaults[0].address.clone(), hash_history);
        pq.save_with_wallet(dir, &w).unwrap();
        let vault = pq.vaults[0].address.clone();
        let pq_seed = Zeroizing::new(pq.master_seed_bytes().unwrap());
        let openings = Zeroizing::new(pq.vaults[0].preimages_hex.clone());
        let mut tl = crate::wallet::tests::populated_timelock_store();
        let mut clawback = clawback_fixture();
        clawback.spent_txid = Some("71".repeat(32));
        clawback.spent_branch = Some(TimelockSpendBranch::HotDelayed);
        clawback.archived = true;
        let mut history = VaultSpend {
            confirmed_height: Some(43),
            confirmed_block_hash: Some("31".repeat(32)),
            ..Default::default()
        };
        history.expose(clawback.spent_branch);
        tl.spends.insert(clawback.address.clone(), history);
        tl.vaults.push(clawback);
        tl.save_with_wallet(dir, &w).unwrap();
        let tl_secrets = Zeroizing::new(serde_json::to_vec(&tl.vaults).unwrap());
        let mut ssp = SspVaultState::load_or_create_with_wallet(dir, None, &w).unwrap();
        let phone = SspVaultState::generate_new(None).unwrap();
        let pairing = phone.wallet_flux_xpub.clone();
        ssp.key_flux_xpub = Some(pairing.clone());
        ssp.next_receive_index = 17;
        ssp.save_with_wallet(dir, &w).unwrap();
        let ssp_seed = Zeroizing::new(ssp.master_seed_hex.clone());
        w.encryptwallet(passphrase).unwrap();
        assert!(!w.is_unlocked_in_memory());
        // Include several distinct generations, even if two were made in the same second.
        for path in [
            ssp.backup_timestamped_with_wallet(dir, &w).unwrap(),
            ssp.backup_timestamped_with_wallet(dir, &w).unwrap(),
            pq.backup_timestamped_with_wallet(dir, &w).unwrap(),
        ] {
            expected.insert(path.file_name().unwrap().to_string_lossy().into_owned());
        }
        for base in [
            WALLET_FILE_NAME,
            FLUXNODE_MANAGER_FILE_NAME,
            COIN_CONTROL_FILE_NAME,
            PQ_TIMELOCK_VAULTS_FILE_NAME,
        ] {
            let name = format!("{base}.bak.123.2");
            fs::copy(dir.join(base), dir.join(&name)).unwrap();
            expected.insert(name);
        }
        fs::write(dir.join("flux.conf"), "ignored").unwrap();
        fs::write(dir.join(".cookie"), "ignored").unwrap();
        fs::write(dir.join("peers.dat"), "ignored").unwrap();
        let wallet = Mutex::new(w);
        let bundle =
            backup_wallet_with_sidecars(&wallet, "recovery.bundle", Some(export.path())).unwrap();
        assert!(!wallet.lock().unwrap().is_unlocked_in_memory());
        assert_private(&bundle);
        assert_eq!(inventory(&bundle, true).unwrap(), expected);
        let raw = fs::read(bundle.join(MANIFEST)).unwrap();
        assert_eq!(
            fs::read_to_string(bundle.join(COMPLETE)).unwrap(),
            format!("{:x}\n", Sha256::digest(&raw))
        );
        assert!(!String::from_utf8_lossy(&raw).contains(custom_wif.as_str()));
        let manifest: Manifest = serde_json::from_slice(&raw).unwrap();
        assert_eq!(manifest.version, 1);
        assert_eq!(manifest.network, "regtest");
        assert_eq!(manifest.files.len(), expected.len());
        for file in manifest.files {
            let bytes = Zeroizing::new(fs::read(dir.join(&file.name)).unwrap());
            assert_eq!(file.bytes, bytes.len() as u64);
            assert_eq!(file.sha256, format!("{:x}", Sha256::digest(&*bytes)));
        }
        (
            bundle,
            fingerprint,
            taddr,
            zaddr,
            tkey,
            zkey,
            vault,
            pq_seed,
            openings,
            tl_secrets,
            pairing,
            ssp_seed,
        )
    }; // Source directory and all in-memory wallet state are gone.

    let args = [
        "wallet",
        "--network",
        "regtest",
        "--data-dir",
        dest.to_str().unwrap(),
        "restore-bundle",
        bundle.to_str().unwrap(),
    ];
    let crate::CliAction::Simple(crate::cli::SimpleCommand::Wallet {
        opts,
        subcommand,
        args,
    }) = crate::parse_args_from(args.into_iter().map(str::to_owned), false).unwrap()
    else {
        panic!("restore must use the wallet command")
    };
    assert_eq!(subcommand, "restore-bundle");
    restore_cli(&opts, &args).unwrap();
    assert_private(&dest);
    assert_eq!(fs::read_dir(&dest).unwrap().count(), expected.len());
    for name in expected {
        let a = Zeroizing::new(fs::read(dest.join(&name)).unwrap());
        let b = Zeroizing::new(fs::read(bundle.join(&name)).unwrap());
        assert!(a == b, "restored payload differs");
    }
    drop(export);
    // Check the restored bytes before an unlock or migration can rewrite them.
    let sealed_pq = PqVaultStore::load(&dest).unwrap().unwrap();
    let sealed_tl = PqTimelockVaultStore::load(&dest).unwrap().unwrap();
    assert!(sealed_pq.is_sealed() && !sealed_pq.has_unsealed_secrets());
    assert!(sealed_tl.is_sealed() && !sealed_tl.has_unsealed_secrets());
    let pq_bytes = Zeroizing::new(fs::read_to_string(dest.join(PQ_VAULT_FILE_NAME)).unwrap());
    let tl_bytes =
        Zeroizing::new(fs::read_to_string(dest.join(PQ_TIMELOCK_VAULTS_FILE_NAME)).unwrap());
    let seed_hex = Zeroizing::new(hex_encode(&*pq_seed));
    assert!(!pq_bytes.contains(seed_hex.as_str()));
    for opening in openings.iter() {
        assert!(!pq_bytes.contains(opening));
    }
    let expected_tl: Vec<PqTimelockVaultRecord> = serde_json::from_slice(&tl_secrets).unwrap();
    for record in &expected_tl {
        for secret in [
            record.immediate_privkey_wif.as_deref(),
            record.delayed_privkey_wif.as_deref(),
            record.immediate_preimage_hex.as_deref(),
            record.delayed_preimage_hex.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(!tl_bytes.contains(secret));
        }
    }
    drop(expected_tl);
    let mut w = Wallet::load_or_create(&dest, NETWORK).unwrap();
    assert!(w.is_encrypted() && !w.is_unlocked_in_memory());
    assert!(w.dump_wif_for_address(&taddr).is_err());
    w.walletpassphrase(passphrase, 60).unwrap();
    assert!(w.integrity_alert().is_none());
    assert_eq!(
        w.hd_fingerprint_hex().as_deref(),
        Some(fingerprint.as_str())
    );
    assert!(Zeroizing::new(w.dump_wif_for_address(&taddr).unwrap().unwrap()) == tkey);
    assert!(Zeroizing::new(w.sapling_extsk_for_address(&zaddr).unwrap().unwrap()) == zkey);
    assert!(w.locked_outpoints().contains(&op));
    let nodes = FluxnodeManagerStore::load_unsealed_with_wallet(&dest, &w).unwrap();
    assert!(nodes.nodes[0].custom_node_wif.as_deref() == Some(custom_wif.as_str()));
    let pq = PqVaultStore::load_or_create_with_wallet(&dest, &w).unwrap();
    assert_eq!(pq.vaults[0].address, vault);
    assert!(Zeroizing::new(pq.master_seed_bytes().unwrap()) == pq_seed);
    assert!(!openings.is_empty() && pq.vaults[0].preimages_hex == *openings);
    let tl = PqTimelockVaultStore::load_or_create_with_wallet(&dest, &w).unwrap();
    assert_eq!(tl.vaults.len(), 2);
    assert_commitments(&pq, &tl);
    let disclosure = &pq.spends[&vault];
    assert!(disclosure.preimage_exposed);
    assert_eq!(disclosure.attempt_height, Some(40));
    assert_eq!(disclosure.attempted_txid, Some("32".repeat(32)));
    assert_eq!(
        disclosure.inputs,
        [VaultInput {
            txid: "14".repeat(32),
            index: 1,
            height: Some(3)
        }]
    );
    assert_eq!(
        disclosure.verification_hint,
        Some(VaultSpendHint {
            txid: "32".repeat(32),
            height: 41,
            block_hash: "51".repeat(32),
            archived: true,
        })
    );
    let record = &tl.vaults[1];
    assert_eq!(record.kind, pq_timelock::PqTimelockVaultKind::Clawback);
    let history = &tl.spends[&record.address];
    assert!(history.preimage_exposed && record.archived);
    assert_eq!(history.exposed_branches, [TimelockSpendBranch::HotDelayed]);
    assert_eq!(history.confirmed_height, Some(43));
    assert_eq!(history.confirmed_block_hash, Some("31".repeat(32)));
    assert!(Zeroizing::new(serde_json::to_vec(&tl.vaults).unwrap()) == tl_secrets);
    let ssp = SspVaultState::load_unsealed_with_wallet(&dest, &w)
        .unwrap()
        .unwrap();
    assert!(ssp.master_seed_hex == *ssp_seed);
    assert!(ssp.key_flux_xpub.as_deref() == Some(pairing.as_str()));
    assert_eq!(ssp.next_receive_index, 17);
}

fn replace_manifest(bundle: &Path, manifest: &Value) {
    let raw = serde_json::to_vec(manifest).unwrap();
    fs::write(bundle.join(MANIFEST), &raw).unwrap();
    fs::write(bundle.join(COMPLETE), marker(&raw)).unwrap();
}

#[test]
fn exact_manifest_rejects_damage_extra_files_and_untrusted_paths_without_publication() {
    let root = tempdir().unwrap();
    let dir = root.path();
    let w = fixture(dir);
    let history = "ssp_vault.json.bak.2.1";
    fs::write(dir.join(history), b"old opaque backup").unwrap();
    let bundle = backup_wallet_with_sidecars(&w, "one", None).unwrap();
    let dest = dir.join("restore");
    let reject = || {
        assert!(restore(&bundle, &dest, NETWORK).is_err());
        assert!(!dest.exists());
        assert!(!fs::read_dir(dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".wallet-recovery-")));
    };
    assert!(restore(&bundle, &dest, Network::Testnet).is_err());
    assert!(restore(&bundle, &bundle.join("nested"), NETWORK).is_err());
    assert!(restore(&bundle, &dir.join("..").join("escape"), NETWORK).is_err());
    let raw = fs::read(bundle.join(MANIFEST)).unwrap();
    let original: Value = serde_json::from_slice(&raw).unwrap();
    fs::remove_file(bundle.join(COMPLETE)).unwrap();
    reject();
    fs::write(bundle.join(COMPLETE), "0".repeat(65)).unwrap();
    reject();
    fs::write(bundle.join(COMPLETE), marker(&raw)).unwrap();
    fs::write(bundle.join("unexpected"), []).unwrap();
    reject();
    fs::remove_file(bundle.join("unexpected")).unwrap();
    fs::write(bundle.join("pq_vault.json.bak.9"), []).unwrap();
    reject();
    fs::remove_file(bundle.join("pq_vault.json.bak.9")).unwrap();
    fs::remove_file(bundle.join(history)).unwrap();
    reject();
    fs::write(bundle.join(history), b"old opaque backuP").unwrap(); // unchanged length
    reject();
    fs::write(bundle.join(history), b"old opaque backup").unwrap();
    for (field, value) in [
        ("version", json!(2)),
        ("extra", json!(true)),
        ("network", json!("mainnet")),
    ] {
        let mut bad = original.clone();
        bad[field] = value;
        replace_manifest(&bundle, &bad);
        reject();
    }
    for (field, value) in [
        ("name", json!("../wallet.dat")),
        ("name", json!("/wallet.dat")),
        ("bytes", json!(1)),
        ("sha256", json!("invalid")),
        ("unexpected", json!(1)),
    ] {
        let mut bad = original.clone();
        bad["files"][0][field] = value;
        replace_manifest(&bundle, &bad);
        reject();
    }
    let mut bad = original.clone();
    bad["files"]
        .as_array_mut()
        .unwrap()
        .push(original["files"][0].clone());
    replace_manifest(&bundle, &bad);
    reject();
    let mut missing = original.clone();
    missing["files"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f["name"] != WALLET_FILE_NAME);
    fs::remove_file(bundle.join(WALLET_FILE_NAME)).unwrap();
    replace_manifest(&bundle, &missing);
    reject();
    // Even a matching digest must not install an undecodable wallet.
    let mut bad = original.clone();
    let last = bad["files"].as_array_mut().unwrap().last_mut().unwrap();
    last["bytes"] = json!(3);
    last["sha256"] = json!(format!("{:x}", Sha256::digest(b"bad")));
    fs::write(bundle.join(WALLET_FILE_NAME), b"bad").unwrap();
    replace_manifest(&bundle, &bad);
    reject();
}

#[cfg(unix)]
#[test]
fn refuses_links_unsafe_sources_and_existing_or_racing_destinations() {
    use std::os::unix::fs::symlink;
    let root = tempdir().unwrap();
    let dir = root.path();
    let w = fixture(dir);
    let backup = || backup_wallet_with_sidecars(&w, "safe", None);
    let history = dir.join("ssp_vault.json.bak.42");
    let unrelated = dir.join("unrelated");
    fs::write(&unrelated, b"outside").unwrap();
    symlink(&unrelated, &history).unwrap();
    assert!(backup().is_err());
    fs::remove_file(&history).unwrap();
    fs::hard_link(&unrelated, &history).unwrap();
    assert!(backup().is_err());
    fs::remove_file(&history).unwrap();
    fs::create_dir(&history).unwrap();
    assert!(backup().is_err());
    fs::remove_dir(&history).unwrap();
    fs::write(dir.join(WALLET_REKEY_JOURNAL_FILE_NAME), b"pending").unwrap();
    assert!(backup().is_err());
    fs::remove_file(dir.join(WALLET_REKEY_JOURNAL_FILE_NAME)).unwrap();
    let bundle = backup().unwrap();
    assert!(backup().is_err());
    let dest = dir.join("new");
    symlink(dir.join("absent"), &dest).unwrap();
    assert!(restore(&bundle, &dest, NETWORK).is_err());
    assert!(dest.is_symlink());
    fs::remove_file(&dest).unwrap();
    // Race in an empty directory after the preflight check.
    let staged = Stage::new(&dest, Some(&bundle)).unwrap();
    let stage_path = staged.path.clone();
    fs::write(stage_path.join("partial"), []).unwrap();
    fs::create_dir(&dest).unwrap();
    assert!(staged.publish().is_err());
    assert!(!stage_path.exists());
    assert!(fs::read_dir(&dest).unwrap().next().is_none());
    assert!(restore(&bundle, &dest, NETWORK).is_err());
    fs::write(dest.join(WALLET_FILE_NAME), "must survive").unwrap();
    assert!(restore(&bundle, &dest, NETWORK).is_err());
    assert_eq!(
        fs::read(dest.join(WALLET_FILE_NAME)).unwrap(),
        b"must survive"
    );
    let other = dir.join("other");
    for name in [COMPLETE, MANIFEST, WALLET_FILE_NAME] {
        let file = bundle.join(name);
        let real = dir.join("outside");
        fs::rename(&file, &real).unwrap();
        symlink(&real, &file).unwrap();
        assert!(restore(&bundle, &other, NETWORK).is_err());
        assert!(!other.exists());
        fs::remove_file(&file).unwrap();
        fs::rename(&real, &file).unwrap();
    }
    symlink(&bundle, &other).unwrap();
    assert!(restore(&other, &dir.join("new-wallet"), NETWORK).is_err());
    assert!(restore(&bundle, &other.join("new-wallet"), NETWORK).is_err());
}

#[test]
fn backup_refuses_corrupt_sidecar_without_leaking_its_content_or_publishing() {
    let dir = tempdir().unwrap();
    let w = fixture(dir.path());
    let path = dir.path().join(FLUXNODE_MANAGER_FILE_NAME);
    fs::write(&path, br#"{"version":"sensitive-example"}"#).unwrap();
    let err = backup_wallet_with_sidecars(&w, "one", None).unwrap_err();
    assert!(!err.message().contains("sensitive-example"));
    assert!(fs::read_dir(dir.path().join("backups"))
        .unwrap()
        .next()
        .is_none());
    fs::remove_file(path).unwrap();
    backup_wallet_with_sidecars(&w, "one", None).unwrap();
}

#[test]
fn interrupted_publication_and_legacy_plaintext_warnings() {
    let root = tempdir().unwrap();
    let dir = root.path();
    let wallet = fixture(dir);
    let backups = backups_dir(dir, None).unwrap();
    let old = backups.join("wallet-pre-restore-1.dat");
    fs::copy(dir.join(WALLET_FILE_NAME), &old).unwrap();
    let target = backups.join("published");
    let stage = Stage::new(&target, None).unwrap();
    copy_payload(dir, &stage, WALLET_FILE_NAME, None).unwrap();
    let tmp = stage.path.clone();
    assert!(!target.exists());
    assert_eq!(unencrypted_backups(dir).len(), 2);
    drop(stage);
    assert!(!target.exists() && !tmp.exists());
    assert_eq!(unencrypted_backups(dir), vec!["wallet-pre-restore-1.dat"]);
    let bundle = backup_wallet_with_sidecars(&wallet, "published", None).unwrap();
    // A crash after the marker was written but before the final rename must
    // not make a temporary directory a restore candidate.
    fs::rename(bundle, &tmp).unwrap();
    let dest = dir.join("restored");
    assert!(restore(&tmp, &dest, NETWORK).is_err());
    assert!(!dest.exists());
    backup_wallet_with_sidecars(&wallet, "published", None).unwrap();
    restore(&target, &dest, NETWORK).unwrap();
}

#[cfg(unix)]
#[test]
fn rejects_unsafe_directories_and_reserved_names_before_materializing_a_new_wallet() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempdir().unwrap();
    let dir = root.path();
    let wallet = Mutex::new(Wallet::load_or_create(dir, NETWORK).unwrap());
    let export = dir.join("outside");
    fs::create_dir(&export).unwrap();
    let link = dir.join("backups");
    symlink(&export, &link).unwrap();
    assert!(backup_wallet_with_sidecars(&wallet, "name", None).is_err());
    let trailing = format!("{}/", link.display());
    assert!(backup_wallet_with_sidecars(&wallet, "name", Some(Path::new(&trailing))).is_err());
    fs::set_permissions(&export, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(backup_wallet_with_sidecars(&wallet, "name", Some(&export)).is_err());
    for name in PAYLOADS {
        assert!(backup_wallet_with_sidecars(&wallet, name, Some(dir)).is_err());
    }
    assert!(!dir.join(WALLET_FILE_NAME).exists());
    assert!(fs::read_dir(&export).unwrap().next().is_none());
}
