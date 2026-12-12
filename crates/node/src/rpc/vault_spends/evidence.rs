//! Index entries and wallet metadata only locate candidates. Verify the
//! active block, transaction, spent output, redeem script and branch here.
use super::*;
use fluxd_primitives::hash::sha256;
use fluxd_storage::StoreError;

// These are per call, shared by all vaults. Never cache a history of blocks.
// Normal sweeps expire after 40 blocks. Alarms retain the 500-block lookback.
const RECENT: i32 = 64;
const ALARM_LOOKBACK: i32 = 500;
const MAX_HINTS: usize = 128;
const MAX_DELTAS: usize = 4096;
const MAX_HITS: usize = 4096;

pub(super) struct Target {
    pub address: String,
    pub script: Vec<u8>,
    redeem: Vec<u8>,
    kind: Option<Kind>,
    pub inputs: HashMap<OutPoint, Option<u32>>,
    pub txid: Option<Hash256>,
    pub anchor: Option<(u32, Hash256)>,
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
    pub value: i64,
    pub origin_height: Option<u32>,
    pub lock_time: u32,
    pub branch: Option<Branch>,
}

type Hits = HashMap<String, Vec<Hit>>;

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

fn heights<S: KeyValueStore>(
    chain: &ChainState<S>,
    targets: &HashMap<Vec<u8>, Target>,
    alarms: bool,
) -> Result<BTreeSet<i32>, String> {
    let mut hints = BTreeSet::new();
    let mut deltas = 0;
    let mut searches = 0;
    let address_ready = chain.index_ready(SecondaryIndex::Address);
    let spent_ready = chain.index_ready(SecondaryIndex::Spent);
    let tx_ready = chain.index_ready(SecondaryIndex::Tx);
    for t in targets.values() {
        if let Some((h, hash)) = t.anchor {
            if let Ok(h) = i32::try_from(h) {
                if chain.height_hash(h).map_err(|e| e.to_string())? == Some(hash) {
                    hints.insert(h);
                    continue;
                }
            }
        }
        if searches == MAX_HINTS || hints.len() >= MAX_HINTS {
            continue;
        }
        searches += 1;
        if spent_ready {
            if let Some(op) = t.inputs.keys().next() {
                if let Some(info) = chain.spent_info(op).map_err(|e| e.to_string())? {
                    if let Ok(h) = i32::try_from(info.block_height) {
                        hints.insert(h);
                        continue;
                    }
                }
            }
        }
        if tx_ready {
            if let Some(h) = t.txid.and_then(|id| indexed_height(chain, &id)) {
                hints.insert(h);
                continue;
            }
        }
        if address_ready && deltas < MAX_DELTAS {
            // Stop the iterator itself instead of collecting an unlimited
            // address history and truncating it afterwards.
            let result = chain.for_each_address_delta(&t.script, &mut |d| {
                deltas += 1;
                if d.spending && (alarms || !t.inputs.is_empty() || t.txid == Some(d.txid)) {
                    if let Ok(h) = i32::try_from(d.height) {
                        hints.insert(h);
                    }
                }
                if deltas == MAX_DELTAS || hints.len() >= MAX_HINTS {
                    return Err(StoreError::Backend("vault history limit reached".into()));
                }
                Ok(())
            });
            if deltas < MAX_DELTAS && hints.len() < MAX_HINTS {
                result.map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(hints)
}

fn active_block<S: KeyValueStore>(
    chain: &ChainState<S>,
    height: i32,
) -> Option<(Block, Vec<Hash256>)> {
    let hash = chain.height_hash(height).ok()??;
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
// only matching outputs and load each funding height at most once.
#[derive(Default)]
struct Origins {
    read: HashSet<i32>,
    values: HashMap<OutPoint, (u32, Vec<u8>, i64)>,
    indexed_searches: usize,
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
            None if self.indexed_searches < MAX_HINTS && chain.index_ready(SecondaryIndex::Tx) => {
                self.indexed_searches += 1;
                u32::try_from(indexed_height(chain, &op.hash)?).ok()?
            }
            None => return None,
        };
        if height > spent_height {
            return None;
        }
        let h = i32::try_from(height).ok()?;
        if self.read.len() < MAX_HINTS && self.read.insert(h) {
            let (block, ids) = active_block(chain, h)?;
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

pub(super) fn find<S: KeyValueStore>(
    chain: &ChainState<S>,
    tip: Option<i32>,
    targets: &HashMap<Vec<u8>, Target>,
    alarms: bool,
) -> Result<Hits, String> {
    let mut hits = Hits::new();
    let Some(tip) = tip.filter(|_| !targets.is_empty()) else {
        return Ok(hits);
    };
    let hints = heights(chain, targets, alarms)?;
    let lookback = if alarms && chain.index_ready(SecondaryIndex::Address) {
        0
    } else if alarms {
        ALARM_LOOKBACK
    } else {
        RECENT
    };
    let mut origins = Origins::default();
    let need_undo = alarms
        && !chain.index_ready(SecondaryIndex::Address)
        && !chain.index_ready(SecondaryIndex::Spent);
    let recent = (1..=tip)
        .rev()
        .take(lookback as usize)
        .filter(|h| !hints.contains(h));
    let mut count = 0;
    for height in hints
        .iter()
        .rev()
        .copied()
        .filter(|h| *h > 0 && *h <= tip)
        .take(MAX_HINTS)
        .chain(recent)
    {
        if !alarms
            && hits.len() == targets.len()
            && targets.values().all(|t| {
                hits.get(&t.address)
                    .is_some_and(|v| v.len() >= t.inputs.len())
            })
        {
            break;
        }
        if need_undo {
            let Some(hash) = chain.height_hash(height).map_err(|e| e.to_string())? else {
                continue;
            };
            if !chain.has_block_undo(&hash).map_err(|e| e.to_string())? {
                continue;
            }
        }
        let Some((block, ids)) = active_block(chain, height) else {
            continue;
        };
        let hash = block.header.hash();
        let Ok(undo) = chain.read_block_undo(&hash, &block.header.prev_block) else {
            continue;
        };
        let by_outpoint = undo.as_ref().map(|u| {
            u.spent
                .iter()
                .map(|s| (&s.outpoint, &s.entry))
                .collect::<HashMap<_, _>>()
        });
        // Historical undo can expire before the block. Require an exact
        // input match in a ready index or re-read the actual funding output.
        let address_ready = by_outpoint.is_none() && chain.index_ready(SecondaryIndex::Address);
        let spent_ready = by_outpoint.is_none() && chain.index_ready(SecondaryIndex::Spent);
        if alarms && by_outpoint.is_none() && !address_ready && !spent_ready {
            continue;
        }
        let height = height as u32;
        for (pos, (tx, txid)) in block.transactions.iter().zip(ids).enumerate().skip(1) {
            for (index, input) in tx.vin.iter().enumerate() {
                let coin = by_outpoint.as_ref().and_then(|m| m.get(&input.prevout));
                if by_outpoint.is_some()
                    && !coin.is_some_and(|c| targets.contains_key(&c.script_pubkey))
                {
                    continue;
                }
                let Some(items) = parse_push_only_script_items(&input.script_sig) else {
                    continue;
                };
                let Some(redeem) = items.last() else {
                    continue;
                };
                let script = crate::pq_vault::pq_vault_script_pubkey(redeem);
                let Some(target) = targets.get(&script) else {
                    continue;
                };
                // With legacy metadata only the named transaction is known.
                // Never substitute a random older spend of the same script.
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
                let mut origin_height = coin
                    .map(|entry| entry.height)
                    .or_else(|| target.inputs.get(&input.prevout).copied().flatten());
                let value = if let Some(entry) = coin {
                    (entry.script_pubkey == script).then_some(entry.value)
                } else if address_ready {
                    chain
                        .address_delta_value_for_script_hash(
                            &sha256(&script),
                            height,
                            pos as u32,
                            &txid,
                            index as u32,
                            true,
                        )
                        .map_err(|e| e.to_string())?
                        .and_then(i64::checked_neg)
                } else if spent_ready {
                    chain
                        .spent_info(&input.prevout)
                        .map_err(|e| e.to_string())?
                        .filter(|s| {
                            s.txid == txid
                                && s.input_index == index as u32
                                && s.block_height == height
                        })
                        .and_then(|s| s.details)
                        .filter(|d| d.address_type == 2 && d.address_hash == script[2..22])
                        .map(|d| d.satoshis)
                } else {
                    origins
                        .value(
                            chain,
                            targets,
                            &input.prevout,
                            &script,
                            origin_height,
                            height,
                        )
                        .map(|(h, value)| {
                            origin_height = Some(h);
                            value
                        })
                };
                let Some(value) = value.filter(|v| *v >= 0) else {
                    continue;
                };
                count += 1;
                if count > MAX_HITS {
                    return Err("Too many vault spends to verify in one scan".into());
                }
                hits.entry(target.address.clone()).or_default().push(Hit {
                    script,
                    txid,
                    height,
                    block_hash: hash,
                    index,
                    prevout: input.prevout.clone(),
                    value,
                    origin_height,
                    lock_time: tx.lock_time,
                    branch,
                });
            }
        }
    }
    Ok(hits)
}
