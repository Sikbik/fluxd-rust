use super::super::timelocks::SweepReader;
use super::*;
use crate::pq_timelock::PqTimelockVaultStore;

fn fixture() -> Harness {
    let mut h = Harness::new("timelock-controls");
    h.state.network = Network::Regtest;
    let mut h = h.with_wallet();
    h.state.set_screen(Screen::Wallet);
    h.state.set_wallet_mode(WalletMode::Timelock);
    h.state.wallet_encrypted = Some(false);
    h
}

fn click_text(h: &mut Harness, width: u16, height: u16, label: &str) {
    let text = h.render(width, height);
    let (row, col) = text
        .lines()
        .enumerate()
        .find_map(|(y, line)| {
            let (prefix, _) = line.split_once(label)?;
            Some((y as u16, prefix.chars().count() as u16))
        })
        .unwrap_or_else(|| panic!("missing {label} in {text}"));
    h.click(col + 1, row);
}

#[test]
fn timelock_empty_actions_open_by_mouse_and_keyboard_without_persisting() {
    let mut h = fixture();
    for (key, action, field) in [
        ('I', "I Inherit", "Locktime"),
        ('C', "C Clawback", "Delay"),
        ('r', "r Import", "Recovery kit"),
    ] {
        h.key(KeyCode::Char(key));
        assert!(
            h.state.wallet_modal.is_some(),
            "key {key} did not open a form"
        );
        assert!(h.render(80, 24).contains(field));
        h.key(KeyCode::Esc);
        for (width, height) in [(48, 16), (80, 24), (148, 38)] {
            click_text(&mut h, width, height, action);
            assert!(
                h.render(width, height).contains(field),
                "click {action} at {width}"
            );
            h.key(KeyCode::Esc);
            assert!(h.state.wallet_modal.is_none());
        }
    }
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    assert!(!crate::pq_vault::PqVaultStore::path_for(&h.data_dir).exists());
}

#[test]
fn timelock_inheritance_requires_review_and_saves_only_on_explicit_confirmation() {
    let mut h = fixture();
    let path = PqTimelockVaultStore::path_for(&h.data_dir);
    h.key(KeyCode::Char('I'));
    h.paste("25000");
    h.key(KeyCode::Tab);
    h.paste(&h.data_dir.display().to_string());
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('Y'));
    assert!(!path.exists());
    let review = h.render(80, 24);
    assert!(
        review.contains("25000") && review.contains("Confirm"),
        "{review}"
    );
    h.key(KeyCode::Enter);
    assert!(!path.exists());
    h.key(KeyCode::Char('Y'));
    let store = PqTimelockVaultStore::load(&h.data_dir)
        .unwrap()
        .expect("vault created");
    assert_eq!(store.vaults.len(), 1);
    assert_eq!(store.vaults[0].locktime, 25000);
    let folder = h.data_dir.join(&store.vaults[0].address);
    for branch in ["owner", "heir"] {
        let kit = folder.join(format!("{branch}.json"));
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&kit).unwrap()).unwrap();
        assert_eq!(json["vault_address"], store.vaults[0].address);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(kit).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    assert_eq!(
        h.state.pq_timelock_snapshot.rows[0].address,
        store.vaults[0].address
    );
    assert!(!crate::pq_vault::PqVaultStore::path_for(&h.data_dir).exists());
}

const EXTERNAL_KEY: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

