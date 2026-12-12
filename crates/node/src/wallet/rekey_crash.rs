use super::*;
use crate::crash_harness;
use crate::pq_vault::{pq_vault_backup_paths, PqVaultStore, PQ_VAULT_FILE_NAME};
use crate::ssp::SspVaultState;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;

const OLD: &str = "regtest-before-rotation";
const NEW: &str = "regtest-after-rotation";

#[derive(Clone, Copy)]
enum Stop {
    FirstSidecar,
    Rollback,
    Cleanup,
}

thread_local! {
    // Armed only on the thread running the child rekey, never during fixture setup.
    static STOP: Cell<Option<Stop>> = const { Cell::new(None) };
}

pub(super) fn after_publish(target: &Path) -> std::io::Result<()> {
    match STOP.get() {
        Some(Stop::FirstSidecar) if target.ends_with(PQ_VAULT_FILE_NAME) => crash_harness::pause(),
        Some(Stop::Cleanup) if target.ends_with(WALLET_FILE_NAME) => crash_harness::pause(),
        Some(Stop::Rollback) if target.ends_with(WALLET_FILE_NAME) => {
            Err(std::io::Error::other("injected wallet publication failure"))
        }
        _ => Ok(()),
    }
}

pub(super) fn after_restage(target: &Path) {
    if matches!(STOP.get(), Some(Stop::Rollback)) && target.ends_with(WALLET_FILE_NAME) {
        // The new wallet is back under its staged name. The old wallet is still absent.
        crash_harness::pause();
    }
}

fn rotate(dir: &Path, case: &str) {
    let source = Path::new(".");
    let files = [
        source.join(WALLET_FILE_NAME),
        PqVaultStore::path_for(source),
        SspVaultState::path_for(source),
    ];
    for file in files
        .into_iter()
        .chain(pq_vault_backup_paths(source).unwrap())
    {
        let target = dir.join(file.file_name().unwrap());
        write_private_file_atomic(&target, &fs::read(file).unwrap()).unwrap();
    }
    let mut wallet = Wallet::load_or_create(dir, Network::Regtest).unwrap();
    STOP.set(Some(match case {
        "sidecar" => Stop::FirstSidecar,
        "rollback" => Stop::Rollback,
        "cleanup" => Stop::Cleanup,
        _ => panic!("unknown rekey case"),
    }));
    wallet
        .walletpassphrasechange_with_rekey(OLD, NEW, true)
        .unwrap();
}

#[test]
fn sigkill_restart_during_wallet_rekey() {
    crash_harness::run_child(rotate);

    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path();
    let mut original = Wallet::load_or_create(base, Network::Regtest).unwrap();
    original.encryptwallet(OLD).unwrap();
    original.walletpassphrase(OLD, 0).unwrap();
    let address = original.generate_new_address(true).unwrap();
    let sapling = original.generate_new_sapling_address_bytes().unwrap();
    let mut pq = PqVaultStore::load_or_create_with_wallet(base, &original).unwrap();
    pq.allocate_deterministic_single(Network::Regtest, 100)
        .unwrap();
    pq.save_with_wallet(base, &original).unwrap();
    let backup = pq.backup_timestamped_with_wallet(base, &original).unwrap();
    let ssp = SspVaultState::load_or_create_with_wallet(base, None, &original).unwrap();
    let files = [
        PqVaultStore::path_for(base),
        backup,
        SspVaultState::path_for(base),
        base.join(WALLET_FILE_NAME),
    ];
    for case in ["sidecar", "rollback", "cleanup"] {
        let scratch = tempfile::tempdir().unwrap();
        for file in &files {
            fs::copy(file, scratch.path().join(file.file_name().unwrap())).unwrap();
        }
        crash_harness::crash(
            &scratch,
            "wallet::rekey_crash::sigkill_restart_during_wallet_rekey",
            case,
        );
        let dir = scratch.path().join("node");
        let journal_path = dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
        let journal: RekeyJournal =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.entries.len(), files.len());
        let mut replacements = Vec::new();
        for (entry, old) in journal.entries.iter().zip(&files) {
            assert_eq!(Path::new(&entry.target_name), old.file_name().unwrap());
            let target = dir.join(&entry.target_name);
            let staged = dir.join(&entry.staged_name);
            let pending = match case {
                "sidecar" => entry.target_name != PQ_VAULT_FILE_NAME,
                "rollback" => entry.target_name == WALLET_FILE_NAME,
                _ => false,
            };
            assert_eq!(staged.is_file(), pending);
            let previous = fs::read(old).unwrap();
            if pending && case == "rollback" {
                assert!(!target.exists());
            } else if pending {
                assert!(fs::read(&target).unwrap() == previous);
            }
            let new = fs::read(if pending { &staged } else { &target }).unwrap();
            assert!(new != previous);
            replacements.push((target, staged, new));
        }

        // Startup alone must finish the exact set in the journal, even if wallet.dat was missing.
        let mut recovered = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(!journal_path.exists());
        assert!(recovered.is_encrypted() && !recovered.is_unlocked_in_memory());
        assert!(matches!(
            recovered.walletpassphrase(OLD, 60),
            Err(WalletError::IncorrectPassphrase)
        ));
        recovered.walletpassphrase(NEW, 60).unwrap();
        assert!(recovered.integrity_alert().is_none());
        assert!(original.unlocked_key != recovered.unlocked_key);
        assert_eq!(
            recovered.hd_fingerprint_hex(),
            original.hd_fingerprint_hex()
        );
        let wif = |w: &Wallet| Zeroizing::new(w.dump_wif_for_address(&address).unwrap().unwrap());
        let extsk =
            |w: &Wallet| Zeroizing::new(w.sapling_extsk_for_address(&sapling).unwrap().unwrap());
        assert!(wif(&recovered) == wif(&original));
        assert!(extsk(&recovered) == extsk(&original));
        for file in &files[..2] {
            let path = dir.join(file.file_name().unwrap());
            let mut vault = PqVaultStore::load_from_path(&path).unwrap().unwrap();
            vault.unseal_with_wallet(&recovered).unwrap();
            assert!(vault.master_seed_hex == pq.master_seed_hex);
            assert!(vault.vaults[0].preimages_hex == pq.vaults[0].preimages_hex);
        }
        let restored = SspVaultState::load_unsealed_with_wallet(&dir, &recovered)
            .unwrap()
            .unwrap();
        assert!(restored.master_seed_hex == ssp.master_seed_hex);
        drop(recovered);
        assert!(Wallet::load_or_create(&dir, Network::Regtest)
            .unwrap()
            .is_encrypted());
        for (target, staged, expected) in replacements {
            assert!(!staged.exists());
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(fs::read(target).unwrap() == expected);
        }
    }
}
