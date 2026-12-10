use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug)]
pub struct BannedPeerInfo {
    pub addr: SocketAddr,
    pub banned_until: SystemTime,
}

#[derive(Debug, Deserialize, Serialize)]
struct BanListFile {
    version: u32,
    banned: Vec<BanListEntry>,
}

#[derive(Debug, Deserialize, Serialize)]
struct BanListEntry {
    addr: SocketAddr,
    banned_until: u64,
}

const BANLIST_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default)]
struct PeerPerf {
    ewma_bps: f64,
    ewma_rtt_ms: f64,
    throughput_samples: u32,
    rtt_samples: u32,
}

impl PeerPerf {
    fn update_rtt(&mut self, rtt_ms: u32) {
        let sample = rtt_ms.max(1) as f64;
        if self.rtt_samples == 0 {
            self.ewma_rtt_ms = sample;
        } else {
            self.ewma_rtt_ms = self.ewma_rtt_ms * 0.7 + sample * 0.3;
        }
        self.rtt_samples = self.rtt_samples.saturating_add(1);
    }

    fn update_throughput(&mut self, bytes: u64, elapsed: Duration) {
        let secs = elapsed.as_secs_f64();
        if bytes == 0 || secs <= 0.000_1 {
            return;
        }
        let sample = (bytes as f64) / secs;
        if self.throughput_samples == 0 {
            self.ewma_bps = sample;
        } else {
            self.ewma_bps = self.ewma_bps * 0.7 + sample * 0.3;
        }
        self.throughput_samples = self.throughput_samples.saturating_add(1);
    }

    /// Composite ranking bonus combining throughput (MB/s) and low latency (ms).
    fn rank_bonus(&self) -> i64 {
        let speed_bonus = if self.throughput_samples > 0 {
            // Up to +400 points for fast multi-MB/s peers (~40 pts per MB/s).
            ((self.ewma_bps / (1024.0 * 1024.0)) * 40.0).min(400.0) as i64
        } else {
            0
        };
        let rtt_bonus = if self.rtt_samples > 0 {
            // Fast (<25ms) peers get up to +60; very slow (>400ms) get penalized.
            let clamped = self.ewma_rtt_ms.clamp(5.0, 2000.0);
            ((120.0 - (clamped / 3.0)).clamp(-80.0, 60.0)) as i64
        } else {
            0
        };
        speed_bonus + rtt_bonus
    }
}

#[derive(Default)]
pub struct HeaderPeerBook {
    scores: Mutex<HashMap<SocketAddr, i32>>,
    perf: Mutex<HashMap<SocketAddr, PeerPerf>>,
    banned: Mutex<HashMap<SocketAddr, SystemTime>>,
    revision: AtomicU64,
}

impl HeaderPeerBook {
    pub fn record_success(&self, addr: SocketAddr) {
        if let Ok(mut scores) = self.scores.lock() {
            let entry = scores.entry(addr).or_insert(0);
            *entry = entry.saturating_add(3);
        }
    }

    pub fn record_failure(&self, addr: SocketAddr) {
        if let Ok(mut scores) = self.scores.lock() {
            let entry = scores.entry(addr).or_insert(0);
            *entry = entry.saturating_sub(1);
        }
    }

    pub fn record_rtt(&self, addr: SocketAddr, rtt_ms: u32) {
        if let Ok(mut perf) = self.perf.lock() {
            perf.entry(addr).or_default().update_rtt(rtt_ms);
        }
    }

    pub fn record_throughput(&self, addr: SocketAddr, bytes: u64, elapsed: Duration) {
        if let Ok(mut perf) = self.perf.lock() {
            perf.entry(addr)
                .or_default()
                .update_throughput(bytes, elapsed);
        }
    }

    #[cfg(test)]
    pub fn throughput_bps(&self, addr: SocketAddr) -> Option<f64> {
        let perf = self.perf.lock().ok()?;
        let entry = perf.get(&addr)?;
        (entry.throughput_samples > 0).then_some(entry.ewma_bps)
    }

    pub fn record_bad_chain(&self, addr: SocketAddr, ban_secs: u64) {
        self.record_failure(addr);
        self.ban_for(addr, ban_secs);
    }

