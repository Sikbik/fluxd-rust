use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[cfg(feature = "operator")]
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
pub const MAX_PEER_STATS: usize = 2048;
pub const MAX_BANNED_ENTRIES: usize = 4096;
pub const MAX_MISBEHAVIOR_ENTRIES: usize = 4096;
pub const MISBEHAVIOR_DECAY_INTERVAL_SECS: u64 = 300;
pub const MISBEHAVIOR_DECAY_POINTS: u32 = 10;
pub const NETGROUP_MISBEHAVIOR_BAN_MULTIPLIER: u32 = 3;
pub const LOOPBACK_MISBEHAVIOR_DECAY_INTERVAL_SECS: u64 = 60;
pub const LOOPBACK_MISBEHAVIOR_DECAY_POINTS: u32 = 50;
pub const LOOPBACK_MISBEHAVIOR_THROTTLE_THRESHOLD: u32 = 400;
pub const LOOPBACK_THROTTLE_SECS: u64 = 15;

/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to IPv4 so bans,
/// misbehavior budgets, and loopback guards cannot be bypassed via dual-stack sockets.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Netgroup bucket key (`/16` for IPv4, `/64` for IPv6, dedicated `Loopback` bucket).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PeerNetgroup {
    Loopback,
    Ipv4Slash16(u16),
    Ipv6Slash64(u64),
}

pub fn peer_netgroup(ip: IpAddr) -> PeerNetgroup {
    let ip = canonical_ip(ip);
    if ip.is_loopback() {
        return PeerNetgroup::Loopback;
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            PeerNetgroup::Ipv4Slash16(u16::from_be_bytes([o[0], o[1]]))
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            PeerNetgroup::Ipv6Slash64(u64::from_be_bytes([
                o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7],
            ]))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MisbehaviorOutcome {
    Ok { score: u32 },
    DisconnectLoopback { score: u32, global_throttled: bool },
    BannedIp { score: u32 },
    BannedNetgroup { ip_score: u32, netgroup_score: u32 },
}

#[derive(Clone, Copy, Debug)]
struct MisbehaviorRecord {
    score: u32,
    last_decay: Instant,
}

impl MisbehaviorRecord {
    fn decay_at(&mut self, now: Instant, interval_secs: u64, decay_points: u32) {
        let elapsed_secs = now.saturating_duration_since(self.last_decay).as_secs();
        let intervals = elapsed_secs / interval_secs.max(1);
        if intervals > 0 {
            let decay = intervals
                .saturating_mul(u64::from(decay_points))
                .min(u64::from(u32::MAX)) as u32;
            self.score = self.score.saturating_sub(decay);
            if self.score == 0 {
                self.last_decay = now;
            } else {
                self.last_decay += Duration::from_secs(intervals.saturating_mul(interval_secs));
            }
        }
    }
}

struct MisbehaviorTable<K> {
    entries: HashMap<K, MisbehaviorRecord>,
}

impl<K> Default for MisbehaviorTable<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<K: Eq + std::hash::Hash + Copy> MisbehaviorTable<K> {
    fn add_points_at(
        &mut self,
        key: K,
        points: u32,
        now: Instant,
        interval_secs: u64,
        decay_points: u32,
    ) -> u32 {
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_MISBEHAVIOR_ENTRIES {
            // Prune entries that have fully decayed to 0 first.
            let mut expired = Vec::new();
            for (&k, rec) in self.entries.iter_mut() {
                rec.decay_at(now, interval_secs, decay_points);
                if rec.score == 0 {
                    expired.push(k);
                }
            }
            for k in expired {
                self.entries.remove(&k);
            }
            // If still at capacity, evict the lowest-score / stalest entry.
            if self.entries.len() >= MAX_MISBEHAVIOR_ENTRIES {
                if let Some(victim) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, rec)| (rec.score, rec.last_decay))
                    .map(|(&k, _)| k)
                {
                    self.entries.remove(&victim);
                }
            }
        }
        let rec = self.entries.entry(key).or_insert(MisbehaviorRecord {
            score: 0,
            last_decay: now,
        });
        rec.decay_at(now, interval_secs, decay_points);
        if rec.score == 0 {
            rec.last_decay = now;
        }
        rec.score = rec.score.saturating_add(points);
        rec.score
    }

    #[cfg(test)]
    fn current_score_at(
        &mut self,
        key: &K,
        now: Instant,
        interval_secs: u64,
        decay_points: u32,
    ) -> u32 {
        let Some(rec) = self.entries.get_mut(key) else {
            return 0;
        };
        rec.decay_at(now, interval_secs, decay_points);
        let score = rec.score;
        if score == 0 {
            self.entries.remove(key);
        }
        score
    }

    fn remove(&mut self, key: &K) {
        self.entries.remove(key);
    }

    #[cfg(feature = "operator")]
    fn clear(&mut self) {
        self.entries.clear();
    }
}

