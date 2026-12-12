//! Stopped-node diagnostics run before flatfile recovery, migrations and peers.
//! Opening Fjall still acquires its lock and may replay its own journal.

use super::*;

pub(super) fn requested(config: &Config) -> bool {
    config.db_info
        || config.db_integrity
        || config.scan_flatfiles
        || config.scan_supply
        || config.scan_fluxnodes
        || config.debug_fluxnode_payee_script.is_some()
        || config.debug_fluxnode_payout_height.is_some()
        || config.debug_fluxnode_payee_candidates.is_some()
}

pub(super) fn check_request(config: &Config, db: &Path, blocks: &Path) -> Result<(), String> {
    if config.resync
        || config.reindex
        || !secondary_indexes::selected(config).is_empty()
        || config.snapshot_action.is_some()
    {
        return Err("Run offline inspection separately from reindex, resync and snapshots".into());
    }
    // Fjall and the flatfile store can create a fresh directory on open.
    if !matches!(config.backend, Backend::Fjall)
        || !db.join("version").is_file()
        || !blocks.is_dir()
    {
        return Err(
            "Offline inspection requires an existing Fjall database and blocks directory".into(),
        );
    }
    Ok(())
}

pub(super) fn read_schema(store: &Store, options: ChainStateOptions) -> Result<u32, String> {
    let version = meta_u32(store, DB_SCHEMA_VERSION_KEY)?
        .ok_or("missing database schema version during offline inspection")?;
    if !matches!(version, LEGACY_DB_SCHEMA_VERSION | DB_SCHEMA_VERSION) {
        return Err(format!("unsupported database schema version {version}"));
    }
    for index in SecondaryIndex::ALL {
        if index.enabled(options) {
            if let Some(found) = meta_u32(store, index.version_key())? {
                if found != index.version() {
                    return Err(format!(
                        "unsupported {} schema version {found}",
                        index.name()
                    ));
                }
            }
        }
    }
    Ok(version)
}

