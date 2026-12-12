//! Index entries and wallet metadata only locate candidates. Verify the
//! active block, transaction, spent output, redeem script and branch here.
use super::*;
use fluxd_primitives::hash::sha256;
use fluxd_storage::StoreError;

// Limits are shared by all vaults. A locally signed sweep expires at the
// next height plus 40. Keep the recent fallback for legacy and replacement txs.
const RECENT: i32 = 64;
const ATTEMPT_WINDOW: i32 = 41;
const ALARM_LOOKBACK: i32 = 500;
const MAX_HINTS: usize = 128;
pub(super) const MAX_DELTAS: usize = 4096;
const MAX_HITS: usize = 4096;
const MAX_HEIGHTS: usize = 4096;

pub(super) struct Target {
    pub address: String,
    pub script: Vec<u8>,
    redeem: Vec<u8>,
    kind: Option<Kind>,
    pub inputs: HashMap<OutPoint, Option<u32>>,
    pub txid: Option<Hash256>,
    pub anchor: Option<(u32, Hash256)>,
    pub attempt_height: Option<u32>,
}

impl Target {
    pub fn new(
        address: &str,
        hex: &str,
        kind: Option<Kind>,
        network: Network,
    ) -> Result<Self, String> {
        let redeem = bytes_from_hex(hex).ok_or("Invalid vault redeem script")?;
        let script = crate::pq_vault::pq_vault_script_pubkey(&redeem);
        if script_pubkey_to_address(&script, network).as_deref() != Some(address) {
            return Err("Vault redeem script does not match its address".into());
        }
        Ok(Self {
            address: address.to_string(),
            script,
            redeem,
            kind,
            inputs: HashMap::new(),
            txid: None,
            anchor: None,
            attempt_height: None,
        })
    }

    /// A disconnect can put either the local spend or a replacement back
    /// into the pool. The transaction must spend the entire recorded set.
    pub fn in_pool(&self, mp: &Mempool) -> Option<(String, Option<Branch>)> {
        let id = mp.spender(self.inputs.keys().next()?)?;
        let tx = &mp.get(&id)?.tx;
        let mut matched = 0;
        let mut opening = None;
        for input in tx
            .vin
            .iter()
            .filter(|i| self.inputs.contains_key(&i.prevout))
        {
            let branch = self.opening(&parse_push_only_script_items(&input.script_sig)?)?;
            if opening.is_some_and(|b| b != branch) {
                return None;
            }
            opening = Some(branch);
            matched += 1;
        }
        (matched == self.inputs.len()).then_some((hash256_to_hex(&id), opening?))
    }

    // The inner option distinguishes hash spends from timelock branches.
    // Check the actual preimages so a malformed selector never gets a default.
    fn opening(&self, items: &[Vec<u8>]) -> Option<Option<Branch>> {
        let n = items.len();
        if n < 3 || *items.last()? != self.redeem {
            return None;
        }
        if let Some(kind) = self.kind {
            return crate::pq_timelock::timelock_branch_from_items(items, kind).map(Some);
        }
        if let Some((commit, _)) = crate::pq_vault::parse_pq_vault_redeem_script(&self.redeem) {
            return (sha256(&items[n - 2]) == commit).then_some(None);
        }
        let parsed = crate::pq_vault::parse_pq_multisig_redeem_script(&self.redeem)?;
        (n >= 6 && [sha256(&items[n - 2]), sha256(&items[n - 3])] == parsed.commits).then_some(None)
    }
}

pub(super) struct Hit {
    pub script: Vec<u8>,
    pub txid: Hash256,
    pub height: u32,
    pub block_hash: Hash256,
    pub index: usize,
    pub prevout: OutPoint,
    // None means that only the opening was proved. Never use it as a
    // confirmation or to infer the complete sweep input set.
    pub value: Option<i64>,
    pub origin_height: Option<u32>,
    pub lock_time: u32,
    pub branch: Option<Branch>,
}

#[derive(Default)]
pub(super) struct Scan {
    pub hits: HashMap<String, Vec<Hit>>,
    pub examined: HashSet<u32>,
    pub unreadable_heights: usize,
    pub limited: bool,
    #[cfg(test)]
    pub body_reads: usize,
}

fn indexed_height<S: KeyValueStore>(chain: &ChainState<S>, id: &Hash256) -> Option<i32> {
    let location = chain.tx_location(id).ok()??;
    if location.block.len > MAX_BLOCK_SIZE {
        return None;
    }
    let raw = chain.read_block(location.block).ok()?;
    let block = Block::consensus_decode(&raw).ok()?;
    if block
        .transactions
        .get(location.index as usize)?
        .txid()
        .ok()?
        != *id
    {
        return None;
    }
    let hash = block.header.hash();
    let height = chain.header_entry(&hash).ok()??.height;
    (chain.height_hash(height).ok()?? == hash).then_some(height)
}

