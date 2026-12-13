//! The first sweep on a wallet without an address index may scan every UTXO.
//! One read at a time. Only the active dialog can receive its result.
use super::*;
use std::thread::{self, JoinHandle};

#[derive(Default)]
pub(in crate::tui) struct SweepReader(Option<JoinHandle<Result<timelock::SweepPlan, String>>>);

impl Drop for SweepReader {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            let _ = job.join();
        }
    }
}

impl SweepReader {
    pub(in crate::tui) fn poll(
        &mut self,
        state: &mut TuiState,
        rt: &TuiInit,
        params: &ChainParams,
    ) -> bool {
        if self.0.as_ref().is_some_and(|job| !job.is_finished()) {
            return false;
        }
        let prior = self.0.take().map(|job| job.join());
        let Some(form) = state.timelock_form.as_mut() else {
            return false;
        };
        // Only this method changes Queued into Scanning. Cancelling or
        // reopening a dialog drops that state, even for an identical sweep.
        match &form.review {
            Some(Review::Scanning) => {
                let result = prior
                    .and_then(Result::ok)
                    .unwrap_or_else(|| Err("Input check stopped. Try again.".into()));
                if !rt
                    .wallet
                    .lock()
                    .is_ok_and(|g| g.require_unlocked_ref().is_ok())
                {
                    close(state);
                    state.wallet_status =
                        Some("Unlock the wallet to review this withdrawal.".into());
                } else {
                    match result {
                        Ok(plan) => form.review = Some(Review::Spend(Box::new(plan))),
                        Err(error) => {
                            form.review = None;
                            state.wallet_status = Some(error);
                        }
                    }
                }
                true
            }
            Some(Review::Queued(request, locktime)) => {
                let request = request.clone();
                let locktime = *locktime;
                let chain = Arc::clone(&rt.chainstate);
                let pool = Arc::clone(&rt.mempool);
                let policy = Arc::clone(&rt.mempool_policy);
                let params = params.clone();
                match thread::Builder::new()
                    .name("timelock-inputs".into())
                    .spawn(move || {
                        timelock::SweepPlan::review(
                            &chain, &pool, &policy, &params, request, locktime,
                        )
                    }) {
                    Ok(job) => {
                        self.0 = Some(job);
                        form.review = Some(Review::Scanning);
                    }
                    Err(error) => {
                        form.review = None;
                        state.wallet_status = Some(format!("Could not start input check. {error}"));
                    }
                }
                true
            }
            _ => false,
        }
    }
}
