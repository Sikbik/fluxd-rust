//! Read and prepare one response at a time. Never buffer a whole getdata batch.

use super::{build_cmpctblock_payload, Block, ChainState, CompactBlock, Hash256, KeyValueStore};
use fluxd_chainstate::flatfiles::FlatFileError;
use fluxd_chainstate::state::ChainStateError;
use fluxd_consensus::constants::MAX_CMPCTBLOCK_DEPTH;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

static BLOCK_READS: Semaphore = Semaphore::const_new(4);

type Response = Option<(&'static str, Vec<u8>)>;

pub(super) async fn block_response<S: KeyValueStore + 'static>(
    chainstate: &Arc<ChainState<S>>,
    hash: Hash256,
    compact: bool,
) -> Result<Response, String> {
    let chainstate = Arc::clone(chainstate);
    blocking_read(&BLOCK_READS, move || read(&chainstate, hash, compact)).await
}

async fn blocking_read<T: Send + 'static>(
    slots: &'static Semaphore,
    read: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let permit = slots.acquire().await.map_err(|err| err.to_string())?;
    // Dropping this set aborts jobs still queued in Tokio. An already running
    // read keeps its slot until it exits even if the requesting peer is gone.
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let _permit = permit;
        read()
    });
    tasks
        .join_next()
        .await
        .ok_or("getdata read cancelled")?
        .map_err(|err| format!("getdata read failed: {err}"))?
}

fn read<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    hash: Hash256,
    compact: bool,
) -> Result<Response, String> {
    let Some(location) = chainstate
        .block_location(&hash)
        .map_err(|err| err.to_string())?
    else {
        return Ok(None);
    };
    let bytes = match chainstate.read_block(location) {
        Ok(bytes) => bytes,
        Err(ChainStateError::FlatFile(FlatFileError::Io(err)))
            if err.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None)
        }
        Err(err) => return Err(err.to_string()),
    };
    if compact {
        let tip = chainstate.best_block().ok().flatten();
        let header = chainstate.header_entry(&hash).ok().flatten();
        if tip.zip(header).is_some_and(|(tip, header)| {
            header.height >= 0 && tip.height.saturating_sub(header.height) <= MAX_CMPCTBLOCK_DEPTH
        }) {
            if let Some(payload) = Block::consensus_decode(&bytes)
                .ok()
                .and_then(|block| CompactBlock::from_block(&block, rand::random()).ok())
                .and_then(|block| build_cmpctblock_payload(&block).ok())
            {
                return Ok(Some(("cmpctblock", payload)));
            }
        }
    }
    Ok(Some(("block", bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{build_coinbase_tx, connect_regtest_block};
    use crate::{
        chain_params, ensure_genesis, FlatFileStore, MemoryStore, Network, ValidationFlags,
    };
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn getdata_full_compact_missing_and_depth_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let cs = Arc::new(ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 16_000_000).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 16_000_000).unwrap(),
        ));
        let params = chain_params(Network::Regtest);
        ensure_genesis(
            &cs,
            &params,
            &ValidationFlags::default(),
            None,
            &Mutex::new(()),
        )
        .unwrap();
        let hash = params.consensus.hash_genesis_block;
        assert!(block_response(&cs, [31; 32], false)
            .await
            .unwrap()
            .is_none());
        let full = block_response(&cs, hash, false).await.unwrap().unwrap();
        assert_eq!(full.0, "block");
        assert_eq!(
            Block::consensus_decode(&full.1).unwrap().header.hash(),
            hash
        );
        let compact = block_response(&cs, hash, true).await.unwrap().unwrap();
        assert_eq!(compact.0, "cmpctblock");
        assert_eq!(
            crate::p2p::parse_cmpctblock(&compact.1)
                .unwrap()
                .header
                .hash(),
            hash
        );
        for height in 1..=MAX_CMPCTBLOCK_DEPTH + 1 {
            connect_regtest_block(
                &cs,
                &params,
                height,
                vec![build_coinbase_tx(height, &params, Vec::new())],
            );
        }
        assert_eq!(
            block_response(&cs, hash, true).await.unwrap().unwrap(),
            full
        );
    }

    #[tokio::test]
    async fn getdata_cancelled_reader_retains_its_slot_until_io_finishes() {
        static SLOTS: Semaphore = Semaphore::const_new(1);
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let caller = std::thread::current().id();
        let task = tokio::spawn(blocking_read(&SLOTS, move || {
            started_tx.send(std::thread::current().id()).unwrap();
            let _ = finish_rx.blocking_recv();
            Ok(())
        }));
        assert_ne!(started_rx.await.unwrap(), caller);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(SLOTS.available_permits(), 0);
        finish_tx.send(()).unwrap();
        assert_eq!(blocking_read(&SLOTS, || Ok(17)).await.unwrap(), 17);
        assert_eq!(SLOTS.available_permits(), 1);
    }
}