#[derive(Default)]
struct LoopbackMisbehaviorBudget {
    score: u32,
    last_decay: Option<Instant>,
    throttled_until: Option<Instant>,
}

impl LoopbackMisbehaviorBudget {
    fn decay_at(&mut self, now: Instant) {
        let Some(last) = self.last_decay else {
            return;
        };
        let elapsed_secs = now.saturating_duration_since(last).as_secs();
        let intervals = elapsed_secs / LOOPBACK_MISBEHAVIOR_DECAY_INTERVAL_SECS;
        if intervals > 0 {
            let decay = intervals
                .saturating_mul(u64::from(LOOPBACK_MISBEHAVIOR_DECAY_POINTS))
                .min(u64::from(u32::MAX)) as u32;
            self.score = self.score.saturating_sub(decay);
            if self.score == 0 {
                self.last_decay = Some(now);
            } else {
                self.last_decay = Some(
                    last + Duration::from_secs(
                        intervals.saturating_mul(LOOPBACK_MISBEHAVIOR_DECAY_INTERVAL_SECS),
                    ),
                );
            }
        }
        if self.throttled_until.is_some_and(|until| now >= until) {
            self.throttled_until = None;
        }
    }

    fn record_at(&mut self, points: u32, now: Instant) -> bool {
        self.decay_at(now);
        if self.score == 0 || self.last_decay.is_none() {
            self.last_decay = Some(now);
        }
        self.score = self.score.saturating_add(points);
        if self.score >= LOOPBACK_MISBEHAVIOR_THROTTLE_THRESHOLD {
            self.throttled_until = Some(now + Duration::from_secs(LOOPBACK_THROTTLE_SECS));
            return true;
        }
        self.is_throttled_at(now)
    }

    fn is_throttled_at(&mut self, now: Instant) -> bool {
        self.decay_at(now);
        self.throttled_until.is_some_and(|until| now < until)
    }

    #[cfg(feature = "operator")]
    fn reset(&mut self) {
        self.score = 0;
        self.last_decay = None;
        self.throttled_until = None;
    }
}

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

#[derive(Clone, Copy, Debug, Default)]
struct PeerStats {
    score: i32,
    successes: u32,
    failures: u32,
    last_seen_seq: u64,
    perf: PeerPerf,
}

impl PeerStats {
    /// Retention priority key (smallest entry is evicted first when at `MAX_PEER_STATS`):
    /// peers with 0 successes are always evicted before peers with successes, then lowest score,
    /// then highest failure count, then oldest `last_seen_seq`.
    fn keep_rank(&self) -> (bool, i32, std::cmp::Reverse<u32>, u64) {
        (
            self.successes > 0,
            self.score,
            std::cmp::Reverse(self.failures),
            self.last_seen_seq,
        )
    }
}

#[derive(Default)]
struct PeerStatsTable {
    entries: HashMap<SocketAddr, PeerStats>,
    next_seq: u64,
}

impl PeerStatsTable {
    fn touch_for_insert(
        &mut self,
        addr: SocketAddr,
        allow_evict_successful: bool,
    ) -> Option<&mut PeerStats> {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        if !self.entries.contains_key(&addr) && self.entries.len() >= MAX_PEER_STATS {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, stats)| stats.keep_rank())
                .map(|(k, stats)| (*k, stats.successes > 0));
            match victim {
                Some((victim_addr, victim_has_success))
                    if allow_evict_successful || !victim_has_success =>
                {
                    self.entries.remove(&victim_addr);
                }
                _ => return None,
            }
        }
        let entry = self.entries.entry(addr).or_default();
        entry.last_seen_seq = seq;
        Some(entry)
    }
}

