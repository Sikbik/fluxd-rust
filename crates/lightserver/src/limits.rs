use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TRACKED_RATE_LIMIT_IPS: usize = 4_096;
const RATE_LIMIT_IDLE_EVICT_SECS: u64 = 60;
pub const MAX_BLOCK_HEADERS_COUNT: usize = 2016;
pub const MAX_HEADER_CP_HEIGHT: i32 = 100_000;
/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their plain IPv4 form
/// so dual-stack sockets cannot evade per-IP connection or rate limits.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Maps client IPs into rate-limit / connection-cap bucket keys:
/// - IPv4 and IPv4-mapped IPv6 (`::ffff:a.b.c.d`) -> exact IPv4 address
/// - IPv6 loopback (`::1`) -> exact `::1`
/// - Remote IPv6 -> `/64` prefix (`a:b:c:d::`) so a single `/64` allocation cannot
///   evade per-IP connection caps or token buckets by rotating interface IDs.
pub fn rate_limit_ip_key(ip: IpAddr) -> IpAddr {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                IpAddr::V6(v6)
            } else {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        }
    }
}

pub struct PerIpConnTracker {
    max_per_ip: usize,
    counts: Mutex<HashMap<IpAddr, usize>>,
}

impl PerIpConnTracker {
    pub fn new(max_per_ip: usize) -> Self {
        Self {
            max_per_ip: max_per_ip.max(1),
            counts: Mutex::new(HashMap::new()),
        }
    }
}

pub struct PerIpConnPermit {
    ip: IpAddr,
    tracker: Arc<PerIpConnTracker>,
}

impl PerIpConnPermit {
    pub fn try_acquire(tracker: Arc<PerIpConnTracker>, ip: IpAddr) -> Option<Self> {
        let key = rate_limit_ip_key(ip);
        let mut guard = tracker.counts.lock().ok()?;
        let count = guard.entry(key).or_insert(0);
        if *count >= tracker.max_per_ip {
            return None;
        }
        *count += 1;
        drop(guard);
        Some(Self { ip: key, tracker })
    }
}