pub(super) fn run(
    config: &Config,
    chainstate: &ChainState<Store>,
    params: &ChainParams,
    blocks_path: &Path,
) -> Result<(), String> {
    let data_dir = &config.data_dir;
    let backend = config.backend;
    if config.db_info {
        let info = db_info::collect_db_info(
            chainstate,
            chainstate.store(),
            data_dir,
            backend,
            true,
            config.db_info_keys,
        )?;
        let json = serde_json::to_string_pretty(&info).map_err(|err| err.to_string())?;
        println!("{json}");
        return Ok(());
    }
    if config.db_integrity {
        const CHECKLEVEL: u32 = 5;
        const NUMBLOCKS: u32 = 288;

        let verify = crate::verify_chain::verify_chain(chainstate, CHECKLEVEL, NUMBLOCKS);
        let verify_json = match verify.as_ref() {
            Ok(report) => serde_json::json!({
                "ok": true,
                "checklevel": CHECKLEVEL,
                "numblocks": NUMBLOCKS,
                "checked_blocks": report.checked_blocks,
                "skipped_indexes": report.skipped_indexes,
                "history_boundary": report.history_boundary,
            }),
            Err(err) => serde_json::json!({
                "ok": false,
                "checklevel": CHECKLEVEL,
                "numblocks": NUMBLOCKS,
                "error": err,
            }),
        };

        let mut info = db_info::collect_db_info(
            chainstate,
            chainstate.store(),
            data_dir,
            backend,
            false,
            false,
        )?;
        if let Some(obj) = info.as_object_mut() {
            obj.insert("verifychain".to_string(), verify_json);
        } else {
            info = serde_json::json!({
                "verifychain": verify_json,
                "db_info": info,
            });
        }
        let output = serde_json::to_string_pretty(&info).map_err(|err| err.to_string())?;
        println!("{output}");

        let flatfiles_ok = info
            .as_object()
            .and_then(|obj| obj.get("integrity"))
            .and_then(|value| value.get("ok"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if verify.is_err() || !flatfiles_ok {
            return Err("database integrity check failed".into());
        }
        return Ok(());
    }

    if config.scan_flatfiles {
        scan_flatfiles(chainstate, blocks_path)?;
        return Ok(());
    }

    if config.scan_supply {
        scan_supply(chainstate, params)?;
        return Ok(());
    }

    if config.scan_fluxnodes {
        scan_fluxnodes(chainstate)?;
        return Ok(());
    }

    if let Some(script) = config.debug_fluxnode_payee_script.as_deref() {
        debug_find_fluxnode_payee_script(chainstate, script)?;
        return Ok(());
    }

    if let Some(height) = config.debug_fluxnode_payout_height {
        debug_print_expected_fluxnode_payouts(chainstate, params, height)?;
        return Ok(());
    }

    if let Some(args) = config.debug_fluxnode_payee_candidates {
        debug_print_fluxnode_payee_candidates(
            chainstate,
            params,
            args.tier,
            args.height,
            args.limit,
        )?;
        return Ok(());
    }

    Err("missing offline inspection command".into())
}

fn scan_supply<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
) -> Result<(), String> {
    let best = chainstate.best_block().map_err(|err| err.to_string())?;
    let Some(best) = best else {
        println!("No blocks found in the local database.");
        return Ok(());
    };
    if best.height < 0 {
        println!("No blocks found in the local database.");
        return Ok(());
    }

    let mut total_coinbase: i128 = 0;
    let mut total_expected: i128 = 0;
    let mut last_progress = Instant::now();

    for height in 0..=best.height {
        let hash = chainstate
            .height_hash(height)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing height index for height {height}"))?;
        let location = chainstate
            .block_location(&hash)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing block location for height {height}"))?;
        let bytes = chainstate
            .read_block(location)
            .map_err(|err| err.to_string())?;
        let block = Block::consensus_decode(&bytes).map_err(|err| err.to_string())?;
        let coinbase = block
            .transactions
            .first()
            .ok_or_else(|| format!("missing coinbase at height {height}"))?;
        let coinbase_value = tx_value_out_for_supply(coinbase)?;
        total_coinbase += coinbase_value as i128;

        let expected = block_subsidy(height, &params.consensus) as i128
            + exchange_fund_amount(height, &params.funding) as i128
            + foundation_fund_amount(height, &params.funding) as i128
            + swap_pool_amount(height as i64, &params.swap_pool) as i128;
        total_expected += expected;

        if height > 0 && height % 100_000 == 0 {
            println!(
                "Scanned height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    let delta = total_coinbase - total_expected;
    println!("Supply scan complete at height {}", best.height);
    println!(
        "Total coinbase out: {} ({})",
        total_coinbase,
        format_amount(total_coinbase)
    );
    println!(
        "Expected subsidy+funds: {} ({})",
        total_expected,
        format_amount(total_expected)
    );
    println!(
        "Coinbase minus expected: {} ({})",
        delta,
        format_amount(delta)
    );
    Ok(())
}

fn scan_fluxnodes<S: KeyValueStore>(chainstate: &ChainState<S>) -> Result<(), String> {
    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    if records.is_empty() {
        println!("No fluxnode records found in the local database.");
        return Ok(());
    }

    let mut total = 0usize;
    let mut confirmed_total = 0usize;
    let mut tier_total = [0usize; 3];
    let mut tier_confirmed = [0usize; 3];
    let mut collateral_value_zero = 0usize;

    let mut min_start: Option<u32> = None;
    let mut max_start: Option<u32> = None;
    let mut min_confirmed: Option<u32> = None;
    let mut max_confirmed: Option<u32> = None;
    let mut min_last_confirmed: Option<u32> = None;
    let mut max_last_confirmed: Option<u32> = None;
    let mut min_last_paid: Option<u32> = None;
    let mut max_last_paid: Option<u32> = None;

    for record in &records {
        total += 1;
        if record.collateral_value == 0 {
            collateral_value_zero += 1;
        }
        if (1..=3).contains(&record.tier) {
            tier_total[(record.tier - 1) as usize] += 1;
        }

        min_start = Some(min_start.map_or(record.start_height, |v| v.min(record.start_height)));
        max_start = Some(max_start.map_or(record.start_height, |v| v.max(record.start_height)));
        min_last_confirmed = Some(
            min_last_confirmed.map_or(record.last_confirmed_height, |v| {
                v.min(record.last_confirmed_height)
            }),
        );
        max_last_confirmed = Some(
            max_last_confirmed.map_or(record.last_confirmed_height, |v| {
                v.max(record.last_confirmed_height)
            }),
        );
        min_last_paid =
            Some(min_last_paid.map_or(record.last_paid_height, |v| v.min(record.last_paid_height)));
        max_last_paid =
            Some(max_last_paid.map_or(record.last_paid_height, |v| v.max(record.last_paid_height)));

        if record.confirmed_height > 0 {
            confirmed_total += 1;
            if (1..=3).contains(&record.tier) {
                tier_confirmed[(record.tier - 1) as usize] += 1;
            }
            min_confirmed = Some(
                min_confirmed.map_or(record.confirmed_height, |v| v.min(record.confirmed_height)),
            );
            max_confirmed = Some(
                max_confirmed.map_or(record.confirmed_height, |v| v.max(record.confirmed_height)),
            );
        }
    }

    println!("Fluxnode DB scan complete");
    println!("Total records: {total}");
    println!("Confirmed records: {confirmed_total}");
    println!(
        "Tier totals: cumulus={} nimbus={} stratus={}",
        tier_total[0], tier_total[1], tier_total[2]
    );
    println!(
        "Tier confirmed: cumulus={} nimbus={} stratus={}",
        tier_confirmed[0], tier_confirmed[1], tier_confirmed[2]
    );
    println!("Records with collateral_value=0: {collateral_value_zero}");
    if let (Some(min), Some(max)) = (min_start, max_start) {
        println!("start_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_confirmed, max_confirmed) {
        println!("confirmed_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_last_confirmed, max_last_confirmed) {
        println!("last_confirmed_height range: {min}..{max}");
    }
    if let (Some(min), Some(max)) = (min_last_paid, max_last_paid) {
        println!("last_paid_height range: {min}..{max}");
    }
    Ok(())
}

fn debug_find_fluxnode_payee_script<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    target_script: &[u8],
) -> Result<(), String> {
    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    if records.is_empty() {
        println!("No fluxnode records found in the local database.");
        return Ok(());
    }

    let mut matches = 0usize;
    for record in &records {
        let utxo = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?;

        let operator_pubkey = chainstate
            .fluxnode_key(record.operator_pubkey)
            .map_err(|err| err.to_string())?
            .unwrap_or_default();

        let mut candidate_scripts = Vec::new();
        if let Some(key) = record.p2sh_script {
            if let Some(redeem_script) = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
            {
                let script_hash = fluxd_primitives::hash::hash160(&redeem_script);
                let mut script = Vec::with_capacity(23);
                script.extend_from_slice(&[0xa9, 0x14]);
                script.extend_from_slice(&script_hash);
                script.push(0x87);
                candidate_scripts.push(("p2sh(redeem_script)", script));
            }
        }
        if let Some(key) = record.collateral_pubkey {
            if let Some(collateral_pubkey) = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
            {
                let pubkey_hash = fluxd_primitives::hash::hash160(&collateral_pubkey);
                let mut script = Vec::with_capacity(25);
                script.extend_from_slice(&[0x76, 0xa9, 0x14]);
                script.extend_from_slice(&pubkey_hash);
                script.extend_from_slice(&[0x88, 0xac]);
                candidate_scripts.push(("p2pkh(collateral_pubkey)", script));
            }
        }
        if let Some(utxo) = utxo.as_ref() {
            candidate_scripts.push(("collateral_utxo_script", utxo.script_pubkey.clone()));
        }

        let found = candidate_scripts
            .iter()
            .any(|(_, script)| script.as_slice() == target_script);
        if !found {
            continue;
        }

        matches += 1;
        println!(
            "Match {matches}: {}",
            outpoint_to_string(&record.collateral)
        );
        println!(
            "  tier={} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={}",
            record.tier,
            record.confirmed_height,
            record.last_confirmed_height,
            record.last_paid_height,
            record.collateral_value,
        );
        println!(
            "  operator_pubkey_hash160={}",
            hex_encode(&fluxd_primitives::hash::hash160(&operator_pubkey))
        );
        if let Some(utxo) = utxo {
            println!(
                "  utxo: value={} script={}",
                utxo.value,
                hex_encode(&utxo.script_pubkey)
            );
        } else {
            println!("  utxo: missing");
        }
        for (label, script) in candidate_scripts {
            let is_match = script.as_slice() == target_script;
            if is_match {
                println!("  script[{label}]=MATCH {}", hex_encode(&script));
            } else {
                println!("  script[{label}]={}", hex_encode(&script));
            }
        }
    }

    if matches == 0 {
        println!(
            "No fluxnode records matched script {}",
            hex_encode(target_script)
        );
    } else {
        println!("Total matches: {matches}");
    }

    Ok(())
}

fn debug_print_expected_fluxnode_payouts<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    height: i32,
) -> Result<(), String> {
    let payouts = chainstate
        .deterministic_fluxnode_payouts(height, params)
        .map_err(|err| err.to_string())?;
    if payouts.is_empty() {
        println!("No deterministic fluxnode payouts at height {height}");
        return Ok(());
    }

    let records = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?;
    let mut record_by_outpoint = HashMap::new();
    for record in records {
        record_by_outpoint.insert(outpoint_to_string(&record.collateral), record);
    }

    let block_value = fluxd_consensus::block_subsidy(height, &params.consensus);
    println!("Expected fluxnode payouts at height {height} (block_value={block_value})");
    for (tier, outpoint, script_pubkey, amount) in payouts {
        let key = outpoint_to_string(&outpoint);
        println!(
            "- tier={} outpoint={} amount={} script={}",
            tier,
            key,
            amount,
            hex_encode(&script_pubkey)
        );
        if let Some(record) = record_by_outpoint.get(&key) {
            println!(
                "  record: tier={} confirmed_height={} last_confirmed_height={} last_paid_height={} p2sh_script={} collateral_pubkey={}",
                record.tier,
                record.confirmed_height,
                record.last_confirmed_height,
                record.last_paid_height,
                record.p2sh_script.is_some(),
                record.collateral_pubkey.is_some()
            );
        } else {
            println!("  record: missing");
        }
    }

    Ok(())
}

fn debug_print_fluxnode_payee_candidates<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    tier: u8,
    height: i32,
    limit: usize,
) -> Result<(), String> {
    if !(1..=3).contains(&tier) {
        return Err(format!("invalid tier {tier} (expected 1..=3)"));
    }
    if height <= 0 {
        return Err(format!("invalid height {height} (expected > 0)"));
    }
    if limit == 0 {
        return Err("limit must be > 0".to_string());
    }

    let pay_height = height.saturating_sub(1);
    let pay_height_u32 =
        u32::try_from(pay_height).map_err(|_| "height out of range".to_string())?;
    let expiration = {
        use fluxd_consensus::constants::{
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4,
        };

        let upgrades = &params.consensus.upgrades;
        let count = if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Pon) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4
        } else if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Halving) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3
        } else if network_upgrade_active(pay_height, upgrades, UpgradeIndex::Flux) {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2
        } else {
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1
        };
        u32::try_from(count).unwrap_or_default()
    };
    let expire_height_for_last_confirmed = |last_confirmed_height: u32| -> u32 {
        use fluxd_consensus::constants::{
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3,
            FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4,
        };

        let expiration_for_height = |height: u32| -> u32 {
            let height_i32 = i32::try_from(height).unwrap_or(i32::MAX);
            let upgrades = &params.consensus.upgrades;
            let count = if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Pon) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4
            } else if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Halving) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3
            } else if network_upgrade_active(height_i32, upgrades, UpgradeIndex::Flux) {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2
            } else {
                FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1
            };
            u32::try_from(count).unwrap_or_default()
        };

        let mut expiration = expiration_for_height(last_confirmed_height);
        let mut expire_height = last_confirmed_height
            .saturating_add(expiration)
            .saturating_add(1);
        loop {
            let next_expiration = expiration_for_height(expire_height);
            if next_expiration == expiration {
                break;
            }
            expiration = next_expiration;
            expire_height = last_confirmed_height
                .saturating_add(expiration)
                .saturating_add(1);
        }
        expire_height
    };

    let mut candidates: Vec<FluxnodeRecord> = chainstate
        .fluxnode_records()
        .map_err(|err| err.to_string())?
        .into_iter()
        .filter(|record| record.tier == tier && record.confirmed_height > 0)
        .collect();

    candidates.sort_by(|a, b| {
        let a_has_last_paid = a.last_paid_height > 0;
        let b_has_last_paid = b.last_paid_height > 0;
        let a_comparator_height = if a_has_last_paid {
            a.last_paid_height
        } else {
            a.confirmed_height
        };
        let b_comparator_height = if b_has_last_paid {
            b.last_paid_height
        } else {
            b.confirmed_height
        };
        a_comparator_height
            .cmp(&b_comparator_height)
            .then_with(|| a_has_last_paid.cmp(&b_has_last_paid))
            .then_with(|| a.collateral.hash.cmp(&b.collateral.hash))
            .then_with(|| a.collateral.index.cmp(&b.collateral.index))
    });

    println!(
        "Fluxnode payee candidates tier={tier} height={height} (pay_height={pay_height} expiration={expiration})",
    );
    println!("Candidates scanned: {}", candidates.len());

    #[derive(Clone)]
    struct EligibleCandidate {
        idx: usize,
        outpoint: OutPoint,
        comparator_height: u32,
        has_last_paid: bool,
        confirmed_height: u32,
        last_confirmed_height: u32,
        last_paid_height: u32,
        collateral_value: i64,
        script: Vec<u8>,
        utxo_value: i64,
        utxo_script: Vec<u8>,
        is_p2sh: bool,
    }

    let mut eligible: Vec<EligibleCandidate> = Vec::new();
    for (idx, record) in candidates.iter().enumerate() {
        let expired =
            pay_height_u32 >= expire_height_for_last_confirmed(record.last_confirmed_height);
        if expired {
            continue;
        }
        let Some(utxo) = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?
        else {
            continue;
        };
        if !fluxd_consensus::fluxnode_collateral_matches_tier(
            pay_height,
            utxo.value,
            tier,
            &params.fluxnode,
        ) {
            continue;
        }

        let (script, is_p2sh) = if let Some(key) = record.p2sh_script {
            let redeem_script = chainstate
                .fluxnode_key(key)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing fluxnode redeem script".to_string())?;
            let script_hash = fluxd_primitives::hash::hash160(&redeem_script);
            let mut script = Vec::with_capacity(23);
            script.extend_from_slice(&[0xa9, 0x14]);
            script.extend_from_slice(&script_hash);
            script.push(0x87);
            (script, true)
        } else {
            let collateral_key = record
                .collateral_pubkey
                .ok_or_else(|| "missing fluxnode collateral pubkey key".to_string())?;
            let pubkey_bytes = chainstate
                .fluxnode_key(collateral_key)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing fluxnode collateral pubkey bytes".to_string())?;
            let is_p2sh_signing_key = params.fluxnode.p2sh_public_keys.iter().any(|key| {
                parse_hex_bytes(key.key)
                    .as_ref()
                    .is_some_and(|expected| expected.as_slice() == pubkey_bytes.as_slice())
            });
            if is_p2sh_signing_key {
                (utxo.script_pubkey.clone(), true)
            } else {
                let pubkey_hash = fluxd_primitives::hash::hash160(&pubkey_bytes);
                let mut script = Vec::with_capacity(25);
                script.extend_from_slice(&[0x76, 0xa9, 0x14]);
                script.extend_from_slice(&pubkey_hash);
                script.extend_from_slice(&[0x88, 0xac]);
                (script, false)
            }
        };

        let has_last_paid = record.last_paid_height > 0;
        let comparator_height = if has_last_paid {
            record.last_paid_height
        } else {
            record.confirmed_height
        };
        eligible.push(EligibleCandidate {
            idx,
            outpoint: record.collateral.clone(),
            comparator_height,
            has_last_paid,
            confirmed_height: record.confirmed_height,
            last_confirmed_height: record.last_confirmed_height,
            last_paid_height: record.last_paid_height,
            collateral_value: record.collateral_value,
            script,
            utxo_value: utxo.value,
            utxo_script: utxo.script_pubkey.clone(),
            is_p2sh,
        });
        if eligible.len() >= 10 {
            break;
        }
    }

    for (idx, record) in candidates.iter().enumerate().take(limit) {
        let has_last_paid = record.last_paid_height > 0;
        let comparator_height = if has_last_paid {
            record.last_paid_height
        } else {
            record.confirmed_height
        };
        let outpoint_str = outpoint_to_string(&record.collateral);

        let expired =
            pay_height_u32 >= expire_height_for_last_confirmed(record.last_confirmed_height);
        let utxo = chainstate
            .utxo_entry(&record.collateral)
            .map_err(|err| err.to_string())?;
        let collateral_matches = utxo.as_ref().is_some_and(|utxo| {
            fluxd_consensus::fluxnode_collateral_matches_tier(
                pay_height,
                utxo.value,
                tier,
                &params.fluxnode,
            )
        });

        let mut status = Vec::new();
        if eligible.first().map(|entry| entry.idx) == Some(idx) {
            status.push("WINNER");
        }
        if expired {
            status.push("expired");
        }
        if utxo.is_none() {
            status.push("missing_utxo");
        }
        if !collateral_matches {
            status.push("collateral_mismatch");
        }
        let status = if status.is_empty() {
            "ok".to_string()
        } else {
            status.join(",")
        };

        println!(
            "#{idx:>5} outpoint={outpoint_str} comparator_height={comparator_height} has_last_paid={has_last_paid} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={} [{status}]",
            record.confirmed_height,
            record.last_confirmed_height,
            record.last_paid_height,
            record.collateral_value,
        );

        if let Some(utxo) = utxo {
            println!(
                "      utxo: value={} script={}",
                utxo.value,
                hex_encode(&utxo.script_pubkey)
            );
        } else {
            println!("      utxo: missing");
        }
    }

    if eligible.is_empty() {
        println!("Selected payee: none (no eligible candidates)");
        return Ok(());
    }
    println!("Eligible candidates (first {}):", eligible.len());
    for entry in &eligible {
        println!(
            "- idx={} outpoint={} comparator_height={} has_last_paid={} confirmed_height={} last_confirmed_height={} last_paid_height={} collateral_value={} script={} utxo_value={} utxo_script={} p2sh={}",
            entry.idx,
            outpoint_to_string(&entry.outpoint),
            entry.comparator_height,
            entry.has_last_paid,
            entry.confirmed_height,
            entry.last_confirmed_height,
            entry.last_paid_height,
            entry.collateral_value,
            hex_encode(&entry.script),
            entry.utxo_value,
            hex_encode(&entry.utxo_script),
            entry.is_p2sh,
        );
    }

    Ok(())
}

