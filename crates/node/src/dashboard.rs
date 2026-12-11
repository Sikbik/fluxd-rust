use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::metrics::ConnectMetrics;
use fluxd_chainstate::state::ChainState;
use fluxd_consensus::params::Network;
use fluxd_storage::KeyValueStore;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};

use fluxd_chainstate::validation::ValidationMetrics;

use crate::electrum::{
    canonical_ip, esplora_route_cost, handle_esplora_route_with_work, read_http_request_bounded,
    validate_esplora_post_csrf, ElectrumContext, HttpReadOutcome, PerIpConnPermit,
    PerIpConnTracker, PerIpCostTracker, ESPLORA_IP_COST_BUCKET_MAX, ESPLORA_IP_COST_REFILL_PER_SEC,
    MAX_ESPLORA_TX_BODY_BYTES,
};
use crate::explorer_ui;
use crate::p2p::{sanitize_terminal_text, NetTotals, PeerKind, PeerRegistry};
use crate::stats::{snapshot_stats, HeaderMetrics, SyncMetrics};
use crate::Backend;
use crate::Store;
use crate::{mempool::Mempool, stats::MempoolMetrics};

const MAX_REQUEST_BYTES: usize = 8192;
const MAX_DASHBOARD_CONNECTIONS: usize = 64;
const MAX_DASHBOARD_CONNS_PER_IP: usize = 16;
const DASHBOARD_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MEMPOOL_HISTOGRAM_CACHE_TTL: Duration = Duration::from_secs(1);
const PON_STATUS_CACHE_TTL: Duration = Duration::from_secs(2);
const DASHBOARD_SERVICE_HEADER: (&str, &str) = ("X-Fluxd-Service", "fluxd-dashboard");
pub(crate) const DASHBOARD_ATTACH_TOKEN_HEADER: &str = "X-Fluxd-Attach-Token";
pub(crate) const DASHBOARD_ATTACH_VERIFIED_HEADER: (&str, &str) = ("X-Fluxd-Attach-Verified", "1");

#[derive(Default)]
struct DashboardApiCache {
    mempool_histogram: Mutex<Option<(Instant, String)>>,
    pon_status: Mutex<Option<(Instant, String)>>,
}

impl DashboardApiCache {
    fn get_mempool_histogram(&self) -> Option<String> {
        let guard = self.mempool_histogram.lock().ok()?;
        let (ts, body) = guard.as_ref()?;
        if ts.elapsed() < MEMPOOL_HISTOGRAM_CACHE_TTL {
            Some(body.clone())
        } else {
            None
        }
    }

    fn put_mempool_histogram(&self, body: String) {
        if let Ok(mut guard) = self.mempool_histogram.lock() {
            *guard = Some((Instant::now(), body));
        }
    }

    fn get_pon_status(&self) -> Option<String> {
        let guard = self.pon_status.lock().ok()?;
        let (ts, body) = guard.as_ref()?;
        if ts.elapsed() < PON_STATUS_CACHE_TTL {
            Some(body.clone())
        } else {
            None
        }
    }

    fn put_pon_status(&self, body: String) {
        if let Ok(mut guard) = self.pon_status.lock() {
            *guard = Some((Instant::now(), body));
        }
    }
}