#[test]
fn timelock_clawback_needs_external_key_and_saves_cold_kit_outside_wallet() {
    let mut h = fixture();
    h.key(KeyCode::Char('C'));
    h.paste("120");
    h.key(KeyCode::Tab);
    h.paste(&h.data_dir.display().to_string());
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).to_lowercase().contains("external"));
    h.key(KeyCode::Tab);
    h.paste(EXTERNAL_KEY);
    h.key(KeyCode::Enter);
    let review = h.render(80, 24);
    assert!(
        review.contains("120") && review.contains(EXTERNAL_KEY),
        "{review}"
    );
    click_text(&mut h, 80, 24, "Confirm");
    let store = PqTimelockVaultStore::load(&h.data_dir).unwrap().unwrap();
    let row = &store.vaults[0];
    assert_eq!(row.locktime, 120);
    assert_eq!(row.immediate_pubkey_hex, EXTERNAL_KEY);
    assert!(row.immediate_privkey_wif.is_none() && row.immediate_preimage_hex.is_none());
    let folder = h.data_dir.join(&row.address);
    let kit: crate::pq_timelock::EmergencyRecoveryKit =
        serde_json::from_slice(&std::fs::read(folder.join("emergency.json")).unwrap()).unwrap();
    assert_eq!(kit.vault_address, row.address);
    assert!(kit.emergency_privkey_wif.is_none());
    assert!(kit.emergency_preimage_hex.is_some());
    assert!(folder.join("hot.json").is_file());
}

#[test]
fn timelock_review_rejects_lost_backup_folder_and_locked_wallet() {
    let mut h = fixture();
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    let pass = "disposable timelock test";
    wallet.lock().unwrap().encryptwallet(pass).unwrap();
    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    let folder = h.data_dir.join("offline");
    std::fs::create_dir(&folder).unwrap();
    h.key(KeyCode::Char('I'));
    h.paste("25000");
    h.key(KeyCode::Tab);
    h.paste(&folder.display().to_string());
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Confirm"));
    std::fs::remove_dir(&folder).unwrap();
    h.key(KeyCode::Char('Y'));
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    assert!(!folder.exists());
    std::fs::create_dir(&folder).unwrap();
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Confirm"));
    #[cfg(unix)]
    {
        // An unmounted device may leave another directory with the same path.
        let moved = folder.with_file_name("original");
        fs::rename(&folder, &moved).unwrap();
        fs::create_dir(&folder).unwrap();
        h.key(KeyCode::Char('Y'));
        assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
        h.key(KeyCode::Enter);
        assert!(h.render(80, 24).contains("Y Confirm"));
    }
    wallet.lock().unwrap().walletlock().unwrap();
    h.key(KeyCode::Char('Y'));
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
}

fn new_inheritance(h: &mut Harness) -> String {
    h.key(KeyCode::Char('I'));
    h.paste("25000");
    h.key(KeyCode::Tab);
    h.paste(&h.data_dir.display().to_string());
    h.key(KeyCode::Enter);
    let review = h.render(80, 24);
    assert!(review.contains("Y Confirm"), "{review}");
    h.key(KeyCode::Char('Y'));
    h.state.pq_timelock_snapshot.rows[0].address.clone()
}

