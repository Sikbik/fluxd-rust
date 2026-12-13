//! One unsigned plan for both local review and the RPC signing path.
use super::*;
use crate::pq_timelock::TimelockSpendBranch as Branch;

pub(in crate::rpc) const MAX_TIMELOCK_SWEEP_FEE_ZAT: i64 = 100_000_000;

#[derive(Clone, PartialEq)]
pub(crate) struct Withdrawal {
    pub(crate) vault_addr: String,
    pub(crate) branch: Branch,
    pub(crate) destination: String,
    pub(crate) requested_fee_zat: i64,
}

#[derive(Default)]
pub(in crate::rpc) struct Overrides {
    pub(in crate::rpc) wif: Option<Zeroizing<String>>,
    pub(in crate::rpc) preimage: Option<Zeroizing<String>>,
}

#[derive(PartialEq)]
pub(crate) struct SweepPlan {
    pub(crate) request: Withdrawal,
    pub(in crate::rpc) tx: Transaction,
    pub(in crate::rpc) spendable: Vec<WalletUtxoRow>,
    pub(in crate::rpc) tip_height: i32,
    tip_hash: Option<Hash256>,
    pub(in crate::rpc) branch_id: u32,
    pub(crate) effective_fee: i64,
    pub(crate) swept_all_confirmed: bool,
    vault_locktime: u32,
}

pub(in crate::rpc) fn plan_sweep<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    chain_params: &ChainParams,
    request: &Withdrawal,
    expected_spk: Vec<u8>,
    to_script: Vec<u8>,
    vault_locktime: u32,
    allow_high_fees: bool,
) -> Result<SweepPlan, RpcError> {
    let branch = request.branch;
    let requested_fee_zat = request.requested_fee_zat;
    let before = chainstate
        .best_block()
        .map_err(map_internal)?
        .map(|t| t.hash);
    // Collect ONLY confirmed UTXOs so unconfirmed dust/double-spend outputs cannot taint sweeps.
    let all_utxos = collect_wallet_utxos(
        chainstate,
        mempool,
        std::slice::from_ref(&expected_spk),
        false,
    )?;
    let confirmed_utxos: Vec<WalletUtxoRow> = all_utxos
        .into_iter()
        .filter(|u| u.confirmations > 0)
        .collect();
    let total_confirmed_utxos = confirmed_utxos.len();
    let mut spendable: Vec<WalletUtxoRow> = confirmed_utxos
        .into_iter()
        .filter(|u| {
            !u.is_coinbase || u.confirmations >= fluxd_consensus::constants::COINBASE_MATURITY
        })
        .collect();
    if spendable.is_empty() {
        return Err(RpcError::new(
            RPC_TRANSACTION_ERROR,
            "Time-locked vault has no confirmed spendable UTXOs",
        ));
    }
    spendable.sort_by(|a, b| {
        b.value
            .cmp(&a.value)
            .then_with(|| a.outpoint.hash.cmp(&b.outpoint.hash))
            .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
    });
    if spendable.len() > vault_spends::MAX_SWEEP_INPUTS {
        spendable.truncate(vault_spends::MAX_SWEEP_INPUTS);
    }
    let swept_all_confirmed = spendable.len() == total_confirmed_utxos;

    let est_tx_bytes: i64 = 120 + (spendable.len() as i64) * 265;
    let min_relay_fee_kb = mempool_policy.min_relay_fee_per_kb.max(1_000);
    let size_scaled_fee = ((est_tx_bytes.saturating_mul(min_relay_fee_kb)) + 999) / 1000;
    let effective_fee = requested_fee_zat.max(size_scaled_fee);
    if !allow_high_fees && effective_fee > MAX_TIMELOCK_SWEEP_FEE_ZAT {
        return Err(RpcError::new(
            RPC_INVALID_PARAMETER,
            format!(
                "requested fee {effective_fee} zat exceeds maximum safety cap ({MAX_TIMELOCK_SWEEP_FEE_ZAT} zat = 1.0 FLUX); pass allowhighfees=true to override"
            ),
        ));
    }

    let total_in: i64 = spendable
        .iter()
        .try_fold(0i64, |acc, u| acc.checked_add(u.value))
        .ok_or_else(|| RpcError::new(RPC_INTERNAL_ERROR, "UTXO sum overflow"))?;
    let send_zat = total_in.saturating_sub(effective_fee);
    if send_zat < 546 {
        return Err(RpcError::new(
            RPC_TRANSACTION_ERROR,
            "Time-locked vault balance is too small to cover fee above dust threshold",
        ));
    }

    let tip = chainstate.best_block().map_err(map_internal)?;
    let tip_hash = tip.as_ref().map(|t| t.hash);
    if tip_hash != before {
        return Err(RpcError::new(
            RPC_TRANSACTION_ERROR,
            "The chain tip changed while checking inputs. Retry the withdrawal.",
        ));
    }
    let tip_height = tip.map_or(0, |t| t.height);
    let next_height = tip_height.saturating_add(1);
    let branch_id = current_epoch_branch_id(next_height, &chain_params.consensus.upgrades);
    let expiry_height = if network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Acadia,
    ) {
        (next_height.saturating_add(40)) as u32
    } else {
        0
    };

    let tx_lock_time = if branch.is_delayed() {
        vault_locktime
    } else {
        0
    };
    let tx = Transaction {
        f_overwintered: true,
        version: 4,
        version_group_id: fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID,
        vin: spendable
            .iter()
            .map(|u| TxIn {
                prevout: u.outpoint.clone(),
                script_sig: Vec::new(),
                sequence: crate::pq_timelock::CLTV_NON_FINAL_SEQUENCE,
            })
            .collect(),
        vout: vec![TxOut {
            value: send_zat,
            script_pubkey: to_script,
        }],
        lock_time: tx_lock_time,
        expiry_height,
        value_balance: 0,
        shielded_spends: Vec::new(),
        shielded_outputs: Vec::new(),
        join_splits: Vec::new(),
        join_split_pub_key: [0u8; 32],
        join_split_sig: [0u8; 64],
        binding_sig: [0u8; 64],
        fluxnode: None,
    };

    Ok(SweepPlan {
        request: request.clone(),
        tx,
        spendable,
        branch_id,
        effective_fee,
        tip_height,
        tip_hash,
        swept_all_confirmed,
        vault_locktime,
    })
}