fn scan_flatfiles<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    blocks_path: &std::path::Path,
) -> Result<(), String> {
    let best = chainstate.best_block().map_err(|err| err.to_string())?;
    let Some(best) = best else {
        println!("No blocks found in the local database.");
        return Ok(());
    };
    if best.height < 0 {
        println!("No blocks found in the local database.");
        return Ok(());
    }

    let mut last_progress = Instant::now();
    for height in 0..=best.height {
        let hash = chainstate
            .height_hash(height)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing height index for height {height}"))?;
        let location = chainstate
            .block_location(&hash)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("missing block location for height {height}"))?;
        match read_flatfile_len(blocks_path, location.file_id, location.offset) {
            Ok(stored_len) => {
                if stored_len != location.len {
                    return Err(format!(
                        "flatfile length mismatch at height {height} hash {}: expected {} got {} (file data{:05}.dat offset {})",
                        hash256_to_hex(&hash),
                        location.len,
                        stored_len,
                        location.file_id,
                        location.offset
                    ));
                }
            }
            Err(err) => {
                return Err(format!(
                    "flatfile read failed at height {height} hash {} (file data{:05}.dat offset {}): {err}",
                    hash256_to_hex(&hash),
                    location.file_id,
                    location.offset
                ));
            }
        }

        if height > 0 && height % 100_000 == 0 {
            println!(
                "Scanned height {} (elapsed {:?})",
                height,
                last_progress.elapsed()
            );
            last_progress = Instant::now();
        }
    }

    println!("Flatfile scan complete at height {}", best.height);
    Ok(())
}

