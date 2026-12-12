//! Operator hints only. Never use peer-advertised versions for validation,
//! peer scoring, software downloads, or deciding which chain to follow.
use crate::{
    p2p::PeerRegistry,
    stats::{SyncMetrics, UpgradeNotice},
    sync_gate::Activity,
    Store,
};
use fluxd_chainstate::state::ChainState;
use fluxd_consensus::{constants::PROTOCOL_VERSION, params::ChainParams};
use fluxd_primitives::block::{CURRENT_VERSION, PON_VERSION};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::watch;

impl UpgradeNotice {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::NewerPeers => {
                "Most outbound peers advertise a newer protocol. Check Flux releases."
            }
            Self::NewerBlock => "Newer block version at the active tip. Check Flux releases.",
        }
    }
}

fn advertised_host(name: &str) -> String {
    if let Ok(ip) = name.parse::<std::net::IpAddr>() {
        return ip.to_canonical().to_string();
    }
    if let Ok(addr) = name.parse::<std::net::SocketAddr>() {
        return addr.ip().to_canonical().to_string();
    }
    name.rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().is_ok())
        .map_or(name, |(host, _)| host)
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

// Multiple connections for headers, blocks and relay can point at one host.
// Conflicting versions from that host count as the lower observation.
fn newer_majority(peers: &PeerRegistry) -> bool {
    let mut versions = HashMap::new();
    for peer in peers.snapshot() {
        if peer.inbound || peer.version <= 0 {
            continue;
        }
        let host = match peer.remote_host {
            Some(name) => advertised_host(&name),
            None => peer.addr.ip().to_canonical().to_string(),
        };
        versions
            .entry(host)
            .and_modify(|old: &mut i32| *old = (*old).min(peer.version))
            .or_insert(peer.version);
    }
    versions.len() >= 3
        && versions.values().filter(|&&v| v > PROTOCOL_VERSION).count() > versions.len() / 2
}

fn newer_tip(chain: &ChainState<Store>, params: &ChainParams) -> bool {
    let Ok(Some(tip)) = chain.best_block() else {
        return false;
    };
    let Ok(Some(headers)) = chain.best_header() else {
        return false;
    };
    if tip.height <= 0
        || tip.hash != headers.hash
        || Activity::Status.waiting(&params.consensus, Some(&tip), headers.height)
    {
        return false;
    }
    let Ok(Some(bytes)) = chain.block_header_bytes(&tip.hash) else {
        return false;
    };
    let Some(raw) = bytes.first_chunk::<4>() else {
        return false;
    };
    let known = if params.consensus.pon_blocks_active(tip.height) {
        PON_VERSION
    } else {
        CURRENT_VERSION
    };
    i32::from_le_bytes(*raw) > known
}

#[derive(Default)]
struct Monitor {
    previous_majority: bool,
    notice: Option<UpgradeNotice>,
}

impl Monitor {
    fn update(&mut self, majority: bool, block: bool) -> bool {
        let notice = if block {
            Some(UpgradeNotice::NewerBlock)
        } else if majority && self.previous_majority {
            Some(UpgradeNotice::NewerPeers)
        } else {
            None
        };
        self.previous_majority = majority;
        let changed = self.notice != notice;
        self.notice = notice;
        changed
    }
}