#[test]
fn timelock_import_is_watch_only_and_rejects_mismatched_metadata() {
    let mut source = fixture();
    let address = new_inheritance(&mut source);
    let kit = source.data_dir.join(&address).join("heir.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&kit).unwrap()).unwrap();
    let mut dest = fixture();
    dest.key(KeyCode::Char('r'));
    dest.paste(&kit.display().to_string());
    dest.key(KeyCode::Tab);
    dest.paste("Family");
    dest.key(KeyCode::Enter);
    let preview = dest.render(80, 24);
    assert!(
        preview.contains("Watch only") && preview.contains(&address),
        "{preview}"
    );
    for field in ["heir_privkey_wif", "heir_preimage_hex"] {
        assert!(!preview.contains(json[field].as_str().unwrap()));
    }
    assert!(!PqTimelockVaultStore::path_for(&dest.data_dir).exists());
    dest.key(KeyCode::Char('Y'));
    let wallet_store = PqTimelockVaultStore::load(&dest.data_dir).unwrap().unwrap();
    let rec = &wallet_store.vaults[0];
    assert_eq!(rec.address, address);
    assert_eq!(rec.label.as_deref(), Some("Family"));
    assert!(!rec.has_unsealed_secrets());
    assert!(rec.delayed_privkey_wif.is_none());
    let mut wrong = fixture();
    json["network"] = serde_json::json!("mainnet");
    let path = source.data_dir.join("wrong.json");
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    wrong.key(KeyCode::Char('r'));
    wrong.paste(&path.display().to_string());
    wrong.key(KeyCode::Enter);
    assert!(!wrong.render(80, 24).contains("Y Confirm"));
    assert!(!PqTimelockVaultStore::path_for(&wrong.data_dir).exists());
}

fn init_regtest(h: &mut Harness) {
    let env = h.wallet_env.as_mut().unwrap();
    let cs = &env.chainstate;
    if cs.best_block().unwrap().is_none() {
        crate::ensure_genesis(
            cs,
            &env.chain_params,
            &ValidationFlags::default(),
            None,
            &Mutex::new(()),
        )
        .unwrap();
        for (idx, upgrade) in env.chain_params.consensus.upgrades.iter_mut().enumerate() {
            if idx != fluxd_consensus::upgrades::UpgradeIndex::Pon.as_usize() {
                upgrade.activation_height = 0;
            }
        }
    }
}

fn seed_coins(h: &mut Harness, address: &str, tag: u8, remove: Option<u8>) -> String {
    use fluxd_storage::{Column, WriteBatch};
    init_regtest(h);
    let env = h.wallet_env.as_mut().unwrap();
    let cs = &env.chainstate;
    let script = address_to_script_pubkey(address, Network::Regtest).unwrap();
    let mut batch = WriteBatch::new();
    for id in remove.into_iter().chain([tag]) {
        let op = OutPoint {
            hash: [id; 32],
            index: 0,
        };
        let key = fluxd_chainstate::utxo::outpoint_key_bytes(&op);
        let addr = fluxd_chainstate::address_index::address_outpoint_key(&script, &op).unwrap();
        if id == tag {
            let entry = fluxd_chainstate::utxo::UtxoEntry {
                value: 120_000_000,
                script_pubkey: script.clone(),
                height: 0,
                tx_version: None,
                is_coinbase: false,
            };
            batch.put(Column::Utxo, key.as_bytes(), entry.encode());
            batch.put(Column::AddressOutpoint, addr, []);
        } else {
            batch.delete(Column::Utxo, key.as_bytes());
            batch.delete(Column::AddressOutpoint, addr);
        }
    }
    cs.commit_batch(batch).unwrap();
    env.wallet
        .lock()
        .unwrap()
        .generate_new_address(true)
        .unwrap()
}

fn review_withdrawal(h: &mut Harness) {
    h.key(KeyCode::Enter);
    let mut reader = SweepReader::default();
    let env = h.wallet_env.as_ref().unwrap();
    let rt = env.to_tui_init();
    assert!(reader.poll(&mut h.state, &rt, &env.chain_params));
    let until = Instant::now() + Duration::from_secs(5);
    while !reader.poll(&mut h.state, &rt, &env.chain_params) {
        assert!(Instant::now() < until, "input check timed out");
        std::thread::yield_now();
    }
}

#[test]
fn timelock_spend_binds_inputs_and_amounts_and_broadcasts_only_once() {
    let mut h = fixture();
    let address = new_inheritance(&mut h);
    let dest = seed_coins(&mut h, &address, 41, None);
    click_text(&mut h, 80, 24, "x Spend");
    h.paste(&dest);
    review_withdrawal(&mut h);
    let review = h.render(80, 24);
    for text in [
        &address[..],
        &dest[..],
        "owner",
        "1.19990000",
        "10000",
        "Y Broadcast",
    ] {
        assert!(review.contains(text), "missing {text} in {review}");
    }
    h.key(KeyCode::Enter);
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .mempool
        .lock()
        .unwrap()
        .txids()
        .is_empty());
    seed_coins(&mut h, &address, 42, Some(41));
    h.key(KeyCode::Char('Y'));
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .mempool
        .lock()
        .unwrap()
        .txids()
        .is_empty());
    assert!(!PqTimelockVaultStore::load(&h.data_dir)
        .unwrap()
        .unwrap()
        .spends
        .contains_key(&address));
    review_withdrawal(&mut h);
    click_text(&mut h, 80, 24, "Y Broadcast");
    assert!(
        h.state.wallet_modal.is_none(),
        "{:?}",
        h.state.wallet_status
    );
    let pool = h.wallet_env.as_ref().unwrap().mempool.lock().unwrap();
    assert_eq!(pool.txids().len(), 1);
    let tx = pool.entries().next().unwrap();
    assert_eq!(tx.fee, 10000);
    assert_eq!(tx.tx.vin[0].prevout.hash, [42; 32]);
    assert_eq!(tx.tx.vout[0].value, 119_990_000);
    assert_eq!(
        tx.tx.vout[0].script_pubkey,
        address_to_script_pubkey(&dest, Network::Regtest).unwrap()
    );
    assert!(h.state.active_wallet_qr_payload().is_none());
    assert!(h.state.pq_timelock_snapshot.rows[0].preimage_exposed);
}