#[derive(Default)]
pub struct HeaderPeerBook {
    peer_stats: Mutex<PeerStatsTable>,
    banned: Mutex<HashMap<SocketAddr, SystemTime>>,
    netgroup_banned: Mutex<HashMap<PeerNetgroup, SystemTime>>,
    ip_misbehavior: Mutex<MisbehaviorTable<IpAddr>>,
    netgroup_misbehavior: Mutex<MisbehaviorTable<PeerNetgroup>>,
    loopback_misbehavior: Mutex<LoopbackMisbehaviorBudget>,
    revision: AtomicU64,
}

impl HeaderPeerBook {
    pub fn record_success(&self, addr: SocketAddr) {
        if let Ok(mut table) = self.peer_stats.lock() {
            if let Some(entry) = table.touch_for_insert(addr, true) {
                entry.score = entry.score.saturating_add(3);
                entry.successes = entry.successes.saturating_add(1);
            }
        }
    }

    pub fn record_failure(&self, addr: SocketAddr) {
        if let Ok(mut table) = self.peer_stats.lock() {
            if let Some(entry) = table.touch_for_insert(addr, false) {
                entry.score = entry.score.saturating_sub(1);
                entry.failures = entry.failures.saturating_add(1);
            }
        }
    }

    pub fn record_rtt(&self, addr: SocketAddr, rtt_ms: u32) {
        if let Ok(mut table) = self.peer_stats.lock() {
            if let Some(entry) = table.touch_for_insert(addr, false) {
                entry.perf.update_rtt(rtt_ms);
            }
        }
    }

    pub fn record_throughput(&self, addr: SocketAddr, bytes: u64, elapsed: Duration) {
        if let Ok(mut table) = self.peer_stats.lock() {
            if let Some(entry) = table.touch_for_insert(addr, true) {
                entry.perf.update_throughput(bytes, elapsed);
            }
        }
    }

    #[cfg(test)]
    pub fn throughput_bps(&self, addr: SocketAddr) -> Option<f64> {
        let table = self.peer_stats.lock().ok()?;
        let entry = table.entries.get(&addr)?;
        (entry.perf.throughput_samples > 0).then_some(entry.perf.ewma_bps)
    }

    pub fn record_bad_chain(&self, addr: SocketAddr, ban_secs: u64) {
        self.record_failure(addr);
        if !canonical_ip(addr.ip()).is_loopback() {
            self.ban_for(addr, ban_secs);
        }
    }