    pub fn is_banned(&self, addr: SocketAddr) -> bool {
        let now = SystemTime::now();
        let Ok(mut banned) = self.banned.lock() else {
            return false;
        };
        let mut changed = false;
        if let Some(until) = banned.get(&addr).copied() {
            if until > now {
                return true;
            }
            banned.remove(&addr);
            changed = true;
        }
        let wildcard = SocketAddr::new(addr.ip(), 0);
        if wildcard != addr {
            if let Some(until) = banned.get(&wildcard).copied() {
                if until > now {
                    return true;
                }
                banned.remove(&wildcard);
                changed = true;
            }
        }
        if changed {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        false
    }

    pub fn is_ip_banned(&self, ip: IpAddr) -> bool {
        let now = SystemTime::now();
        let Ok(mut banned) = self.banned.lock() else {
            return false;
        };
        let wildcard = SocketAddr::new(ip, 0);
        let Some(until) = banned.get(&wildcard).copied() else {
            return false;
        };
        if until > now {
            return true;
        }
        banned.remove(&wildcard);
        self.revision.fetch_add(1, Ordering::Relaxed);
        false
    }

    pub fn ban_ip_for(&self, ip: IpAddr, secs: u64) {
        self.ban_for(SocketAddr::new(ip, 0), secs);
    }

    pub fn ban_for(&self, addr: SocketAddr, secs: u64) {
        if let Ok(mut banned) = self.banned.lock() {
            banned.insert(addr, SystemTime::now() + Duration::from_secs(secs));
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn unban(&self, addr: SocketAddr) -> bool {
        let Ok(mut banned) = self.banned.lock() else {
            return false;
        };
        let mut removed = banned.remove(&addr).is_some();
        let wildcard = SocketAddr::new(addr.ip(), 0);
        if wildcard != addr {
            removed |= banned.remove(&wildcard).is_some();
        }
        if removed {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn clear_banned(&self) -> usize {
        let Ok(mut banned) = self.banned.lock() else {
            return 0;
        };
        let removed = banned.len();
        if removed > 0 {
            banned.clear();
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn preferred(&self, limit: usize) -> Vec<SocketAddr> {
        if limit == 0 {
            return Vec::new();
        }
        let scores = match self.scores.lock() {
            Ok(scores) => scores,
            Err(_) => return Vec::new(),
        };
        let perf = self.perf.lock().ok();
        let mut entries: Vec<(SocketAddr, i64)> = scores
            .iter()
            .filter(|(addr, score)| **score > 0 && !self.is_banned(**addr))
            .map(|(addr, score)| {
                let perf_bonus = perf
                    .as_ref()
                    .and_then(|map| map.get(addr))
                    .map_or(0, PeerPerf::rank_bonus);
                let composite = i64::from(*score)
                    .saturating_mul(10)
                    .saturating_add(perf_bonus);
                (*addr, composite)
            })
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        entries.truncate(limit);
        entries.into_iter().map(|(addr, _)| addr).collect()
    }

    pub fn banned_peers(&self) -> Vec<BannedPeerInfo> {
        let now_system = SystemTime::now();
        let mut out = Vec::new();
        let Ok(mut banned) = self.banned.lock() else {
            return out;
        };
        let mut expired = Vec::new();
        for (addr, until) in banned.iter() {
            if *until <= now_system {
                expired.push(*addr);
                continue;
            }
            out.push(BannedPeerInfo {
                addr: *addr,
                banned_until: *until,
            });
        }
        for addr in expired {
            banned.remove(&addr);
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        out
    }

    pub fn banlist_revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn load_banlist(&self, path: &Path) -> Result<usize, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.to_string()),
        };
        let file: BanListFile =
            serde_json::from_slice(&bytes).map_err(|err| format!("invalid banlist: {err}"))?;
        if file.version != BANLIST_VERSION {
            return Err(format!(
                "unsupported banlist version {} (expected {})",
                file.version, BANLIST_VERSION
            ));
        }
        let now = SystemTime::now();
        let mut inserted = 0usize;
        if let Ok(mut banned) = self.banned.lock() {
            for entry in file.banned {
                let until = UNIX_EPOCH + Duration::from_secs(entry.banned_until);
                if until <= now {
                    continue;
                }
                banned.insert(entry.addr, until);
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    pub fn save_banlist(&self, path: &Path) -> Result<(), String> {
        let now = SystemTime::now();
        let mut entries = Vec::new();
        if let Ok(mut banned) = self.banned.lock() {
            let mut expired = Vec::new();
            for (addr, until) in banned.iter() {
                if *until <= now {
                    expired.push(*addr);
                    continue;
                }
                let secs = until
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                entries.push(BanListEntry {
                    addr: *addr,
                    banned_until: secs,
                });
            }
            for addr in expired {
                banned.remove(&addr);
            }
        }
        entries.sort_by_key(|entry| entry.addr.to_string());
        let file = BanListFile {
            version: BANLIST_VERSION,
            banned: entries,
        };
        let json = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, json).map_err(|err| err.to_string())?;
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|err| err.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_ranks_fast_low_rtt_peers_ahead_of_slow_peers() {
        let book = HeaderPeerBook::default();
        let fast: SocketAddr = "10.0.0.1:16125".parse().unwrap();
        let slow: SocketAddr = "10.0.0.2:16125".parse().unwrap();

        book.record_success(fast);
        book.record_success(slow);

        book.record_rtt(fast, 15);
        book.record_throughput(fast, 8 * 1024 * 1024, Duration::from_secs(1));

        book.record_rtt(slow, 450);
        book.record_throughput(slow, 64 * 1024, Duration::from_secs(1));

        let ranked = book.preferred(2);
        assert_eq!(ranked, vec![fast, slow]);
        assert!(book.throughput_bps(fast).unwrap() > 1_000_000.0);
    }

    #[test]
    fn ip_ban_checks_wildcard_only_and_unban_clears_both_port_and_wildcard() {
        let book = HeaderPeerBook::default();
        let outbound: SocketAddr = "203.0.113.10:16125".parse().unwrap();
        let ip = outbound.ip();

        // Outbound port-specific ban must NOT trigger wildcard inbound IP ban.
        book.ban_for(outbound, 60);
        assert!(book.is_banned(outbound));
        assert!(!book.is_ip_banned(ip));

        // Explicit IP-level ban triggers both is_ip_banned and is_banned.
        book.ban_ip_for(ip, 60);
        assert!(book.is_ip_banned(ip));
        assert!(book.is_banned(outbound));

        // `unban(ip:16125)` (as called by `setban <ip> remove`) clears both port and wildcard bans.
        assert!(book.unban(outbound));
        assert!(!book.is_banned(outbound));
        assert!(!book.is_ip_banned(ip));
        assert!(!book.unban(outbound));
    }
}