fn is_sensitive_dashboard_route_authorized(
    client_ip: IpAddr,
    expected_token: Option<&str>,
    supplied_token: Option<&str>,
) -> bool {
    if client_ip.is_loopback() {
        return true;
    }
    expected_token.is_some_and(|expected| {
        !expected.is_empty()
            && supplied_token
                .is_some_and(|supplied| ct_eq(expected.as_bytes(), supplied.as_bytes()))
    })
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_dashboard<S: KeyValueStore + Send + Sync + 'static>(
    addr: SocketAddr,
    chainstate: Arc<ChainState<S>>,
    store: Arc<Store>,
    metrics: Arc<SyncMetrics>,
    header_metrics: Arc<HeaderMetrics>,
    validation_metrics: Arc<ValidationMetrics>,
    connect_metrics: Arc<ConnectMetrics>,
    mempool: Arc<Mutex<Mempool>>,
    mempool_metrics: Arc<MempoolMetrics>,
    net_totals: Arc<NetTotals>,
    peer_registry: Arc<PeerRegistry>,
    network: Network,
    backend: Backend,
    start_time: Instant,
    esplora_ctx: Arc<ElectrumContext<S>>,
    esplora_enabled: bool,
    attach_token: Option<Arc<zeroize::Zeroizing<String>>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| format!("dashboard bind failed: {err}"))?;
    let bound_addr = listener.local_addr().unwrap_or(addr);
    if esplora_enabled {
        log_info!(
            "Dashboard listening on http://{bound_addr} (Esplora API enabled at /esplora/...)"
        );
    } else {
        log_info!("Dashboard listening on http://{bound_addr} (Esplora API disabled; pass --esplora to enable)");
    }
    serve_dashboard_with_listener(
        listener,
        chainstate,
        store,
        metrics,
        header_metrics,
        validation_metrics,
        connect_metrics,
        mempool,
        mempool_metrics,
        net_totals,
        peer_registry,
        network,
        backend,
        start_time,
        esplora_ctx,
        esplora_enabled,
        attach_token,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_dashboard_with_listener<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    chainstate: Arc<ChainState<S>>,
    store: Arc<Store>,
    metrics: Arc<SyncMetrics>,
    header_metrics: Arc<HeaderMetrics>,
    validation_metrics: Arc<ValidationMetrics>,
    connect_metrics: Arc<ConnectMetrics>,
    mempool: Arc<Mutex<Mempool>>,
    mempool_metrics: Arc<MempoolMetrics>,
    net_totals: Arc<NetTotals>,
    peer_registry: Arc<PeerRegistry>,
    network: Network,
    backend: Backend,
    start_time: Instant,
    esplora_ctx: Arc<ElectrumContext<S>>,
    esplora_enabled: bool,
    attach_token: Option<Arc<zeroize::Zeroizing<String>>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let bound_addr = listener
        .local_addr()
        .map_err(|err| format!("dashboard local_addr failed: {err}"))?;
    let conn_limit = Arc::new(Semaphore::new(MAX_DASHBOARD_CONNECTIONS));
    let ip_conn_tracker = Arc::new(PerIpConnTracker::new(MAX_DASHBOARD_CONNS_PER_IP));
    let ip_cost_tracker = Arc::new(PerIpCostTracker::new(
        ESPLORA_IP_COST_BUCKET_MAX,
        ESPLORA_IP_COST_REFILL_PER_SEC,
    ));
    let api_cache = Arc::new(DashboardApiCache::default());

    loop {
        let (stream, remote_addr) = tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        log_warn!("dashboard accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };
        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let client_ip = canonical_ip(remote_addr.ip());
        let Some(ip_permit) = PerIpConnPermit::try_acquire(Arc::clone(&ip_conn_tracker), client_ip)
        else {
            drop(permit);
            drop(stream);
            continue;
        };
        let chainstate = Arc::clone(&chainstate);
        let store = Arc::clone(&store);
        let metrics = Arc::clone(&metrics);
        let header_metrics = Arc::clone(&header_metrics);
        let validation_metrics = Arc::clone(&validation_metrics);
        let connect_metrics = Arc::clone(&connect_metrics);
        let mempool = Arc::clone(&mempool);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let net_totals = Arc::clone(&net_totals);
        let peer_registry = Arc::clone(&peer_registry);
        let esplora_ctx = Arc::clone(&esplora_ctx);
        let attach_token = attach_token.as_ref().map(Arc::clone);
        let ip_cost_tracker = Arc::clone(&ip_cost_tracker);
        let api_cache = Arc::clone(&api_cache);
        tokio::spawn(async move {
            let _permit = permit;
            let _ip_permit = ip_permit;
            if let Err(err) = handle_connection(
                stream,
                client_ip,
                bound_addr,
                chainstate,
                store,
                metrics,
                header_metrics,
                validation_metrics,
                connect_metrics,
                mempool,
                mempool_metrics,
                net_totals,
                peer_registry,
                network,
                backend,
                start_time,
                esplora_ctx,
                esplora_enabled,
                attach_token,
                ip_cost_tracker,
                api_cache,
            )
            .await
            {
                log_debug!("dashboard error: {err}");
            }
        });
    }
    Ok(())
}

pub(crate) fn validate_dashboard_host_header(
    host_header: Option<&str>,
    bound_addr: SocketAddr,
) -> Result<(), (&'static str, &'static str)> {
    let Some(host) = host_header else {
        return Err(("400 Bad Request", "missing host header"));
    };
    if !is_allowed_dashboard_host(host, bound_addr) {
        return Err(("403 Forbidden", "forbidden host"));
    }
    Ok(())
}

fn is_allowed_dashboard_host(host_header: &str, bound_addr: SocketAddr) -> bool {
    let raw = host_header.trim();
    if raw.is_empty() {
        return false;
    }
    // Strip optional :port (handling IPv6 bracketed hosts like [::1]:8080).
    let host_only = if let Some(rest) = raw.strip_prefix('[') {
        match rest.split_once(']') {
            Some((v6, _)) => v6,
            None => return false,
        }
    } else {
        raw.split(':').next().unwrap_or(raw)
    };
    let lower = host_only.to_ascii_lowercase();
    if lower == "localhost" || lower == "127.0.0.1" || lower == "::1" {
        return true;
    }
    if !bound_addr.ip().is_unspecified()
        && lower == bound_addr.ip().to_string().to_ascii_lowercase()
    {
        return true;
    }
    // When explicitly bound to 0.0.0.0 / ::, permit numeric IP literals (still blocking arbitrary
    // external DNS-rebinding hostnames unless the operator accesses via IP or localhost).
    if bound_addr.ip().is_unspecified() && host_only.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    false
}

fn dashboard_route_cost(method: &str, path: &str, esplora_enabled: bool) -> f64 {
    if esplora_enabled {
        if path == "/esplora" {
            return esplora_route_cost(method, "/");
        }
        if let Some(sub) = path.strip_prefix("/esplora") {
            return esplora_route_cost(method, sub);
        }
    }
    match path {
        "/api/search" => 5.0,
        "/api/blocks/recent" | "/api/pon/status" | "/api/mempool/histogram" => 2.0,
        "/healthz" | "/" | "/index.html" => 0.5,
        _ => 1.0,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection<S: KeyValueStore + Send + Sync + 'static>(
    mut stream: tokio::net::TcpStream,
    client_ip: IpAddr,
    bound_addr: SocketAddr,
    chainstate: Arc<ChainState<S>>,
    store: Arc<Store>,
    metrics: Arc<SyncMetrics>,
    header_metrics: Arc<HeaderMetrics>,
    validation_metrics: Arc<ValidationMetrics>,
    connect_metrics: Arc<ConnectMetrics>,
    mempool: Arc<Mutex<Mempool>>,
    mempool_metrics: Arc<MempoolMetrics>,
    net_totals: Arc<NetTotals>,
    peer_registry: Arc<PeerRegistry>,
    network: Network,
    backend: Backend,
    start_time: Instant,
    esplora_ctx: Arc<ElectrumContext<S>>,
    esplora_enabled: bool,
    attach_token: Option<Arc<zeroize::Zeroizing<String>>>,
    ip_cost_tracker: Arc<PerIpCostTracker>,
    api_cache: Arc<DashboardApiCache>,
) -> Result<(), String> {
    let max_body_bytes = if esplora_enabled {
        MAX_ESPLORA_TX_BODY_BYTES
    } else {
        MAX_REQUEST_BYTES
    };
    let parsed = match read_http_request_bounded(
        &mut stream,
        MAX_REQUEST_BYTES,
        max_body_bytes,
        DASHBOARD_IO_TIMEOUT,
    )
    .await?
    {
        HttpReadOutcome::Empty => return Ok(()),
        HttpReadOutcome::Error(resp) => {
            let response = build_response(resp.status, resp.content_type, &resp.body);
            let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response)).await;
            return Ok(());
        }
        HttpReadOutcome::Request(req) => req,
    };

    if let Err((status, message)) =
        validate_dashboard_host_header(parsed.host.as_deref(), bound_addr)
    {
        let response = build_response(status, "text/plain; charset=utf-8", message);
        let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response)).await;
        return Ok(());
    }
    let method = parsed.method.as_str();
    let path = parsed.path.as_str();
    let query = parsed.query.clone();

    // Always allow local loopback /healthz probes (e.g. Docker HEALTHCHECK and local TUI attach)
    // without being starved by remote dashboard/Esplora traffic exhausting the shared global budget.
    let exempt_loopback_healthz =
        client_ip.is_loopback() && method.eq_ignore_ascii_case("GET") && path == "/healthz";
    let route_cost = dashboard_route_cost(method, path, esplora_enabled);
    if !exempt_loopback_healthz
        && !ip_cost_tracker.try_consume_at(client_ip, route_cost, Instant::now())
    {
        let response = build_response(
            "429 Too Many Requests",
            "text/plain; charset=utf-8",
            "rate limit exceeded",
        );
        let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response)).await;
        let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.shutdown()).await;
        return Ok(());
    }

    if esplora_enabled {
        let esplora_sub_path = if path == "/esplora" {
            Some("/")
        } else {
            path.strip_prefix("/esplora/")
        };
        if let Some(sub_path) = esplora_sub_path {
            if parsed.method.eq_ignore_ascii_case("POST") {
                if let Err((status, message)) = validate_esplora_post_csrf(
                    parsed.origin.as_deref(),
                    parsed.sec_fetch_site.as_deref(),
                    parsed.host.as_deref(),
                    bound_addr,
                ) {
                    let response = build_response(status, "text/plain; charset=utf-8", message);
                    let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response))
                        .await;
                    let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.shutdown()).await;
                    return Ok(());
                }
            }
            let method_owned = parsed.method.clone();
            let sub_path_owned = if sub_path.starts_with('/') {
                sub_path.to_string()
            } else {
                format!("/{sub_path}")
            };
            let req_body = parsed.body;
            let (resp, block_reads) = tokio::task::spawn_blocking(move || {
                handle_esplora_route_with_work(
                    &method_owned,
                    &sub_path_owned,
                    &req_body,
                    esplora_ctx.as_ref(),
                )
            })
            .await
            .unwrap_or_else(|err| {
                (
                    crate::electrum::EsploraResponse {
                        status: "500 Internal Server Error",
                        content_type: "text/plain; charset=utf-8",
                        body: format!("esplora task error: {err}"),
                    },
                    0,
                )
            });
            if block_reads > 0 {
                ip_cost_tracker.debit_at(client_ip, (block_reads as f64) * 2.0, Instant::now());
            }
            let response = build_response(resp.status, resp.content_type, &resp.body);
            tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response))
                .await
                .map_err(|_| "dashboard write timed out".to_string())?
                .map_err(|err| err.to_string())?;
            let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.shutdown()).await;
            return Ok(());
        }
    }

    let is_html = matches!((method, path), ("GET", "/") | ("GET", "/index.html"));
    let (status, content_type, body) = match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => (
            "200 OK",
            "text/html; charset=utf-8",
            explorer_ui::render_explorer_html(),
        ),
        ("GET", "/api/blocks/recent") => {
            match explorer_ui::parse_recent_blocks_limit(query.as_deref()) {
                Err(err) => (
                    "400 Bad Request",
                    "application/json",
                    serde_json::json!({ "error": err }).to_string(),
                ),
                Ok(limit) => {
                    let cs = Arc::clone(&chainstate);
                    let params = Arc::clone(&esplora_ctx.chain_params);
                    match tokio::task::spawn_blocking(move || {
                        explorer_ui::build_recent_blocks(cs.as_ref(), params.as_ref(), limit)
                    })
                    .await
                    {
                        Ok(Ok(blocks)) => match serde_json::to_string(&blocks) {
                            Ok(body) => ("200 OK", "application/json", body),
                            Err(err) => (
                                "500 Internal Server Error",
                                "application/json",
                                serde_json::json!({ "error": format!("encode error: {err}") })
                                    .to_string(),
                            ),
                        },
                        Ok(Err(err)) => (
                            "500 Internal Server Error",
                            "application/json",
                            serde_json::json!({ "error": err }).to_string(),
                        ),
                        Err(err) => (
                            "500 Internal Server Error",
                            "application/json",
                            serde_json::json!({ "error": format!("blocks task error: {err}") })
                                .to_string(),
                        ),
                    }
                }
            }
        }
        ("GET", "/api/pon/status") => {
            if let Some(cached) = api_cache.get_pon_status() {
                ("200 OK", "application/json", cached)
            } else {
                let cs = Arc::clone(&chainstate);
                let params = Arc::clone(&esplora_ctx.chain_params);
                match tokio::task::spawn_blocking(move || {
                    explorer_ui::build_pon_status_now(cs.as_ref(), params.as_ref())
                })
                .await
                {
                    Ok(Ok(status_view)) => match serde_json::to_string(&status_view) {
                        Ok(body) => {
                            api_cache.put_pon_status(body.clone());
                            ("200 OK", "application/json", body)
                        }
                        Err(err) => (
                            "500 Internal Server Error",
                            "application/json",
                            serde_json::json!({ "error": format!("encode error: {err}") })
                                .to_string(),
                        ),
                    },
                    Ok(Err(err)) => (
                        "500 Internal Server Error",
                        "application/json",
                        serde_json::json!({ "error": err }).to_string(),
                    ),
                    Err(err) => (
                        "500 Internal Server Error",
                        "application/json",
                        serde_json::json!({ "error": format!("pon status task error: {err}") })
                            .to_string(),
                    ),
                }
            }
        }
        ("GET", "/api/mempool/histogram") => {
            if let Some(cached) = api_cache.get_mempool_histogram() {
                ("200 OK", "application/json", cached)
            } else {
                let mp = Arc::clone(&mempool);
                match tokio::task::spawn_blocking(move || match mp.lock() {
                    Err(_) => Err("mempool lock poisoned".to_string()),
                    Ok(guard) => {
                        let hist = explorer_ui::build_mempool_histogram(&guard);
                        serde_json::to_string(&hist)
                            .map_err(|err| format!("mempool histogram error: {err}"))
                    }
                })
                .await
                {
                    Ok(Ok(body)) => {
                        api_cache.put_mempool_histogram(body.clone());
                        ("200 OK", "application/json", body)
                    }
                    Ok(Err(err)) => (
                        "500 Internal Server Error",
                        "application/json",
                        serde_json::json!({ "error": err }).to_string(),
                    ),
                    Err(err) => (
                        "500 Internal Server Error",
                        "application/json",
                        serde_json::json!({ "error": format!("mempool histogram task error: {err}") })
                            .to_string(),
                    ),
                }
            }
        }
        ("GET", "/api/search") => {
            let cs = Arc::clone(&chainstate);
            let mp = Arc::clone(&mempool);
            let params = Arc::clone(&esplora_ctx.chain_params);
            match tokio::task::spawn_blocking(move || {
                explorer_ui::handle_search_query(
                    cs.as_ref(),
                    mp.as_ref(),
                    params.as_ref(),
                    query.as_deref(),
                )
            })
            .await
            {
                Ok((status, body)) => (status, "application/json", body),
                Err(err) => (
                    "500 Internal Server Error",
                    "application/json",
                    serde_json::json!({ "error": format!("search task error: {err}") }).to_string(),
                ),
            }
        }
        ("GET", "/stats") | ("GET", "/metrics") => {
            let want_prom = path == "/metrics";
            let cs = Arc::clone(&chainstate);
            let st = Arc::clone(&store);
            let m = Arc::clone(&metrics);
            let hm = Arc::clone(&header_metrics);
            let vm = Arc::clone(&validation_metrics);
            let cm = Arc::clone(&connect_metrics);
            let mp = Arc::clone(&mempool);
            let mm = Arc::clone(&mempool_metrics);
            let res = tokio::task::spawn_blocking(move || {
                snapshot_stats(
                    &cs,
                    Some(st.as_ref()),
                    network,
                    backend,
                    start_time,
                    Some(&m),
                    Some(&hm),
                    Some(&vm),
                    Some(&cm),
                    Some(mp.as_ref()),
                    Some(mm.as_ref()),
                )
            })
            .await;
            match res {
                Ok(Ok(stats)) if want_prom => (
                    "200 OK",
                    "text/plain; version=0.0.4; charset=utf-8",
                    stats.to_prometheus(),
                ),
                Ok(Ok(mut stats)) => {
                    // Defense-in-depth: never expose the node's `.onion` hidden service address or
                    // internal SOCKS5/Tor proxy endpoint on the unauthenticated `/stats` endpoint.
                    stats.tor_active = stats.tor_active || stats.proxy.is_some();
                    stats.proxy = None;
                    stats.local_onion = None;
                    ("200 OK", "application/json", stats.to_json())
                }
                Ok(Err(err)) => (
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    format!("stats error: {err}"),
                ),
                Err(err) => (
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    format!("stats task error: {err}"),
                ),
            }
        }
        ("GET", "/nettotals") => {
            #[derive(serde::Serialize)]
            struct NetTotalsView {
                bytes_recv: u64,
                bytes_sent: u64,
                connections: usize,
            }
            let totals = net_totals.snapshot();
            match serde_json::to_string(&NetTotalsView {
                bytes_recv: totals.bytes_recv,
                bytes_sent: totals.bytes_sent,
                connections: totals.connections,
            }) {
                Ok(body) => ("200 OK", "application/json", body),
                Err(err) => (
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    format!("nettotals error: {err}"),
                ),
            }
        }
        ("GET", "/peers") => {
            if !is_sensitive_dashboard_route_authorized(
                client_ip,
                attach_token.as_deref().map(|s| s.as_str()),
                parsed.attach_token.as_deref().map(|s| s.as_str()),
            ) {
                (
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    "endpoint requires loopback access or valid dashboard token".to_string(),
                )
            } else {
                #[derive(serde::Serialize)]
                struct PeerInfoView {
                    addr: String,
                    kind: String,
                    inbound: bool,
                    version: i32,
                    start_height: i32,
                    user_agent: String,
                    bytes_recv: u64,
                    bytes_sent: u64,
                    transport_protocol_type: &'static str,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    v2_session_id: Option<String>,
                }
                let peers = peer_registry.snapshot();
                let view = peers
                    .into_iter()
                    .map(|peer| PeerInfoView {
                        addr: peer.display_addr(),
                        kind: match peer.kind {
                            PeerKind::Block => "block",
                            PeerKind::Header => "header",
                            PeerKind::Relay => "relay",
                        }
                        .to_string(),
                        inbound: peer.inbound,
                        version: peer.version,
                        start_height: peer.start_height,
                        user_agent: sanitize_terminal_text(&peer.user_agent),
                        bytes_recv: peer.bytes_recv,
                        bytes_sent: peer.bytes_sent,
                        transport_protocol_type: peer.transport_protocol.as_str(),
                        v2_session_id: peer.v2_session_id,
                    })
                    .collect::<Vec<_>>();
                match serde_json::to_string(&view) {
                    Ok(body) => ("200 OK", "application/json", body),
                    Err(err) => (
                        "500 Internal Server Error",
                        "text/plain; charset=utf-8",
                        format!("peers error: {err}"),
                    ),
                }
            }
        }
        ("GET", "/mempool") => match mempool.lock() {
            Err(_) => (
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                "mempool lock poisoned".to_string(),
            ),
            Ok(guard) => {
                #[derive(serde::Serialize)]
                struct VersionCount {
                    version: i32,
                    count: u64,
                }

                #[derive(serde::Serialize)]
                struct AgeSecs {
                    newest_secs: u64,
                    median_secs: u64,
                    oldest_secs: u64,
                }

                #[derive(serde::Serialize)]
                struct MempoolSummaryView {
                    size: u64,
                    bytes: u64,
                    fee_zero: u64,
                    fee_nonzero: u64,
                    versions: Vec<VersionCount>,
                    age_secs: AgeSecs,
                }

                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                let mut fee_zero = 0u64;
                let mut fee_nonzero = 0u64;
                let mut versions: BTreeMap<i32, u64> = BTreeMap::new();
                let mut ages: Vec<u64> = Vec::with_capacity(guard.size());

                for entry in guard.entries() {
                    if entry.fee == 0 {
                        fee_zero = fee_zero.saturating_add(1);
                    } else {
                        fee_nonzero = fee_nonzero.saturating_add(1);
                    }
                    *versions.entry(entry.tx.version).or_insert(0) += 1;
                    ages.push(now.saturating_sub(entry.time));
                }

                ages.sort_unstable();
                let newest_secs = ages.first().copied().unwrap_or(0);
                let oldest_secs = ages.last().copied().unwrap_or(0);
                let median_secs = ages.get(ages.len() / 2).copied().unwrap_or(0);
                let versions = versions
                    .into_iter()
                    .map(|(version, count)| VersionCount { version, count })
                    .collect::<Vec<_>>();

                match serde_json::to_string(&MempoolSummaryView {
                    size: guard.size() as u64,
                    bytes: guard.bytes() as u64,
                    fee_zero,
                    fee_nonzero,
                    versions,
                    age_secs: AgeSecs {
                        newest_secs,
                        median_secs,
                        oldest_secs,
                    },
                }) {
                    Ok(body) => ("200 OK", "application/json", body),
                    Err(err) => (
                        "500 Internal Server Error",
                        "text/plain; charset=utf-8",
                        format!("mempool error: {err}"),
                    ),
                }
            }
        },
        ("GET", "/logs") => {
            if !is_sensitive_dashboard_route_authorized(
                client_ip,
                attach_token.as_deref().map(|s| s.as_str()),
                parsed.attach_token.as_deref().map(|s| s.as_str()),
            ) {
                (
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    "endpoint requires loopback access or valid dashboard token".to_string(),
                )
            } else {
                #[derive(serde::Serialize)]
                struct LogEntryView {
                    ts_ms: u64,
                    level: &'static str,
                    target: &'static str,
                    file: &'static str,
                    line: u32,
                    msg: String,
                }
                let entries = fluxd_log::capture_snapshot(1000)
                    .into_iter()
                    .map(|entry| LogEntryView {
                        ts_ms: entry.ts_ms,
                        level: entry.level.as_str(),
                        target: entry.target,
                        file: entry.file,
                        line: entry.line,
                        msg: entry.msg,
                    })
                    .collect::<Vec<_>>();
                match serde_json::to_string(&entries) {
                    Ok(body) => ("200 OK", "application/json", body),
                    Err(err) => (
                        "500 Internal Server Error",
                        "text/plain; charset=utf-8",
                        format!("logs error: {err}"),
                    ),
                }
            }
        }
        ("GET", "/healthz") => ("200 OK", "text/plain; charset=utf-8", "ok".to_string()),
        _ => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found".to_string(),
        ),
    };

    let is_healthz = matches!((method, path), ("GET", "/healthz"));
    let attach_verified = is_healthz
        && attach_token.as_deref().is_some_and(|expected| {
            !expected.is_empty()
                && parsed
                    .attach_token
                    .as_deref()
                    .is_some_and(|supplied| ct_eq(expected.as_bytes(), supplied.as_bytes()))
        });
    let response = if is_html {
        build_response_with_headers(
            status,
            content_type,
            &body,
            &[
                ("Content-Security-Policy", explorer_ui::EXPLORER_CSP_HEADER),
                ("Referrer-Policy", "no-referrer"),
            ],
        )
    } else if is_healthz && attach_verified {
        build_response_with_headers(
            status,
            content_type,
            &body,
            &[DASHBOARD_SERVICE_HEADER, DASHBOARD_ATTACH_VERIFIED_HEADER],
        )
    } else if is_healthz {
        build_response_with_headers(status, content_type, &body, &[DASHBOARD_SERVICE_HEADER])
    } else {
        build_response(status, content_type, &body)
    };
    tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.write_all(&response))
        .await
        .map_err(|_| "dashboard write timed out".to_string())?
        .map_err(|err| err.to_string())?;
    let _ = tokio::time::timeout(DASHBOARD_IO_TIMEOUT, stream.shutdown()).await;
    Ok(())
}