impl SweepPlan {
    pub(crate) fn review<S: fluxd_storage::KeyValueStore>(
        chainstate: &ChainState<S>,
        mempool: &Mutex<Mempool>,
        mempool_policy: &MempoolPolicy,
        chain_params: &ChainParams,
        request: Withdrawal,
        locktime: u32,
    ) -> Result<Self, String> {
        let source = address_to_script_pubkey(&request.vault_addr, chain_params.network)
            .map_err(|_| "Invalid vault address.")?;
        let dest = address_to_script_pubkey(&request.destination, chain_params.network)
            .map_err(|_| "Enter a valid transparent destination on this network.")?;
        if source == dest {
            return Err("Choose a different address. Never reuse the spent vault.".into());
        }
        if !(0..=MAX_TIMELOCK_SWEEP_FEE_ZAT).contains(&request.requested_fee_zat) {
            return Err("Fee must be between 0 and 100000000 zatoshis.".into());
        }
        let plan = plan_sweep(
            chainstate,
            mempool,
            mempool_policy,
            chain_params,
            &request,
            source,
            dest,
            locktime,
            false,
        )
        .map_err(|err| err.message)?;
        plan.check_ready(chainstate, chain_params)
            .map_err(|err| err.message)?;
        Ok(plan)
    }

    pub(in crate::rpc) fn check_ready<S: fluxd_storage::KeyValueStore>(
        &self,
        chainstate: &ChainState<S>,
        chain_params: &ChainParams,
    ) -> Result<(), RpcError> {
        check_node_synced_and_tip_fresh(chainstate, chain_params.network, "sweep this vault", ".")?;
        if chainstate
            .best_block()
            .map_err(map_internal)?
            .map(|t| t.hash)
            != self.tip_hash
        {
            return Err(RpcError::new(
                RPC_TRANSACTION_ERROR,
                "The tip changed. Review the withdrawal again.",
            ));
        }
        if !fluxd_chainstate::validation::is_final_tx(
            &self.tx,
            self.tip_height.saturating_add(1),
            unix_now_secs() as i64,
        ) {
            return Err(RpcError::new(
                RPC_TRANSACTION_ERROR,
                format!(
                    "The {} branch is still locked. Check the countdown.",
                    self.request.branch.as_str()
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn sent_zat(&self) -> i64 {
        self.tx.vout[0].value
    }

    pub(crate) fn inputs(&self) -> usize {
        self.spendable.len()
    }

    pub(crate) fn submit<S: fluxd_storage::KeyValueStore>(
        self,
        chainstate: &ChainState<S>,
        mempool: &Mutex<Mempool>,
        mempool_policy: &MempoolPolicy,
        mempool_metrics: &MempoolMetrics,
        fee_estimator: &Mutex<FeeEstimator>,
        mempool_flags: &ValidationFlags,
        wallet: &Mutex<Wallet>,
        chain_params: &ChainParams,
        tx_announce: &broadcast::Sender<Hash256>,
        kit: &str,
        key_file: &str,
        preimage_file: &str,
    ) -> Result<(String, String), String> {
        self.check_ready(chainstate, chain_params)
            .map_err(|err| err.message)?;
        let secrets =
            Overrides::from_files(&self.request, chain_params, kit, key_file, preimage_file)?;
        let result = submit_timelock_sweep(
            chainstate,
            mempool,
            mempool_policy,
            mempool_metrics,
            fee_estimator,
            mempool_flags,
            wallet,
            self.request.clone(),
            secrets,
            None,
            false,
            Some(&self),
            chain_params,
            tx_announce,
        )
        .map_err(|err| err.message)?;
        let txid = result["txid"].as_str().unwrap_or_default();
        Ok((
            self.request.vault_addr,
            format!("Sweep sent. Transaction {txid}"),
        ))
    }
}