#[test]
fn timelock_confirmation_requires_current_visible_review_and_nonprivate_session() {
    let mut h = fixture();
    h.state.is_remote = true;
    for key in ['I', 'C', 'r', 'x'] {
        h.key(KeyCode::Char(key));
        assert!(h.state.wallet_modal.is_none());
    }
    h.state.is_remote = false;
    h.state.set_privacy_mode(true);
    h.key(KeyCode::Char('I'));
    assert!(h.state.wallet_modal.is_none());
    h.state.set_privacy_mode(false);
    h.key(KeyCode::Char('I'));
    h.paste("45000");
    h.key(KeyCode::Tab);
    h.paste(&h.data_dir.display().to_string());
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Y Confirm"));
    assert!(!h.render(32, 9).contains("Y Confirm"));
    h.key(KeyCode::Char('Y'));
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    assert!(h.render(80, 24).contains("Y Confirm"));
    h.state.set_privacy_mode(true);
    h.key(KeyCode::Char('Y'));
    assert!(h.state.wallet_modal.is_none());
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
}

#[test]
fn timelock_rejects_raw_secret_paste_and_does_not_silently_edit_key_or_path() {
    let mut h = fixture();
    h.key(KeyCode::Char('r'));
    let raw = r#"{"heir_privkey_wif":"DO_NOT_ECHO"}"#;
    h.paste(raw);
    assert!(!h.render(80, 24).contains("DO_NOT_ECHO"));
    assert!(h.focused_text().is_empty());
    h.paste("/a\nb");
    assert!(h.focused_text().is_empty());
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('C'));
    h.key(KeyCode::Tab);
    h.key(KeyCode::Tab);
    h.paste(&format!("{EXTERNAL_KEY}!!!"));
    assert!(h.focused_text().is_empty());
}