fn read_flatfile_len(
    blocks_path: &std::path::Path,
    file_id: u32,
    offset: u64,
) -> Result<u32, String> {
    let path = blocks_path.join(format!("data{file_id:05}.dat"));
    let mut file = File::open(&path).map_err(|err| err.to_string())?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|err| err.to_string())?;
    let mut len_bytes = [0u8; 4];
    file.read_exact(&mut len_bytes)
        .map_err(|err| err.to_string())?;
    Ok(u32::from_le_bytes(len_bytes))
}

fn tx_value_out_for_supply(tx: &Transaction) -> Result<i64, String> {
    let mut total = 0i64;
    for output in &tx.vout {
        if output.value < 0 || output.value > MAX_MONEY {
            return Err("coinbase output value out of range".to_string());
        }
        total = total
            .checked_add(output.value)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    if tx.value_balance <= 0 {
        let balance = -tx.value_balance;
        total = total
            .checked_add(balance)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(balance) || !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    for joinsplit in &tx.join_splits {
        total = total
            .checked_add(joinsplit.vpub_old)
            .ok_or_else(|| "coinbase output value out of range".to_string())?;
        if !money_range(joinsplit.vpub_old) || !money_range(total) {
            return Err("coinbase output value out of range".to_string());
        }
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_never_seeds_or_upgrades_schema_metadata() {
        let store = Store::memory();
        let options = ChainStateOptions::full();
        assert!(read_schema(&store, options).is_err());
        assert_eq!(meta_u32(&store, DB_SCHEMA_VERSION_KEY).unwrap(), None);
        set_meta_u32(&store, DB_SCHEMA_VERSION_KEY, LEGACY_DB_SCHEMA_VERSION).unwrap();
        assert_eq!(
            read_schema(&store, options).unwrap(),
            LEGACY_DB_SCHEMA_VERSION
        );
        assert_eq!(
            meta_u32(&store, DB_SCHEMA_VERSION_KEY).unwrap(),
            Some(LEGACY_DB_SCHEMA_VERSION)
        );
        for index in SecondaryIndex::ALL {
            assert_eq!(meta_u32(&store, index.version_key()).unwrap(), None);
        }
        let key = SecondaryIndex::ALL[0].version_key();
        set_meta_u32(&store, key, u32::MAX).unwrap();
        assert!(read_schema(&store, options).is_err());
        assert_eq!(meta_u32(&store, key).unwrap(), Some(u32::MAX));
    }
}