fn build_response(status: &str, content_type: &str, body: &str) -> Vec<u8> {
    build_response_with_headers(status, content_type, body, &[])
}

fn build_response_with_headers(
    status: &str,
    content_type: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
) -> Vec<u8> {
    let mut response = String::new();
    response.push_str("HTTP/1.1 ");
    response.push_str(status);
    response.push_str("\r\nContent-Type: ");
    response.push_str(content_type);
    response.push_str(
        "\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY",
    );
    for (name, value) in extra_headers {
        response.push_str("\r\n");
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
    }
    response.push_str("\r\nConnection: close\r\nContent-Length: ");
    response.push_str(&body.len().to_string());
    response.push_str("\r\n\r\n");
    let mut bytes = response.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_host_header_blocks_dns_rebinding() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(is_allowed_dashboard_host("127.0.0.1:8080", loopback));
        assert!(is_allowed_dashboard_host("localhost:8080", loopback));
        assert!(is_allowed_dashboard_host("[::1]:8080", loopback));
        assert!(!is_allowed_dashboard_host("evil.example:8080", loopback));
        assert!(!is_allowed_dashboard_host("", loopback));
        assert_eq!(
            validate_dashboard_host_header(None, loopback),
            Err(("400 Bad Request", "missing host header"))
        );
        assert_eq!(
            validate_dashboard_host_header(Some("evil.example:8080"), loopback),
            Err(("403 Forbidden", "forbidden host"))
        );
        assert_eq!(
            validate_dashboard_host_header(Some("127.0.0.1:8080"), loopback),
            Ok(())
        );
        let html = explorer_ui::render_explorer_html();
        assert!(!html.contains("fonts.googleapis.com"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
    }

    async fn http_get(addr: SocketAddr, host: &str, path: &str) -> (String, String) {
        use tokio::io::AsyncReadExt;

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        (headers.to_string(), body.to_string())
    }

    #[tokio::test]
    async fn dashboard_serves_explorer_ui_and_api_endpoints_end_to_end() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_chainstate::validation::ValidationFlags;
        use fluxd_consensus::params::chain_params;
        use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus, KeyId};
        use fluxd_primitives::address::script_pubkey_to_address;
        use fluxd_primitives::encoding::{Encodable, Encoder};
        use fluxd_primitives::outpoint::OutPoint;
        use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::{Column, KeyValueStore, WriteBatch};

        let dir =
            std::env::temp_dir().join(format!("fluxd-dash-explorer-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blocks_dir = dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).unwrap();

        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024).unwrap();
        let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1000,
            ChainStateOptions::full(),
        ));
        let params = Arc::new(chain_params(Network::Regtest));
        let flags = ValidationFlags::default();
        let genesis = crate::build_genesis_block(params.as_ref()).unwrap();
        let genesis_hash_hex = crate::stats::hash256_to_hex(&genesis.header.hash());
        let genesis_coinbase_txid_hex =
            crate::stats::hash256_to_hex(&genesis.transactions[0].txid().unwrap());
        let genesis_bytes = genesis.consensus_encode().unwrap();

        let mut hb = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hb,
                false,
            )
            .unwrap();
        chainstate.commit_batch(hb).unwrap();
        let batch = chainstate
            .connect_block(
                &genesis,
                0,
                params.as_ref(),
                &flags,
                true,
                None,
                None,
                Some(genesis_bytes.as_slice()),
                None,
            )
            .unwrap();
        chainstate.commit_batch(batch).unwrap();

        // Populate deterministic FluxNode records (2 Cumulus, 1 Nimbus, 1 Stratus, 1 DOS, 1 Started)
        let mut fn_batch = WriteBatch::new();
        let sample_nodes = [
            (1u8, 1u8, FluxnodeStatus::Confirmed),
            (2u8, 1u8, FluxnodeStatus::Confirmed),
            (3u8, 2u8, FluxnodeStatus::Confirmed),
            (4u8, 3u8, FluxnodeStatus::Confirmed),
            (5u8, 2u8, FluxnodeStatus::DosProtection),
            (6u8, 1u8, FluxnodeStatus::Started),
        ];
        for (id, tier, status) in sample_nodes {
            let collateral = OutPoint {
                hash: [id; 32],
                index: 0,
            };
            let rec = FluxnodeRecord {
                collateral: collateral.clone(),
                status,
                tier,
                start_height: 0,
                confirmed_height: u32::from(status == FluxnodeStatus::Confirmed),
                last_confirmed_height: u32::from(status == FluxnodeStatus::Confirmed),
                last_paid_height: 0,
                collateral_value: 0,
                operator_pubkey: KeyId([id; 32]),
                collateral_pubkey: None,
                p2sh_script: None,
                delegates: None,
                ip: "127.0.0.1:16125".to_string(),
                ip_raw: None,
            };
            let mut enc = Encoder::new();
            collateral.consensus_encode(&mut enc);
            fn_batch.put(Column::Fluxnode, enc.into_inner(), rec.encode());
        }
        store.write_batch(&fn_batch).unwrap();

        // Insert 3 mempool transactions with distinct fee rates (0 sat/vB, ~2 sat/vB, ~15 sat/vB)
        let mempool = Arc::new(Mutex::new(Mempool::new(4 * 1024 * 1024)));
        let mut p2pkh = vec![0x76, 0xa9, 0x14];
        p2pkh.extend_from_slice(&[0x42u8; 20]);
        p2pkh.extend_from_slice(&[0x88, 0xac]);
        let regtest_addr = script_pubkey_to_address(&p2pkh, Network::Regtest).unwrap();

        let mut inserted_mempool_txid = String::new();
        for (idx, fee_multiplier) in [(1u8, 0i64), (2u8, 2i64), (3u8, 15i64)] {
            let tx = Transaction {
                f_overwintered: false,
                version: 1,
                version_group_id: 0,
                vin: vec![TxIn {
                    prevout: OutPoint {
                        hash: [idx + 0x50; 32],
                        index: 0,
                    },
                    script_sig: vec![0x51],
                    sequence: 0xffff_ffff,
                }],
                vout: vec![TxOut {
                    value: 50_000_000,
                    script_pubkey: p2pkh.clone(),
                }],
                lock_time: 0,
                expiry_height: 0,
                value_balance: 0,
                shielded_spends: Vec::new(),
                shielded_outputs: Vec::new(),
                join_splits: Vec::new(),
                join_split_pub_key: [0u8; 32],
                join_split_sig: [0u8; 64],
                binding_sig: [0u8; 64],
                fluxnode: None,
            };
            let raw = tx.consensus_encode().unwrap();
            let txid = tx.txid().unwrap();
            let fee = fee_multiplier * (raw.len() as i64);
            if idx == 3 {
                inserted_mempool_txid = crate::stats::hash256_to_hex(&txid);
            }
            let entry = crate::mempool::MempoolEntry {
                txid,
                tx,
                raw,
                time: 1_700_000_000 + u64::from(idx),
                height: 0,
                fee,
                value_in: 50_000_000 + fee,
                modified_size: 100,
                priority: 0.0,
                was_clear_at_entry: true,
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints: vec![OutPoint {
                    hash: [idx + 0x50; 32],
                    index: 0,
                }],
                parents: Vec::new(),
                sigops: 1,
            };
            mempool.lock().unwrap().insert(entry).unwrap();
        }

        let mempool_policy = Arc::new(crate::mempool::MempoolPolicy::standard(100, false));
        let mempool_metrics = Arc::new(MempoolMetrics::default());
        let fee_estimator = Arc::new(Mutex::new(crate::fee_estimator::FeeEstimator::new(100)));
        let (tx_announce, _) = tokio::sync::broadcast::channel(16);
        let (block_announce, _) = tokio::sync::broadcast::channel(16);
        let esplora_ctx = Arc::new(ElectrumContext {
            chainstate: Arc::clone(&chainstate),
            mempool: Arc::clone(&mempool),
            mempool_policy,
            mempool_metrics: Arc::clone(&mempool_metrics),
            fee_estimator,
            mempool_flags: flags,
            chain_params: Arc::clone(&params),
            tx_announce,
            block_announce,
            header_cp_cache: Arc::new(crate::electrum::HeaderCheckpointCache::default()),
            touched_cache: Arc::new(crate::electrum::TouchedScripthashCache::default()),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let srv = tokio::spawn(serve_dashboard_with_listener(
            listener,
            Arc::clone(&chainstate),
            Arc::new(Store::memory()),
            Arc::new(SyncMetrics::default()),
            Arc::new(HeaderMetrics::default()),
            Arc::new(ValidationMetrics::default()),
            Arc::new(ConnectMetrics::default()),
            Arc::clone(&mempool),
            Arc::clone(&mempool_metrics),
            Arc::new(NetTotals::default()),
            Arc::new(PeerRegistry::default()),
            Network::Regtest,
            Backend::Memory,
            Instant::now(),
            Arc::clone(&esplora_ctx),
            false,
            None,
            shutdown_rx,
        ));

        // 1. GET / serves self-contained HTML with strict CSP and security headers
        let (hdrs, html) = http_get(addr, &host, "/").await;
        assert!(hdrs.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(hdrs.contains("Content-Type: text/html; charset=utf-8"));
        assert!(hdrs.contains(&format!(
            "Content-Security-Policy: {}",
            explorer_ui::EXPLORER_CSP_HEADER
        )));
        assert!(hdrs.contains("X-Content-Type-Options: nosniff"));
        assert!(hdrs.contains("X-Frame-Options: DENY"));
        assert!(!html.contains("http://"));
        assert!(!html.contains("https://"));
        assert!(!html.contains("innerHTML"));

        // 2. GET /api/blocks/recent?limit=10
        let (hdrs, body) = http_get(addr, &host, "/api/blocks/recent?limit=10").await;
        assert!(hdrs.starts_with("HTTP/1.1 200 OK\r\n"));
        let recent: Vec<explorer_ui::RecentBlockView> = serde_json::from_str(&body).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].height, 0);
        assert_eq!(recent[0].hash, genesis_hash_hex);
        assert_eq!(recent[0].tx_count, 1);
        assert!(recent[0].size_bytes > 0);
        assert!(!recent[0].is_pon);

        let (bad_lim_hdrs, _) = http_get(addr, &host, "/api/blocks/recent?limit=nope").await;
        assert!(bad_lim_hdrs.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // 3. GET /api/pon/status
        let (hdrs, body) = http_get(addr, &host, "/api/pon/status").await;
        assert!(hdrs.starts_with("HTTP/1.1 200 OK\r\n"));
        let pon: explorer_ui::PonStatusView = serde_json::from_str(&body).unwrap();
        assert_eq!(pon.network, "Regtest");
        assert_eq!(pon.tip_height, 0);
        assert_eq!(pon.tip_hash.as_deref(), Some(genesis_hash_hex.as_str()));
        assert!(!pon.pon_active);
        assert_eq!(pon.slot_duration_secs, 120);
        assert_eq!(
            pon.seconds_into_slot + pon.seconds_until_next_slot,
            pon.slot_duration_secs as u64
        );
        assert_eq!(pon.cumulus_count, 2);
        assert_eq!(pon.nimbus_count, 1);
        assert_eq!(pon.stratus_count, 1);
        assert_eq!(pon.total_confirmed, 4);
        assert_eq!(pon.dos_count, 1);
        assert_eq!(pon.started_count, 1);
        assert_eq!(pon.total_collateral_flux, 2 * 1_000 + 12_500 + 40_000);

        // 4. GET /api/mempool/histogram
        let (hdrs, body) = http_get(addr, &host, "/api/mempool/histogram").await;
        assert!(hdrs.starts_with("HTTP/1.1 200 OK\r\n"));
        let hist: explorer_ui::MempoolHistogramView = serde_json::from_str(&body).unwrap();
        assert_eq!(hist.tx_count, 3);
        assert!(hist.total_bytes > 0);
        assert!(hist.total_fee_zat > 0);
        assert_eq!(hist.min_fee_rate, 0.0);
        assert_eq!(hist.max_fee_rate, 15.0);
        assert_eq!(hist.recent_txs.len(), 3);
        assert_eq!(hist.buckets[0].tx_count, 1); // 0 sat/vB
        assert_eq!(hist.buckets[2].tx_count, 1); // 2 sat/vB -> [2, 5)
        assert_eq!(hist.buckets[4].tx_count, 1); // 15 sat/vB -> [10, 25)

        // 5. GET /api/search?q=... across height, block hash, mempool tx, confirmed tx, address, errors
        let (h_h, b_h) = http_get(addr, &host, "/api/search?q=0").await;
        assert!(h_h.starts_with("HTTP/1.1 200 OK\r\n"));
        let v_h: serde_json::Value = serde_json::from_str(&b_h).unwrap();
        assert_eq!(v_h["type"], "block");
        assert_eq!(v_h["height"], 0);
        assert_eq!(v_h["hash"], genesis_hash_hex);

        let (h_bh, b_bh) =
            http_get(addr, &host, &format!("/api/search?q={genesis_hash_hex}")).await;
        assert!(h_bh.starts_with("HTTP/1.1 200 OK\r\n"));
        let v_bh: serde_json::Value = serde_json::from_str(&b_bh).unwrap();
        assert_eq!(v_bh["type"], "block");
        assert_eq!(v_bh["height"], 0);

        let (h_mp, b_mp) = http_get(
            addr,
            &host,
            &format!("/api/search?q={inserted_mempool_txid}"),
        )
        .await;
        assert!(h_mp.starts_with("HTTP/1.1 200 OK\r\n"));
        let v_mp: serde_json::Value = serde_json::from_str(&b_mp).unwrap();
        assert_eq!(v_mp["type"], "tx");
        assert_eq!(v_mp["confirmed"], false);
        assert_eq!(v_mp["txid"], inserted_mempool_txid);

        let (h_ctx, b_ctx) = http_get(
            addr,
            &host,
            &format!("/api/search?q={genesis_coinbase_txid_hex}"),
        )
        .await;
        assert!(h_ctx.starts_with("HTTP/1.1 200 OK\r\n"));
        let v_ctx: serde_json::Value = serde_json::from_str(&b_ctx).unwrap();
        assert_eq!(v_ctx["type"], "tx");
        assert_eq!(v_ctx["confirmed"], true);
        assert_eq!(v_ctx["is_coinbase"], true);

        let (h_addr, b_addr) =
            http_get(addr, &host, &format!("/api/search?q={regtest_addr}")).await;
        assert!(h_addr.starts_with("HTTP/1.1 200 OK\r\n"));
        let v_addr: serde_json::Value = serde_json::from_str(&b_addr).unwrap();
        assert_eq!(v_addr["type"], "address");
        assert_eq!(v_addr["index_required"], false);
        assert_eq!(v_addr["unconfirmed_balance_zat"], 150_000_000);

        // Missing, oversized (>128 bytes), and invalid queries -> 400 / 404
        let (h_empty, _) = http_get(addr, &host, "/api/search").await;
        assert!(h_empty.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        let oversized = "a".repeat(explorer_ui::MAX_SEARCH_QUERY_BYTES + 1);
        let (h_big, _) = http_get(addr, &host, &format!("/api/search?q={oversized}")).await;
        assert!(h_big.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        let (h_bad, _) = http_get(addr, &host, "/api/search?q=not-a-valid-query").await;
        assert!(h_bad.starts_with("HTTP/1.1 404 Not Found\r\n"));

        let (h_oob, _) = http_get(addr, &host, "/api/search?q=999999").await;
        assert!(h_oob.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // 6. Existing endpoints & DNS-rebinding Host check remain 100% intact
        for legacy in [
            "/stats", "/metrics", "/peers", "/mempool", "/logs", "/healthz",
        ] {
            let (lh, body) = http_get(addr, &host, legacy).await;
            assert!(
                lh.starts_with("HTTP/1.1 200 OK\r\n"),
                "legacy route {legacy} failed: {lh}"
            );
            if legacy == "/stats" {
                let parsed: serde_json::Value =
                    serde_json::from_str(&body).expect("/stats must return valid JSON");
                assert!(
                    parsed.get("local_onion").is_none(),
                    "unauthenticated /stats JSON must omit local_onion"
                );
            }
        }
        let (reb_hdrs, _) = http_get(addr, "evil.example:8080", "/api/pon/status").await;
        assert!(reb_hdrs.starts_with("HTTP/1.1 403 Forbidden\r\n"));

        // 7. Esplora routes return 404 Not Found by default unless opted in with --esplora
        for disabled_esplora in ["/esplora", "/esplora/blocks/tip/height", "/esplora/mempool"] {
            let (eh, _) = http_get(addr, &host, disabled_esplora).await;
            assert!(
                eh.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "esplora route {disabled_esplora} must return 404 when disabled, got: {eh}"
            );
        }
        {
            use tokio::io::AsyncReadExt;
            let mut post_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            post_stream
                .write_all(
                    format!(
                        "POST /esplora/tx HTTP/1.1\r\nHost: {host}\r\nContent-Length: 4\r\n\r\n0000"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut post_resp = String::new();
            post_stream.read_to_string(&mut post_resp).await.unwrap();
            assert!(
                post_resp.starts_with("HTTP/1.1 404 Not Found\r\n"),
                "POST /esplora/tx must return 404 when disabled, got: {post_resp}"
            );
        }

        let _ = shutdown_tx.send(true);
        srv.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_address_returns_index_required_hint_when_addressindex_disabled() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_consensus::params::chain_params;
        use fluxd_primitives::address::script_pubkey_to_address;
        use fluxd_storage::memory::MemoryStore;

        let dir =
            std::env::temp_dir().join(format!("fluxd-dash-noindex-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blocks_dir = dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).unwrap();

        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024).unwrap();
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            store,
            blocks,
            undo,
            100,
            ChainStateOptions::standard(),
        );
        let mempool = Mutex::new(Mempool::new(1024 * 1024));
        let params = chain_params(Network::Regtest);

        let mut p2pkh = vec![0x76, 0xa9, 0x14];
        p2pkh.extend_from_slice(&[0x11u8; 20]);
        p2pkh.extend_from_slice(&[0x88, 0xac]);
        let addr = script_pubkey_to_address(&p2pkh, Network::Regtest).unwrap();

        let (status, body) = explorer_ui::handle_search_query(
            &chainstate,
            &mempool,
            &params,
            Some(&format!("q={addr}")),
        );
        assert_eq!(status, "200 OK");
        let val: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(val["type"], "address");
        assert_eq!(val["index_required"], true);
        assert!(val["hint"].as_str().unwrap().contains("--addressindex"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dashboard_mounts_esplora_routes_and_post_tx_bounds() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_chainstate::validation::ValidationFlags;
        use fluxd_consensus::params::chain_params;
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::WriteBatch;
        use tokio::io::AsyncReadExt;

        let dir =
            std::env::temp_dir().join(format!("fluxd-dash-esplora-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let blocks_dir = dir.join("blocks");
        std::fs::create_dir_all(&blocks_dir).unwrap();

        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024).unwrap();
        let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            store,
            blocks,
            undo,
            1000,
            ChainStateOptions::full(),
        ));
        let params = Arc::new(chain_params(Network::Regtest));
        let flags = ValidationFlags::default();
        let genesis = crate::build_genesis_block(params.as_ref()).unwrap();
        let genesis_bytes = genesis.consensus_encode().unwrap();
        let mut hb = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hb,
                false,
            )
            .unwrap();
        chainstate.commit_batch(hb).unwrap();
        let batch = chainstate
            .connect_block(
                &genesis,
                0,
                params.as_ref(),
                &flags,
                true,
                None,
                None,
                Some(genesis_bytes.as_slice()),
                None,
            )
            .unwrap();
        chainstate.commit_batch(batch).unwrap();

        let mempool = Arc::new(Mutex::new(Mempool::new(1024 * 1024)));
        let mempool_policy = Arc::new(crate::mempool::MempoolPolicy::standard(100, false));
        let mempool_metrics = Arc::new(MempoolMetrics::default());
        let fee_estimator = Arc::new(Mutex::new(crate::fee_estimator::FeeEstimator::new(100)));
        let (tx_announce, _) = tokio::sync::broadcast::channel(16);
        let (block_announce, _) = tokio::sync::broadcast::channel(16);
        let esplora_ctx = Arc::new(ElectrumContext {
            chainstate: Arc::clone(&chainstate),
            mempool: Arc::clone(&mempool),
            mempool_policy,
            mempool_metrics: Arc::clone(&mempool_metrics),
            fee_estimator,
            mempool_flags: flags,
            chain_params: Arc::clone(&params),
            tx_announce,
            block_announce,
            header_cp_cache: Arc::new(crate::electrum::HeaderCheckpointCache::default()),
            touched_cache: Arc::new(crate::electrum::TouchedScripthashCache::default()),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store_enum = Arc::new(Store::memory());
        let sync_metrics = Arc::new(SyncMetrics::default());
        let header_metrics = Arc::new(HeaderMetrics::default());
        let validation_metrics = Arc::new(ValidationMetrics::default());
        let connect_metrics = Arc::new(ConnectMetrics::default());
        let net_totals = Arc::new(NetTotals::default());
        let peer_registry = Arc::new(PeerRegistry::default());
        let start_time = Instant::now();

        // Spawn a short-lived server loop handling 5 requests with Esplora explicitly opted in
        // and a tight per-IP cost budget so we can verify both Esplora routes and 429 throttling.
        let test_attach_token = Arc::new(zeroize::Zeroizing::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        ));
        let ip_cost_tracker = Arc::new(PerIpCostTracker::new(23.0, 0.0));
        let api_cache = Arc::new(DashboardApiCache::default());
        let srv_token = Arc::clone(&test_attach_token);
        let srv = tokio::spawn(async move {
            for _ in 0..7 {
                let (stream, remote_addr) = listener.accept().await.unwrap();
                handle_connection(
                    stream,
                    canonical_ip(remote_addr.ip()),
                    addr,
                    Arc::clone(&chainstate),
                    Arc::clone(&store_enum),
                    Arc::clone(&sync_metrics),
                    Arc::clone(&header_metrics),
                    Arc::clone(&validation_metrics),
                    Arc::clone(&connect_metrics),
                    Arc::clone(&mempool),
                    Arc::clone(&mempool_metrics),
                    Arc::clone(&net_totals),
                    Arc::clone(&peer_registry),
                    Network::Regtest,
                    Backend::Memory,
                    start_time,
                    Arc::clone(&esplora_ctx),
                    true,
                    Some(Arc::clone(&srv_token)),
                    Arc::clone(&ip_cost_tracker),
                    Arc::clone(&api_cache),
                )
                .await
                .unwrap();
            }
        });

        // 1. GET /esplora/blocks/tip/height (cost 1.0 -> remaining 21.0)
        let mut s1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s1.write_all(
            format!("GET /esplora/blocks/tip/height HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let mut r1 = String::new();
        s1.read_to_string(&mut r1).await.unwrap();
        assert!(r1.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r1.ends_with("\r\n\r\n0"));

        // 2. POST /esplora/tx with invalid hex -> 400 Bad Request (cost 10.0 -> remaining 11.0)
        let mut s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s2.write_all(
            format!("POST /esplora/tx HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 4\r\n\r\nzzzz")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r2 = String::new();
        s2.read_to_string(&mut r2).await.unwrap();
        assert!(r2.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // 3. POST /esplora/tx exceeding body limit -> 413 Payload Too Large (rejected at reader)
        let mut s3 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let big = MAX_ESPLORA_TX_BODY_BYTES + 10;
        s3.write_all(
            format!("POST /esplora/tx HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {big}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r3 = String::new();
        s3.read_to_string(&mut r3).await.unwrap();
        assert!(r3.starts_with("HTTP/1.1 413 Payload Too Large\r\n"));

        // 4. GET /healthz emits X-Fluxd-Service: fluxd-dashboard without leaking token or setting verified (cost 0.5 -> remaining 11.5)
        let mut s4 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s4.write_all(format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut r4 = String::new();
        s4.read_to_string(&mut r4).await.unwrap();
        assert!(r4.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r4.contains("X-Fluxd-Service: fluxd-dashboard"));
        assert!(!r4.contains("X-Fluxd-Attach-Verified"));
        assert!(!r4.contains(test_attach_token.as_str()));

        // 4b. GET /healthz with wrong X-Fluxd-Attach-Token must NOT verify (cost 0.5 -> remaining 11.0)
        let mut s4b = tokio::net::TcpStream::connect(addr).await.unwrap();
        s4b.write_all(
            format!(
                "GET /healthz HTTP/1.1\r\nHost: {addr}\r\n{DASHBOARD_ATTACH_TOKEN_HEADER}: wrongtoken\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut r4b = String::new();
        s4b.read_to_string(&mut r4b).await.unwrap();
        assert!(r4b.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r4b.contains("X-Fluxd-Service: fluxd-dashboard"));
        assert!(!r4b.contains("X-Fluxd-Attach-Verified"));

        // 4c. GET /healthz with matching X-Fluxd-Attach-Token emits X-Fluxd-Attach-Verified: 1 without echoing token (cost 0.5 -> remaining 10.5)
        let mut s4c = tokio::net::TcpStream::connect(addr).await.unwrap();
        s4c.write_all(
            format!(
                "GET /healthz HTTP/1.1\r\nHost: {addr}\r\n{DASHBOARD_ATTACH_TOKEN_HEADER}: {}\r\n\r\n",
                test_attach_token.as_str()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut r4c = String::new();
        s4c.read_to_string(&mut r4c).await.unwrap();
        assert!(r4c.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(r4c.contains("X-Fluxd-Service: fluxd-dashboard"));
        assert!(r4c.contains("X-Fluxd-Attach-Verified: 1"));
        assert!(!r4c.contains(test_attach_token.as_str()));

        // 5. GET /esplora/address/t1abc/txs (cost 15.0 > remaining 10.5) -> 429 Too Many Requests
        let mut s5 = tokio::net::TcpStream::connect(addr).await.unwrap();
        s5.write_all(
            format!("GET /esplora/address/t1abc/txs HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let mut r5 = String::new();
        s5.read_to_string(&mut r5).await.unwrap();
        assert!(
            r5.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "expected 429 rate limit, got: {r5}"
        );

        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dashboard_dl6_dl7_dl8_sensitive_routes_and_api_cache() {
        let loopback_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let remote_ip: IpAddr = "203.0.113.25".parse().unwrap();
        let token = Some("secret-attach-token");

        // D-L6: Loopback always authorized; remote requires matching dashboard.token header.
        assert!(is_sensitive_dashboard_route_authorized(
            loopback_ip,
            None,
            token
        ));
        assert!(!is_sensitive_dashboard_route_authorized(
            remote_ip, None, token
        ));
        assert!(!is_sensitive_dashboard_route_authorized(
            remote_ip,
            Some("wrong-token"),
            token
        ));
        assert!(!is_sensitive_dashboard_route_authorized(
            remote_ip,
            Some("secret-attach-token"),
            None
        ));
        assert!(is_sensitive_dashboard_route_authorized(
            remote_ip,
            Some("secret-attach-token"),
            token
        ));

        // D-L7 & D-L8: DashboardApiCache caches histogram (~1s) and PoN status (~2s) briefly.
        let cache = DashboardApiCache::default();
        assert!(cache.get_mempool_histogram().is_none());
        cache.put_mempool_histogram("{\"ok\":1}".to_string());
        assert_eq!(cache.get_mempool_histogram().as_deref(), Some("{\"ok\":1}"));

        assert!(cache.get_pon_status().is_none());
        cache.put_pon_status("{\"pon\":true}".to_string());
        assert_eq!(cache.get_pon_status().as_deref(), Some("{\"pon\":true}"));
    }
}