#[test]
fn timelock_imported_owner_kit_can_authorize_only_its_own_branch() {
    let mut source = fixture();
    let address = new_inheritance(&mut source);
    let file = source.data_dir.join(&address).join("owner.json");
    let kit: crate::pq_timelock::BranchRecoveryBackup =
        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let mut h = fixture();
    h.key(KeyCode::Char('r'));
    h.paste(file.to_str().unwrap());
    h.key(KeyCode::Enter);
    click_text(&mut h, 80, 24, "Y Confirm");
    let dest = seed_coins(&mut h, &address, 76, None);
    h.key(KeyCode::Char('x'));
    h.paste(&dest);
    h.key(KeyCode::Tab);
    h.paste("15000");
    h.key(KeyCode::Tab);
    h.paste(file.to_str().unwrap());
    click_text(&mut h, 80, 24, "Ctrl+F Use heir");
    assert!(h.focused_text().is_empty());
    review_withdrawal(&mut h);
    let locked = h.render(80, 24);
    assert!(
        locked.contains("still locked") && !locked.contains("Y Broadcast"),
        "{locked}"
    );
    h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    h.paste(file.with_file_name("heir.json").to_str().unwrap());
    review_withdrawal(&mut h);
    click_text(&mut h, 80, 24, "Y Broadcast");
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .mempool
        .lock()
        .unwrap()
        .txids()
        .is_empty());
    h.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    h.paste(file.to_str().unwrap());
    review_withdrawal(&mut h);
    let review = h.render(80, 24);
    assert!(
        review.contains("Y Broadcast") && review.contains("15000"),
        "{review}"
    );
    assert!(!review.contains(&kit.wif) && !review.contains(&kit.preimage_hex));
    h.key(KeyCode::Char('Y'));
    let pool = h.wallet_env.as_ref().unwrap().mempool.lock().unwrap();
    assert_eq!(pool.txids().len(), 1, "{:?}", h.state.wallet_status);
    assert_eq!(pool.entries().next().unwrap().fee, 15000);
    let row = &PqTimelockVaultStore::load(&h.data_dir)
        .unwrap()
        .unwrap()
        .vaults[0];
    assert!(!row.has_unsealed_secrets());
}

#[test]
fn timelock_emergency_recovery_uses_an_external_key_and_keeps_watch_only_state() {
    use crate::pq_timelock::{encode_secret_key_wif, generate_fresh_keypair};
    let (secret, public) = generate_fresh_keypair().unwrap();
    let mut hot = fixture();
    let wallet = hot.wallet_env.as_ref().unwrap().wallet.clone();
    let pass = "disposable-synthetic";
    wallet.lock().unwrap().encryptwallet(pass).unwrap();
    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    hot.key(KeyCode::Char('C'));
    hot.paste("120");
    hot.key(KeyCode::Tab);
    hot.paste(hot.data_dir.clone().to_str().unwrap());
    hot.key(KeyCode::Tab);
    hot.paste(&crate::airgap_qr::hex_bytes(&public));
    hot.key(KeyCode::Enter);
    click_text(&mut hot, 80, 24, "Y Confirm");
    let store = PqTimelockVaultStore::load(&hot.data_dir).unwrap().unwrap();
    assert!(store.is_sealed());
    let address = &store.vaults[0].address;
    let kit = hot.data_dir.join(address).join("emergency.json");
    let mut h = fixture();
    h.key(KeyCode::Char('r'));
    h.paste(kit.to_str().unwrap());
    h.key(KeyCode::Enter);
    click_text(&mut h, 80, 24, "Y Confirm");
    let dest = seed_coins(&mut h, address, 83, None);
    h.key(KeyCode::Char('x'));
    h.paste(&dest);
    review_withdrawal(&mut h);
    assert!(h.render(80, 24).contains("still locked"));
    h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Tab);
    h.paste(kit.to_str().unwrap());
    review_withdrawal(&mut h);
    click_text(&mut h, 80, 24, "Y Broadcast");
    let err = h.render(80, 24);
    assert!(
        err.contains("Key file") && !err.contains("override_privkey_wif"),
        "{err}"
    );
    assert!(h
        .wallet_env
        .as_ref()
        .unwrap()
        .mempool
        .lock()
        .unwrap()
        .txids()
        .is_empty());
    let key = h.data_dir.join("offline.wif");
    let wif = encode_secret_key_wif(&secret, Network::Regtest);
    fs::write(&key, &wif).unwrap();
    h.key(KeyCode::Tab);
    h.paste(key.to_str().unwrap());
    review_withdrawal(&mut h);
    let review = h.render(80, 24);
    assert!(review.contains("emergency") && review.contains("Y Broadcast"));
    assert!(!review.contains(&wif));
    h.key(KeyCode::Char('Y'));
    assert_eq!(
        h.wallet_env
            .as_ref()
            .unwrap()
            .mempool
            .lock()
            .unwrap()
            .txids()
            .len(),
        1,
        "{:?}",
        h.state.wallet_status
    );
    let row = &PqTimelockVaultStore::load(&h.data_dir)
        .unwrap()
        .unwrap()
        .vaults[0];
    assert!(!row.has_unsealed_secrets());
}