mod plan;

fn active_block<S: KeyValueStore>(
    chain: &ChainState<S>,
    height: i32,
    hash: Hash256,
) -> Option<(Block, Vec<Hash256>)> {
    let loc = chain.block_location(&hash).ok()??;
    if loc.len > MAX_BLOCK_SIZE || chain.header_entry(&hash).ok()??.height != height {
        return None;
    }
    let block = Block::consensus_decode(&chain.read_block(loc).ok()?).ok()?;
    if block.header.hash() != hash {
        return None;
    }
    let ids = block
        .transactions
        .iter()
        .map(Transaction::txid)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (crate::verify_chain::compute_merkle_root(&ids) == block.header.merkle_root)
        .then_some((block, ids))
}

// Standard nodes prune undo after the reorg window. The original output
// can still prove ownership if its active funding block is retained. Keep
// only matching outputs and reuse funding heights within each batch.
#[derive(Default)]
struct Origins {
    read: HashSet<i32>,
    values: HashMap<OutPoint, (u32, Vec<u8>, i64)>,
}

impl Origins {
    fn value<S: KeyValueStore>(
        &mut self,
        chain: &ChainState<S>,
        targets: &HashMap<Vec<u8>, Target>,
        op: &OutPoint,
        script: &[u8],
        origin_height: Option<u32>,
        spent_height: u32,
    ) -> Option<(u32, i64)> {
        let height = match origin_height {
            Some(h) => h,
            // There is at most one lookup per opening, bounded by MAX_HITS.
            None if chain.index_ready(SecondaryIndex::Tx) => {
                u32::try_from(indexed_height(chain, &op.hash)?).ok()?
            }
            None => return None,
        };
        if height > spent_height {
            return None;
        }
        let h = i32::try_from(height).ok()?;
        if !self.read.contains(&h) && self.read.len() == MAX_HINTS {
            self.read.clear();
            self.values.clear();
        }
        if self.read.insert(h) {
            let (block, ids) = active_block(chain, h, chain.height_hash(h).ok()??)?;
            for (tx, hash) in block.transactions.iter().zip(ids) {
                for (index, output) in tx.vout.iter().enumerate() {
                    let Some(target) = targets.get(&output.script_pubkey) else {
                        continue;
                    };
                    let output_op = OutPoint {
                        hash,
                        index: index as u32,
                    };
                    if (target.inputs.is_empty() || target.inputs.contains_key(&output_op))
                        && self.values.len() < MAX_HITS
                    {
                        self.values.insert(
                            output_op,
                            (height, output.script_pubkey.clone(), output.value),
                        );
                    }
                }
            }
        }
        let (found_height, spk, value) = self.values.get(op)?;
        (*found_height == height && spk == script).then_some((height, *value))
    }
}

impl Hit {
    fn verify_prevout<S: KeyValueStore>(
        &mut self,
        chain: &ChainState<S>,
        targets: &HashMap<Vec<u8>, Target>,
        origins: &mut Origins,
        undo: Option<&HashMap<OutPoint, fluxd_chainstate::utxo::UtxoEntry>>,
        tx_position: u32,
    ) -> Result<(), String> {
        let value = if let Some(coins) = undo {
            coins
                .get(&self.prevout)
                .filter(|entry| entry.script_pubkey == self.script)
                .map(|entry| {
                    self.origin_height = Some(entry.height);
                    entry.value
                })
        } else if chain.index_ready(SecondaryIndex::Address) {
            chain
                .address_delta_value_for_script_hash(
                    &sha256(&self.script),
                    self.height,
                    tx_position,
                    &self.txid,
                    self.index as u32,
                    true,
                )
                .map_err(|e| e.to_string())?
                .and_then(i64::checked_neg)
        } else if chain.index_ready(SecondaryIndex::Spent) {
            chain
                .spent_info(&self.prevout)
                .map_err(|e| e.to_string())?
                .filter(|s| {
                    s.txid == self.txid
                        && s.input_index == self.index as u32
                        && s.block_height == self.height
                })
                .and_then(|s| s.details)
                .filter(|d| d.address_type == 2 && d.address_hash == self.script[2..22])
                .map(|d| d.satoshis)
        } else {
            origins
                .value(
                    chain,
                    targets,
                    &self.prevout,
                    &self.script,
                    self.origin_height,
                    self.height,
                )
                .map(|(height, value)| {
                    self.origin_height = Some(height);
                    value
                })
        };
        self.value = value.filter(|v| *v >= 0);
        Ok(())
    }
}