impl Drop for PerIpConnPermit {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tracker.counts.lock() {
            if let Some(count) = guard.get_mut(&self.ip) {
                if *count <= 1 {
                    guard.remove(&self.ip);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

pub struct CostBucket {
    tokens: f64,
    last_refill: Instant,
    capacity: f64,
    refill_per_sec: f64,
}

impl CostBucket {
    pub fn new_at(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last_refill: now,
            capacity,
            refill_per_sec,
        }
    }

    fn refill_at(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last_refill = now;
        }
    }

    pub fn can_afford_at(&mut self, cost: f64, now: Instant) -> bool {
        self.refill_at(now);
        self.tokens >= cost
    }

    pub fn try_consume_at(&mut self, cost: f64, now: Instant) -> bool {
        self.refill_at(now);
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    pub fn debit_at(&mut self, cost: f64, now: Instant) {
        if cost <= 0.0 {
            return;
        }
        self.refill_at(now);
        self.tokens = (self.tokens - cost).max(-self.capacity);
    }
}

struct PerIpCostState {
    global: CostBucket,
    buckets: HashMap<IpAddr, CostBucket>,
}

pub struct PerIpCostTracker {
    capacity: f64,
    refill_per_sec: f64,
    state: Mutex<PerIpCostState>,
}

impl PerIpCostTracker {
    pub fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self::new_with_global(
            capacity,
            refill_per_sec,
            capacity * 16.0,
            refill_per_sec * 16.0,
        )
    }

    pub fn new_with_global(
        capacity: f64,
        refill_per_sec: f64,
        global_capacity: f64,
        global_refill_per_sec: f64,
    ) -> Self {
        Self {
            capacity,
            refill_per_sec,
            state: Mutex::new(PerIpCostState {
                global: CostBucket::new_at(global_capacity, global_refill_per_sec, Instant::now()),
                buckets: HashMap::new(),
            }),
        }
    }

    pub fn try_consume_at(&self, ip: IpAddr, cost: f64, now: Instant) -> bool {
        let key = rate_limit_ip_key(ip);
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if !guard.global.can_afford_at(cost, now) {
            return false;
        }
        if !guard.buckets.contains_key(&key) && guard.buckets.len() >= MAX_TRACKED_RATE_LIMIT_IPS {
            guard.buckets.retain(|_, bucket| {
                now.saturating_duration_since(bucket.last_refill)
                    < Duration::from_secs(RATE_LIMIT_IDLE_EVICT_SECS)
            });
            if guard.buckets.len() >= MAX_TRACKED_RATE_LIMIT_IPS {
                if let Some(oldest_ip) = guard
                    .buckets
                    .iter()
                    .min_by_key(|(_, bucket)| bucket.last_refill)
                    .map(|(k, _)| *k)
                {
                    guard.buckets.remove(&oldest_ip);
                }
            }
        }
        let capacity = self.capacity;
        let refill_per_sec = self.refill_per_sec;
        let bucket = guard
            .buckets
            .entry(key)
            .or_insert_with(|| CostBucket::new_at(capacity, refill_per_sec, now));
        if !bucket.can_afford_at(cost, now) {
            return false;
        }
        let _ = bucket.try_consume_at(cost, now);
        let _ = guard.global.try_consume_at(cost, now);
        true
    }

    pub fn debit_at(&self, ip: IpAddr, cost: f64, now: Instant) {
        if cost <= 0.0 {
            return;
        }
        let key = rate_limit_ip_key(ip);
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        guard.global.debit_at(cost, now);
        let capacity = self.capacity;
        let refill_per_sec = self.refill_per_sec;
        let bucket = guard
            .buckets
            .entry(key)
            .or_insert_with(|| CostBucket::new_at(capacity, refill_per_sec, now));
        bucket.debit_at(cost, now);
    }
}

pub fn consume_request_cost(
    conn_bucket: &mut CostBucket,
    ip_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
    cost: f64,
) -> bool {
    let now = Instant::now();
    if !conn_bucket.can_afford_at(cost, now) {
        return false;
    }
    if !ip_tracker.try_consume_at(client_ip, cost, now) {
        return false;
    }
    conn_bucket.try_consume_at(cost, now)
}

pub fn response_byte_cost(response_bytes: usize) -> f64 {
    if response_bytes <= 4096 {
        0.0
    } else {
        ((response_bytes - 4096) as f64) / 8192.0
    }
}

pub fn charge_response_byte_cost(
    conn_bucket: &mut CostBucket,
    ip_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
    response_bytes: usize,
) {
    let extra = response_byte_cost(response_bytes);
    if extra > 0.0 {
        let now = Instant::now();
        conn_bucket.debit_at(extra, now);
        ip_tracker.debit_at(client_ip, extra, now);
    }
}

pub fn cp_height_extra_cost(cp_height: i64) -> f64 {
    if cp_height <= 0 {
        0.0
    } else {
        let bounded = cp_height.min(i64::from(MAX_HEADER_CP_HEIGHT));
        10.0 + ((bounded as f64) / 2000.0).ceil()
    }
}

pub fn electrum_method_cost(method: &str, params: &[Value]) -> f64 {
    match method {
        "server.ping"
        | "server.version"
        | "server.banner"
        | "server.donation_address"
        | "server.features"
        | "blockchain.relayfee"
        | "blockchain.scripthash.unsubscribe" => 1.0,
        "blockchain.headers.subscribe" | "blockchain.estimatefee" => 2.0,
        "blockchain.block.header" => {
            let cp = params.get(1).and_then(Value::as_i64).unwrap_or(0);
            if cp > 0 {
                2.0 + cp_height_extra_cost(cp)
            } else {
                2.0
            }
        }
        "blockchain.block.headers" => {
            let count = params
                .get(1)
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(MAX_BLOCK_HEADERS_COUNT as u64);
            let cp = params.get(2).and_then(Value::as_i64).unwrap_or(0);
            let base = 3.0 + (count as f64 / 200.0).ceil();
            base + cp_height_extra_cost(cp)
        }
        "blockchain.transaction.get" => {
            let verbose = params.get(1).and_then(Value::as_bool).unwrap_or(false);
            if verbose {
                5.0
            } else {
                2.0
            }
        }
        "blockchain.transaction.get_merkle"
        | "blockchain.scripthash.get_balance"
        | "blockchain.scripthash.listunspent"
        | "blockchain.scripthash.get_history"
        | "blockchain.scripthash.subscribe"
        | "mempool.get_fee_histogram" => 5.0,
        "blockchain.transaction.broadcast" => 10.0,
        _ => 1.0,
    }
}

pub fn esplora_route_cost(method: &str, path: &str) -> f64 {
    if method.eq_ignore_ascii_case("POST") {
        return 10.0;
    }
    if (path.contains("/address/") || path.contains("/scripthash/")) && path.contains("/txs") {
        25.0
    } else if path.contains("/address/") || path.contains("/scripthash/") {
        5.0
    } else if path.contains("/tx/") && !path.ends_with("/hex") && !path.ends_with("/status") {
        8.0
    } else if path.contains("/tx/") || path.contains("/block/") || path.contains("/mempool") {
        3.0
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_drop_releases_the_shared_address_budget() {
        let tracker = Arc::new(PerIpConnTracker::new(1));
        for (first, second) in [
            ("192.0.2.6", "::ffff:192.0.2.6"),
            ("2001:db8:42::1", "2001:db8:42::2"),
        ] {
            let permit =
                PerIpConnPermit::try_acquire(tracker.clone(), first.parse().unwrap()).unwrap();
            let other = second.parse().unwrap();
            assert!(PerIpConnPermit::try_acquire(tracker.clone(), other).is_none());
            drop(permit);
            assert!(PerIpConnPermit::try_acquire(tracker.clone(), other).is_some());
        }
    }

    #[test]
    fn cost_refills_with_elapsed_time_and_accounts_for_response_size() {
        let now = Instant::now();
        let mut budget = CostBucket::new_at(2.0, 1.0, now);
        assert!(budget.try_consume_at(2.0, now));
        assert_eq!(response_byte_cost(4096), 0.0);
        budget.debit_at(response_byte_cost(4096 + 8192), now);
        assert!(!budget.try_consume_at(1.0, now + Duration::from_secs(1)));
        assert!(budget.try_consume_at(1.0, now + Duration::from_secs(2)));
        assert!(!budget.try_consume_at(1.0, now));
    }
}