#[test]
fn timelock_review_button_does_not_overlap_confirmation_on_double_click() {
    let mut h = fixture();
    h.key(KeyCode::Char('I'));
    h.paste("25000");
    h.key(KeyCode::Tab);
    h.paste(h.data_dir.clone().to_str().unwrap());
    let (x, y) = h
        .render(80, 24)
        .lines()
        .enumerate()
        .find_map(|(y, l)| {
            l.split_once("Enter Review")
                .map(|(p, _)| (p.chars().count() as u16 + 11, y as u16))
        })
        .unwrap();
    h.click(x, y);
    assert!(h.render(80, 24).contains("Y Confirm"));
    h.click(x, y);
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
}

#[test]
fn timelock_spend_scan_is_cancelable_without_review_or_signature() {
    let mut h = fixture();
    let address = new_inheritance(&mut h);
    let destination = seed_coins(&mut h, &address, 24, None);
    h.key(KeyCode::Char('x'));
    h.paste(&destination);
    h.key(KeyCode::Enter);
    let mut reader = SweepReader::default();
    let env = h.wallet_env.as_ref().unwrap();
    let rt = env.to_tui_init();
    let params = env.chain_params.clone();
    let blocked = rt.mempool.lock().unwrap();
    assert!(reader.poll(&mut h.state, &rt, &params));
    assert!(rt.wallet.try_lock().is_ok());
    let view = h.render(80, 24);
    assert!(
        view.contains("Checking confirmed inputs") && !view.contains("Y Broadcast"),
        "{view}"
    );
    h.key(KeyCode::Char('Y'));
    h.key(KeyCode::Esc);
    assert_eq!(h.focused_text(), destination);
    // Queue a different branch while the old read is still blocked.
    h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    h.key(KeyCode::Enter);
    assert!(!reader.poll(&mut h.state, &rt, &params));
    drop(blocked);
    let until = Instant::now() + Duration::from_secs(5);
    for _ in 0..2 {
        while !reader.poll(&mut h.state, &rt, &params) {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
        assert!(!h.render(80, 24).contains("Y Broadcast"));
    }
    assert!(h.render(80, 24).contains("still locked"));
    assert!(rt.mempool.lock().unwrap().txids().is_empty());
}

#[test]
fn timelock_rejects_an_emergency_kit_with_an_incorrect_unlock_height() {
    let mut src = fixture();
    src.key(KeyCode::Char('C'));
    src.paste("200");
    src.key(KeyCode::Tab);
    src.paste(src.root.clone().to_str().unwrap());
    src.key(KeyCode::Tab);
    src.paste(EXTERNAL_KEY);
    src.key(KeyCode::Enter);
    click_text(&mut src, 80, 24, "Y Confirm");
    let kit = src
        .root
        .join(&src.state.pq_timelock_snapshot.rows[0].address)
        .join("emergency.json");
    let mut metadata: serde_json::Value = serde_json::from_slice(&fs::read(&kit).unwrap()).unwrap();
    metadata["unlock_locktime"] = 201.into();
    fs::write(&kit, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let mut dest = fixture();
    dest.key(KeyCode::Char('r'));
    dest.paste(kit.to_str().unwrap());
    dest.key(KeyCode::Enter);
    assert!(!dest.render(80, 24).contains("Y Confirm"));
    assert!(dest
        .state
        .wallet_status
        .as_ref()
        .unwrap()
        .contains("metadata"));
}

fn set_height_one(h: &Harness, tag: u8) {
    use fluxd_chainstate::index::{ChainIndex, HeaderEntry};
    use fluxd_storage::WriteBatch;
    let env = h.wallet_env.as_ref().unwrap();
    let index = ChainIndex::new(Arc::clone(&env.store));
    let genesis = env.chainstate.height_hash(0).unwrap().unwrap();
    let tip = [tag; 32];
    let mut batch = WriteBatch::new();
    index.put_header(
        &mut batch,
        &tip,
        &HeaderEntry {
            prev_hash: genesis,
            skip_hash: genesis,
            height: 1,
            time: unix_seconds() as u32,
            bits: 1,
            chainwork: [1; 32],
            status: 0,
        },
    );
    index.set_height_hash(&mut batch, 1, &tip);
    index.set_best_block(&mut batch, &tip);
    index.set_best_header(&mut batch, &tip);
    env.chainstate.commit_batch(batch).unwrap();
}

#[test]
fn timelock_heir_and_hot_spend_only_after_the_displayed_height_is_reached() {
    for (key, branch) in [('I', "heir"), ('C', "hot")] {
        let mut h = fixture();
        h.key(KeyCode::Char(key));
        h.paste("1");
        h.key(KeyCode::Tab);
        h.paste(h.root.clone().to_str().unwrap());
        if key == 'C' {
            h.key(KeyCode::Tab);
            h.paste(EXTERNAL_KEY);
        }
        h.key(KeyCode::Enter);
        click_text(&mut h, 80, 24, "Y Confirm");
        let address = h.state.pq_timelock_snapshot.rows[0].address.clone();
        let dest = seed_coins(&mut h, &address, 73, None);
        h.key(KeyCode::Char('x'));
        if key == 'I' {
            h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
        }
        h.paste(&dest);
        review_withdrawal(&mut h);
        assert!(h.render(80, 24).contains("still locked"));

        // Simulate a new regtest tip at the exact unlock height. A transaction
        // with nLockTime 1 first becomes eligible for inclusion in block 2.
        set_height_one(&h, 121);
        review_withdrawal(&mut h);
        let review = h.render(80, 24);
        assert!(
            review.contains(branch) && review.contains("Y Broadcast"),
            "{review}"
        );
        h.key(KeyCode::Char('Y'));
        let pool = h.wallet_env.as_ref().unwrap().mempool.lock().unwrap();
        assert_eq!(pool.txids().len(), 1, "{:?}", h.state.wallet_status);
        let tx = &pool.entries().next().unwrap().tx;
        assert_eq!(tx.lock_time, 1);
        let kind = h.state.pq_timelock_snapshot.rows[0].kind;
        let signed_branch =
            crate::pq_timelock::detect_timelock_spend_branch(&tx.vin[0].script_sig, kind)
                .expect("recognizable opening for the selected branch");
        assert_eq!(signed_branch.as_str(), branch);
        assert_eq!(
            tx.vin[0].sequence,
            crate::pq_timelock::CLTV_NON_FINAL_SEQUENCE
        );
    }
}

#[test]
fn timelock_clawback_rechecks_the_displayed_unlock_height_before_writing() {
    let mut h = fixture();
    init_regtest(&mut h);
    let backup = h.root.join("kits");
    fs::create_dir(&backup).unwrap();
    h.key(KeyCode::Char('C'));
    h.paste("120");
    h.key(KeyCode::Tab);
    h.paste(backup.to_str().unwrap());
    h.key(KeyCode::Tab);
    h.paste(EXTERNAL_KEY);
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("block 120"));
    set_height_one(&h, 22);
    h.key(KeyCode::Char('Y'));
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    assert_eq!(fs::read_dir(&backup).unwrap().count(), 0);
    assert!(h.render(80, 24).contains("Review the new unlock height"));
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("block 121"));
    h.key(KeyCode::Char('Y'));
    let store = PqTimelockVaultStore::load(&h.data_dir).unwrap().unwrap();
    assert_eq!(store.vaults[0].locktime, 121);
}

