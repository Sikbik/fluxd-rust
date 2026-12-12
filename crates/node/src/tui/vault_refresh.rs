//! Continue reconciling hidden vaults without making Standard wait for
//! address-index fallbacks. The visible vault screen still checks its own
//! evidence before showing an address or keeping a deposit QR open.
use super::*;
use crate::pq_timelock::PqTimelockVaultStore;
use crate::pq_vault::PqVaultStore;
use std::thread::{self, JoinHandle};

struct Checks {
    hash: Result<bool, String>,
    timelock: Result<bool, String>,
}

impl Checks {
    fn run(
        chain: &ChainState<Store>,
        pool: &Mutex<Mempool>,
        wallet: &Mutex<Wallet>,
        network: Network,
        timelock_checked: bool,
    ) -> Self {
        let timelock = if timelock_checked {
            Ok(false)
        } else {
            crate::rpc::reconcile_pq_timelock_pending_spends(chain, pool, wallet, network)
        };
        let hash = crate::rpc::reconcile_pq_vault_pending_spends(chain, pool, wallet, network);
        Self { hash, timelock }
    }

    fn apply(self, state: &mut TuiState) {
        if let Err(err) = self.timelock {
            state.pq_timelock_snapshot = crate::tui_features::TimelockSnapshot {
                error: Some(err),
                ..Default::default()
            };
        }
        match self.hash {
            Ok(true) => state.reload_ssp_vault(),
            Ok(false) => {}
            Err(err) => {
                state.pq_vault = None;
                state.wallet_status = Some(format!("Vault verification failed. {err}"));
            }
        }
        state.recheck_vault_qr();
    }
}

#[derive(Default)]
pub(super) struct VaultRefresh(Option<JoinHandle<Checks>>);

impl Drop for VaultRefresh {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            let _ = job.join();
        }
    }
}

impl VaultRefresh {
    fn finish(&mut self, state: &mut TuiState) {
        if let Some(job) = self.0.take() {
            job.join()
                .unwrap_or_else(|_| Checks {
                    timelock: Err("Timelock verification stopped".into()),
                    hash: Err("Hash vault verification stopped".into()),
                })
                .apply(state);
        }
    }

    pub(super) fn poll(&mut self, state: &mut TuiState) -> bool {
        if !self.0.as_ref().is_some_and(JoinHandle::is_finished) {
            return false;
        }
        self.finish(state);
        true
    }

    pub(super) fn refresh(&mut self, state: &mut TuiState, rt: &TuiInit, height: i32) {
        let network = state.network;
        if state.wallet_mode == WalletMode::Timelock {
            // Serialize with any hidden check before reloading the visible store.
            self.finish(state);
            if !state.showing_legacy_vaults() {
                state.pq_timelock_snapshot = crate::tui_features::load_timelock_snapshot(
                    &rt.chainstate,
                    &rt.mempool,
                    &rt.wallet,
                    height,
                    unix_seconds(),
                );
                state.pq_timelock_selected = state
                    .pq_timelock_selected
                    .min(state.pq_timelock_snapshot.rows.len().saturating_sub(1));
            }
            Checks::run(
                &rt.chainstate,
                &rt.mempool,
                &rt.wallet,
                network,
                !state.showing_legacy_vaults(),
            )
            .apply(state);
            return;
        }
        if self.0.is_some()
            || (matches!(
                PqVaultStore::path_for(&state.data_dir).try_exists(),
                Ok(false)
            ) && matches!(
                PqTimelockVaultStore::path_for(&state.data_dir).try_exists(),
                Ok(false)
            ))
        {
            return;
        }
        let chain = Arc::clone(&rt.chainstate);
        let pool = Arc::clone(&rt.mempool);
        let wallet = Arc::clone(&rt.wallet);
        match thread::Builder::new()
            .name("wallet-vault-check".into())
            .spawn(move || Checks::run(&chain, &pool, &wallet, network, false))
        {
            Ok(job) => self.0 = Some(job),
            Err(err) => {
                state.wallet_status = Some(format!("Could not start vault verification. {err}"));
            }
        }
    }
}