    pub fn is_banned(&self, addr: SocketAddr) -> bool {
        let now = SystemTime::now();
        let canonical = canonical_ip(addr.ip());
        let canonical_addr = SocketAddr::new(canonical, addr.port());
        let Ok(mut banned) = self.banned.lock() else {
            return false;
        };
        let mut changed = false;
        if let Some(until) = banned.get(&canonical_addr).copied() {
            if until > now {
                return true;
            }
            banned.remove(&canonical_addr);
            changed = true;
        }
        let wildcard = SocketAddr::new(canonical, 0);
        if wildcard != canonical_addr {
            if let Some(until) = banned.get(&wildcard).copied() {
                if until > now {
                    return true;
                }
                banned.remove(&wildcard);
                changed = true;
            }
        }
        drop(banned);
        if changed {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        false
    }

    pub fn is_ip_banned(&self, ip: IpAddr) -> bool {
        let canonical = canonical_ip(ip);
        let now = SystemTime::now();
        let Ok(mut banned) = self.banned.lock() else {
            return false;
        };
        let wildcard = SocketAddr::new(canonical, 0);
        if let Some(until) = banned.get(&wildcard).copied() {
            if until > now {
                return true;
            }
            banned.remove(&wildcard);
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        false
    }

    /// Returns true while the `/16` (IPv4) or `/64` (IPv6) netgroup containing `ip` is under
    /// inbound admission throttling due to sustained multi-IP misbehavior. Unlike `is_banned`
    /// and `is_ip_banned`, netgroup throttling NEVER bans innocent bystander IPs or blocks
    /// outbound peer selection.
    pub fn is_netgroup_throttled(&self, ip: IpAddr) -> bool {
        let canonical = canonical_ip(ip);
        self.is_netgroup_banned(peer_netgroup(canonical), SystemTime::now())
    }

    fn is_netgroup_banned(&self, group: PeerNetgroup, now: SystemTime) -> bool {
        if group == PeerNetgroup::Loopback {
            return false;
        }
        let Ok(mut banned) = self.netgroup_banned.lock() else {
            return false;
        };
        let Some(until) = banned.get(&group).copied() else {
            return false;
        };
        if until > now {
            return true;
        }
        banned.remove(&group);
        false
    }

    pub fn ban_netgroup_for(&self, group: PeerNetgroup, secs: u64) {
        if group == PeerNetgroup::Loopback {
            return;
        }
        if let Ok(mut banned) = self.netgroup_banned.lock() {
            let now = SystemTime::now();
            if !banned.contains_key(&group) && banned.len() >= MAX_BANNED_ENTRIES {
                banned.retain(|_, until| *until > now);
                while banned.len() >= MAX_BANNED_ENTRIES {
                    let Some(evict) = banned
                        .iter()
                        .min_by_key(|(_, until)| *until)
                        .map(|(k, _)| *k)
                    else {
                        break;
                    };
                    banned.remove(&evict);
                }
            }
            banned.insert(group, now + Duration::from_secs(secs));
        }
    }

    /// Records persistent decaying misbehavior for `ip` and its `/16` IPv4 or `/64` IPv6 netgroup.
    ///
    /// Loopback addresses (including `::ffff:127.0.0.1`) are NEVER IP-banned or netgroup-banned;
    /// instead they accumulate into a global decaying loopback throttle budget so Tor hidden-service
    /// abuse cannot exhaust node resources without blocking loopback indefinitely.
    pub fn record_misbehavior_at(
        &self,
        ip: IpAddr,
        points: u32,
        ban_threshold: u32,
        ban_secs: u64,
        now: Instant,
    ) -> MisbehaviorOutcome {
        let canonical = canonical_ip(ip);
        if canonical.is_loopback() {
            let global_throttled = self.record_loopback_misbehavior_at(points, now);
            return MisbehaviorOutcome::DisconnectLoopback {
                score: points,
                global_throttled,
            };
        }

        let ip_score = self
            .ip_misbehavior
            .lock()
            .map(|mut table| {
                table.add_points_at(
                    canonical,
                    points,
                    now,
                    MISBEHAVIOR_DECAY_INTERVAL_SECS,
                    MISBEHAVIOR_DECAY_POINTS,
                )
            })
            .unwrap_or(points);

        let group = peer_netgroup(canonical);
        let netgroup_score = self
            .netgroup_misbehavior
            .lock()
            .map(|mut table| {
                table.add_points_at(
                    group,
                    points,
                    now,
                    MISBEHAVIOR_DECAY_INTERVAL_SECS,
                    MISBEHAVIOR_DECAY_POINTS,
                )
            })
            .unwrap_or(points);

        let netgroup_threshold = ban_threshold.saturating_mul(NETGROUP_MISBEHAVIOR_BAN_MULTIPLIER);
        if netgroup_score >= netgroup_threshold {
            self.ban_ip_for(canonical, ban_secs);
            self.ban_netgroup_for(group, ban_secs);
            if let Ok(mut table) = self.ip_misbehavior.lock() {
                table.remove(&canonical);
            }
            if let Ok(mut table) = self.netgroup_misbehavior.lock() {
                table.remove(&group);
            }
            return MisbehaviorOutcome::BannedNetgroup {
                ip_score,
                netgroup_score,
            };
        }

        if ip_score >= ban_threshold {
            self.ban_ip_for(canonical, ban_secs);
            if let Ok(mut table) = self.ip_misbehavior.lock() {
                table.remove(&canonical);
            }
            return MisbehaviorOutcome::BannedIp { score: ip_score };
        }

        MisbehaviorOutcome::Ok { score: ip_score }
    }

    pub fn record_loopback_misbehavior_at(&self, points: u32, now: Instant) -> bool {
        self.loopback_misbehavior
            .lock()
            .map(|mut budget| budget.record_at(points, now))
            .unwrap_or(false)
    }

    pub fn is_loopback_throttled_at(&self, now: Instant) -> bool {
        self.loopback_misbehavior
            .lock()
            .map(|mut budget| budget.is_throttled_at(now))
            .unwrap_or(false)
    }

    pub fn is_loopback_throttled(&self) -> bool {
        self.is_loopback_throttled_at(Instant::now())
    }

    #[cfg(test)]
    pub fn ip_misbehavior_score_at(&self, ip: IpAddr, now: Instant) -> u32 {
        let canonical = canonical_ip(ip);
        if canonical.is_loopback() {
            return 0;
        }
        self.ip_misbehavior
            .lock()
            .map(|mut table| {
                table.current_score_at(
                    &canonical,
                    now,
                    MISBEHAVIOR_DECAY_INTERVAL_SECS,
                    MISBEHAVIOR_DECAY_POINTS,
                )
            })
            .unwrap_or(0)
    }

    pub fn ban_ip_for(&self, ip: IpAddr, secs: u64) {
        let canonical = canonical_ip(ip);
        self.ban_for(SocketAddr::new(canonical, 0), secs);
    }

    pub fn ban_for(&self, addr: SocketAddr, secs: u64) {
        let canonical = canonical_ip(addr.ip());
        let addr = SocketAddr::new(canonical, addr.port());
        if let Ok(mut banned) = self.banned.lock() {
            let now = SystemTime::now();
            if !banned.contains_key(&addr) && banned.len() >= MAX_BANNED_ENTRIES {
                banned.retain(|_, until| *until > now);
                while banned.len() >= MAX_BANNED_ENTRIES {
                    let Some(evict_addr) = banned
                        .iter()
                        .min_by_key(|(_, until)| *until)
                        .map(|(k, _)| *k)
                    else {
                        break;
                    };
                    banned.remove(&evict_addr);
                }
            }
            banned.insert(addr, now + Duration::from_secs(secs));
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(any(feature = "operator", test))]
    pub fn unban(&self, addr: SocketAddr) -> bool {
        let canonical = canonical_ip(addr.ip());
        let mut removed = false;
        if let Ok(mut banned) = self.banned.lock() {
            removed |= banned.remove(&addr).is_some();
            let canonical_addr = SocketAddr::new(canonical, addr.port());
            if canonical_addr != addr {
                removed |= banned.remove(&canonical_addr).is_some();
            }
            let wildcard = SocketAddr::new(canonical, 0);
            if wildcard != addr && wildcard != canonical_addr {
                removed |= banned.remove(&wildcard).is_some();
            }
        }
        let group = peer_netgroup(canonical);
        if group != PeerNetgroup::Loopback {
            if let Ok(mut ng_banned) = self.netgroup_banned.lock() {
                removed |= ng_banned.remove(&group).is_some();
            }
            if let Ok(mut table) = self.ip_misbehavior.lock() {
                table.remove(&canonical);
            }
            if let Ok(mut table) = self.netgroup_misbehavior.lock() {
                table.remove(&group);
            }
        }
        if removed {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    #[cfg(feature = "operator")]
    pub fn clear_banned(&self) -> usize {
        let mut removed = 0usize;
        if let Ok(mut banned) = self.banned.lock() {
            removed = removed.saturating_add(banned.len());
            banned.clear();
        }
        if let Ok(mut ng_banned) = self.netgroup_banned.lock() {
            removed = removed.saturating_add(ng_banned.len());
            ng_banned.clear();
        }
        if let Ok(mut table) = self.ip_misbehavior.lock() {
            table.clear();
        }
        if let Ok(mut table) = self.netgroup_misbehavior.lock() {
            table.clear();
        }
        if let Ok(mut budget) = self.loopback_misbehavior.lock() {
            budget.reset();
        }
        if removed > 0 {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn preferred(&self, limit: usize) -> Vec<SocketAddr> {
        if limit == 0 {
            return Vec::new();
        }
        let candidates: Vec<(SocketAddr, i64)> = {
            let table = match self.peer_stats.lock() {
                Ok(table) => table,
                Err(_) => return Vec::new(),
            };
            table
                .entries
                .iter()
                .filter(|(_, stats)| stats.score > 0)
                .map(|(addr, stats)| {
                    let composite = i64::from(stats.score)
                        .saturating_mul(10)
                        .saturating_add(stats.perf.rank_bonus());
                    (*addr, composite)
                })
                .collect()
        };
        let mut entries: Vec<(SocketAddr, i64)> = candidates
            .into_iter()
            .filter(|(addr, _)| !self.is_banned(*addr))
            .collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        entries.truncate(limit);
        entries.into_iter().map(|(addr, _)| addr).collect()
    }

    #[cfg(feature = "operator")]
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
        crate::private_file::write_private_file_atomic(path, &json)
            .map_err(|err| err.to_string())?;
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

    #[test]
    fn peer_stats_is_capped_and_evicts_lowest_value_peers() {
        let book = HeaderPeerBook::default();
        let addr_for = |i: u32| -> SocketAddr {
            let a = ((i >> 16) & 0xff) as u8;
            let b = ((i >> 8) & 0xff) as u8;
            let c = (i & 0xff) as u8;
            SocketAddr::from(([10, a, b, c], 16125))
        };

        // Seed proven high-value peers first.
        let anchor_good = addr_for(0);
        for _ in 0..5 {
            book.record_success(anchor_good);
        }
        book.record_rtt(anchor_good, 20);

        // Insert 2500 distinct peers across mixed outcomes (failures, single successes, RTT).
        for i in 1u32..2500 {
            let addr = addr_for(i);
            if i % 3 == 0 {
                book.record_success(addr);
                book.record_throughput(addr, 1024 * 1024, Duration::from_secs(1));
            } else {
                book.record_failure(addr);
                if i % 5 == 0 {
                    book.record_failure(addr);
                }
            }
            let len = book.peer_stats.lock().unwrap().entries.len();
            assert!(
                len <= MAX_PEER_STATS,
                "peer_stats exceeded cap: {len} > {MAX_PEER_STATS}"
            );
        }

        let table = book.peer_stats.lock().unwrap();
        assert_eq!(table.entries.len(), MAX_PEER_STATS);
        assert!(
            table.entries.contains_key(&anchor_good),
            "high-value peer with successes must not be evicted by failing churn"
        );
        // Every peer with 0 successes should have been evicted ahead of proven peers.
        let successful_count = table.entries.values().filter(|s| s.successes > 0).count();
        assert!(successful_count >= 800);
        drop(table);

        // Additional failing peers must never evict successful peers once all slots are proven.
        for i in 3000u32..5500 {
            book.record_success(addr_for(i));
        }
        assert_eq!(
            book.peer_stats.lock().unwrap().entries.len(),
            MAX_PEER_STATS
        );
        let failure_probe = addr_for(99_999);
        book.record_failure(failure_probe);
        let table = book.peer_stats.lock().unwrap();
        assert_eq!(table.entries.len(), MAX_PEER_STATS);
        assert!(!table.entries.contains_key(&failure_probe));
    }

    #[test]
    fn record_rtt_does_not_evict_proven_peers_at_cap() {
        let book = HeaderPeerBook::default();
        let addr_for = |i: u32| -> SocketAddr {
            let a = ((i >> 16) & 0xff) as u8;
            let b = ((i >> 8) & 0xff) as u8;
            let c = (i & 0xff) as u8;
            SocketAddr::from(([10, a, b, c], 16125))
        };

        // Fill table completely with proven peers (successes > 0).
        for i in 0u32..(MAX_PEER_STATS as u32) {
            book.record_success(addr_for(i));
        }
        assert_eq!(
            book.peer_stats.lock().unwrap().entries.len(),
            MAX_PEER_STATS
        );

        // An unscored newcomer calling record_rtt must NOT evict any proven peer.
        let newcomer = addr_for(100_000);
        book.record_rtt(newcomer, 12);
        {
            let table = book.peer_stats.lock().unwrap();
            assert_eq!(table.entries.len(), MAX_PEER_STATS);
            assert!(!table.entries.contains_key(&newcomer));
            assert!(table.entries.values().all(|s| s.successes > 0));
        }

        // Updating RTT for an already-present proven peer still works at cap.
        let existing = addr_for(0);
        book.record_rtt(existing, 18);
        {
            let table = book.peer_stats.lock().unwrap();
            let stats = table.entries.get(&existing).expect("existing peer");
            assert_eq!(stats.perf.rtt_samples, 1);
            assert!((stats.perf.ewma_rtt_ms - 18.0).abs() < 0.001);
        }

        // When a 0-success victim slot exists at cap, record_rtt evicts it to admit the newcomer.
        let book_with_victim = HeaderPeerBook::default();
        for i in 0u32..((MAX_PEER_STATS - 1) as u32) {
            book_with_victim.record_success(addr_for(i));
        }
        let zero_success_victim = addr_for(200_000);
        book_with_victim.record_failure(zero_success_victim);
        assert_eq!(
            book_with_victim.peer_stats.lock().unwrap().entries.len(),
            MAX_PEER_STATS
        );

        book_with_victim.record_rtt(newcomer, 15);
        let table = book_with_victim.peer_stats.lock().unwrap();
        assert_eq!(table.entries.len(), MAX_PEER_STATS);
        assert!(!table.entries.contains_key(&zero_success_victim));
        assert!(table.entries.contains_key(&newcomer));
        assert_eq!(
            table.entries.values().filter(|s| s.successes > 0).count(),
            MAX_PEER_STATS - 1
        );
    }

    #[test]
    fn ban_for_caps_banned_map_and_evicts_earliest_expiring() {
        let book = HeaderPeerBook::default();
        let addr_for = |i: u32| -> SocketAddr {
            let a = ((i >> 16) & 0xff) as u8;
            let b = ((i >> 8) & 0xff) as u8;
            let c = (i & 0xff) as u8;
            SocketAddr::from(([198, a, b, c], 16125))
        };

        // Insert MAX_BANNED_ENTRIES active bans, with entry 0 expiring earliest.
        let earliest = addr_for(0);
        book.ban_for(earliest, 30);
        for i in 1u32..(MAX_BANNED_ENTRIES as u32) {
            book.ban_for(addr_for(i), 600);
        }
        assert_eq!(book.banned.lock().unwrap().len(), MAX_BANNED_ENTRIES);

        // Inserting additional bans must keep banned.len() <= MAX_BANNED_ENTRIES
        // and evict earliest-expiring entries first.
        for i in (MAX_BANNED_ENTRIES as u32)..((MAX_BANNED_ENTRIES + 25) as u32) {
            book.ban_for(addr_for(i), 600);
            assert!(
                book.banned.lock().unwrap().len() <= MAX_BANNED_ENTRIES,
                "banned map exceeded MAX_BANNED_ENTRIES"
            );
        }
        assert_eq!(book.banned.lock().unwrap().len(), MAX_BANNED_ENTRIES);
        assert!(!book.is_banned(earliest));
        assert!(book.is_banned(addr_for((MAX_BANNED_ENTRIES + 24) as u32)));

        // When an expired entry exists at capacity, ban_for prunes it instead of evicting live entries.
        let expired_book = HeaderPeerBook::default();
        let expired_addr = addr_for(500_000);
        {
            let mut map = expired_book.banned.lock().unwrap();
            map.insert(expired_addr, SystemTime::now() - Duration::from_secs(10));
            for i in 1u32..(MAX_BANNED_ENTRIES as u32) {
                map.insert(addr_for(i), SystemTime::now() + Duration::from_secs(600));
            }
            assert_eq!(map.len(), MAX_BANNED_ENTRIES);
        }
        let fresh = addr_for(500_001);
        expired_book.ban_for(fresh, 600);
        let map = expired_book.banned.lock().unwrap();
        assert_eq!(map.len(), MAX_BANNED_ENTRIES);
        assert!(!map.contains_key(&expired_addr));
        assert!(map.contains_key(&fresh));
        assert!(map.contains_key(&addr_for(1)));
    }

    #[test]
    fn persistent_ip_and_netgroup_misbehavior_bans_across_reconnects_and_protects_loopback() {
        let book = HeaderPeerBook::default();
        let t0 = Instant::now();
        let ip_v4: IpAddr = "203.0.113.10".parse().expect("ip");
        let ip_mapped: IpAddr = "::ffff:203.0.113.10".parse().expect("mapped ip");

        // Reconnect evasion test: 60 points on conn 1, then 85 points after decay (IPv4-mapped) -> IP ban.
        assert_eq!(
            book.record_misbehavior_at(ip_v4, 60, 100, 900, t0),
            MisbehaviorOutcome::Ok { score: 60 }
        );
        assert!(!book.is_ip_banned(ip_v4));
        assert_eq!(book.ip_misbehavior_score_at(ip_v4, t0), 60);

        // Score decays after 10 minutes (10 points per 5-minute interval = 20 points decayed -> 40 left).
        let t_decay = t0 + Duration::from_secs(600);
        assert_eq!(book.ip_misbehavior_score_at(ip_v4, t_decay), 40);

        // Adding 65 more points at t_decay crosses 100 and bans canonical IPv4 & IPv4-mapped form.
        assert_eq!(
            book.record_misbehavior_at(ip_mapped, 65, 100, 900, t_decay),
            MisbehaviorOutcome::BannedIp { score: 105 }
        );
        assert!(book.is_ip_banned(ip_v4));
        assert!(book.is_ip_banned(ip_mapped));

        // Netgroup cumulative ban across distinct IPs in the same /64 IPv6 prefix.
        let ipv6_a: IpAddr = "2001:db8:abcd:0001::1".parse().expect("v6 a");
        let ipv6_b: IpAddr = "2001:db8:abcd:0001::2".parse().expect("v6 b");
        let ipv6_c: IpAddr = "2001:db8:abcd:0001::3".parse().expect("v6 c");
        let ipv6_d: IpAddr = "2001:db8:abcd:0001::4".parse().expect("v6 d");
        let ipv6_other_netgroup: IpAddr = "2001:db8:abcd:0002::1".parse().expect("v6 other");

        assert!(matches!(
            book.record_misbehavior_at(ipv6_a, 80, 100, 900, t0),
            MisbehaviorOutcome::Ok { .. }
        ));
        assert!(matches!(
            book.record_misbehavior_at(ipv6_b, 80, 100, 900, t0),
            MisbehaviorOutcome::Ok { .. }
        ));
        assert!(matches!(
            book.record_misbehavior_at(ipv6_c, 80, 100, 900, t0),
            MisbehaviorOutcome::Ok { .. }
        ));
        // 4th IP in same /64 pushes cumulative netgroup score to 320 (>= 300) -> bans the
        // offending IP and throttles inbound admission for the /64 WITHOUT IP-banning innocent
        // bystanders or excluding them from outbound candidate selection.
        assert!(matches!(
            book.record_misbehavior_at(ipv6_d, 80, 100, 900, t0),
            MisbehaviorOutcome::BannedNetgroup { .. }
        ));
        assert!(book.is_ip_banned(ipv6_d));
        let ipv6_bystander: IpAddr = "2001:db8:abcd:0001::99".parse().expect("v6 e");
        assert!(
            !book.is_ip_banned(ipv6_a),
            "non-threshold IP must not be IP-banned by netgroup throttling"
        );
        assert!(
            !book.is_ip_banned(ipv6_bystander),
            "bystander in same /64 must never be IP-banned"
        );
        assert!(
            !book.is_banned(SocketAddr::new(ipv6_bystander, 16125)),
            "bystander in same /64 must never be blocked from outbound selection"
        );
        assert!(book.is_netgroup_throttled(ipv6_bystander));
        assert!(!book.is_netgroup_throttled(ipv6_other_netgroup));
        assert!(!book.is_ip_banned(ipv6_other_netgroup));

        // Loopback (including ::ffff:127.0.0.1 and ::1) is NEVER IP-banned or netgroup-banned,
        // but sustained abuse trips the global loopback throttle budget.
        let lo4: IpAddr = "127.0.0.1".parse().expect("lo4");
        let lo6: IpAddr = "::1".parse().expect("lo6");
        let lo_mapped: IpAddr = "::ffff:127.0.0.1".parse().expect("lo mapped");
        for _ in 0..3 {
            assert_eq!(
                book.record_misbehavior_at(lo4, 100, 100, 900, t0),
                MisbehaviorOutcome::DisconnectLoopback {
                    score: 100,
                    global_throttled: false,
                }
            );
        }
        assert!(!book.is_loopback_throttled_at(t0));
        // Crossing LOOPBACK_MISBEHAVIOR_THROTTLE_THRESHOLD (400) via ::ffff:127.0.0.1 throttles loopback.
        assert_eq!(
            book.record_misbehavior_at(lo_mapped, 150, 100, 900, t0),
            MisbehaviorOutcome::DisconnectLoopback {
                score: 150,
                global_throttled: true,
            }
        );
        assert!(book.is_loopback_throttled_at(t0));
        assert!(!book.is_ip_banned(lo4));
        assert!(!book.is_ip_banned(lo6));
        assert!(!book.is_ip_banned(lo_mapped));
        assert!(!book.is_banned(SocketAddr::new(lo4, 16125)));

        // Throttle expires cleanly after LOOPBACK_THROTTLE_SECS.
        let t_after_throttle = t0 + Duration::from_secs(LOOPBACK_THROTTLE_SECS + 1);
        assert!(!book.is_loopback_throttled_at(t_after_throttle));
    }
}
