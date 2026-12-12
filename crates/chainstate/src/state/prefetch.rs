//! Live UTXO probes for one block. No spent coin or negative read is published.

use super::*;

const BIP30_PARALLEL_THRESHOLD: usize = 16;
const SPEND_PARALLEL_THRESHOLD: usize = 8;

#[derive(Default)]
struct SpendProbes {
    hits: Vec<(OutPointKey, Box<[u8]>)>,
    misses: Vec<OutPointKey>,
}

pub(super) struct BlockUtxos {
    generation: u64,
    pub(super) spends: HashMap<OutPointKey, Option<UtxoEntry>, FastKeyBuildHasher>,
}

impl<S: KeyValueStore> ChainState<S> {
    pub(super) fn prefetch_utxos(
        &self,
        transactions: &[Transaction],
        txids: &[Hash256],
        estimated_inputs: usize,
        stats: &mut UtxoCacheStats,
    ) -> Result<BlockUtxos, ChainStateError> {
        let mut block_txids = HashSet::with_hasher(FastKeyBuildHasher::default());
        if estimated_inputs > 0 && txids.len() > 2 {
            block_txids.extend(txids.iter().copied());
        }
        let probe_spends = |cache: &mut UtxoCache| {
            let mut probes = SpendProbes::default();
            if estimated_inputs == 0 {
                return probes;
            }
            let mut seen =
                HashSet::with_capacity_and_hasher(estimated_inputs, FastKeyBuildHasher::default());
            for tx in transactions.iter().skip(1) {
                for input in &tx.vin {
                    if block_txids.contains(&input.prevout.hash) {
                        continue;
                    }
                    let key = outpoint_key_bytes(&input.prevout);
                    if !seen.insert(key) {
                        continue;
                    }
                    if let Some(bytes) = cache.get(&key) {
                        probes.hits.push((key, Box::from(bytes)));
                    } else {
                        probes.misses.push(key);
                    }
                }
            }
            probes
        };

        // BIP 30 checks the state before the block, even for outputs spent
        // later in this block. A cache hit takes precedence over any DB error.
        let duplicate =
            || ChainStateError::Validation(ValidationError::InvalidBlock("bad-txns-BIP30"));
        let mut outputs = Vec::new();
        let (generation, mut cache) = self.published_cache(&self.utxo_cache)?;
        for (tx, txid) in transactions.iter().zip(txids) {
            for (index, output) in tx.vout.iter().enumerate() {
                if is_unspendable(&output.script_pubkey) {
                    continue;
                }
                let key = outpoint_key_bytes(&OutPoint {
                    hash: *txid,
                    index: index as u32,
                });
                if cache.get(&key).is_some() {
                    return Err(duplicate());
                }
                outputs.push(key);
            }
        }
        let probes = probe_spends(&mut cache);
        drop(cache);

        let check_output = |key: &OutPointKey| {
            if self.store.get(Column::Utxo, key.as_bytes())?.is_some() {
                return Err(duplicate());
            }
            Ok(())
        };
        let check_outputs = || -> Result<(), ChainStateError> {
            if outputs.len() >= BIP30_PARALLEL_THRESHOLD {
                outputs.par_iter().try_for_each(check_output)?;
            } else {
                outputs.iter().try_for_each(check_output)?;
            }
            // The original spend pass acquired a healthy generation here.
            if estimated_inputs != 0 {
                self.store.check_health()?;
            }
            Ok(())
        };
        // Share one Rayon dispatch when both sets are large. Never let an
        // input error outrank BIP 30 or escape from a superseded generation.
        if outputs.len() >= BIP30_PARALLEL_THRESHOLD
            && probes.misses.len() >= SPEND_PARALLEL_THRESHOLD
        {
            let (checked, reads) = rayon::join(check_outputs, || {
                self.fetch_spends(generation, probes, stats, true)
            });
            checked?;
            // The spend worker can outlive the BIP30 worker. Only trust its
            // result if the whole join finished in the observed generation.
            if self.generation() == generation {
                return reads;
            }
        } else {
            check_outputs()?;
            if estimated_inputs == 0 || self.generation() == generation {
                let reads = self.fetch_spends(generation, probes, stats, true);
                if estimated_inputs == 0 || self.generation() == generation {
                    return reads;
                }
            }
        }

        // Bound retries during continuous publication. Do not dispatch to
        // Rayon while holding the writer or hold a cache mutex over I/O.
        let _writer = consensus_lock(&self.commit_lock);
        self.store.check_health()?;
        let generation = self.generation();
        let probes = probe_spends(&mut consensus_lock(&self.utxo_cache));
        self.fetch_spends(generation, probes, stats, false)
    }

    fn fetch_spends(
        &self,
        generation: u64,
        probes: SpendProbes,
        stats: &mut UtxoCacheStats,
        parallel: bool,
    ) -> Result<BlockUtxos, ChainStateError> {
        let SpendProbes { hits, misses } = probes;
        stats.hits = hits.len() as u64;
        stats.misses = misses.len() as u64;
        let mut spends = HashMap::with_capacity_and_hasher(
            hits.len() + misses.len(),
            FastKeyBuildHasher::default(),
        );
        for (key, bytes) in hits {
            let entry =
                UtxoEntry::decode(&bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
            spends.insert(key, Some(entry));
        }
        let read = |key: &OutPointKey| -> Result<_, StoreError> {
            let entry = self
                .store
                .get(Column::Utxo, key.as_bytes())?
                .map(|bytes| {
                    UtxoEntry::decode(&bytes).map_err(|err| StoreError::Backend(err.to_string()))
                })
                .transpose()?;
            Ok((*key, entry))
        };
        if parallel && misses.len() >= SPEND_PARALLEL_THRESHOLD {
            let fetched = misses.par_iter().map(read).collect::<Result<Vec<_>, _>>()?;
            spends.extend(fetched);
        } else {
            for key in &misses {
                let (key, entry) = read(key)?;
                spends.insert(key, entry);
            }
        }
        Ok(BlockUtxos { generation, spends })
    }

    pub(super) fn collateral_utxo(
        &self,
        key: OutPointKey,
        prefetched: Option<&BlockUtxos>,
    ) -> Result<Option<UtxoEntry>, ChainStateError> {
        // The actual spend still needs the entry. Never carry the result across a publication.
        if let Some(block) = prefetched.filter(|block| block.generation == self.generation()) {
            if let Some(entry) = block.spends.get(&key) {
                self.store.check_health()?;
                return Ok(entry.clone());
            }
        }
        self.utxo_entry_cached(key)
    }
}