pub(crate) fn spawn(
    peers: Arc<PeerRegistry>,
    chain: Arc<ChainState<Store>>,
    params: Arc<ChainParams>,
    metrics: Arc<SyncMetrics>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Independent of status logging, which is usually disabled with the TUI.
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut monitor = Monitor::default();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break,
                _ = timer.tick() => {}
            }
            let block = crate::run_blocking_inline(|| newer_tip(&chain, &params));
            if monitor.update(newer_majority(&peers), block) {
                if let Some(message) = monitor.notice {
                    log_warn!("{}", message.message());
                } else {
                    log_info!("Network version notice cleared.");
                }
                if let Ok(mut current) = metrics.upgrade_notice.lock() {
                    *current = monitor.notice;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2p::{PeerKind, TransportVersion};
    use fluxd_chainstate::{
        flatfiles::FlatFileStore,
        index::{ChainIndex, HeaderEntry},
    };
    use fluxd_consensus::params::{chain_params, Network};
    use fluxd_storage::{Column, KeyValueStore, WriteBatch};

    #[test]
    fn proxied_hosts_count_once_across_ports_and_ipv6_keeps_its_last_segment() {
        let peers = PeerRegistry::default();
        let add = |host: &str| {
            let id = peers.register_with_host(
                ([127, 0, 0, 1], 9050).into(),
                Some(host.into()),
                PeerKind::Block,
                TransportVersion::V1,
                None,
            );
            peers.update_version(id, PROTOCOL_VERSION + 1, 0, String::new(), 0);
        };
        add("one.onion:16125");
        add("ONE.onion:26125");
        add("2001:db8::1");
        add("[2001:db8::1]:16125");
        assert!(!newer_majority(&peers));
        add("2001:db8::2");
        assert!(newer_majority(&peers));
    }

    #[test]
    fn distinct_outbound_versions_only_count_after_announcement() {
        let peers = PeerRegistry::default();
        let add = |host: u8, port: u16, version: i32, inbound: bool| {
            let address = ([192, 0, 2, host], port).into();
            let id = if inbound {
                peers.register_inbound(address, PeerKind::Relay, TransportVersion::V1, None)
            } else {
                peers.register_with_host(address, None, PeerKind::Block, TransportVersion::V1, None)
            };
            peers.update_version(id, version, 0, String::new(), 0);
        };
        let higher = PROTOCOL_VERSION + 1;
        add(1, 1, higher, false);
        add(1, 2, higher, false);
        add(2, 1, higher, false);
        add(3, 1, higher, true);
        add(4, 1, 0, false);
        assert!(!newer_majority(&peers));
        add(5, 1, PROTOCOL_VERSION, false);
        assert!(newer_majority(&peers));
        add(6, 1, PROTOCOL_VERSION, false);
        assert!(!newer_majority(&peers));
    }

    #[test]
    fn persistent_majority_and_block_notices_log_only_on_transitions() {
        let mut monitor = Monitor::default();
        assert!(!monitor.update(true, false));
        assert!(!monitor.update(false, false));
        assert!(!monitor.update(true, false));
        assert!(monitor.update(true, false));
        assert_eq!(monitor.notice, Some(UpgradeNotice::NewerPeers));
        assert!(!monitor.update(true, false));
        assert!(monitor.update(true, true));
        assert_eq!(monitor.notice, Some(UpgradeNotice::NewerBlock));
        assert!(!monitor.update(false, true));
        assert!(monitor.update(false, false));
        assert_eq!(monitor.notice, None);
    }

    #[test]
    fn only_applied_versions_at_the_synced_tip_raise_a_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let files = |name: &str| FlatFileStore::new(tmp.path().join(name), 1024 * 1024).unwrap();
        let store = Arc::new(Store::memory());
        let chain = ChainState::new(Arc::clone(&store), files("blocks"), files("undo"));
        let mut params = chain_params(Network::Regtest);
        let index = ChainIndex::new(Arc::clone(&store));
        let hash = [7; 32];
        let mut batch = WriteBatch::new();
        let mut row = HeaderEntry {
            prev_hash: [0; 32],
            skip_hash: [0; 32],
            height: 50,
            time: 1,
            bits: 1,
            chainwork: [0; 32],
            status: 0,
        };
        index.put_header(&mut batch, &hash, &row);
        index.set_best_block(&mut batch, &hash);
        index.set_best_header(&mut batch, &hash);
        store.write_batch(&batch).unwrap();
        for (pon, known) in [(false, CURRENT_VERSION), (true, PON_VERSION)] {
            params.consensus.regtest_pon = pon;
            store
                .put(Column::BlockHeader, &hash, &known.to_le_bytes())
                .unwrap();
            assert!(!newer_tip(&chain, &params));
            store
                .put(Column::BlockHeader, &hash, &(known + 1).to_le_bytes())
                .unwrap();
            assert!(newer_tip(&chain, &params));
        }
        row.height += 1;
        let mut lead = WriteBatch::new();
        index.put_header(&mut lead, &[8; 32], &row);
        index.set_best_header(&mut lead, &[8; 32]);
        store.write_batch(&lead).unwrap();
        assert!(!newer_tip(&chain, &params));
    }
}