#[test]
fn timelock_replaced_tip_invalidates_a_review_even_with_identical_coins_and_height() {
    let mut h = fixture();
    let address = new_inheritance(&mut h);
    let dest = seed_coins(&mut h, &address, 67, None);
    set_height_one(&h, 11);
    h.key(KeyCode::Char('x'));
    h.paste(&dest);
    review_withdrawal(&mut h);
    assert!(h.render(80, 24).contains("Y Broadcast"));
    set_height_one(&h, 12);
    h.key(KeyCode::Char('Y'));
    let view = h.render(80, 24);
    assert!(
        view.contains("tip changed") && !view.contains("Y Broadcast"),
        "{view}"
    );
    let env = h.wallet_env.as_ref().unwrap();
    assert!(env.mempool.lock().unwrap().txids().is_empty());
    let store = PqTimelockVaultStore::load(&h.data_dir).unwrap().unwrap();
    assert!(!store.spends.contains_key(&address));
}

#[test]
fn timelock_unix_locktime_is_displayed_and_blocks_an_early_heir_sweep() {
    let mut h = fixture();
    let future = unix_seconds() as u32 + 86_400;
    h.key(KeyCode::Char('I'));
    h.paste(&future.to_string());
    h.key(KeyCode::Tab);
    h.paste(h.root.clone().to_str().unwrap());
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains(&format!("Unix time {future}")));
    h.key(KeyCode::Char('Y'));
    let store = PqTimelockVaultStore::load(&h.data_dir).unwrap().unwrap();
    assert_eq!(store.vaults[0].locktime, future);
    let dest = seed_coins(&mut h, &store.vaults[0].address, 65, None);
    h.key(KeyCode::Char('x'));
    h.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    h.paste(&dest);
    review_withdrawal(&mut h);
    let view = h.render(80, 24);
    assert!(
        view.contains("still locked") && !view.contains("Y Broadcast"),
        "{view}"
    );
}