// Cache only the absence of a matching redeem script in a merkle-verified
// body. The active hash and the complete set of fixed-width P2SH scripts bind
// a miss. A new vault, a reorg or a previously unreadable height gets a fresh
// scan. A positive result always requires fresh body and prevout evidence.
type EmptyBlocks = HashSet<(Hash256, Hash256)>;
static EMPTY_BLOCKS: OnceLock<Mutex<EmptyBlocks>> = OnceLock::new();

pub(super) fn find<S: KeyValueStore>(
    chain: &ChainState<S>,
    tip: Option<i32>,
    targets: &HashMap<Vec<u8>, Target>,
    alarms: bool,
) -> Result<Scan, String> {
    let mut scan = Scan::default();
    let Some(tip) = tip.filter(|_| !targets.is_empty()) else {
        return Ok(scan);
    };
    let plan = plan::heights(chain, tip, targets, alarms)?;
    scan.limited = plan.limited;
    let by_redeem: HashMap<_, _> = targets.values().map(|t| (t.redeem.as_slice(), t)).collect();
    let key = plan.empty_cache_key;
    let cache = EMPTY_BLOCKS.get_or_init(Mutex::default);
    let mut count = 0;
    let mut complete = 0;
    for batch in plan.heights.chunks(MAX_HINTS) {
        let mut origins = Origins::default();
        for &height in batch {
            if !alarms && complete == targets.len() {
                return Ok(scan);
            }
            let Some(hash) = chain.height_hash(height).map_err(|e| e.to_string())? else {
                scan.unreadable_heights += 1;
                continue;
            };
            let cache_key = key.map(|k| (k, hash));
            if cache_key.is_some_and(|k| cache.lock().is_ok_and(|c| c.contains(&k))) {
                scan.examined.insert(height as u32);
                continue;
            }
            #[cfg(test)]
            {
                scan.body_reads += 1;
            }
            let Some((block, ids)) = active_block(chain, height, hash) else {
                scan.unreadable_heights += 1;
                continue;
            };
            let height = height as u32;
            scan.examined.insert(height);
            let mut saw_script = false;
            let mut undo = None;
            for (pos, (tx, txid)) in block.transactions.iter().zip(ids).enumerate().skip(1) {
                for (index, input) in tx.vin.iter().enumerate() {
                    let Some(items) = parse_push_only_script_items(&input.script_sig) else {
                        continue;
                    };
                    let Some(redeem) = items.last() else {
                        continue;
                    };
                    let Some(target) = by_redeem.get(redeem.as_slice()) else {
                        continue;
                    };
                    saw_script = true;
                    // A legacy txid alone never permits substituting a different spend.
                    let matches = if target.inputs.is_empty() {
                        target.txid == Some(txid)
                    } else {
                        target.inputs.contains_key(&input.prevout)
                    };
                    if !alarms && !matches {
                        continue;
                    }
                    let Some(branch) = target.opening(&items) else {
                        continue;
                    };
                    // A checked opening is evidence even after undo has expired.
                    // Avoid loading undo at all for blocks without an opening.
                    let by_outpoint = undo.get_or_insert_with(|| {
                        chain
                            .read_block_undo(&hash, &block.header.prev_block)
                            .ok()
                            .flatten()
                            .map(|u| {
                                u.spent
                                    .into_iter()
                                    .map(|s| (s.outpoint, s.entry))
                                    .collect::<HashMap<_, _>>()
                            })
                    });
                    count += 1;
                    if count > MAX_HITS {
                        return Err("Too many vault spends to verify in one scan".into());
                    }
                    let mut hit = Hit {
                        script: target.script.clone(),
                        txid,
                        height,
                        block_hash: hash,
                        index,
                        prevout: input.prevout.clone(),
                        value: None,
                        origin_height: target.inputs.get(&input.prevout).copied().flatten(),
                        lock_time: tx.lock_time,
                        branch,
                    };
                    hit.verify_prevout(
                        chain,
                        targets,
                        &mut origins,
                        by_outpoint.as_ref(),
                        pos as u32,
                    )?;
                    let entries = scan.hits.entry(target.address.clone()).or_default();
                    entries.push(hit);
                    if entries.len() == target.inputs.len().max(1) {
                        complete += 1;
                    }
                }
            }
            if !saw_script {
                if let Some(k) = cache_key {
                    if let Ok(mut c) = cache.lock() {
                        if c.len() >= MAX_HEIGHTS * 2 {
                            c.clear();
                        }
                        c.insert(k);
                    }
                }
            }
        }
    }
    Ok(scan)
}