#[test]
fn timelock_locked_wallet_blocks_open_import_and_a_completed_spend_scan() {
    let mut h = fixture();
    let wallet = h.wallet_env.as_ref().unwrap().wallet.clone();
    let pass = "disposable timelock wallet";
    wallet.lock().unwrap().encryptwallet(pass).unwrap();
    for key in ['I', 'C', 'r', 'x'] {
        h.key(KeyCode::Char(key));
        assert!(h.state.wallet_modal.is_none());
        assert!(h.state.wallet_status.as_deref().unwrap().contains("Unlock"));
    }

    let mut source = fixture();
    let address = new_inheritance(&mut source);
    let kit = source.data_dir.join(&address).join("owner.json");
    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    h.key(KeyCode::Char('r'));
    h.paste(kit.to_str().unwrap());
    h.key(KeyCode::Enter);
    assert!(h.render(80, 24).contains("Y Confirm"));
    wallet.lock().unwrap().walletlock().unwrap();
    h.key(KeyCode::Char('Y'));
    assert!(!PqTimelockVaultStore::path_for(&h.data_dir).exists());
    h.key(KeyCode::Esc);

    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    let address = new_inheritance(&mut h);
    let dest = seed_coins(&mut h, &address, 52, None);
    h.key(KeyCode::Char('x'));
    h.paste(&dest);
    h.key(KeyCode::Enter);
    let mut reader = SweepReader::default();
    let env = h.wallet_env.as_ref().unwrap();
    let rt = env.to_tui_init();
    assert!(reader.poll(&mut h.state, &rt, &env.chain_params));
    wallet.lock().unwrap().walletlock().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !reader.poll(&mut h.state, &rt, &env.chain_params) {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert!(h.state.wallet_modal.is_none() && h.state.timelock_form.is_none());
    assert!(h.state.wallet_status.as_deref().unwrap().contains("Unlock"));
    assert!(rt.mempool.lock().unwrap().txids().is_empty());
}
