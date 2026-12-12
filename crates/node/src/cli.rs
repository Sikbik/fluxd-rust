//! Everyday user-friendly CLI subcommands and built-in pure-Rust JSON-RPC client.
//!
//! Designed so non-technical users can manage a Flux node with single-word commands
//! (`fluxd-rust start`, `fluxd-rust lite`, `fluxd-rust status`, `fluxd-rust stop`,
//! `fluxd-rust doctor`, `fluxd-rust setup`) while preserving full power-user RPC and flag control.

mod fusion_claim;
mod vault_status;

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fluxd_consensus::params::Network;
use fluxd_shielded::default_params_dir;
use serde_json::{json, Value};
use zeroize::Zeroize;

use crate::airgap_qr::{
    crc32_ieee, encode_fxqr_frames, extract_fxqr_frames_from_text,
    finalize_airgap_envelope_with_height, format_inspection_summary, inspect_envelope_with_options,
    reassemble_fxqr_envelope, render_fxqr_terminal_styled, sign_airgap_envelope_with_height,
    SigningMaterial, ZeroizingPreimage, ZeroizingSecretKey, DEFAULT_FXQR_CHUNK_BYTES,
    MAX_FXQR_CHUNK_BYTES, MAX_FXQR_PAYLOAD_BYTES, MIN_FXQR_CHUNK_BYTES,
};

use crate::rpc::STANDARD_RPC_COOKIE_FILE;
use crate::RPC_COOKIE_FILE;
use crate::{
    default_rpc_addr, detect_host_ram_mb, load_flux_conf, resolve_default_data_dir, NodeMode,
    RunProfile, DATA_DIR_LOCK_FILE_NAME,
};

pub const LOG_FILE_NAME: &str = "fluxd.log";
const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Longer RPC read timeout for outbound Fusion API calls (multi-address checks and 2-step claims over Tor).
const RPC_FUSION_IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RPC_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ClientOpts {
    pub network: Network,
    pub network_set: bool,
    pub data_dir: PathBuf,
    pub data_dir_set: bool,
    pub conf_path: Option<PathBuf>,
    pub rpc_addr: Option<SocketAddr>,
    pub rpc_user: Option<String>,
    pub rpc_pass: Option<String>,
    pub allow_plaintext_rpc: bool,
    pub json: bool,
    pub watch: bool,
}

impl Default for ClientOpts {
    fn default() -> Self {
        Self {
            network: Network::Mainnet,
            network_set: false,
            data_dir: resolve_default_data_dir(),
            data_dir_set: false,
            conf_path: None,
            rpc_addr: None,
            rpc_user: None,
            rpc_pass: None,
            allow_plaintext_rpc: false,
            json: false,
            watch: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SimpleCommand {
    Status {
        opts: ClientOpts,
    },
    Stop {
        opts: ClientOpts,
    },
    Peers {
        opts: ClientOpts,
    },
    Balance {
        opts: ClientOpts,
    },
    Fluxnodes {
        opts: ClientOpts,
    },
    Rpc {
        opts: ClientOpts,
        method: String,
        params: Vec<String>,
    },
    Doctor {
        data_dir: PathBuf,
        conf_path: Option<PathBuf>,
        params_dir: PathBuf,
        network: Network,
    },
    Setup {
        data_dir: PathBuf,
        conf_path: Option<PathBuf>,
        network: Network,
        node_mode: NodeMode,
        profile: Option<RunProfile>,
        force: bool,
    },
    Logs {
        data_dir: PathBuf,
        lines: usize,
        follow: bool,
    },
    Completions {
        shell: String,
    },
    InstallService {
        data_dir: PathBuf,
        lite: bool,
        system: bool,
        output: Option<PathBuf>,
        dry_run: bool,
    },
    Ssp {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Pq {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Wallet {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Nodes {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Fusion {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Tx {
        opts: ClientOpts,
        subcommand: String,
        args: Vec<String>,
    },
    Cold(ColdCommand),
    BackgroundStart {
        data_dir: PathBuf,
        forward_args: Vec<String>,
    },
}

/// Strictly offline air-gapped cold signer commands.
/// Never touches network sockets, DNS, RPC cookies, config files, or node databases.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ColdCommand {
    Help,
    Inspect {
        frame_sources: Vec<String>,
        network: Option<Network>,
        target_height: Option<i32>,
        key_stdin: bool,
        key_file: Option<PathBuf>,
        json: bool,
    },
    Sign {
        frame_sources: Vec<String>,
        network: Network,
        target_height: Option<i32>,
        confirm_digest: Option<String>,
        key_stdin: bool,
        key_file: Option<PathBuf>,
        pq_preimage_stdin: bool,
        pq_preimage_file: Option<PathBuf>,
        render_qr: bool,
        out_path: Option<PathBuf>,
        max_chunk_bytes: usize,
        json: bool,
    },
    Finalize {
        frame_sources: Vec<String>,
        network: Option<Network>,
        target_height: Option<i32>,
        out_path: Option<PathBuf>,
        json: bool,
    },
}

fn use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn paint(code: &str, text: &str) -> String {
    if use_color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn bold(text: &str) -> String {
    paint("1", text)
}

fn dim(text: &str) -> String {
    paint("2", text)
}

fn green(text: &str) -> String {
    paint("32", text)
}

fn yellow(text: &str) -> String {
    paint("33", text)
}

fn red(text: &str) -> String {
    paint("31", text)
}

fn cyan(text: &str) -> String {
    paint("36", text)
}

pub fn short_usage() -> String {
    let title = bold("fluxd-rust");
    let hdr = |s: &str| bold(&cyan(s));
    let cmd = |s: &str| green(s);
    let col = |s: &str| green(&format!("{s:<24}"));
    [
        format!(
            "{title} {} — High-performance pure-Rust Flux node",
            env!("CARGO_PKG_VERSION")
        ),
        String::new(),
        hdr("QUICK START"),
        format!(
            "  {}  Launch interactive TUI (starts node or attaches if running)",
            col("fluxd-rust")
        ),
        format!(
            "  {}  Start your Flux node (interactive TUI dashboard)",
            col("fluxd-rust start")
        ),
        format!(
            "  {}  Start in the background (daemon mode)",
            col("fluxd-rust start -d")
        ),
        format!(
            "  {}  Start lightweight pruned node (low disk & RAM)",
            col("fluxd-rust lite")
        ),
        format!(
            "  {}  Check sync progress, peers, and FluxNodes",
            col("fluxd-rust status")
        ),
        format!(
            "  {}  Gracefully stop a running node",
            col("fluxd-rust stop")
        ),
        String::new(),
        hdr("EVERYDAY COMMANDS"),
        format!(
            "  {}  Start the node (use -d for background, --headless for logs)",
            col("start")
        ),
        format!(
            "  {}  Start in lightweight pruned mode (--lite + low-ram)",
            col("lite")
        ),
        format!(
            "  {}  Open the live terminal dashboard (or --attach <url>)",
            col("tui")
        ),
        format!(
            "  {}  Show live node status (add --watch or --json)",
            col("status")
        ),
        format!("  {}  Gracefully shut down the running node", col("stop")),
        format!("  {}  Show connected P2P peers", col("peers")),
        format!("  {}  Show wallet balance summary", col("balance")),
        format!(
            "  {}  2-of-2 mobile multisig (SSP-compatible: init | pair | send | relay | status)",
            col("ssp [subcmd]")
        ),
        format!(
            "  {}  Hash Vaults (new | multisig | list | balance | seed | recover)",
            col("pq [subcmd]")
        ),
        format!(
            "  {}  Dry-run a raw transaction through the consensus VM (--offline | --json)",
            col("tx simulate <hex|@file>")
        ),
        format!(
            "  {}  Air-gapped offline cold signer (inspect | sign | finalize)",
            col("cold [subcmd]")
        ),
        format!(
            "  {}  Show FluxNode tier counts (Cumulus / Nimbus / Stratus)",
            col("fluxnodes")
        ),
        format!(
            "  {}  Manage wallet FluxNodes (list | setup | info | start | start-all | delegates)",
            col("nodes [subcmd]")
        ),
        format!(
            "  {}  Check & claim Fusion Parallel Asset rewards (check | claim | history)",
            col("fusion [subcmd]")
        ),
        format!(
            "  {}  View node logs (add -f to follow, -n <lines>)",
            col("logs")
        ),
        format!(
            "  {}  Create a recommended flux.conf for this machine",
            col("setup")
        ),
        format!(
            "  {}  Check RAM, disk, config, cookie, and shielded params",
            col("doctor")
        ),
        String::new(),
        hdr("ADVANCED & MAINTENANCE"),
        format!(
            "  {}  Call any JSON-RPC method (auto-reads rpc.cookie)",
            col("rpc <method> [args]")
        ),
        format!(
            "  {}  Rebuild indexes from local blocks / resync from network",
            col("reindex | resync")
        ),
        format!(
            "  {}  Export, import, or inspect fast-sync state snapshots",
            col("snapshot <export|import|inspect> <file>")
        ),
        format!(
            "  {}  Import via local RPC before initial sync",
            col("snapshot serve")
        ),
        format!(
            "  {}  Inspect database sizes or check integrity",
            col("db-info | db-integrity")
        ),
        format!(
            "  {}  Generate shell tab-completion (bash | zsh | fish)",
            col("completions <shell>")
        ),
        format!(
            "  {}  Generate & install a hardened systemd service unit",
            col("install-service")
        ),
        String::new(),
        hdr("COMMON OPTIONS"),
        format!(
            "  {}  Use testnet or regtest network",
            cmd("--testnet | --regtest   ")
        ),
        format!(
            "  {}  Force low-RAM or high-speed resource profile (default: auto)",
            cmd("--low-ram | --fast      ")
        ),
        format!(
            "  {}  Enable Insight explorer indexes (off by default for fast sync)",
            cmd("--explorer              ")
        ),
        format!(
            "  {}  Route all outbound P2P through Tor SOCKS5 (fail-closed privacy mode)",
            cmd("--tor | --proxy <addr>  ")
        ),
        format!(
            "  {}  Auto-create a Tor v3 hidden service and join the .onion mesh",
            cmd("--tor-listen            ")
        ),
        format!(
            "  {}  Use a custom data directory",
            cmd("--data-dir <path>       ")
        ),
        format!(
            "  {}  Show all 70+ advanced daemon, RPC, ZMQ, and DB flags",
            cmd("--help-all              ")
        ),
        format!("  {}  Print version", cmd("--version               ")),
    ]
    .join("\n")
}

/// Coerces a CLI positional argument into a JSON-RPC parameter value.
pub fn parse_rpc_param(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed == "true" {
        return Value::Bool(true);
    }
    if trimmed == "false" {
        return Value::Bool(false);
    }
    if trimmed == "null" {
        return Value::Null;
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            return parsed;
        }
    }
    if let Ok(int_val) = trimmed.parse::<i64>() {
        return json!(int_val);
    }
    if let Ok(uint_val) = trimmed.parse::<u64>() {
        return json!(uint_val);
    }
    // Only parse floats if it contains a decimal point (avoid hex hashes with 'e' like 123e4).
    if trimmed.contains('.') {
        if let Ok(float_val) = trimmed.parse::<f64>() {
            if float_val.is_finite() {
                return json!(float_val);
            }
        }
    }
    Value::String(raw.to_string())
}

#[derive(Clone, Debug)]
struct ResolvedRpcEndpoint {
    addr: SocketAddr,
    auth: Option<(String, String)>,
    data_dir: PathBuf,
    allow_plaintext_rpc: bool,
}

impl Drop for ResolvedRpcEndpoint {
    fn drop(&mut self) {
        if let Some((ref mut user, ref mut pass)) = self.auth {
            user.zeroize();
            pass.zeroize();
        }
    }
}

fn sanitize_terminal_multiline(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (line_idx, line) in input.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        for (tab_idx, seg) in line.split('\t').enumerate() {
            if tab_idx > 0 {
                out.push('\t');
            }
            out.push_str(&crate::p2p::sanitize_terminal_text(seg));
        }
    }
    out
}

fn is_secret_bearing_rpc_method(method: &str) -> bool {
    matches!(
        method.trim().to_ascii_lowercase().as_str(),
        "walletpassphrase"
            | "walletpassphrasechange"
            | "encryptwallet"
            | "importprivkey"
            | "dumpprivkey"
            | "dumpwallet"
            | "z_exportwallet"
            | "z_importwallet"
            | "z_exportkey"
            | "z_importkey"
            | "z_exportviewingkey"
            | "z_importviewingkey"
            | "signrawtransaction"
            | "signrawtransactionwithkey"
            | "signmessage"
            | "signmessagewithprivkey"
            | "getpqseed"
            | "getwalletseed"
            | "restorewalletseed"
            | "recoverpqvaults"
            | "spendpqtimelockvault"
            | "getmanagedfluxnodesetupinfo"
            | "setupmanagedfluxnode"
            | "importmulti"
    )
}

fn conf_has_privacy_proxy(conf: &std::collections::HashMap<String, Vec<String>>) -> bool {
    let tor = conf
        .get("tor")
        .and_then(|v| v.last())
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let proxy = conf
        .get("proxy")
        .and_then(|v| v.last())
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0");
    tor || proxy || crate::configured_p2p_proxy().is_some()
}

fn resolve_rpc_endpoint(opts: &ClientOpts) -> Result<ResolvedRpcEndpoint, String> {
    let data_dir = opts.data_dir.clone();
    let conf_file = opts
        .conf_path
        .clone()
        .unwrap_or_else(|| data_dir.join("flux.conf"));
    let conf = load_flux_conf(&conf_file)
        .ok()
        .flatten()
        .unwrap_or_default();

    let mut network = opts.network;
    if !opts.network_set {
        let regtest = conf
            .get("regtest")
            .and_then(|v| v.last())
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let testnet = conf
            .get("testnet")
            .and_then(|v| v.last())
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        if regtest {
            network = Network::Regtest;
        } else if testnet {
            network = Network::Testnet;
        }
    }

    let addr = if let Some(explicit) = opts.rpc_addr {
        explicit
    } else {
        let default = default_rpc_addr(network);
        let mut ip: IpAddr = default.ip();
        let mut port: u16 = default.port();
        if let Some(raw) = conf.get("rpcbind").and_then(|v| v.last()) {
            if let Ok(sock) = raw.parse::<SocketAddr>() {
                ip = sock.ip();
                port = sock.port();
            } else if let Ok(parsed_ip) = raw.parse::<IpAddr>() {
                ip = parsed_ip;
            }
        }
        if let Some(raw_port) = conf.get("rpcport").and_then(|v| v.last()) {
            if let Ok(parsed_port) = raw_port.parse::<u16>() {
                port = parsed_port;
            }
        }
        // Connect to loopback if the daemon binds 0.0.0.0 / ::.
        if ip.is_unspecified() {
            ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        }
        SocketAddr::new(ip, port)
    };

    if conf_has_privacy_proxy(&conf) && !addr.ip().is_loopback() {
        return Err(format!(
            "Refusing non-loopback RPC connection to {addr} while Tor/proxy privacy mode is active; use loopback or an SSH tunnel."
        ));
    }

    let auth = if let (Some(u), Some(p)) = (&opts.rpc_user, &opts.rpc_pass) {
        Some((u.clone(), p.clone()))
    } else if let (Some(u), Some(p)) = (
        conf.get("rpcuser").and_then(|v| v.last()),
        conf.get("rpcpassword").and_then(|v| v.last()),
    ) {
        Some((u.clone(), p.clone()))
    } else {
        let mut candidates = Vec::new();
        if let Some(configured) = conf.get("rpccookiefile").and_then(|v| v.last()) {
            let p = PathBuf::from(configured.trim());
            candidates.push(if p.is_absolute() { p } else { data_dir.join(p) });
        }
        candidates.push(data_dir.join(RPC_COOKIE_FILE));
        candidates.push(data_dir.join(STANDARD_RPC_COOKIE_FILE));
        let mut found = None;
        for cookie_path in candidates {
            if !cookie_path.exists() {
                continue;
            }
            let lock_active = crate::is_data_dir_locked(&data_dir)
                || cookie_path.parent().is_some_and(crate::is_data_dir_locked);
            if !lock_active {
                return Err(format!(
                    "Refusing to send RPC cookie credentials from {} because {} is not actively locked by a running daemon (stale cookie protection). Start the node or configure explicit RPC credentials.",
                    cookie_path.display(),
                    data_dir.join(DATA_DIR_LOCK_FILE_NAME).display()
                ));
            }
            if let Ok(mut raw) = fs::read_to_string(&cookie_path) {
                let parsed = raw
                    .trim()
                    .split_once(':')
                    .map(|(u, p)| (u.to_string(), p.to_string()));
                raw.zeroize();
                if parsed.is_some() {
                    found = parsed;
                    break;
                }
            }
        }
        found
    };

    if !addr.ip().is_loopback() && !opts.allow_plaintext_rpc && auth.is_some() {
        return Err(format!(
            "Refusing to send RPC credentials over plaintext HTTP to non-loopback endpoint {addr}; use an SSH tunnel/loopback or pass --allow-plaintext-rpc to override."
        ));
    }

    Ok(ResolvedRpcEndpoint {
        addr,
        auth,
        data_dir,
        allow_plaintext_rpc: opts.allow_plaintext_rpc,
    })
}

fn rpc_call(endpoint: &ResolvedRpcEndpoint, method: &str, params: Value) -> Result<Value, String> {
    if !endpoint.addr.ip().is_loopback()
        && !endpoint.allow_plaintext_rpc
        && (endpoint.auth.is_some() || is_secret_bearing_rpc_method(method))
    {
        return Err(format!(
            "Refusing plaintext HTTP RPC call '{}' with credentials or secrets to non-loopback endpoint {}; use an SSH tunnel/loopback or pass --allow-plaintext-rpc to override.",
            crate::p2p::sanitize_terminal_text(method),
            endpoint.addr
        ));
    }
    let mut stream = TcpStream::connect_timeout(&endpoint.addr, RPC_CONNECT_TIMEOUT).map_err(
        |_| {
            format!(
                "Could not connect to your Flux node at {} (is it running?)\n  Tip: Start it with: fluxd-rust start   (or in background: fluxd-rust start -d)",
                endpoint.addr
            )
        },
    )?;
    let io_timeout = if method.starts_with("fusion") {
        RPC_FUSION_IO_TIMEOUT
    } else {
        RPC_IO_TIMEOUT
    };
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(RPC_IO_TIMEOUT));

    let body = serde_json::to_string(&json!({
        "jsonrpc": "1.0",
        "id": "fluxd-rust",
        "method": method,
        "params": params,
    }))
    .map_err(|err| format!("failed to encode RPC request: {err}"))?;

    let req = crate::http_client::rpc_post(
        "/",
        &endpoint.addr.to_string(),
        &body,
        endpoint.auth.as_ref(),
    );
    let write_res = stream.write_all(req.as_bytes());
    drop(req);
    write_res.map_err(|err| format!("failed to send RPC request to {}: {err}", endpoint.addr))?;

    let raw_resp = crate::http_client::read_to_end_capped(&mut stream, MAX_RPC_RESPONSE_BYTES)
        .map_err(|err| match err {
            crate::http_client::ResponseError::TooLarge { .. } => format!(
                "RPC response from {} exceeded maximum allowed size ({} MiB)",
                endpoint.addr,
                MAX_RPC_RESPONSE_BYTES / (1024 * 1024)
            ),
            other => format!(
                "failed to read RPC response from {}: {other}",
                endpoint.addr
            ),
        })?;
    let mut reader = raw_resp.as_slice();
    let limits = crate::http_client::ResponseLimits::uniform(MAX_RPC_RESPONSE_BYTES);
    let head = crate::http_client::read_head(&mut reader, limits)
        .map_err(|_| "invalid HTTP response from Flux node RPC".to_string())?;
    let status_code = head.status_code;
    if status_code == 401 {
        return Err(format!(
            "RPC authentication failed for {}.\n  Checked cookie: {}\n  Tip: Pass --data-dir <path> or --rpc-user/--rpc-pass if using a non-default directory.",
            endpoint.addr,
            endpoint.data_dir.join(RPC_COOKIE_FILE).display()
        ));
    }

    let decoded_body = head.read_body(&mut reader).map_err(|err| err.to_string())?;
    let parsed: Value = serde_json::from_slice(&decoded_body)
        .map_err(|err| format!("unexpected RPC response (HTTP {status_code}): {err}"))?;

    if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let msg = crate::p2p::sanitize_terminal_text(
            err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown RPC error"),
        );
        return Err(format!("RPC error ({code}): {msg}"));
    }

    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

/// Parses everyday client/utility subcommands (`status`, `stop`, `peers`, `balance`,
/// `fluxnodes`, `rpc`, `doctor`, `setup`/`init`, `logs`, `completions`).
/// Returns `Ok(None)` when the invocation should be handled by the daemon argument parser.
pub fn try_parse_simple_command(args: &[String]) -> Result<Option<SimpleCommand>, String> {
    let Some(first) = args.first().map(String::as_str) else {
        return Ok(None);
    };
    let rest = &args[1..];
    match first {
        "status" | "stop" | "peers" | "balance" | "fluxnodes" => {
            let opts = parse_client_opts(rest, first)?;
            let cmd = match first {
                "status" => SimpleCommand::Status { opts },
                "stop" => SimpleCommand::Stop { opts },
                "peers" => SimpleCommand::Peers { opts },
                "balance" => SimpleCommand::Balance { opts },
                "fluxnodes" => SimpleCommand::Fluxnodes { opts },
                _ => unreachable!(),
            };
            Ok(Some(cmd))
        }
        "rpc" => {
            let (opts, positional) = parse_rpc_args(rest)?;
            let Some((method, params)) = positional.split_first() else {
                return Err(
                    "Missing RPC method.\n  Example: fluxd-rust rpc getblockcount\n           fluxd-rust rpc getblockhash 1000"
                        .to_string(),
                );
            };
            Ok(Some(SimpleCommand::Rpc {
                opts,
                method: method.clone(),
                params: params.to_vec(),
            }))
        }
        "doctor" => {
            let mut data_dir = resolve_default_data_dir();
            let mut conf_path: Option<PathBuf> = None;
            let mut params_dir = default_params_dir();
            let mut network = Network::Mainnet;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data-dir" | "-d" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --data-dir".to_string())?;
                        data_dir = PathBuf::from(val);
                    }
                    "--conf" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --conf".to_string())?;
                        conf_path = Some(PathBuf::from(val));
                    }
                    "--params-dir" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --params-dir".to_string())?;
                        params_dir = PathBuf::from(val);
                    }
                    "--testnet" => network = Network::Testnet,
                    "--regtest" => network = Network::Regtest,
                    "--network" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --network".to_string())?;
                        network = parse_network_str(val)?;
                    }
                    other => {
                        return Err(format!("unknown option '{other}' for `fluxd-rust doctor`"))
                    }
                }
                i += 1;
            }
            Ok(Some(SimpleCommand::Doctor {
                data_dir,
                conf_path,
                params_dir,
                network,
            }))
        }
        "setup" | "init" => {
            let mut data_dir = resolve_default_data_dir();
            let mut conf_path: Option<PathBuf> = None;
            let mut network = Network::Mainnet;
            let mut node_mode = NodeMode::Full;
            let mut profile: Option<RunProfile> = None;
            let mut force = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data-dir" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --data-dir".to_string())?;
                        data_dir = PathBuf::from(val);
                    }
                    "--conf" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --conf".to_string())?;
                        conf_path = Some(PathBuf::from(val));
                    }
                    "--testnet" => network = Network::Testnet,
                    "--regtest" => network = Network::Regtest,
                    "--network" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --network".to_string())?;
                        network = parse_network_str(val)?;
                    }
                    "--lite" => node_mode = NodeMode::Lite,
                    "--full" => node_mode = NodeMode::Full,
                    "--low-ram" => profile = Some(RunProfile::Low),
                    "--fast" => profile = Some(RunProfile::High),
                    "--profile" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --profile".to_string())?;
                        if !val.eq_ignore_ascii_case("auto") {
                            profile = Some(RunProfile::parse(val).ok_or_else(|| {
                                format!(
                                    "invalid profile '{val}' (expected auto|low-ram|balanced|fast)"
                                )
                            })?);
                        }
                    }
                    "--force" | "-f" => force = true,
                    other => {
                        return Err(format!("unknown option '{other}' for `fluxd-rust setup`"))
                    }
                }
                i += 1;
            }
            Ok(Some(SimpleCommand::Setup {
                data_dir,
                conf_path,
                network,
                node_mode,
                profile,
                force,
            }))
        }
        "logs" => {
            let mut data_dir = resolve_default_data_dir();
            let mut lines: usize = 50;
            let mut follow = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data-dir" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --data-dir".to_string())?;
                        data_dir = PathBuf::from(val);
                    }
                    "-n" | "--lines" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --lines".to_string())?;
                        lines = val
                            .parse::<usize>()
                            .map_err(|_| format!("invalid line count '{val}'"))?;
                    }
                    "-f" | "--follow" => follow = true,
                    other => return Err(format!("unknown option '{other}' for `fluxd-rust logs`")),
                }
                i += 1;
            }
            Ok(Some(SimpleCommand::Logs {
                data_dir,
                lines,
                follow,
            }))
        }
        "completions" => {
            let shell = rest.first().cloned().ok_or_else(|| {
                "Missing shell name.\n  Usage: fluxd-rust completions <bash|zsh|fish>".to_string()
            })?;
            Ok(Some(SimpleCommand::Completions { shell }))
        }
        "install-service" => {
            let mut data_dir = resolve_default_data_dir();
            let mut lite = false;
            let mut system = false;
            let mut output: Option<PathBuf> = None;
            let mut dry_run = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data-dir" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --data-dir".to_string())?;
                        data_dir = PathBuf::from(val);
                    }
                    "--lite" => lite = true,
                    "--system" => system = true,
                    "--user" => system = false,
                    "--dry-run" => dry_run = true,
                    "--output" | "-o" => {
                        i += 1;
                        let val = rest
                            .get(i)
                            .ok_or_else(|| "missing value for --output".to_string())?;
                        output = Some(PathBuf::from(val));
                    }
                    other => {
                        return Err(format!(
                            "unknown option '{other}' for `fluxd-rust install-service`"
                        ))
                    }
                }
                i += 1;
            }
            Ok(Some(SimpleCommand::InstallService {
                data_dir,
                lite,
                system,
                output,
                dry_run,
            }))
        }
        "ssp" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "status".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Ssp {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "pq" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "new".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Pq {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "wallet" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "info".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Wallet {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "nodes" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "list".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Nodes {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "fusion" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "check".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Fusion {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "tx" => {
            let (opts, positional) = parse_rpc_args(&args[1..])?;
            let subcommand = positional
                .first()
                .cloned()
                .unwrap_or_else(|| "help".to_string());
            let rest = if positional.len() > 1 {
                positional[1..].to_vec()
            } else {
                Vec::new()
            };
            Ok(Some(SimpleCommand::Tx {
                opts,
                subcommand,
                args: rest,
            }))
        }
        "cold" => Ok(Some(SimpleCommand::Cold(parse_cold_command(rest)?))),
        _ => Ok(None),
    }
}

fn parse_network_str(value: &str) -> Result<Network, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "mainnet" | "main" => Ok(Network::Mainnet),
        "testnet" | "test" => Ok(Network::Testnet),
        "regtest" | "reg" => Ok(Network::Regtest),
        other => Err(format!(
            "invalid network '{other}' (expected mainnet|testnet|regtest)"
        )),
    }
}

fn parse_client_opts(args: &[String], cmd_name: &str) -> Result<ClientOpts, String> {
    let mut opts = ClientOpts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--testnet" => {
                opts.network = Network::Testnet;
                opts.network_set = true;
            }
            "--regtest" => {
                opts.network = Network::Regtest;
                opts.network_set = true;
            }
            "--network" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --network".to_string())?;
                opts.network = parse_network_str(val)?;
                opts.network_set = true;
            }
            "--data-dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --data-dir".to_string())?;
                opts.data_dir = PathBuf::from(val);
                opts.data_dir_set = true;
            }
            "--conf" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --conf".to_string())?;
                opts.conf_path = Some(PathBuf::from(val));
            }
            "--rpc-addr" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --rpc-addr".to_string())?;
                opts.rpc_addr = Some(
                    val.parse::<SocketAddr>()
                        .map_err(|_| format!("invalid --rpc-addr '{val}'"))?,
                );
            }
            "--rpc-user" => {
                i += 1;
                opts.rpc_user = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --rpc-user".to_string())?
                        .clone(),
                );
            }
            "--rpc-pass" => {
                i += 1;
                eprintln!(
                    "Warning: passing --rpc-pass on the command line exposes secrets in process listings and shell history; prefer cookie authentication or flux.conf."
                );
                opts.rpc_pass = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --rpc-pass".to_string())?
                        .clone(),
                );
            }
            "--allow-plaintext-rpc" => opts.allow_plaintext_rpc = true,
            "--json" => opts.json = true,
            "--watch" | "-w" => opts.watch = true,
            other => {
                return Err(format!(
                    "unknown option '{other}' for `fluxd-rust {cmd_name}`\n  Tip: Run `fluxd-rust --help` to see available commands."
                ));
            }
        }
        i += 1;
    }
    Ok(opts)
}

fn parse_rpc_args(args: &[String]) -> Result<(ClientOpts, Vec<String>), String> {
    let mut opts = ClientOpts::default();
    let mut positional = Vec::new();
    let mut i = 0;
    let mut after_method = false;
    while i < args.len() {
        if !after_method {
            match args[i].as_str() {
                "--testnet" => {
                    opts.network = Network::Testnet;
                    opts.network_set = true;
                    i += 1;
                    continue;
                }
                "--regtest" => {
                    opts.network = Network::Regtest;
                    opts.network_set = true;
                    i += 1;
                    continue;
                }
                "--network" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value for --network".to_string())?;
                    opts.network = parse_network_str(val)?;
                    opts.network_set = true;
                    i += 1;
                    continue;
                }
                "--data-dir" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value for --data-dir".to_string())?;
                    opts.data_dir = PathBuf::from(val);
                    opts.data_dir_set = true;
                    i += 1;
                    continue;
                }
                "--conf" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value for --conf".to_string())?;
                    opts.conf_path = Some(PathBuf::from(val));
                    i += 1;
                    continue;
                }
                "--rpc-addr" => {
                    i += 1;
                    let val = args
                        .get(i)
                        .ok_or_else(|| "missing value for --rpc-addr".to_string())?;
                    opts.rpc_addr = Some(
                        val.parse::<SocketAddr>()
                            .map_err(|_| format!("invalid --rpc-addr '{val}'"))?,
                    );
                    i += 1;
                    continue;
                }
                "--rpc-user" => {
                    i += 1;
                    opts.rpc_user = Some(
                        args.get(i)
                            .ok_or_else(|| "missing value for --rpc-user".to_string())?
                            .clone(),
                    );
                    i += 1;
                    continue;
                }
                "--rpc-pass" => {
                    i += 1;
                    eprintln!(
                        "Warning: passing --rpc-pass on the command line exposes secrets in process listings and shell history; prefer cookie authentication or flux.conf."
                    );
                    opts.rpc_pass = Some(
                        args.get(i)
                            .ok_or_else(|| "missing value for --rpc-pass".to_string())?
                            .clone(),
                    );
                    i += 1;
                    continue;
                }
                "--allow-plaintext-rpc" => {
                    opts.allow_plaintext_rpc = true;
                    i += 1;
                    continue;
                }
                "--json" => {
                    opts.json = true;
                    i += 1;
                    continue;
                }
                _ => {
                    after_method = true;
                }
            }
        }
        positional.push(args[i].clone());
        i += 1;
    }
    Ok((opts, positional))
}

pub fn run_simple_command(cmd: SimpleCommand) -> Result<(), String> {
    match cmd {
        SimpleCommand::Status { opts } => run_status(&opts),
        SimpleCommand::Stop { opts } => run_stop(&opts),
        SimpleCommand::Peers { opts } => run_peers(&opts),
        SimpleCommand::Balance { opts } => run_balance(&opts),
        SimpleCommand::Fluxnodes { opts } => run_fluxnodes(&opts),
        SimpleCommand::Rpc {
            opts,
            method,
            params,
        } => run_rpc(&opts, &method, &params),
        SimpleCommand::Doctor {
            data_dir,
            conf_path,
            params_dir,
            network,
        } => run_doctor(&data_dir, conf_path.as_deref(), &params_dir, network),
        SimpleCommand::Setup {
            data_dir,
            conf_path,
            network,
            node_mode,
            profile,
            force,
        } => run_setup(
            &data_dir,
            conf_path.as_deref(),
            network,
            node_mode,
            profile,
            force,
        ),
        SimpleCommand::Logs {
            data_dir,
            lines,
            follow,
        } => run_logs(&data_dir, lines, follow),
        SimpleCommand::Completions { shell } => run_completions(&shell),
        SimpleCommand::InstallService {
            data_dir,
            lite,
            system,
            output,
            dry_run,
        } => run_install_service(&data_dir, lite, system, output.as_deref(), dry_run),
        SimpleCommand::Ssp {
            opts,
            subcommand,
            args,
        } => run_ssp_cli(&opts, &subcommand, &args),
        SimpleCommand::Pq {
            opts,
            subcommand,
            args,
        } => run_pq_cli(&opts, &subcommand, &args),
        SimpleCommand::Wallet {
            opts,
            subcommand,
            args,
        } => run_wallet_cli(&opts, &subcommand, &args),
        SimpleCommand::Nodes {
            opts,
            subcommand,
            args,
        } => run_nodes_cli(&opts, &subcommand, &args),
        SimpleCommand::Fusion {
            opts,
            subcommand,
            args,
        } => run_fusion_cli(&opts, &subcommand, &args),
        SimpleCommand::Tx {
            opts,
            subcommand,
            args,
        } => run_tx_cli(&opts, &subcommand, &args),
        SimpleCommand::Cold(cold_cmd) => run_cold_cli(cold_cmd),
        SimpleCommand::BackgroundStart {
            data_dir,
            forward_args,
        } => run_background_start(&data_dir, &forward_args),
    }
}

fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn render_progress_bar(pct: f64, width: usize) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!(
        "[{}{}]",
        green(&"█".repeat(filled)),
        dim(&"░".repeat(empty))
    )
}

fn run_status(opts: &ClientOpts) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    loop {
        let chain = rpc_call(&endpoint, "getblockchaininfo", json!([]))?;
        let chainstates = rpc_call(&endpoint, "getchainstates", json!([])).ok();
        let net = rpc_call(&endpoint, "getnetworkinfo", json!([])).ok();
        let mempool = rpc_call(&endpoint, "getmempoolinfo", json!([])).ok();
        let fn_count = rpc_call(&endpoint, "getfluxnodecount", json!([])).ok();

        if opts.json {
            let mut combined = json!({
                "rpc_addr": endpoint.addr.to_string(),
                "blockchain": chain,
                "network": net,
                "mempool": mempool,
                "fluxnodes": fn_count,
            });
            if let Some(cs) = &chainstates {
                combined["chainstates"] = cs.clone();
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&combined).unwrap_or_else(|_| combined.to_string())
            );
            if !opts.watch {
                return Ok(());
            }
        } else {
            if opts.watch && std::io::stdout().is_terminal() {
                print!("\x1b[2J\x1b[H");
            }
            let chain_name = chain
                .get("chain")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_ascii_uppercase();
            let blocks = chain.get("blocks").and_then(Value::as_u64).unwrap_or(0);
            let headers = chain
                .get("headers")
                .and_then(Value::as_u64)
                .unwrap_or(blocks);
            let pruned = chain
                .get("pruned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pct = if headers == 0 {
                0.0
            } else {
                ((blocks as f64) / (headers as f64) * 100.0).min(100.0)
            };
            let gap = headers.saturating_sub(blocks);
            let state_badge = if gap <= 1 && headers > 0 {
                green("SYNCED")
            } else {
                yellow(&format!("SYNCING ({gap} behind)"))
            };
            let mode_str = if pruned { "LITE (pruned)" } else { "FULL" };

            println!(
                "{}  {}  {}  {}",
                bold(&cyan("Flux Node")),
                bold(&chain_name),
                dim(mode_str),
                state_badge
            );
            println!(
                "  Sync:      {} {:>5.1}%  ({} / {} blocks)",
                render_progress_bar(pct, 24),
                pct,
                format_commas(blocks),
                format_commas(headers)
            );
            if let Some(best_hash) = chain.get("bestblockhash").and_then(Value::as_str) {
                let short = if best_hash.len() > 24 {
                    format!(
                        "{}...{}",
                        &best_hash[..12],
                        &best_hash[best_hash.len() - 12..]
                    )
                } else {
                    best_hash.to_string()
                };
                println!("  Tip hash:  {}", dim(&short));
            }
            if let Some(cs_entry) = chainstates
                .as_ref()
                .and_then(|v| v.get("chainstates"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .filter(|entry| {
                    entry
                        .get("snapshot_blockhash")
                        .and_then(Value::as_str)
                        .is_some()
                })
            {
                let status = cs_entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let bg_height = cs_entry
                    .get("background_validation_height")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let bg_pct = cs_entry
                    .get("background_validation_progress")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    * 100.0;
                let badge = match status {
                    "verified" => green("VERIFIED"),
                    "active_validating" => yellow(&format!(
                        "VALIDATING {:>5.1}% (height {})",
                        bg_pct,
                        format_commas(bg_height)
                    )),
                    "mismatch" => red("MISMATCH"),
                    other => dim(other),
                };
                println!("  AssumeUTXO: {badge}");
            }
            if let Some(net) = &net {
                let conns = net.get("connections").and_then(Value::as_u64).unwrap_or(0);
                let subver = crate::p2p::sanitize_terminal_text(
                    net.get("subversion").and_then(Value::as_str).unwrap_or(""),
                );
                let proto = net
                    .get("protocolversion")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!(
                    "  Network:   {} peer(s)  {}  (protocol {})",
                    bold(&conns.to_string()),
                    dim(&subver),
                    proto
                );
                if let Some(local_onion) = net.get("local_onion").and_then(Value::as_str) {
                    let clean_onion = crate::p2p::sanitize_terminal_text(local_onion);
                    println!("  Onion:     {}", cyan(&clean_onion));
                }
            }
            if let Some(mp) = &mempool {
                let size = mp.get("size").and_then(Value::as_u64).unwrap_or(0);
                let bytes = mp.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                println!(
                    "  Mempool:   {} tx(s)  ({})",
                    format_commas(size),
                    format_bytes(bytes)
                );
            }
            if let Some(fn_obj) = &fn_count {
                let total = fn_obj.get("total").and_then(Value::as_u64).unwrap_or(0);
                let cumulus = fn_obj
                    .get("cumulus-enabled")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let nimbus = fn_obj
                    .get("nimbus-enabled")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let stratus = fn_obj
                    .get("stratus-enabled")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!(
                    "  FluxNodes: {} total  (Cumulus {} · Nimbus {} · Stratus {})",
                    format_commas(total),
                    format_commas(cumulus),
                    format_commas(nimbus),
                    format_commas(stratus)
                );
            }
            println!("  RPC:       {}", dim(&endpoint.addr.to_string()));
            if opts.watch {
                println!("{}", dim("  Refreshing every 2s — press Ctrl+C to exit"));
            }
        }

        if !opts.watch {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn run_stop(opts: &ClientOpts) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let res = rpc_call(&endpoint, "stop", json!([]))?;
    if opts.json {
        println!("{res}");
    } else {
        println!(
            "{} Stop signal sent to Flux node ({}).",
            green("OK"),
            endpoint.addr
        );
    }
    Ok(())
}

fn run_peers(opts: &ClientOpts) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let res = rpc_call(&endpoint, "getpeerinfo", json!([]))?;
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
        );
        return Ok(());
    }
    let Some(peers) = res.as_array() else {
        println!("No peer data returned.");
        return Ok(());
    };
    if peers.is_empty() {
        println!("No peers currently connected.");
        return Ok(());
    }
    println!("{}", bold(&format!("Connected Peers ({})", peers.len())));
    println!(
        "  {:<24} {:<5} {:<4} {:>10} {:>8}  {}",
        dim("ADDRESS"),
        dim("DIR"),
        dim("TR"),
        dim("HEIGHT"),
        dim("PING"),
        dim("CLIENT")
    );
    for peer in peers {
        let addr = crate::p2p::sanitize_terminal_text(
            peer.get("addr").and_then(Value::as_str).unwrap_or("-"),
        );
        let inbound = peer
            .get("inbound")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dir = if inbound { "in" } else { "out" };
        let transport = crate::p2p::sanitize_terminal_text(
            peer.get("transport_protocol_type")
                .and_then(Value::as_str)
                .unwrap_or("v1"),
        );
        let height = peer
            .get("synced_headers")
            .or_else(|| peer.get("startingheight"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ping = peer
            .get("pingtime")
            .and_then(Value::as_f64)
            .map(|s| format!("{:.0}ms", s * 1000.0))
            .unwrap_or_else(|| "-".to_string());
        let subver = crate::p2p::sanitize_terminal_text(
            peer.get("subver").and_then(Value::as_str).unwrap_or("-"),
        );
        println!("  {addr:<24} {dir:<5} {transport:<4} {height:>10} {ping:>8}  {subver}");
    }
    Ok(())
}

fn run_balance(opts: &ClientOpts) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let info = rpc_call(&endpoint, "getwalletinfo", json!([]))?;
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&info).unwrap_or_else(|_| info.to_string())
        );
        return Ok(());
    }
    let bal = info.get("balance").and_then(Value::as_f64).unwrap_or(0.0);
    let unconf = info
        .get("unconfirmed_balance")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let immature = info
        .get("immature_balance")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let txcount = info.get("txcount").and_then(Value::as_u64).unwrap_or(0);
    println!("{}", bold(&cyan("Wallet Balance")));
    println!("  Confirmed:   {} FLUX", green(&format!("{bal:.8}")));
    println!("  Unconfirmed: {unconf:.8} FLUX");
    println!("  Immature:    {immature:.8} FLUX");
    println!("  Transactions: {}", format_commas(txcount));
    Ok(())
}

fn run_fluxnodes(opts: &ClientOpts) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let info = rpc_call(&endpoint, "getfluxnodecount", json!([]))?;
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&info).unwrap_or_else(|_| info.to_string())
        );
        return Ok(());
    }
    let total = info.get("total").and_then(Value::as_u64).unwrap_or(0);
    let stable = info.get("stable").and_then(Value::as_u64).unwrap_or(0);
    let cumulus = info
        .get("cumulus-enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let nimbus = info
        .get("nimbus-enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let stratus = info
        .get("stratus-enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    println!("{}", bold(&cyan("FluxNode Network")));
    println!(
        "  Total:    {}  (stable: {})",
        bold(&format_commas(total)),
        format_commas(stable)
    );
    println!("  Cumulus:  {}", format_commas(cumulus));
    println!("  Nimbus:   {}", format_commas(nimbus));
    println!("  Stratus:  {}", format_commas(stratus));
    Ok(())
}

fn format_cli_rpc_output(result: &Value, force_json: bool) -> String {
    if !force_json {
        if let Some(s) = result.as_str() {
            return sanitize_terminal_multiline(s);
        }
    }
    let formatted = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    sanitize_terminal_multiline(&formatted)
}

fn run_rpc(opts: &ClientOpts, method: &str, raw_params: &[String]) -> Result<(), String> {
    if !raw_params.is_empty() && is_secret_bearing_rpc_method(method) {
        eprintln!(
            "Warning: passing secrets to '{}' via CLI arguments exposes them in process listings and shell history; prefer `fluxd-cli -stdin`.",
            crate::p2p::sanitize_terminal_text(method)
        );
    }
    let endpoint = resolve_rpc_endpoint(opts)?;
    let params: Vec<Value> = raw_params.iter().map(|s| parse_rpc_param(s)).collect();
    let result = rpc_call(&endpoint, method, Value::Array(params))?;
    println!("{}", format_cli_rpc_output(&result, opts.json));
    Ok(())
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

fn run_doctor(
    data_dir: &Path,
    conf_path: Option<&Path>,
    params_dir: &Path,
    network: Network,
) -> Result<(), String> {
    println!("{}", bold(&cyan("Flux Node Doctor")));
    println!("  Network:   {network:?}");
    println!("  Data dir:  {}", data_dir.display());
    println!();

    let mut warnings = 0usize;

    // 1. Host RAM & auto-profile
    if let Some(ram_mb) = detect_host_ram_mb() {
        let rec = RunProfile::select_auto(Some(ram_mb), NodeMode::Full);
        println!(
            "  {} System RAM: {:.1} GiB (auto profile: {})",
            green("[OK]"),
            ram_mb as f64 / 1024.0,
            bold(rec.as_str())
        );
    } else {
        println!(
            "  {} System RAM: unable to detect (using balanced profile)",
            yellow("[WARN]")
        );
        warnings += 1;
    }

    // 2. Data dir status & footprint
    if data_dir.exists() {
        let db_bytes = dir_size_bytes(&data_dir.join("db"));
        let blk_bytes = dir_size_bytes(&data_dir.join("blocks"));
        let pruned = data_dir.join("blocks").join(".pruned").exists();
        println!(
            "  {} Data dir exists (db: {}, blocks: {}{})",
            green("[OK]"),
            format_bytes(db_bytes),
            format_bytes(blk_bytes),
            if pruned { ", pruned/lite" } else { "" }
        );
    } else {
        println!(
            "  {} Data dir does not exist yet (will be created on first start)",
            yellow("[INFO]")
        );
    }

    // 3. Running node lock check
    let lock_path = data_dir.join(DATA_DIR_LOCK_FILE_NAME);
    if lock_path.exists() {
        let content = fs::read_to_string(&lock_path).unwrap_or_default();
        let pid_str = content.trim();
        let is_locked = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok()
            .map(|f| match f.try_lock() {
                Ok(()) => {
                    let _ = f.unlock();
                    false
                }
                Err(_) => true,
            })
            .unwrap_or(false);
        if is_locked {
            println!("  {} Node status: RUNNING ({pid_str})", green("[OK]"));
        } else {
            println!("  {} Node status: stopped", dim("[INFO]"));
        }
    } else {
        println!("  {} Node status: stopped", dim("[INFO]"));
    }

    // 4. flux.conf check
    let conf_file = conf_path
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("flux.conf"));
    if conf_file.exists() {
        match load_flux_conf(&conf_file) {
            Ok(Some(map)) => println!(
                "  {} Config: {} ({} setting(s))",
                green("[OK]"),
                conf_file.display(),
                map.len()
            ),
            Ok(None) => println!(
                "  {} Config: {} (empty)",
                green("[OK]"),
                conf_file.display()
            ),
            Err(err) => {
                println!(
                    "  {} Config parse error in {}: {err}",
                    red("[FAIL]"),
                    conf_file.display()
                );
                warnings += 1;
            }
        }
    } else {
        println!(
            "  {} Config: no flux.conf (optional — defaults work automatically, or run `fluxd-rust setup`)",
            dim("[INFO]")
        );
    }

    // 5. RPC cookie check
    let cookie_path = {
        let primary = data_dir.join(RPC_COOKIE_FILE);
        if primary.exists() {
            primary
        } else {
            data_dir.join(STANDARD_RPC_COOKIE_FILE)
        }
    };
    if cookie_path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cookie_path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            if (mode & 0o077) != 0 {
                println!(
                    "  {} RPC cookie permissions are {:03o} (should be 600): {}",
                    yellow("[WARN]"),
                    mode,
                    cookie_path.display()
                );
                warnings += 1;
            } else {
                println!(
                    "  {} RPC cookie: {} (mode {:03o})",
                    green("[OK]"),
                    cookie_path.display(),
                    mode
                );
            }
        }
        #[cfg(not(unix))]
        println!("  {} RPC cookie: {}", green("[OK]"), cookie_path.display());
    } else {
        println!(
            "  {} RPC cookie: will be generated automatically on first start",
            dim("[INFO]")
        );
    }

    // 6. Shielded params check
    let required_params = [
        "sapling-spend.params",
        "sapling-output.params",
        "sprout-groth16.params",
    ];
    let missing_params: Vec<&str> = required_params
        .iter()
        .copied()
        .filter(|name| !params_dir.join(name).exists())
        .collect();
    if missing_params.is_empty() {
        println!(
            "  {} Shielded params present in {}",
            green("[OK]"),
            params_dir.display()
        );
    } else {
        println!(
            "  {} Missing shielded params ({}) — will download automatically on first start",
            yellow("[INFO]"),
            missing_params.join(", ")
        );
    }

    // 7. Tor / SOCKS5 privacy proxy check
    let conf_map = if conf_file.exists() {
        load_flux_conf(&conf_file).ok().flatten()
    } else {
        None
    };
    let configured_proxy = conf_map
        .as_ref()
        .and_then(|map| map.get("proxy").and_then(|v| v.last()).cloned())
        .filter(|s| !s.trim().is_empty());
    let configured_tor_listen = conf_map
        .as_ref()
        .and_then(|map| map.get("torlisten").and_then(|v| v.last()))
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
    let configured_tor = conf_map
        .as_ref()
        .and_then(|map| map.get("tor").and_then(|v| v.last()))
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        || configured_tor_listen;
    if let Some(proxy_raw) = configured_proxy {
        match proxy_raw.trim().parse::<SocketAddr>() {
            Ok(proxy_addr) => {
                if crate::socks5::probe_socks5_blocking(proxy_addr, Duration::from_millis(400)) {
                    println!(
                        "  {} Tor / SOCKS5 proxy: {} reachable (configured in flux.conf)",
                        green("[OK]"),
                        proxy_addr
                    );
                } else {
                    println!(
                        "  {} Tor / SOCKS5 proxy: {} configured in flux.conf is NOT reachable",
                        yellow("[WARN]"),
                        proxy_addr
                    );
                    warnings += 1;
                }
            }
            Err(_) => {
                println!(
                    "  {} Tor / SOCKS5 proxy: invalid proxy='{}' in flux.conf (expected host:port)",
                    yellow("[WARN]"),
                    proxy_raw
                );
                warnings += 1;
            }
        }
    } else {
        let detected = crate::socks5::DEFAULT_TOR_SOCKS_PORTS
            .into_iter()
            .map(|p| SocketAddr::from(([127, 0, 0, 1], p)))
            .find(|&addr| crate::socks5::probe_socks5_blocking(addr, Duration::from_millis(250)));
        if let Some(addr) = detected {
            println!(
                "  {} Tor SOCKS5 proxy detected at {} ({})",
                green("[OK]"),
                addr,
                if configured_tor {
                    "required by tor=1 in flux.conf"
                } else {
                    "ready for `fluxd-rust start --tor`"
                }
            );
        } else if configured_tor {
            println!(
                "  {} Tor SOCKS5 proxy: NOT running, but tor=1 is enabled in flux.conf (node will refuse to start until Tor is running on 127.0.0.1:9050/9150)",
                yellow("[WARN]")
            );
            warnings += 1;
        } else {
            println!(
                "  {} Tor SOCKS5 proxy: not running (optional — install tor to use `--tor` privacy mode)",
                dim("[INFO]")
            );
        }
    }

    if configured_tor_listen {
        let control_raw = conf_map
            .as_ref()
            .and_then(|map| map.get("torcontrol").and_then(|v| v.last()).cloned())
            .filter(|s| !s.trim().is_empty());
        let control_addr = match control_raw.as_deref() {
            Some(raw) => match raw.trim().parse::<SocketAddr>() {
                Ok(addr) => Some(addr),
                Err(_) => {
                    println!(
                        "  {} Tor ControlPort: invalid torcontrol='{}' in flux.conf (expected host:port)",
                        yellow("[WARN]"),
                        raw
                    );
                    warnings += 1;
                    None
                }
            },
            None => Some(crate::tor_control::default_tor_control_addr()),
        };
        if let Some(addr) = control_addr {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
                println!(
                    "  {} Tor ControlPort: {} reachable (required by torlisten=1)",
                    green("[OK]"),
                    addr
                );
            } else {
                println!(
                    "  {} Tor ControlPort: {} NOT reachable (required by torlisten=1)",
                    yellow("[WARN]"),
                    addr
                );
                warnings += 1;
            }
        }
    }

    println!();
    if warnings == 0 {
        println!(
            "{} Everything looks ready! Run: {}",
            green("All good!"),
            bold("fluxd-rust start")
        );
    } else {
        println!(
            "{} Found {} warning(s) above.",
            yellow("Attention:"),
            warnings
        );
    }
    Ok(())
}

fn run_setup(
    data_dir: &Path,
    conf_path: Option<&Path>,
    network: Network,
    node_mode: NodeMode,
    explicit_profile: Option<RunProfile>,
    force: bool,
) -> Result<(), String> {
    fs::create_dir_all(data_dir)
        .map_err(|err| format!("failed to create data dir {}: {err}", data_dir.display()))?;
    let conf_file = conf_path
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("flux.conf"));
    if conf_file.exists() && !force {
        return Err(format!(
            "{} already exists.\n  Tip: Pass --force to overwrite it, or start directly with: fluxd-rust start",
            conf_file.display()
        ));
    }

    let ram_mb = detect_host_ram_mb();
    let profile = explicit_profile.unwrap_or_else(|| RunProfile::select_auto(ram_mb, node_mode));
    let mut content = String::new();
    content.push_str("# Generated by `fluxd-rust setup`\n");
    content.push_str("# Edit any setting below, or remove it to use automatic defaults.\n\n");
    if network == Network::Testnet {
        content.push_str("testnet=1\n");
    } else if network == Network::Regtest {
        content.push_str("regtest=1\n");
    }
    if node_mode == NodeMode::Lite {
        content.push_str("# Lightweight pruned node mode\n");
        content.push_str("lite=1\n");
        content.push_str("profile=low-ram\n");
    } else {
        content.push_str(&format!("profile={}\n", profile.as_str()));
    }
    content.push_str("listen=1\n");
    content.push_str("rpcbind=127.0.0.1\n");
    content.push_str("# RPC authentication uses an automatic rpc.cookie by default.\n");
    content.push_str(
        "# Uncomment rpcuser/rpcpassword only if external tools need fixed credentials:\n",
    );
    content.push_str("# rpcuser=fluxrpc\n");
    content.push_str("# rpcpassword=change-me\n");

    fs::write(&conf_file, content)
        .map_err(|err| format!("failed to write {}: {err}", conf_file.display()))?;

    println!("{} Created {}", green("OK"), conf_file.display());
    println!(
        "  Profile:  {} (mode: {}, network: {:?})",
        bold(profile.as_str()),
        node_mode.as_str(),
        network
    );
    if node_mode == NodeMode::Lite {
        println!("\nNext step: {}", bold("fluxd-rust lite"));
    } else {
        println!("\nNext step: {}", bold("fluxd-rust start"));
    }
    Ok(())
}

fn read_tail_lines(path: &Path, max_lines: usize) -> Result<Vec<String>, String> {
    if max_lines == 0 {
        return Ok(Vec::new());
    }
    let mut file =
        File::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let file_len = file
        .metadata()
        .map_err(|err| format!("failed to stat {}: {err}", path.display()))?
        .len();
    if file_len == 0 {
        return Ok(Vec::new());
    }
    const CHUNK_SIZE: u64 = 64 * 1024;
    let mut pos = file_len;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut newline_count = 0usize;
    let mut total_read = 0usize;
    const MAX_TAIL_BYTES: usize = 32 * 1024 * 1024;

    while pos > 0 && total_read < MAX_TAIL_BYTES {
        let to_read = pos.min(CHUNK_SIZE);
        pos -= to_read;
        file.seek(SeekFrom::Start(pos))
            .map_err(|err| format!("failed to seek {}: {err}", path.display()))?;
        let mut buf = vec![0u8; to_read as usize];
        file.read_exact(&mut buf)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        let chunk_newlines = buf.iter().filter(|&&b| b == b'\n').count();
        newline_count = newline_count.saturating_add(chunk_newlines);
        total_read = total_read.saturating_add(buf.len());
        chunks.push(buf);
        // Need max_lines + 1 newlines to be certain the first kept line is complete.
        if newline_count > max_lines {
            break;
        }
    }

    chunks.reverse();
    let mut merged = Vec::with_capacity(total_read);
    for chunk in chunks {
        merged.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&merged);
    let mut all_lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    if all_lines.len() > max_lines {
        all_lines.drain(0..all_lines.len() - max_lines);
    }
    Ok(all_lines)
}

fn sanitize_log_stream_chunk(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    for ch in chunk.chars() {
        if matches!(ch, '\n' | '\t') || !crate::p2p::is_unsafe_terminal_char(ch) {
            out.push(ch);
        }
    }
    out
}

fn run_logs(data_dir: &Path, lines: usize, follow: bool) -> Result<(), String> {
    let log_path = data_dir.join(LOG_FILE_NAME);
    if !log_path.exists() {
        return Err(format!(
            "No log file found at {}.\n  Tip: Background nodes write logs there automatically via: fluxd-rust start -d",
            log_path.display()
        ));
    }

    let tail = read_tail_lines(&log_path, lines)?;
    for line in &tail {
        println!("{}", crate::p2p::sanitize_terminal_text(line));
    }

    if !follow {
        return Ok(());
    }

    let mut file = File::open(&log_path)
        .map_err(|err| format!("failed to open {}: {err}", log_path.display()))?;
    let mut offset = file.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let meta_len = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(offset);
        if meta_len < offset {
            if let Ok(reopened) = File::open(&log_path) {
                file = reopened;
            } else {
                let _ = file.seek(SeekFrom::Start(0));
            }
            offset = 0;
        }
        if let Ok(n) = file.read_to_end(&mut buf) {
            if n > 0 {
                offset = offset.saturating_add(n as u64);
                let text = String::from_utf8_lossy(&buf);
                let safe = sanitize_log_stream_chunk(&text);
                let _ = std::io::stdout().write_all(safe.as_bytes());
                let _ = std::io::stdout().flush();
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn pick_available_dashboard_addr() -> Option<String> {
    for port in 18080u16..=18099u16 {
        let candidate = SocketAddr::from(([127, 0, 0, 1], port));
        if std::net::TcpListener::bind(candidate).is_ok() {
            return Some(candidate.to_string());
        }
    }
    None
}

fn run_background_start(data_dir: &Path, forward_args: &[String]) -> Result<(), String> {
    fs::create_dir_all(data_dir)
        .map_err(|err| format!("failed to create data dir {}: {err}", data_dir.display()))?;
    let log_path = data_dir.join(LOG_FILE_NAME);
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|err| format!("failed to open log file {}: {err}", log_path.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|err| format!("failed to clone log handle: {err}"))?;

    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to locate fluxd-rust executable: {err}"))?;

    let has_dashboard = forward_args
        .iter()
        .any(|a| a == "--dashboard-addr" || a.starts_with("--dashboard-addr="));
    let mut cmd = Command::new(exe);
    cmd.args(forward_args).arg("--headless");
    let chosen_dashboard = if !has_dashboard {
        let picked = pick_available_dashboard_addr();
        if let Some(ref addr) = picked {
            cmd.args(["--dashboard-addr", addr.as_str()]);
        }
        picked
    } else {
        None
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .map_err(|err| format!("failed to start background node: {err}"))?;

    let pid = child.id();
    let deadline = Instant::now() + Duration::from_millis(450);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "Flux node exited immediately ({status}). Check logs:\n  fluxd-rust logs   (file: {})",
                log_path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    println!(
        "{} Flux node started in background (PID {})",
        green("OK"),
        bold(&pid.to_string())
    );
    if let Some(ref dash) = chosen_dashboard {
        println!("  Dashboard: http://{dash}");
    }
    println!("  Logs:      {}", log_path.display());
    println!("  Status:    {}", bold("fluxd-rust status"));
    println!("  Stop:      {}", bold("fluxd-rust stop"));
    Ok(())
}

fn systemd_quote_arg(path: &Path) -> Result<String, String> {
    let raw = path.to_string_lossy();
    if raw.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return Err(format!(
            "systemd unit path contains forbidden control character: {}",
            path.display()
        ));
    }
    let needs_quotes = raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '%'));
    if !needs_quotes {
        return Ok(raw.into_owned());
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Ok(out)
}

fn render_systemd_unit(
    bin_path: &Path,
    data_dir: &Path,
    lite: bool,
    system: bool,
) -> Result<String, String> {
    let mode_flag = if lite { " --lite" } else { "" };
    let quoted_bin = systemd_quote_arg(bin_path)?;
    let quoted_data = systemd_quote_arg(data_dir)?;
    let wanted_by = if system {
        "multi-user.target"
    } else {
        "default.target"
    };
    let system_user_block = if system {
        let user = std::env::var("SUDO_USER")
            .ok()
            .filter(|u| {
                !u.is_empty()
                    && u != "root"
                    && u.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            })
            .unwrap_or_else(|| "fluxd".to_string());
        format!(
            "User={user}\n\
Group={user}\n\
ProtectHome=read-only\n"
        )
    } else {
        String::new()
    };
    Ok(format!(
        "[Unit]\n\
Description=fluxd-rust — Pure-Rust Flux Blockchain Node\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
Type=simple\n\
{system_user_block}ExecStart={quoted_bin} start --headless{mode_flag} --data-dir {quoted_data}\n\
Restart=on-failure\n\
RestartSec=5\n\
TimeoutStopSec=90\n\
KillSignal=SIGINT\n\
LimitNOFILE=65536\n\
UMask=0077\n\
NoNewPrivileges=true\n\
PrivateTmp=true\n\
PrivateDevices=yes\n\
ProtectSystem=strict\n\
ProtectKernelTunables=yes\n\
ProtectKernelModules=yes\n\
ProtectControlGroups=yes\n\
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX\n\
ReadWritePaths={quoted_data}\n\
\n\
[Install]\n\
WantedBy={wanted_by}\n"
    ))
}

fn run_install_service(
    data_dir: &Path,
    lite: bool,
    system: bool,
    output: Option<&Path>,
    dry_run: bool,
) -> Result<(), String> {
    let bin_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fluxd-rust"));
    let unit = render_systemd_unit(&bin_path, data_dir, lite, system)?;
    if dry_run {
        print!("{unit}");
        return Ok(());
    }

    let target = if let Some(path) = output {
        path.to_path_buf()
    } else if system {
        PathBuf::from("/etc/systemd/system/fluxd-rust.service")
    } else {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is not set; pass --output <path>".to_string())?;
        home.join(".config/systemd/user/fluxd-rust.service")
    };

    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    fs::write(&target, &unit)
        .map_err(|err| format!("failed to write {}: {err}", target.display()))?;

    println!("{} Installed systemd service unit:", green("✓"));
    println!("  {}", target.display());
    println!();
    if system {
        println!("Enable and start:");
        println!("  sudo systemctl daemon-reload");
        println!("  sudo systemctl enable --now fluxd-rust");
    } else {
        println!("Enable and start:");
        println!("  systemctl --user daemon-reload");
        println!("  systemctl --user enable --now fluxd-rust");
    }
    Ok(())
}

fn run_ssp_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let sub = subcommand.to_ascii_lowercase();

    if sub == "send" {
        let mut positional = Vec::new();
        let mut no_wait = false;
        for a in args {
            if a == "--no-wait" {
                no_wait = true;
            } else {
                positional.push(a.clone());
            }
        }
        if positional.len() < 2 || positional.len() > 3 {
            return Err(
                "usage: fluxd-rust ssp send <to_address> <amount> [fee] [--no-wait]".to_string(),
            );
        }
        let mut params = vec![json!(positional[0]), parse_rpc_param(&positional[1])];
        if let Some(fee) = positional.get(2) {
            params.push(parse_rpc_param(fee));
        } else {
            params.push(Value::Null);
        }
        params.push(Value::Bool(true)); // post_to_relay = true

        let sent = rpc_call(&endpoint, "sspsend", Value::Array(params))?;
        if opts.json && no_wait {
            println!(
                "{}",
                serde_json::to_string_pretty(&sent).unwrap_or_else(|_| sent.to_string())
            );
            return Ok(());
        }
        if !opts.json {
            println!("{}", bold(&cyan("SSP 2-of-2 Send")));
            if let Some(from) = sent.get("fromAddress").and_then(|v| v.as_str()) {
                println!("  From:   {from}");
            }
            if let Some(to) = sent.get("toAddress").and_then(|v| v.as_str()) {
                println!("  To:     {to}");
            }
            if let Some(amt) = sent.get("amount").and_then(|v| v.as_f64()) {
                let fee = sent.get("fee").and_then(|v| v.as_f64()).unwrap_or(0.0);
                println!(
                    "  Amount: {} FLUX  (fee {:.8} FLUX)",
                    green(&format!("{amt:.8}")),
                    fee
                );
            }
            if let Some(relay) = sent.get("relayUrl").and_then(|v| v.as_str()) {
                println!("  Relay:  {}", cyan(relay));
            }
        }
        if no_wait {
            if !opts.json {
                println!(
                    "\n  {}",
                    yellow("Sent to relay! Tap Approve on your SSP Key phone app.")
                );
            }
            return Ok(());
        }

        if !opts.json {
            println!(
                "\n  {} Waiting for approval on your SSP Key phone app (Ctrl+C to stop)...",
                yellow("◐")
            );
        }
        let started = std::time::Instant::now();
        let timeout = Duration::from_secs(120);
        while started.elapsed() < timeout {
            std::thread::sleep(Duration::from_secs(2));
            let poll = rpc_call(&endpoint, "ssppollaction", Value::Array(vec![]))?;
            match poll.get("status").and_then(|v| v.as_str()).unwrap_or("") {
                "approved" => {
                    if opts.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&poll)
                                .unwrap_or_else(|_| poll.to_string())
                        );
                    } else {
                        let txid = crate::p2p::sanitize_terminal_text(
                            poll.get("txid").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        let via = crate::p2p::sanitize_terminal_text(
                            poll.get("broadcast")
                                .and_then(|v| v.as_str())
                                .unwrap_or("phone"),
                        );
                        println!(
                            "  {} Approved & broadcast ({via})! txid: {}",
                            green("✓"),
                            green(&txid)
                        );
                    }
                    return Ok(());
                }
                "rejected" => {
                    let reason = crate::p2p::sanitize_terminal_text(
                        poll.get("reason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Rejected on SSP Key phone"),
                    );
                    return Err(reason);
                }
                _ => {}
            }
        }
        return Err(
            "timed out after 120s waiting for SSP Key phone approval (you can still approve in the app or run `fluxd-rust rpc ssppollaction`)".to_string(),
        );
    }

    if sub == "pair"
        && (args.is_empty() || (args.len() == 1 && (args[0] == "--wait" || args[0] == "poll")))
    {
        let wait_mode = args.is_empty() || args[0] == "--wait";
        let started = std::time::Instant::now();
        let timeout = Duration::from_secs(120);
        let mut announced_btc = false;
        loop {
            let val = rpc_call(&endpoint, "ssppair", Value::Array(vec![json!("poll")]))?;
            let paired_id = val
                .get("pairedIdentity")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let paired_flux = val
                .get("pairedFlux")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if paired_flux || !wait_mode || started.elapsed() >= timeout {
                if opts.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                    );
                    return Ok(());
                }
                print_ssp_status_summary(&val);
                return Ok(());
            }
            if paired_id && !announced_btc {
                announced_btc = true;
                if !opts.json {
                    println!(
                        "  {} BTC identity paired! Sent one-tap Flux sync request to your SSP Key phone...",
                        green("✓")
                    );
                }
            } else if !announced_btc && started.elapsed() < Duration::from_secs(3) && !opts.json {
                println!(
                    "  {} Waiting for SSP Key phone scan (Ctrl+C to stop)...",
                    yellow("◐")
                );
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    if sub == "align-hd" {
        let mut force_if_funded = false;
        for a in args {
            if a == "--force-if-funded" {
                force_if_funded = true;
            } else {
                return Err("usage: fluxd-rust ssp align-hd [--force-if-funded]".to_string());
            }
        }
        let val = rpc_call(
            &endpoint,
            "alignssptohd",
            Value::Array(vec![json!(force_if_funded)]),
        )?;
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
            );
            return Ok(());
        }
        println!("{}", bold(&cyan("SSP 2-of-2 Aligned to Unified HD Seed")));
        if let Some(fp) = val.get("hdFingerprint").and_then(|v| v.as_str()) {
            println!("  HD fingerprint: {}", green(fp));
        }
        if val
            .get("requiresRepair")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            println!(
                "  {}",
                yellow(
                    "Note: Previous phone pairing was archived; scan the new Pairing QR in SSP Key to re-pair."
                )
            );
        }
        if let Some(bak) = val.get("backupFile").and_then(|v| v.as_str()) {
            println!(
                "  Backup saved:   {}",
                crate::p2p::sanitize_terminal_text(bak)
            );
        }
        return Ok(());
    }

    let (method, params): (&str, Vec<Value>) = match sub.as_str() {
        "status" => ("sspstatus", vec![]),
        "init" => ("sspinit", args.iter().take(1).map(|s| json!(s)).collect()),
        "pair" => ("ssppair", args.iter().take(2).map(|s| json!(s)).collect()),
        "relay" => {
            let url = args.first().ok_or_else(|| {
                "usage: fluxd-rust ssp relay <public | local | https://your-relay>".to_string()
            })?;
            ("sspsetrelay", vec![json!(url)])
        }
        other => {
            return Err(format!(
                "unknown ssp subcommand '{other}' (expected: status | init [relay] | pair [--wait | poll | <btc_xpub> [flux_xpub]] | send <to> <amount> [fee] | relay <url> | align-hd [--force-if-funded])"
            ));
        }
    };

    let val = rpc_call(&endpoint, method, Value::Array(params))?;
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        );
        return Ok(());
    }
    print_ssp_status_summary(&val);
    Ok(())
}

fn print_ssp_status_summary(val: &Value) {
    println!("{}", bold(&cyan("SSP 2-of-2 Multisig Wallet")));
    if let Some(relay) = val.get("relayUrl").and_then(|v| v.as_str()) {
        println!("  Relay:          {}", cyan(relay));
    }
    if let Some(local) = val.get("builtInRelay").and_then(|v| v.as_str()) {
        println!("  Built-in relay: {}", green(local));
    }
    if let Some(id) = val.get("walletIdentity").and_then(|v| v.as_str()) {
        println!("  Wallet ID:      {id}");
    }
    if let Some(wk) = val.get("wkIdentity").and_then(|v| v.as_str()) {
        println!("  Paired wkID:    {}", green(wk));
    }
    if let Some(bal) = val.get("balance").and_then(|v| v.as_f64()) {
        println!("  Balance:        {} FLUX", green(&format!("{bal:.8}")));
    }
    if let Some(paired) = val.get("pairedFlux").and_then(|v| v.as_bool()) {
        let badge = if paired {
            green("PAIRED (ready for 2-of-2 Flux)")
        } else {
            yellow("NOT PAIRED (scan QR in SSP Key mobile app)")
        };
        println!("  Flux status:    {badge}");
    }
    if let Some(qr) = val.get("identityPairingQr").and_then(|v| v.as_str()) {
        println!("  Step 1 QR:      {qr}");
    }
    if let Some(qr) = val.get("fluxPairingQr").and_then(|v| v.as_str()) {
        println!("  Step 2 QR:      {qr}");
    }
    if let Some(addrs) = val.get("fluxAddresses").and_then(|v| v.as_array()) {
        if !addrs.is_empty() {
            println!("  2-of-2 Addrs:");
            for a in addrs {
                let idx = a.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let addr = a.get("address").and_then(|v| v.as_str()).unwrap_or("");
                println!("    [{idx}] {}", green(addr));
            }
        }
    }
    if let Some(hint) = val.get("instructions").and_then(|v| v.as_str()) {
        println!("\n  {}", dim(hint));
    }
}

#[cfg(unix)]
fn warn_if_secret_file_too_open(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            eprintln!(
                "WARNING: '{}' has group/world permissions ({mode:03o}); restrict it with `chmod 600`.",
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_secret_file_too_open(_path: &Path) {}

fn run_wallet_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let sub = subcommand.to_ascii_lowercase();
    match sub.as_str() {
        "info" | "status" => {
            let hd = rpc_call(&endpoint, "gethdinfo", Value::Array(Vec::new()))?;
            let info = rpc_call(&endpoint, "getwalletinfo", Value::Array(Vec::new()))?;
            if opts.json {
                let merged = json!({ "hd": hd, "wallet": info });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&merged).unwrap_or_else(|_| merged.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("Flux HD Wallet Summary")));
            let hd_enabled = hd.get("hd_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let fp = hd
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            let encrypted = hd.get("encrypted").and_then(|v| v.as_bool()).unwrap_or(false);
            let locked = hd.get("locked").and_then(|v| v.as_bool()).unwrap_or(false);
            let backed_up = hd
                .get("seed_backed_up")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let imported = hd
                .get("imported_keys")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let retired_seeds = hd
                .get("retired_seed_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let pq_status = hd
                .get("pq_vault_seed_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let ssp_status = hd
                .get("ssp_vault_seed_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let bal = info.get("balance").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let enc_label = if !encrypted {
                yellow("Unencrypted (run: fluxd-rust wallet encrypt)")
            } else if locked {
                green("Encrypted · Locked")
            } else {
                cyan("Encrypted · Unlocked")
            };
            let backup_label = if backed_up {
                green("Backed Up")
            } else {
                yellow("Not Backed Up (run: fluxd-rust wallet seed)")
            };
            println!("  Balance:        {} FLUX", green(&format!("{bal:.8}")));
            println!("  Encryption:     {enc_label}");
            println!(
                "  HD Seed:        {}",
                if hd_enabled {
                    format!("BIP-39 HD · fingerprint {fp} · {backup_label}")
                } else {
                    "Legacy non-HD wallet".to_string()
                }
            );
            if hd_enabled {
                let pq_desc = match pq_status {
                    "covered" => green("Covered by HD seed"),
                    "derived_on_first_use" => dim("Derives from HD seed on first use"),
                    "separate_seed" => yellow("Separate hash vault sub-seed (back up pq_vault.json / pq seed)"),
                    _ => dim(pq_status),
                };
                let ssp_desc = match ssp_status {
                    "covered" => green("Covered by HD seed"),
                    "derived_on_first_use" => dim("Derives from HD seed on first use"),
                    "separate_seed" => yellow("Separate SSP seed (back up ssp_vault.json)"),
                    _ => dim(ssp_status),
                };
                println!("  Hash Vaults:    {pq_desc}");
                println!("  SSP 2-of-2:     {ssp_desc}");
            }
            if retired_seeds > 0 {
                println!(
                    "  Retired Seeds:  {} pre-encryption seed(s) stored (run: fluxd-rust wallet seed --include-retired)",
                    yellow(&retired_seeds.to_string())
                );
            }
            if imported > 0 {
                println!(
                    "  Imported Keys:  {imported} standalone key(s) (back up wallet.dat as well)"
                );
            }
            if let Some(alert) = hd.get("integrity_alert").and_then(|v| v.as_str()) {
                println!("  INTEGRITY ALERT: {}", yellow(alert));
            }
            Ok(())
        }
        "seed" => {
            let mut allow_unencrypted = false;
            let mut confirm_backup = false;
            let mut include_retired = false;
            for arg in args {
                match arg.as_str() {
                    "--allow-unencrypted" => allow_unencrypted = true,
                    "--confirm" => confirm_backup = true,
                    "--include-retired" => include_retired = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust wallet seed [--allow-unencrypted] [--confirm] [--include-retired])"
                        ));
                    }
                }
            }
            if !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to fetch the wallet recovery phrase over unencrypted HTTP from non-loopback RPC endpoint {}. Run locally on loopback or over an SSH tunnel.",
                    endpoint.addr
                ));
            }
            let params = if include_retired {
                vec![json!(allow_unencrypted), json!(true)]
            } else if allow_unencrypted {
                vec![json!(true)]
            } else {
                Vec::new()
            };
            let val = rpc_call(&endpoint, "getwalletseed", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let fp = val
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("--------");
            let word_count = val
                .get("word_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(24);
            println!(
                "{}",
                bold(&cyan(&format!(
                    "Unified {word_count}-Word Wallet Seed (BIP-39 · fingerprint {fp})"
                )))
            );
            if let Some(words) = val.get("words").and_then(|v| v.as_array()) {
                let list: Vec<&str> = words.iter().filter_map(|w| w.as_str()).collect();
                if !list.is_empty() {
                    println!(
                        "\n  {}",
                        bold("Write these words down offline in exact order (never share):")
                    );
                    let rows = list.len().div_ceil(4);
                    for row in 0..rows {
                        let mut cols = Vec::with_capacity(4);
                        for col in 0..4 {
                            let idx = col * rows + row;
                            if idx < list.len() {
                                cols.push(format!("{:>2}. {:<12}", idx + 1, yellow(list[idx])));
                            }
                        }
                        println!("    {}", cols.join("  "));
                    }
                    println!();
                }
            }
            let pq_covered = val
                .get("pq_vault_covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let ssp_covered = val
                .get("ssp_vault_covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut covers = vec![
                "Transparent (m/44'/19167'/0')",
                "Sapling (m/32'/19167'/0')",
            ];
            let mut separate = Vec::new();
            if pq_covered {
                covers.push("Hash Vaults");
            } else {
                separate.push("Hash Vaults (separate sub-seed)");
            }
            if ssp_covered {
                covers.push("local SSP co-signer half");
            } else {
                separate.push("SSP 2-of-2 (uses separate seed)");
            }
            println!("  Covers:         {}.", covers.join(", "));
            if !separate.is_empty() {
                println!(
                    "  Not Covered:    {}",
                    yellow(&separate.join("; "))
                );
            }
            if let Some(retired) = val.get("retired_seeds").and_then(|v| v.as_array()) {
                if !retired.is_empty() {
                    println!(
                        "\n  {}",
                        bold(&yellow("Retired Pre-Encryption Seed(s):"))
                    );
                    for entry in retired {
                        let rfp = entry
                            .get("fingerprint")
                            .and_then(|v| v.as_str())
                            .unwrap_or("--------");
                        let rphrase = entry
                            .get("mnemonic")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        println!("    [{rfp}] {rphrase}");
                    }
                }
            } else {
                let retired_count = val
                    .get("retired_seed_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if retired_count > 0 {
                    println!(
                        "  Retired Seeds:  {} pre-encryption seed(s) present (pass --include-retired to export)",
                        yellow(&retired_count.to_string())
                    );
                }
            }
            if confirm_backup {
                let _ = rpc_call(&endpoint, "confirmwalletseedbackup", Value::Array(Vec::new()))?;
                println!("  Backup Status:  {}", green("Marked as backed up"));
            }
            Ok(())
        }
        "restore" => {
            let mut read_stdin = false;
            let mut seed_file: Option<PathBuf> = None;
            let mut passphrase_file: Option<PathBuf> = None;
            let mut birthday_height: u32 = 0;
            let mut gap_limit: u32 = crate::hd_wallet::DEFAULT_HD_GAP_LIMIT;
            let mut force = false;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--stdin" => read_stdin = true,
                    "--seed-file" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing path for --seed-file".to_string())?;
                        seed_file = Some(PathBuf::from(v));
                    }
                    "--passphrase-file" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing path for --passphrase-file".to_string())?;
                        passphrase_file = Some(PathBuf::from(v));
                    }
                    "--birthday" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing height for --birthday".to_string())?;
                        birthday_height = v
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --birthday '{v}'"))?;
                    }
                    "--gap-limit" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing value for --gap-limit".to_string())?;
                        gap_limit = v
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --gap-limit '{v}'"))?;
                    }
                    "--force" => force = true,
                    other => {
                        return Err(format!(
                            "unexpected argument '{other}' (never pass a seed phrase on argv; use --stdin or --seed-file <path>)"
                        ));
                    }
                }
                i += 1;
            }
            if !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to send a recovery seed over unencrypted HTTP to non-loopback RPC endpoint {}. Run locally on loopback or over an SSH tunnel.",
                    endpoint.addr
                ));
            }
            let mut mnemonic = if let Some(path) = seed_file {
                if read_stdin {
                    return Err("cannot combine --seed-file with --stdin".to_string());
                }
                warn_if_secret_file_too_open(&path);
                let mut raw = fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read --seed-file '{}': {e}", path.display()))?;
                let trimmed = raw.trim().to_string();
                raw.zeroize();
                trimmed
            } else if read_stdin {
                if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    return Err(
                        "Refusing to read a recovery seed phrase from an interactive terminal (input would echo). Pipe via stdin, use --seed-file <path>, or use the TUI Restore modal."
                            .to_string(),
                    );
                }
                let mut raw = String::new();
                std::io::stdin()
                    .read_to_string(&mut raw)
                    .map_err(|e| format!("failed to read recovery seed from stdin: {e}"))?;
                let trimmed = raw.trim().to_string();
                raw.zeroize();
                trimmed
            } else {
                return Err(
                    "provide recovery phrase via --stdin or --seed-file <path> (never on argv)"
                        .to_string(),
                );
            };
            if mnemonic.is_empty() {
                return Err("recovery seed phrase was empty".to_string());
            }
            let mut passphrase = if let Some(path) = passphrase_file {
                warn_if_secret_file_too_open(&path);
                let mut raw = fs::read_to_string(&path).map_err(|e| {
                    format!("failed to read --passphrase-file '{}': {e}", path.display())
                })?;
                let trimmed = raw.trim_end_matches(&['\r', '\n'][..]).to_string();
                raw.zeroize();
                trimmed
            } else {
                String::new()
            };
            let params = vec![
                json!(mnemonic),
                json!(passphrase),
                json!(birthday_height),
                json!(gap_limit),
                json!(force),
            ];
            mnemonic.zeroize();
            passphrase.zeroize();
            let val = rpc_call(&endpoint, "restorewalletseed", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let fp = val
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("--------");
            let recv = val
                .get("receive_keys_derived")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let chg = val
                .get("change_keys_derived")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let start_h = val
                .get("rescan_start_height")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let stop_h = val
                .get("rescan_stop_height")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            println!("{}", bold(&cyan("HD Wallet Restored")));
            println!("  Fingerprint:    {}", green(fp));
            println!("  Derived Keys:   {recv} receive + {chg} change + Sapling account 0");
            println!("  Rescan Range:   height {start_h}..{stop_h}");
            if let Some(bak) = val.get("backup_path").and_then(|v| v.as_str()) {
                println!("  Prior Backup:   {}", dim(bak));
            }
            if let Some(warnings) = val.get("warnings").and_then(|v| v.as_array()) {
                for w in warnings.iter().filter_map(|v| v.as_str()) {
                    println!("  WARNING:        {}", yellow(w));
                }
            }
            Ok(())
        }
        "encrypt" => {
            let mut read_stdin = false;
            for arg in args {
                match arg.as_str() {
                    "--stdin" => read_stdin = true,
                    other => {
                        return Err(format!(
                            "unexpected argument '{other}' (expected: fluxd-rust wallet encrypt --stdin)"
                        ));
                    }
                }
            }
            if !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to send a wallet passphrase over unencrypted HTTP to non-loopback RPC endpoint {}.",
                    endpoint.addr
                ));
            }
            if !read_stdin {
                return Err(
                    "pass the wallet passphrase via --stdin (or use the TUI [Encrypt Wallet] modal)"
                        .to_string(),
                );
            }
            if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return Err(
                    "Refusing to read a wallet passphrase from an interactive terminal (input would echo). Pipe from a file or password manager, or use the TUI [Encrypt Wallet] modal."
                        .to_string(),
                );
            }
            let mut raw = String::new();
            std::io::stdin()
                .read_to_string(&mut raw)
                .map_err(|e| format!("failed to read passphrase from stdin: {e}"))?;
            let mut pass = raw.trim_end_matches(&['\r', '\n'][..]).to_string();
            raw.zeroize();
            let params = vec![json!(pass)];
            pass.zeroize();
            let _ = rpc_call(&endpoint, "encryptwallet", Value::Array(params))?;
            println!(
                "{}",
                green("Wallet encrypted. Unlock and run `fluxd-rust wallet seed` to verify and back up your recovery phrase.")
            );
            Ok(())
        }
        "backup" => {
            let Some(dest) = args.first() else {
                return Err("expected: fluxd-rust wallet backup <new-directory>".to_string());
            };
            let _ = rpc_call(&endpoint, "backupwallet", Value::Array(vec![json!(dest)]))?;
            println!("{}", green(&format!("Wallet recovery bundle written to {dest}")));
            Ok(())
        }
        "rekey" => {
            let mut read_stdin = false;
            let mut rotate_dek = false;
            for arg in args {
                match arg.as_str() {
                    "--stdin" => read_stdin = true,
                    "--rotate-dek" => rotate_dek = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust wallet rekey --stdin [--rotate-dek])"
                        ));
                    }
                }
            }
            if !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to send wallet passphrases over unencrypted HTTP to non-loopback RPC endpoint {}.",
                    endpoint.addr
                ));
            }
            if !read_stdin {
                return Err(
                    "pass old and new passphrases as two newline-separated lines on --stdin"
                        .to_string(),
                );
            }
            if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return Err(
                    "Refusing to read wallet passphrases from an interactive terminal (input would echo). Pipe from a file or password manager."
                        .to_string(),
                );
            }
            let mut raw = String::new();
            std::io::stdin()
                .read_to_string(&mut raw)
                .map_err(|e| format!("failed to read passphrases from stdin: {e}"))?;
            let mut lines = raw.lines();
            let mut old_pass = lines.next().unwrap_or_default().to_string();
            let mut new_pass = lines.next().unwrap_or_default().to_string();
            raw.zeroize();
            if old_pass.is_empty() || new_pass.is_empty() {
                old_pass.zeroize();
                new_pass.zeroize();
                return Err(
                    "expected two lines on stdin: old passphrase on line 1, new passphrase on line 2"
                        .to_string(),
                );
            }
            let params = vec![json!(old_pass), json!(new_pass), json!(rotate_dek)];
            old_pass.zeroize();
            new_pass.zeroize();
            let _ = rpc_call(&endpoint, "walletpassphrasechange", Value::Array(params))?;
            if rotate_dek {
                println!(
                    "{}",
                    green("Wallet passphrase changed with full DEK rotation across wallet.dat and sidecars.")
                );
            } else {
                println!("{}", green("Wallet passphrase changed."));
            }
            Ok(())
        }
        "upgrade-hd" => {
            if !args.is_empty() {
                return Err(format!(
                    "unexpected argument '{}' (expected: fluxd-rust wallet upgrade-hd)",
                    args[0]
                ));
            }
            let res = rpc_call(&endpoint, "upgradewallettohd", Value::Array(vec![]))?;
            let fp = res
                .get("fingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let legacy_t = res
                .get("legacy_transparent_keys_preserved")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let legacy_z = res
                .get("legacy_sapling_keys_preserved")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let pq_cov = res
                .get("pq_vault_covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let ssp_cov = res
                .get("ssp_vault_covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            println!(
                "{}",
                green(&format!(
                    "Legacy wallet upgraded to unified 24-word BIP-39 HD seed (fingerprint {fp})."
                ))
            );
            println!(
                "  Preserved keys: {legacy_t} transparent, {legacy_z} Sapling"
            );
            println!(
                "  Sidecar coverage: hash vaults={}, SSP 2-of-2={}",
                if pq_cov { "covered" } else { "separate" },
                if ssp_cov { "covered" } else { "separate" }
            );
            if let Some(backup) = res.get("backup_path").and_then(|v| v.as_str()) {
                println!(
                    "  Pre-upgrade backup: {}",
                    crate::p2p::sanitize_terminal_text(backup)
                );
            }
            if let Some(warnings) = res.get("warnings").and_then(|v| v.as_array()) {
                for w in warnings {
                    if let Some(msg) = w.as_str() {
                        println!(
                            "  {} {}",
                            yellow("Warning:"),
                            crate::p2p::sanitize_terminal_text(msg)
                        );
                    }
                }
            }
            println!(
                "{}",
                cyan("Run `fluxd-rust wallet seed` (or press B in the TUI) to reveal and back up your 24-word recovery phrase.")
            );
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("{}", bold(&cyan("Flux HD Wallet CLI")));
            println!("  fluxd-rust wallet info");
            println!("  fluxd-rust wallet seed [--allow-unencrypted] [--confirm] [--include-retired]");
            println!("  fluxd-rust wallet upgrade-hd");
            println!(
                "  fluxd-rust wallet restore --stdin | --seed-file <path> [--passphrase-file <path>] [--birthday <h>] [--gap-limit <n>] [--force]"
            );
            println!("  fluxd-rust wallet encrypt --stdin");
            println!("  fluxd-rust wallet backup <new-directory>");
            println!("  fluxd-rust wallet --network <network> --data-dir <new-directory> restore-bundle <bundle>");
            println!("  fluxd-rust wallet rekey --stdin [--rotate-dek]");
            Ok(())
        }
        other => Err(format!(
            "unknown wallet subcommand '{other}' (expected: info, seed, upgrade-hd, restore, restore-bundle, encrypt, backup, rekey)"
        )),
    }
}

fn run_pq_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    let endpoint = resolve_rpc_endpoint(opts)?;
    let sub = subcommand.to_ascii_lowercase();
    match sub.as_str() {
        "seed" | "backup" => {
            let mut generate_new = false;
            let mut allow_unencrypted = false;
            for arg in args {
                match arg.as_str() {
                    "--new" | "--rotate" | "new" => generate_new = true,
                    "--allow-unencrypted" => allow_unencrypted = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq seed [--new] [--allow-unencrypted])"
                        ));
                    }
                }
            }
            if !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to fetch a Hash Vault master seed over unencrypted HTTP from non-loopback RPC endpoint {}. Run locally on loopback or over an SSH tunnel.",
                    endpoint.addr
                ));
            }
            let params = if allow_unencrypted {
                vec![json!(generate_new), json!(false), json!(true)]
            } else if generate_new {
                vec![json!(true)]
            } else {
                Vec::new()
            };
            let val = rpc_call(&endpoint, "getpqseed", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let title = if val
                .get("rotated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                "New Hash Vault Sub-Seed Generated (BIP-39 24-Word)"
            } else {
                "Hash Vault Backup (24-word seed)"
            };
            println!("{}", bold(&cyan(title)));
            if let Some(words) = val.get("words").and_then(|v| v.as_array()) {
                let list: Vec<&str> = words.iter().filter_map(|w| w.as_str()).collect();
                if list.len() == 24 {
                    println!(
                        "\n  {}",
                        bold("24-Word Recovery Phrase (write down offline):")
                    );
                    for row in 0..6 {
                        let mut cols = Vec::with_capacity(4);
                        for col in 0..4 {
                            let idx = col * 6 + row;
                            cols.push(format!("{:>2}. {:<12}", idx + 1, yellow(list[idx])));
                        }
                        println!("    {}", cols.join("  "));
                    }
                    println!();
                }
            }
            if let Some(seed) = val.get("masterSeedHex").and_then(|v| v.as_str()) {
                println!("  Raw Hex Seed:   {}", dim(seed));
            }
            let det = val
                .get("deterministicVaults")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let leg = val
                .get("legacyRandomVaults")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let next_s = val
                .get("nextSingleIndex")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let next_m = val
                .get("nextMultisigIndex")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!(
                "  Deterministic:  {det} vault(s) (next 1-of-1 index: #{next_s}, next 2-of-2 index: #{next_m})"
            );
            if leg > 0 {
                println!(
                    "  Legacy Random:  {} vault(s) (back up wallet.dat + pq_vault.json separately)",
                    yellow(&leg.to_string())
                );
            }
            if let Some(path) = val.get("vaultFile").and_then(|v| v.as_str()) {
                println!("  Vault File:     {}", dim(path));
            }
            if let Some(w) = val.get("backupWarning").and_then(|v| v.as_str()) {
                println!("\n  {} {w}", yellow("WARNING:"));
            }
            println!(
                "  {} fluxd-rust pq recover \"<24-word phrase or 64-hex>\"",
                dim("Recover on a fresh machine:")
            );
            println!(
                "  {} fluxd-rust pq seed --new",
                dim("Generate a brand-new hash vault seed:")
            );
            return Ok(());
        }
        "list" | "ls" | "balance" | "bal" => {
            let mut include_archived = false;
            for arg in args {
                match arg.as_str() {
                    "--all" | "--archived" | "-a" => include_archived = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq {sub} [--all])"
                        ));
                    }
                }
            }
            let val = rpc_call(
                &endpoint,
                "listpqvaults",
                Value::Array(vec![json!(include_archived)]),
            )?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let confirmed = val
                .get("totalConfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let unconfirmed = val
                .get("totalUnconfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let active = val.get("activeCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let archived = val
                .get("archivedCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if matches!(sub.as_str(), "balance" | "bal") {
                println!("{}", bold(&cyan("Hash Vaults Balance")));
                println!("  Confirmed:    {} FLUX", green(&format!("{confirmed:.8}")));
                println!("  Unconfirmed:  {unconfirmed:.8} FLUX");
                println!("  Vaults:       {active} active · {archived} archived");
                if let Some(message) = vault_status::balance_warning(&val) {
                    println!("  {}", red(message));
                }
                return Ok(());
            }
            println!(
                "{} ({} active · {} archived · {} FLUX)",
                bold(&cyan("Hash Vaults")),
                active,
                archived,
                green(&format!("{:.8}", confirmed + unconfirmed))
            );
            if let Some(arr) = val.get("vaults").and_then(|v| v.as_array()) {
                if arr.is_empty() {
                    println!("  No hash vaults yet. To create one, run fluxd-rust pq new");
                }
                for row in arr {
                    let kind = row
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pq_1of1");
                    let addr = row.get("address").and_then(|v| v.as_str()).unwrap_or("");
                    let conf = row.get("confirmed").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let unconf = row
                        .get("unconfirmed")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let is_arch = row
                        .get("archived")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let spent = row.get("spentTxid").and_then(|v| v.as_str());
                    let tag = if kind == "pq_2of2_multisig" {
                        "2of2"
                    } else {
                        "1of1"
                    };
                    let idx_str = row
                        .get("derivationIndex")
                        .and_then(|v| v.as_u64())
                        .map(|n| format!(" #{n}"))
                        .unwrap_or_default();
                    let status_tag = if spent.is_some() {
                        yellow(" [SPENT]")
                    } else if is_arch {
                        dim(" [ARCHIVED]")
                    } else {
                        String::new()
                    };
                    println!(
                        "  [{tag}{idx_str}] {}  {:.8} FLUX{}",
                        green(addr),
                        conf + unconf,
                        status_tag
                    );
                    vault_status::print_warnings(row);
                }
            }
            return Ok(());
        }
        "recover" | "restore" => {
            let mut seed_tokens: Vec<String> = Vec::new();
            let mut read_stdin = false;
            let mut seed_file: Option<PathBuf> = None;
            let mut gap_limit: u32 = 20;
            let mut force_count: u32 = 0;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--stdin" => {
                        read_stdin = true;
                    }
                    "--seed-file" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing path for --seed-file".to_string())?;
                        seed_file = Some(PathBuf::from(v));
                    }
                    "--gap-limit" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing value for --gap-limit".to_string())?;
                        gap_limit = v
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --gap-limit '{v}'"))?;
                    }
                    "--count" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing value for --count".to_string())?;
                        force_count = v
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --count '{v}'"))?;
                    }
                    other if other.starts_with("--") => {
                        return Err(format!(
                            "unknown option '{other}' (expected: pq recover [--seed-file <path> | --stdin | \"24-word phrase\"] [--gap-limit N] [--count N])"
                        ));
                    }
                    pos => {
                        seed_tokens.push(pos.to_string());
                    }
                }
                i += 1;
            }
            let seed_input = if let Some(path) = seed_file {
                if read_stdin || !seed_tokens.is_empty() {
                    return Err(
                        "cannot combine --seed-file with --stdin or positional seed arguments"
                            .to_string(),
                    );
                }
                warn_if_secret_file_too_open(&path);
                let mut raw = fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read --seed-file '{}': {e}", path.display()))?;
                let trimmed = raw.trim().to_string();
                raw.zeroize();
                if trimmed.is_empty() {
                    return Err(
                        "seed file was empty; expected 24-word BIP-39 phrase or hex seed"
                            .to_string(),
                    );
                }
                Some(trimmed)
            } else if read_stdin {
                if !seed_tokens.is_empty() {
                    return Err(
                        "cannot combine --stdin with a positional seed argument".to_string()
                    );
                }
                if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    return Err(
                        "Refusing to read a hash vault recovery seed from an interactive terminal (input would echo). Pipe via stdin or use --seed-file <path>."
                            .to_string(),
                    );
                }
                let mut raw = String::new();
                std::io::stdin()
                    .read_to_string(&mut raw)
                    .map_err(|e| format!("failed to read hash vault seed from stdin: {e}"))?;
                let trimmed = raw.trim().to_string();
                raw.zeroize();
                if trimmed.is_empty() {
                    return Err(
                        "stdin was empty; expected 24-word BIP-39 phrase or hex seed".to_string(),
                    );
                }
                Some(trimmed)
            } else if seed_tokens.is_empty() {
                None
            } else {
                eprintln!(
                    "WARNING: Passing a recovery seed via command-line arguments exposes it in shell history and process listings. Use --stdin or --seed-file <path> instead."
                );
                Some(seed_tokens.join(" "))
            };
            if seed_input.is_some() && !endpoint.addr.ip().is_loopback() {
                return Err(format!(
                    "Refusing to send a hash vault recovery seed over unencrypted HTTP to non-loopback RPC endpoint {}. Run `fluxd-rust pq recover` locally on loopback or over an SSH tunnel.",
                    endpoint.addr
                ));
            }
            let params = vec![
                seed_input.map(Value::String).unwrap_or(Value::Null),
                json!(gap_limit),
                json!(force_count),
            ];
            let val = rpc_call(&endpoint, "recoverpqvaults", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let recovered = val
                .get("recoveredCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let funded = val.get("fundedCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let confirmed = val
                .get("totalConfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let unconfirmed = val
                .get("totalUnconfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let sc1 = val
                .get("scannedSingle")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let sc2 = val
                .get("scannedMultisig")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!("{}", bold(&cyan("Hash Vault Recovery Complete")));
            println!(
                "  Scanned:        {sc1} 1-of-1 indices · {sc2} 2-of-2 indices (gap limit {gap_limit})"
            );
            println!("  Recovered:      {recovered} vault(s) ({funded} funded)");
            println!(
                "  Balance Found:  {} FLUX confirmed (+{:.8} unconfirmed)",
                green(&format!("{confirmed:.8}")),
                unconfirmed
            );
            if let Some(warning) = val["warning"].as_str() {
                println!("  {}", yellow(&crate::p2p::sanitize_terminal_text(warning)));
            }
            if let Some(arr) = val.get("vaults").and_then(|v| v.as_array()) {
                for row in arr {
                    let kind = row
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pq_1of1");
                    let idx = row
                        .get("derivationIndex")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let addr = row.get("address").and_then(|v| v.as_str()).unwrap_or("");
                    let conf = row.get("confirmed").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let unconf = row
                        .get("unconfirmed")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let tag = if kind == "pq_2of2_multisig" {
                        "2of2"
                    } else {
                        "1of1"
                    };
                    println!(
                        "    [{tag} #{idx}] {}  {:.8} FLUX{}",
                        green(addr),
                        conf + unconf,
                        if unconf > 0.0 { " (unconfirmed)" } else { "" }
                    );
                    vault_status::print_warnings(row);
                }
            }
            return Ok(());
        }
        "inheritance-new" => {
            let mut locktime: Option<u32> = None;
            let mut heir_pubkey: Option<String> = None;
            let mut heir_commit: Option<String> = None;
            let mut label: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--locktime" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing value for --locktime".to_string())?;
                        locktime = Some(
                            v.parse::<u32>()
                                .map_err(|_| format!("invalid --locktime '{v}'"))?,
                        );
                    }
                    "--heir-pubkey" => {
                        i += 1;
                        heir_pubkey = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --heir-pubkey".to_string())?
                                .clone(),
                        );
                    }
                    "--heir-commit" => {
                        i += 1;
                        heir_commit = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --heir-commit".to_string())?
                                .clone(),
                        );
                    }
                    "--label" => {
                        i += 1;
                        label = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --label".to_string())?
                                .clone(),
                        );
                    }
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq inheritance-new --locktime <height-or-unix> [--heir-pubkey <hex>] [--heir-commit <hex>] [--label <name>])"
                        ));
                    }
                }
                i += 1;
            }
            let lt = locktime.ok_or_else(|| {
                "usage: fluxd-rust pq inheritance-new --locktime <height-or-unix> [--heir-pubkey <hex>] [--heir-commit <hex>] [--label <name>]".to_string()
            })?;
            let params = vec![
                json!(lt),
                heir_pubkey.map(Value::String).unwrap_or(Value::Null),
                heir_commit.map(Value::String).unwrap_or(Value::Null),
                label.map(Value::String).unwrap_or(Value::Null),
            ];
            let val = rpc_call(&endpoint, "createpqinheritancevault", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("Inheritance Vault (BIP 65 OP_CLTV)")));
            if let Some(addr) = val.get("address").and_then(|v| v.as_str()) {
                println!("  Vault Address:  {}", green(addr));
            }
            if let Some(lbl) = val.get("label").and_then(|v| v.as_str()) {
                println!(
                    "  Label:          {}",
                    crate::p2p::sanitize_terminal_text(lbl)
                );
            }
            let lt_kind = val
                .get("locktimeKind")
                .and_then(|v| v.as_str())
                .unwrap_or("block_height");
            println!("  Heir Locktime:  {lt} ({lt_kind})");
            if let Some(rem) = val.get("blocksRemaining").and_then(|v| v.as_u64()) {
                println!("  Blocks Left:    {rem}");
            }
            if let Some(sz) = val.get("scriptSize").and_then(|v| v.as_u64()) {
                println!("  Redeem Size:    {sz} bytes (standard mainnet P2SH, 2 sigops)");
            }
            if let Some(rs) = val.get("redeemScript").and_then(|v| v.as_str()) {
                println!("  Redeem Script:  {rs}");
            }
            if let Some(pre) = val.get("ownerPreimage").and_then(|v| v.as_str()) {
                println!("  Owner Preimg:   {}", yellow(pre));
            }
            if let Some(kit) = val.get("heirRecoveryKit") {
                println!(
                    "\n  {}",
                    bold("Heir Recovery Kit (store offline for heir):")
                );
                if let Some(pk) = kit.get("heir_pubkey_hex").and_then(|v| v.as_str()) {
                    println!("    Heir Pubkey:  {pk}");
                }
                if let Some(wif) = kit.get("heir_privkey_wif").and_then(|v| v.as_str()) {
                    println!("    Heir WIF:     {}", yellow(wif));
                }
                if let Some(pre) = kit.get("heir_preimage_hex").and_then(|v| v.as_str()) {
                    println!("    Heir Preimg:  {}", yellow(pre));
                }
                if let Some(instr) = kit.get("spend_instructions").and_then(|v| v.as_str()) {
                    println!("    Instructions: {}", dim(instr));
                }
            }
            if let Some(w) = val.get("singleUseWarning").and_then(|v| v.as_str()) {
                println!("\n  {} {w}", yellow("NOTE:"));
            }
            return Ok(());
        }
        "clawback-new" => {
            let mut delay_blocks: Option<u32> = None;
            let mut emergency_pubkey: Option<String> = None;
            let mut emergency_commit: Option<String> = None;
            let mut label: Option<String> = None;
            let mut allow_unsynced = false;
            let mut allow_hot_emergency_key = false;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--delay-blocks" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| "missing value for --delay-blocks".to_string())?;
                        delay_blocks = Some(
                            v.parse::<u32>()
                                .map_err(|_| format!("invalid --delay-blocks '{v}'"))?,
                        );
                    }
                    "--emergency-pubkey" => {
                        i += 1;
                        emergency_pubkey = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --emergency-pubkey".to_string())?
                                .clone(),
                        );
                    }
                    "--emergency-commit" => {
                        i += 1;
                        emergency_commit = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --emergency-commit".to_string())?
                                .clone(),
                        );
                    }
                    "--label" => {
                        i += 1;
                        label = Some(
                            args.get(i)
                                .ok_or_else(|| "missing value for --label".to_string())?
                                .clone(),
                        );
                    }
                    "--allow-unsynced" => allow_unsynced = true,
                    "--allow-hot-emergency-key" => allow_hot_emergency_key = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq clawback-new --delay-blocks <n> --emergency-pubkey <hex> [--emergency-commit <hex>] [--label <name>] [--allow-unsynced] [--allow-hot-emergency-key])"
                        ));
                    }
                }
                i += 1;
            }
            let delay = delay_blocks.ok_or_else(|| {
                "usage: fluxd-rust pq clawback-new --delay-blocks <n> --emergency-pubkey <hex> [--emergency-commit <hex>] [--label <name>] [--allow-unsynced] [--allow-hot-emergency-key]".to_string()
            })?;
            let params = vec![
                json!(delay),
                emergency_pubkey.map(Value::String).unwrap_or(Value::Null),
                emergency_commit.map(Value::String).unwrap_or(Value::Null),
                label.map(Value::String).unwrap_or(Value::Null),
                Value::Bool(allow_unsynced),
                Value::Bool(allow_hot_emergency_key),
            ];
            let val = rpc_call(&endpoint, "createpqclawbackvault", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("Time-Locked Clawback Vault (BIP 65)")));
            if let Some(addr) = val.get("address").and_then(|v| v.as_str()) {
                println!("  Vault Address:  {}", green(addr));
            }
            if let Some(lbl) = val.get("label").and_then(|v| v.as_str()) {
                println!(
                    "  Label:          {}",
                    crate::p2p::sanitize_terminal_text(lbl)
                );
            }
            let unlock = val
                .get("unlockLocktime")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let created_h = val
                .get("creationHeight")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!("  Hot Unlock:     block {unlock} (tip {created_h} + {delay} blocks)");
            if let Some(sz) = val.get("scriptSize").and_then(|v| v.as_u64()) {
                println!("  Redeem Size:    {sz} bytes (standard mainnet P2SH, 2 sigops)");
            }
            if let Some(rs) = val.get("redeemScript").and_then(|v| v.as_str()) {
                println!("  Redeem Script:  {rs}");
            }
            if let Some(kit) = val.get("emergencyRecoveryKit") {
                println!(
                    "\n  {}",
                    bold("Emergency Cold Clawback Kit (store offline; spends immediately):")
                );
                if let Some(pk) = kit.get("emergency_pubkey_hex").and_then(|v| v.as_str()) {
                    println!("    Emerg Pubkey: {pk}");
                }
                if let Some(wif) = kit.get("emergency_privkey_wif").and_then(|v| v.as_str()) {
                    println!("    Emerg WIF:    {}", yellow(wif));
                }
                if let Some(pre) = kit.get("emergency_preimage_hex").and_then(|v| v.as_str()) {
                    println!("    Emerg Preimg: {}", yellow(pre));
                }
            }
            if let Some(note) = val.get("securityNote").and_then(|v| v.as_str()) {
                println!("\n  {} {note}", yellow("NOTE:"));
            }
            return Ok(());
        }
        "timelock-list" => {
            let mut include_archived = true;
            for arg in args {
                match arg.as_str() {
                    "--all" | "--archived" | "-a" => include_archived = true,
                    "--active" => include_archived = false,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq timelock-list [--all | --active])"
                        ));
                    }
                }
            }
            let val = rpc_call(
                &endpoint,
                "listpqtimelockvaults",
                Value::Array(vec![json!(include_archived)]),
            )?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let tip = val
                .get("currentHeight")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let active = val.get("activeCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let archived = val
                .get("archivedCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let confirmed = val
                .get("totalConfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let unconfirmed = val
                .get("totalUnconfirmed")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            println!(
                "{} (tip #{tip} · {active} active · {archived} archived · {} FLUX)",
                bold(&cyan("Time-Locked Vaults")),
                green(&format!("{:.8}", confirmed + unconfirmed))
            );
            if let Some(arr) = val.get("vaults").and_then(|v| v.as_array()) {
                if arr.is_empty() {
                    println!(
                        "  No time-locked vaults yet. Choose an inheritance or clawback vault."
                    );
                    println!("    fluxd-rust pq inheritance-new --locktime <height-or-unix>");
                    println!("    fluxd-rust pq clawback-new --delay-blocks <n> --emergency-pubkey <hex>");
                }
                for row in arr {
                    let kind = row
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let addr = row.get("address").and_then(|v| v.as_str()).unwrap_or("");
                    let lbl = row
                        .get("label")
                        .and_then(|v| v.as_str())
                        .map(|s| format!(" ({})", crate::p2p::sanitize_terminal_text(s)))
                        .unwrap_or_default();
                    let lt = row.get("locktime").and_then(|v| v.as_u64()).unwrap_or(0);
                    let conf = row.get("confirmed").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let unconf = row
                        .get("unconfirmed")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let rem_desc = if let Some(b) =
                        row.get("blocksRemaining").and_then(|v| v.as_u64())
                    {
                        format!("lock={lt}, {b} blk left")
                    } else if let Some(s) = row.get("secondsRemaining").and_then(|v| v.as_u64()) {
                        format!("lock={lt}s, {s}s left")
                    } else {
                        format!("lock={lt}")
                    };
                    let badge = vault_status::timelock_status(row);
                    let tag = if kind == "clawback" {
                        "CLAWBACK"
                    } else {
                        "INHERIT"
                    };
                    println!(
                        "  [{tag}] {}{}  {:.8} FLUX  ({rem_desc}) {badge}",
                        green(addr),
                        lbl,
                        conf + unconf
                    );
                    vault_status::print_warnings(row);
                    if let Some(warn) = row.get("warning").and_then(|v| v.as_str()) {
                        println!(
                            "    {} {}",
                            red("WARNING:"),
                            crate::p2p::sanitize_terminal_text(warn)
                        );
                    }
                }
            }
            return Ok(());
        }
        "timelock-spend" => {
            let parsed = parse_pq_timelock_spend_args(args)?;
            let (privkey_wif, preimage_hex, redeem_script_hex) =
                load_pq_timelock_spend_inputs(&parsed, std::io::stdin().lock())?;
            if (privkey_wif.is_some() || preimage_hex.is_some())
                && !endpoint.addr.ip().is_loopback()
            {
                return Err(format!(
                    "Refusing to send a private key or vault preimage over unencrypted HTTP to non-loopback RPC endpoint {}. Run locally on loopback or over an SSH tunnel.",
                    endpoint.addr
                ));
            }
            let mut params = vec![
                json!(parsed.vault_addr),
                json!(parsed.branch),
                json!(parsed.destination),
                parsed.fee_zat.map(|f| json!(f)).unwrap_or(Value::Null),
                privkey_wif
                    .as_deref()
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null),
                preimage_hex
                    .as_deref()
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null),
            ];
            if let Some(rs) = redeem_script_hex {
                params.push(Value::String(rs));
            }
            drop(privkey_wif);
            drop(preimage_hex);
            let val = rpc_call(&endpoint, "spendpqtimelockvault", Value::Array(params))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("Time-Locked Vault Spend Broadcast")));
            if let Some(txid) = val.get("txid").and_then(|v| v.as_str()) {
                println!("  TXID:           {}", green(txid));
            }
            if let Some(branch) = val.get("branch").and_then(|v| v.as_str()) {
                println!("  Branch:         {branch}");
            }
            if let Some(dest) = val.get("destination").and_then(|v| v.as_str()) {
                println!("  Destination:    {dest}");
            }
            if let Some(amt) = val.get("amount").and_then(|v| v.as_f64()) {
                let fee = val.get("fee").and_then(|v| v.as_f64()).unwrap_or(0.0);
                println!("  Amount:         {amt:.8} FLUX (fee {fee:.8} FLUX)");
            }
            return Ok(());
        }
        "timelock-alarms" | "alarms" => {
            if !args.is_empty() {
                return Err(format!(
                    "unknown argument '{}' (expected: fluxd-rust pq alarms)",
                    args[0]
                ));
            }
            let val = rpc_call(&endpoint, "checkpqvaultalarms", Value::Array(Vec::new()))?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let tracked = val
                .get("trackedVaults")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let count = val.get("alertCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let expired_count = val
                .get("expiredVaultCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!(
                "{} ({tracked} tracked vault(s) · {count} alert(s) · {expired_count} expired vault(s))",
                bold(&cyan("Timelock vault alarms"))
            );
            if let Some(message) = vault_status::scan_status(&val) {
                println!("  {message}");
            }
            if let Some(arr) = val.get("alerts").and_then(|v| v.as_array()) {
                for alert in arr {
                    let sev = alert
                        .get("severity")
                        .and_then(|v| v.as_str())
                        .unwrap_or("info");
                    let addr = alert
                        .get("vault_address")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let branch = alert.get("branch").and_then(|v| v.as_str()).unwrap_or("");
                    let txid = alert.get("txid").and_then(|v| v.as_str()).unwrap_or("");
                    let msg = crate::p2p::sanitize_terminal_text(
                        alert.get("message").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    let sev_badge = match sev {
                        "critical" => red("[CRITICAL]"),
                        "high" => yellow("[HIGH]"),
                        _ => dim("[INFO]"),
                    };
                    let evidence = vault_status::alert_status(alert);
                    println!("  {sev_badge} {evidence} {addr} branch={branch} txid={txid}");
                    println!("    {msg}");
                }
            }
            if let Some(exp_arr) = val.get("expiredVaultWarnings").and_then(|v| v.as_array()) {
                for item in exp_arr {
                    let addr = item
                        .get("vault_address")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let kind = item
                        .get("vault_kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let msg = crate::p2p::sanitize_terminal_text(
                        item.get("warning").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    println!("  {} {addr} ({kind})", red("[EXPIRED/UNLOCKED]"));
                    println!("    {msg}");
                }
            }
            return Ok(());
        }
        _ => {}
    }

    let (method, params): (&str, Vec<Value>) = match sub.as_str() {
        "new" | "single" | "1of1" => (
            "createpqvault",
            args.iter().take(1).map(|s| json!(s)).collect(),
        ),
        "multisig" | "2of2" => (
            "createpqmultisigvault",
            args.iter().take(2).map(|s| json!(s)).collect(),
        ),
        "align-hd" => {
            let mut force_if_funded = false;
            for arg in args {
                match arg.as_str() {
                    "--force-if-funded" => force_if_funded = true,
                    other => {
                        return Err(format!(
                            "unknown option '{other}' (expected: fluxd-rust pq align-hd [--force-if-funded])"
                        ));
                    }
                }
            }
            let val = rpc_call(
                &endpoint,
                "alignpqtohd",
                Value::Array(vec![json!(force_if_funded)]),
            )?;
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let fp = val
                .get("hdFingerprint")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let archived = val
                .get("archivedVaultCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            println!(
                "{}",
                green(&format!(
                    "Hash Vaults aligned to unified 24-word HD seed (fingerprint {fp})."
                ))
            );
            println!("  Archived old hash vaults: {archived}");
            if let Some(bak) = val.get("backupFile").and_then(|v| v.as_str()) {
                println!(
                    "  Previous store backup:  {}",
                    crate::p2p::sanitize_terminal_text(bak)
                );
            }
            return Ok(());
        }
        other => {
            return Err(format!(
                "unknown pq subcommand '{other}' (expected: new [pubkey] | multisig [pubkey_a pubkey_b] | list [--all] | balance | seed [--new] | align-hd | recover [seed | --stdin] | inheritance-new --locktime <n> | clawback-new --delay-blocks <n> | timelock-list | timelock-spend <addr> <branch> <dest> | alarms)"
            ));
        }
    };

    let val = rpc_call(&endpoint, method, Value::Array(params))?;
    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        );
        return Ok(());
    }

    let kind = val
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("pq_1of1");
    println!("{}", bold(&cyan(&format!("Hash Vault ({kind})"))));
    if let Some(addr) = val.get("address").and_then(|v| v.as_str()) {
        println!("  Vault Address:  {}", green(addr));
    }
    if val
        .get("deterministic")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let idx = val
            .get("derivationIndex")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!(
            "  Derivation:     {} (single-seed recoverable via `fluxd-rust pq recover`)",
            green(&format!("Deterministic Seed #{idx}"))
        );
    }
    if let Some(sz) = val.get("scriptSize").and_then(|v| v.as_u64()) {
        println!("  Redeem Size:    {sz} bytes (standard mainnet P2SH)");
    }
    if let Some(rs) = val.get("redeemScript").and_then(|v| v.as_str()) {
        println!("  Redeem Script:  {rs}");
    }
    if let Some(p) = val.get("preimage").and_then(|v| v.as_str()) {
        println!("  Secret Preimg:  {}", yellow(p));
    }
    if let Some(arr) = val.get("preimages").and_then(|v| v.as_array()) {
        for (i, p) in arr.iter().enumerate() {
            if let Some(s) = p.as_str() {
                println!("  Preimage [{}]:   {}", i, yellow(s));
            }
        }
    }
    if let Some(w) = val.get("singleUseWarning").and_then(|v| v.as_str()) {
        println!("\n  {} {w}", yellow("NOTE:"));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PqTimelockSpendArgs {
    vault_addr: String,
    branch: String,
    destination: String,
    fee_zat: Option<i64>,
    privkey_stdin: bool,
    privkey_file: Option<PathBuf>,
    preimage_stdin: bool,
    preimage_file: Option<PathBuf>,
    redeem_script: Option<String>,
}

fn parse_pq_timelock_spend_args(args: &[String]) -> Result<PqTimelockSpendArgs, String> {
    let mut positional: Vec<String> = Vec::new();
    let mut fee_zat: Option<i64> = None;
    let mut privkey_stdin = false;
    let mut privkey_file: Option<PathBuf> = None;
    let mut preimage_stdin = false;
    let mut preimage_file: Option<PathBuf> = None;
    let mut redeem_script: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].as_str();
        let (flag, inline_val) = if raw.starts_with("--") {
            match raw.split_once('=') {
                Some((f, v)) => (f, Some(v)),
                None => (raw, None),
            }
        } else {
            (raw, None)
        };
        let take_val = |idx: &mut usize, name: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_string());
            }
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("missing value for {name}"))
        };

        match flag {
            "--privkey-wif" | "--wif" | "--privkey" | "--key" => {
                return Err(
                    "refusing to accept private keys on command-line arguments (visible in shell history and ps); use --privkey-stdin or --privkey-file <path>"
                        .to_string(),
                );
            }
            "--preimage" | "--pq-preimage" => {
                return Err(
                    "refusing to accept vault preimages on command-line arguments (visible in shell history and ps). Use --preimage-stdin or --preimage-file <path>"
                        .to_string(),
                );
            }
            "--fee" | "--fee-zat" => {
                let v = take_val(&mut i, "--fee")?;
                fee_zat = Some(
                    v.parse::<i64>()
                        .map_err(|_| format!("invalid --fee '{v}'"))?,
                );
            }
            "--privkey-stdin" => privkey_stdin = true,
            "--privkey-file" => {
                let v = take_val(&mut i, "--privkey-file")?;
                privkey_file = Some(PathBuf::from(v));
            }
            "--preimage-stdin" => preimage_stdin = true,
            "--preimage-file" => {
                let v = take_val(&mut i, "--preimage-file")?;
                preimage_file = Some(PathBuf::from(v));
            }
            "--redeem-script" => {
                let v = take_val(&mut i, "--redeem-script")?;
                redeem_script = Some(v);
            }
            other if other.starts_with("--") => {
                return Err(format!(
                    "unknown option '{other}' (expected: fluxd-rust pq timelock-spend <vault_addr> <owner|heir|emergency|hot> <dest_addr> [--fee <zat>] [--privkey-stdin | --privkey-file <path>] [--preimage-stdin | --preimage-file <path>] [--redeem-script <hex|@file>])"
                ));
            }
            pos => positional.push(pos.to_string()),
        }
        i += 1;
    }

    if positional.len() != 3 {
        return Err(
            "usage: fluxd-rust pq timelock-spend <vault_addr> <owner|heir|emergency|hot> <dest_addr> [--fee <zat>] [--privkey-stdin | --privkey-file <path>] [--preimage-stdin | --preimage-file <path>] [--redeem-script <hex|@file>]"
                .to_string(),
        );
    }
    if privkey_stdin && privkey_file.is_some() {
        return Err("cannot specify both --privkey-stdin and --privkey-file".to_string());
    }
    if preimage_stdin && preimage_file.is_some() {
        return Err("cannot specify both --preimage-stdin and --preimage-file".to_string());
    }

    Ok(PqTimelockSpendArgs {
        vault_addr: positional[0].clone(),
        branch: positional[1].clone(),
        destination: positional[2].clone(),
        fee_zat,
        privkey_stdin,
        privkey_file,
        preimage_stdin,
        preimage_file,
        redeem_script,
    })
}

fn parse_single_secret_line(
    raw: &mut String,
    optional_prefix: &str,
    label: &str,
) -> Result<zeroize::Zeroizing<String>, String> {
    let mut found: Option<zeroize::Zeroizing<String>> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let val = trimmed
            .strip_prefix(optional_prefix)
            .map(str::trim)
            .unwrap_or(trimmed);
        if val.is_empty() {
            raw.zeroize();
            return Err(format!("{label} contains an empty secret value"));
        }
        if found.is_some() {
            raw.zeroize();
            return Err(format!("{label} must contain exactly one secret line"));
        }
        found = Some(zeroize::Zeroizing::new(val.to_string()));
    }
    raw.zeroize();
    found.ok_or_else(|| format!("no secret found in {label}"))
}

fn load_pq_timelock_spend_inputs<R: Read>(
    parsed: &PqTimelockSpendArgs,
    stdin_reader: R,
) -> Result<
    (
        Option<zeroize::Zeroizing<String>>,
        Option<zeroize::Zeroizing<String>>,
        Option<String>,
    ),
    String,
> {
    const MAX_SECRET_INPUT_BYTES: usize = 64 * 1024;
    let mut privkey_wif: Option<zeroize::Zeroizing<String>> = None;
    let mut preimage_hex: Option<zeroize::Zeroizing<String>> = None;

    if let Some(path) = parsed.privkey_file.as_deref() {
        let file = File::open(path).map_err(|err| {
            format!(
                "failed to open private key file '{}': {err}",
                path.display()
            )
        })?;
        let mut raw = read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, "private key file")?;
        let res = parse_single_secret_line(&mut raw, "wif:", "private key file");
        raw.zeroize();
        privkey_wif = Some(res?);
    }
    if let Some(path) = parsed.preimage_file.as_deref() {
        let file = File::open(path).map_err(|err| {
            format!(
                "failed to open vault preimage file '{}': {err}",
                path.display()
            )
        })?;
        let mut raw = read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, "vault preimage file")?;
        let res = parse_single_secret_line(&mut raw, "preimage:", "vault preimage file");
        raw.zeroize();
        preimage_hex = Some(res?);
    }

    if parsed.privkey_stdin && parsed.preimage_stdin {
        let mut raw = read_bounded_utf8(stdin_reader, MAX_SECRET_INPUT_BYTES, "stdin")?;
        let parse_res = (|| -> Result<(), String> {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some(wif) = trimmed.strip_prefix("wif:") {
                    if privkey_wif.is_some() {
                        return Err("duplicate WIF key in stdin".to_string());
                    }
                    privkey_wif = Some(zeroize::Zeroizing::new(wif.trim().to_string()));
                    continue;
                }
                if let Some(pre) = trimmed.strip_prefix("preimage:") {
                    if preimage_hex.is_some() {
                        return Err("duplicate vault preimage in stdin".to_string());
                    }
                    preimage_hex = Some(zeroize::Zeroizing::new(pre.trim().to_string()));
                    continue;
                }
                let is_64_hex =
                    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
                if is_64_hex {
                    if preimage_hex.is_some() {
                        return Err("duplicate vault preimage in stdin".to_string());
                    }
                    preimage_hex = Some(zeroize::Zeroizing::new(trimmed.to_string()));
                } else {
                    if privkey_wif.is_some() {
                        return Err("duplicate WIF key in stdin".to_string());
                    }
                    privkey_wif = Some(zeroize::Zeroizing::new(trimmed.to_string()));
                }
            }
            if privkey_wif.is_none() || preimage_hex.is_none() {
                return Err(
                    "both WIF private key and 64-hex vault preimage are required when using --privkey-stdin with --preimage-stdin"
                        .to_string(),
                );
            }
            Ok(())
        })();
        raw.zeroize();
        parse_res?;
    } else if parsed.privkey_stdin {
        let mut raw = read_bounded_utf8(stdin_reader, MAX_SECRET_INPUT_BYTES, "stdin")?;
        let res = parse_single_secret_line(&mut raw, "wif:", "private key stdin");
        raw.zeroize();
        privkey_wif = Some(res?);
    } else if parsed.preimage_stdin {
        let mut raw = read_bounded_utf8(stdin_reader, MAX_SECRET_INPUT_BYTES, "stdin")?;
        let res = parse_single_secret_line(&mut raw, "preimage:", "vault preimage stdin");
        raw.zeroize();
        preimage_hex = Some(res?);
    }

    let redeem_script = match parsed.redeem_script.as_deref() {
        None => None,
        Some(spec) => {
            let trimmed = spec.trim();
            if let Some(path_str) = trimmed.strip_prefix('@') {
                if path_str.is_empty() {
                    return Err("empty file path after '@' for --redeem-script".to_string());
                }
                let file = File::open(path_str).map_err(|err| {
                    format!("failed to open redeem script file '{path_str}': {err}")
                })?;
                let content = read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, path_str)?;
                let body = content.trim();
                if body.starts_with('{') {
                    let obj: Value = serde_json::from_str(body).map_err(|err| {
                        format!("failed to parse JSON recovery kit '{path_str}': {err}")
                    })?;
                    let hex = obj
                        .get("redeem_script_hex")
                        .or_else(|| obj.get("redeemScript"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            format!("JSON file '{path_str}' does not contain 'redeem_script_hex'")
                        })?;
                    Some(hex)
                } else if body.is_empty() {
                    return Err(format!("redeem script file '{path_str}' is empty"));
                } else {
                    Some(body.to_string())
                }
            } else if trimmed.is_empty() {
                return Err("empty value for --redeem-script".to_string());
            } else {
                Some(trimmed.to_string())
            }
        }
    };

    Ok((privkey_wif, preimage_hex, redeem_script))
}

fn tx_usage() -> &'static str {
    "Usage:
  fluxd-rust tx simulate <rawhex-or-@file> [options]

Options:
  --json                                        Output structured SimulationReport JSON
  --offline                                     Simulate locally without a running daemon
  --prevout <txid:vout:value_zat:script_hex>    Supply or override a prevout (repeatable)
  --tip-height <height>                         Simulated chain tip height (offline mode)
  --tip-time <unix_secs>                        Simulated chain tip timestamp (offline mode)
  --testnet | --regtest | --network <net>       Select network (default: mainnet)
  --data-dir <path> | --conf <path>             Node data directory or flux.conf
  --rpc-addr <host:port>                        Node RPC address
  --rpc-user <user> --rpc-pass <pass>           Node RPC credentials"
}

fn read_raw_tx_hex_arg(spec: &str) -> Result<String, String> {
    let max_text_bytes = (crate::tx_sim::MAX_SIM_RAW_TX_BYTES * 2).saturating_add(4_096);
    if let Some(path) = spec.strip_prefix('@') {
        if path.is_empty() {
            return Err("missing file path after '@'".to_string());
        }
        let file = File::open(path).map_err(|e| format!("failed to open '{path}': {e}"))?;
        let mut buf = String::new();
        let mut limited = file.take((max_text_bytes as u64).saturating_add(1));
        limited
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read '{path}': {e}"))?;
        if buf.len() > max_text_bytes {
            return Err(format!(
                "transaction file '{path}' exceeds maximum allowed size"
            ));
        }
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            return Err(format!("transaction file '{path}' is empty"));
        }
        Ok(trimmed)
    } else if spec == "-" {
        let mut buf = String::new();
        let mut limited = std::io::stdin().take((max_text_bytes as u64).saturating_add(1));
        limited
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read transaction hex from stdin: {e}"))?;
        if buf.len() > max_text_bytes {
            return Err("stdin transaction payload exceeds maximum allowed size".to_string());
        }
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            return Err("stdin was empty; expected raw transaction hex".to_string());
        }
        Ok(trimmed)
    } else {
        Ok(spec.trim().to_string())
    }
}

pub(crate) fn run_tx_simulate_to_string(
    base_opts: &ClientOpts,
    args: &[String],
    color: bool,
) -> Result<String, String> {
    let mut opts = base_opts.clone();
    let mut offline = false;
    let mut prevouts: Vec<crate::tx_sim::SimPrevoutOverride> = Vec::new();
    let mut tip_height: Option<i32> = None;
    let mut tip_time: Option<i64> = None;
    let mut raw_arg: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(tx_usage().to_string()),
            "--json" => opts.json = true,
            "--offline" => offline = true,
            "--prevout" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| {
                    "missing value for --prevout (expected <txid:vout:value_zat:script_pubkey_hex>)"
                        .to_string()
                })?;
                prevouts.push(crate::tx_sim::parse_prevout_spec(val)?);
            }
            "--tip-height" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --tip-height".to_string())?;
                tip_height = Some(
                    val.parse::<i32>()
                        .map_err(|_| format!("invalid --tip-height '{val}'"))?,
                );
            }
            "--tip-time" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --tip-time".to_string())?;
                tip_time = Some(
                    val.parse::<i64>()
                        .map_err(|_| format!("invalid --tip-time '{val}'"))?,
                );
            }
            "--testnet" => {
                opts.network = Network::Testnet;
                opts.network_set = true;
            }
            "--regtest" => {
                opts.network = Network::Regtest;
                opts.network_set = true;
            }
            "--network" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --network".to_string())?;
                opts.network = parse_network_str(val)?;
                opts.network_set = true;
            }
            "--data-dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --data-dir".to_string())?;
                opts.data_dir = PathBuf::from(val);
                opts.data_dir_set = true;
            }
            "--conf" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --conf".to_string())?;
                opts.conf_path = Some(PathBuf::from(val));
            }
            "--rpc-addr" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --rpc-addr".to_string())?;
                opts.rpc_addr = Some(
                    val.parse::<SocketAddr>()
                        .map_err(|_| format!("invalid --rpc-addr '{val}'"))?,
                );
            }
            "--rpc-user" => {
                i += 1;
                opts.rpc_user = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --rpc-user".to_string())?
                        .clone(),
                );
            }
            "--rpc-pass" => {
                i += 1;
                eprintln!(
                    "Warning: passing --rpc-pass on the command line exposes secrets in process listings and shell history; prefer cookie authentication or flux.conf."
                );
                opts.rpc_pass = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value for --rpc-pass".to_string())?
                        .clone(),
                );
            }
            "--allow-plaintext-rpc" => opts.allow_plaintext_rpc = true,
            other if other.starts_with("--") => {
                return Err(format!(
                    "unknown option '{other}' for `fluxd-rust tx simulate`\n\n{}",
                    tx_usage()
                ));
            }
            pos => {
                if raw_arg.is_some() {
                    return Err(format!(
                        "unexpected extra argument '{pos}' for `fluxd-rust tx simulate`"
                    ));
                }
                raw_arg = Some(pos.to_string());
            }
        }
        i += 1;
    }

    let raw_spec = raw_arg.ok_or_else(|| {
        format!(
            "missing raw transaction hex or @file argument\n\n{}",
            tx_usage()
        )
    })?;
    let raw_hex = read_raw_tx_hex_arg(&raw_spec)?;

    let report = if offline {
        let params = fluxd_consensus::params::chain_params(opts.network);
        let policy = crate::mempool::MempoolPolicy::standard(
            crate::tx_sim::REFERENCE_DUST_RELAY_FEE_PER_KB,
            opts.network != Network::Regtest,
        );
        crate::tx_sim::simulate_transaction_offline(
            &raw_hex, &params, &policy, &prevouts, tip_height, tip_time,
        )
        .map_err(|e| e.to_string())?
    } else {
        if tip_height.is_some() || tip_time.is_some() {
            return Err(
                "--tip-height and --tip-time are only supported with --offline".to_string(),
            );
        }
        let endpoint = resolve_rpc_endpoint(&opts)?;
        let rpc_params = if prevouts.is_empty() {
            vec![Value::String(raw_hex)]
        } else {
            let prevs_json: Vec<Value> = prevouts
                .iter()
                .map(|ov| {
                    let mut obj = json!({
                        "txid": crate::stats::hash256_to_hex(&ov.txid),
                        "vout": ov.vout,
                        "value_zat": ov.value,
                        "scriptPubKey": crate::tx_sim::hex_encode(&ov.script_pubkey),
                        "is_coinbase": ov.is_coinbase,
                    });
                    if let Some(h) = ov.height {
                        obj["height"] = json!(h);
                    }
                    obj
                })
                .collect();
            vec![Value::String(raw_hex), Value::Array(prevs_json)]
        };
        let val = rpc_call(&endpoint, "simulatetransaction", Value::Array(rpc_params))?;
        if opts.json {
            return Ok(serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()));
        }
        serde_json::from_value::<crate::tx_sim::SimulationReport>(val)
            .map_err(|e| format!("failed to parse simulatetransaction response: {e}"))?
    };

    if opts.json {
        serde_json::to_string_pretty(&report)
            .map_err(|e| format!("failed to serialize simulation report: {e}"))
    } else {
        Ok(crate::tx_sim::format_simulation_report(&report, color))
    }
}

fn nodes_usage() -> &'static str {
    "Wallet-Integrated FluxNode Control (no external fluxnode.conf required)\n\n\
Usage:\n\
  fluxd-rust nodes [list]                                       Discover and list wallet FluxNodes\n\
  fluxd-rust nodes setup <txid> <vout> <name> [--ip <ip>] [--generate-key | --use-ssp-key | --key <wif> | --clear-key]\n\
                                                                Use --generate-key for a new SSP node or --use-ssp-key for compatibility\n\
  fluxd-rust nodes info <name|txid:vout> [--reveal]             Show VPS setup sheet (masked by default)\n\
  fluxd-rust nodes start <name|txid:vout> [--delegates <all|none|a,b>]\n\
                                                                Start a single wallet FluxNode\n\
  fluxd-rust nodes start-all [--delegates <all|none|a,b>]       Start all configured offline FluxNodes. The none option revokes existing delegates.\n\
  fluxd-rust nodes delete <name|txid:vout>                      Remove saved node metadata\n\
  fluxd-rust nodes delegates [list]                             List saved starting delegates (max 4)\n\
  fluxd-rust nodes delegates add <name> <compressed_pubkey_hex> Add a named starting delegate\n\
  fluxd-rust nodes delegates remove <name|pubkey_hex>           Remove a saved starting delegate\n"
}

fn fusion_usage() -> &'static str {
    "Fusion Parallel Asset (PA) Native-FLUX Claims (on-demand, Tor-compatible)\n\n\
Usage:\n\
  fluxd-rust fusion [check] [address]                           Check claimable native FLUX PA rewards\n\
  fluxd-rust fusion claim [address] [--yes] [--expect-api URL]      Review rewards. Add --yes to sign and --expect-api URL for a trusted custom server.\n\
  fluxd-rust fusion history [address]                           Show recent claimed PA payouts\n"
}

fn parse_delegates_flag(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(Value::Null);
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Ok(Value::Array(Vec::new()));
    }
    let mut items = Vec::new();
    for name in trimmed.split(',').map(str::trim) {
        if name.is_empty() {
            return Err(
                "Empty delegate name. Use --delegates none only to revoke all delegates.".into(),
            );
        }
        items.push(Value::String(name.to_owned()));
    }
    Ok(Value::Array(items))
}

fn run_nodes_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    let sub = subcommand.to_ascii_lowercase();
    if matches!(sub.as_str(), "help" | "--help" | "-h") {
        println!("{}", nodes_usage());
        return Ok(());
    }
    let endpoint = resolve_rpc_endpoint(opts)?;
    let mut json_out = opts.json;
    let filtered_args: Vec<String> = args
        .iter()
        .filter(|a| {
            if a.as_str() == "--json" {
                json_out = true;
                false
            } else {
                true
            }
        })
        .cloned()
        .collect();

    match sub.as_str() {
        "list" | "ls" | "status" => {
            let val = rpc_call(&endpoint, "listmanagedfluxnodes", Value::Array(Vec::new()))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                );
                return Ok(());
            }
            let snap: crate::fluxnode_manager::ManagedFluxnodesSnapshot =
                serde_json::from_value(val)
                    .map_err(|e| format!("failed parsing listmanagedfluxnodes: {e}"))?;
            println!(
                "{}  {}",
                bold(&cyan("Managed FluxNodes")),
                dim(&format!(
                    "(height {} · delegates {}/{})",
                    snap.best_height,
                    snap.delegates.len(),
                    crate::fluxnode_manager::MAX_NAMED_DELEGATES
                ))
            );
            if snap.nodes.is_empty() {
                println!(
                    "  {}",
                    dim("No FluxNode collaterals (1,000 / 12,500 / 40,000 FLUX) detected in Standard or SSP 2-of-2 wallets.")
                );
                return Ok(());
            }
            println!(
                "  {:<16} {:<8} {:<7} {:<16} {:<18} {}",
                dim("NAME"),
                dim("TIER"),
                dim("WALLET"),
                dim("IP"),
                dim("STATUS"),
                dim("COLLATERAL")
            );
            let mut startable = 0usize;
            for node in &snap.nodes {
                if node.can_start {
                    startable += 1;
                }
                let st_label = node.status.label();
                let st_styled = match node.status {
                    crate::fluxnode_manager::ManagedFluxnodeStatus::Confirmed
                    | crate::fluxnode_manager::ManagedFluxnodeStatus::Started => green(&st_label),
                    crate::fluxnode_manager::ManagedFluxnodeStatus::Starting
                    | crate::fluxnode_manager::ManagedFluxnodeStatus::Immature { .. }
                    | crate::fluxnode_manager::ManagedFluxnodeStatus::Syncing => yellow(&st_label),
                    crate::fluxnode_manager::ManagedFluxnodeStatus::Offline
                    | crate::fluxnode_manager::ManagedFluxnodeStatus::Dos { .. }
                    | crate::fluxnode_manager::ManagedFluxnodeStatus::Spent => red(&st_label),
                    crate::fluxnode_manager::ManagedFluxnodeStatus::Unassigned => dim(&st_label),
                };
                let short_op = if node.txid.len() >= 12 {
                    format!(
                        "{}..{}:{}",
                        &node.txid[..6],
                        &node.txid[node.txid.len() - 6..],
                        node.vout
                    )
                } else {
                    node.outpoint_str()
                };
                let ip_disp = if node.ip.is_empty() { "-" } else { &node.ip };
                println!(
                    "  {:<16} {:<8} {:<7} {:<16} {:<18} {}",
                    crate::p2p::sanitize_terminal_text(node.display_name()),
                    node.tier_label(),
                    node.ownership.compact_badge(),
                    crate::p2p::sanitize_terminal_text(ip_disp),
                    st_styled,
                    short_op
                );
            }
            if startable > 0 {
                println!(
                    "\n  {} {} node(s) ready to start -> run {}",
                    green("●"),
                    startable,
                    cyan("fluxd-rust nodes start-all")
                );
            }
            Ok(())
        }
        "setup" | "edit" => {
            let mut pos = Vec::new();
            let mut ip: Option<String> = None;
            let mut key_option: Option<Value> = None;
            let mut i = 0;
            while i < filtered_args.len() {
                match filtered_args[i].as_str() {
                    "--ip" => {
                        i += 1;
                        ip = Some(
                            filtered_args
                                .get(i)
                                .ok_or_else(|| "missing value for --ip".to_string())?
                                .clone(),
                        );
                    }
                    "--key" | "--clear-key" | "--generate-key" | "--use-ssp-key"
                        if key_option.is_some() =>
                    {
                        return Err("Choose only one FluxNode operator key option".into());
                    }
                    "--generate-key" => key_option = Some(json!({"source":"generate"})),
                    "--use-ssp-key" => key_option = Some(json!({"source":"ssp-bip48"})),
                    "--key" => {
                        i += 1;
                        eprintln!(
                            "Warning: --key can appear in process lists and shell history. Use TUI Setup to import a key or --generate-key for a new node."
                        );
                        let wif = filtered_args
                            .get(i)
                            .ok_or_else(|| "missing value for --key".to_string())?
                            .clone();
                        if wif.trim().is_empty() {
                            return Err(
                                "Empty operator key. Use --clear-key to remove a saved key.".into(),
                            );
                        }
                        key_option = Some(Value::String(wif));
                    }
                    "--clear-key" => {
                        key_option = Some(Value::Null);
                    }
                    other => pos.push(other.to_string()),
                }
                i += 1;
            }
            if pos.len() != 3 {
                return Err(
                    "usage: fluxd-rust nodes setup <txid> <vout> <name> [--ip <ip>] [--generate-key | --use-ssp-key | --key <wif> | --clear-key]"
                        .to_string(),
                );
            }
            let vout: u64 = pos[1]
                .parse()
                .map_err(|_| format!("invalid vout '{}'", pos[1]))?;
            let mut params = vec![
                Value::String(pos[0].clone()),
                json!(vout),
                Value::String(pos[2].clone()),
                match ip {
                    Some(v) => Value::String(v),
                    None => Value::Null,
                },
            ];
            if let Some(option) = key_option {
                params.push(option);
            }
            let res = rpc_call(&endpoint, "setupmanagedfluxnode", Value::Array(params))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
            } else {
                if let Some(advice) = res["key_advice"].as_str() {
                    eprintln!("{}", crate::p2p::sanitize_terminal_text(advice));
                }
                let saved_name = crate::p2p::sanitize_terminal_text(
                    res.get("name").and_then(|v| v.as_str()).unwrap_or(&pos[2]),
                );
                let saved_txid = crate::p2p::sanitize_terminal_text(
                    res.get("txid").and_then(|v| v.as_str()).unwrap_or(&pos[0]),
                );
                println!(
                    "{} Saved FluxNode '{}' ({}:{}) inside wallet store.",
                    green("✓"),
                    saved_name,
                    saved_txid,
                    vout
                );
            }
            Ok(())
        }
        "info" => {
            let mut reveal = false;
            let mut target: Option<String> = None;
            for a in &filtered_args {
                if a == "--reveal" {
                    reveal = true;
                } else if target.is_none() {
                    target = Some(a.clone());
                }
            }
            let Some(t) = target else {
                return Err("usage: fluxd-rust nodes info <name|txid:vout> [--reveal]".to_string());
            };
            // L10: Pass `reveal` flag to the daemon so secrets are never derived or sent over RPC
            // unless `--reveal` was explicitly requested.
            let res = rpc_call(
                &endpoint,
                "getmanagedfluxnodesetupinfo",
                Value::Array(vec![Value::String(t), Value::Bool(reveal)]),
            )?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("FluxNode VPS Setup Info")));
            println!(
                "  Name:          {}",
                crate::p2p::sanitize_terminal_text(
                    res.get("name").and_then(|v| v.as_str()).unwrap_or("---")
                )
            );
            println!(
                "  Tier:          {}",
                crate::p2p::sanitize_terminal_text(
                    res.get("tier")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                )
            );
            println!(
                "  Collateral TX: {}",
                crate::p2p::sanitize_terminal_text(
                    res.get("txid").and_then(|v| v.as_str()).unwrap_or("")
                )
            );
            println!(
                "  Output Index:  {}",
                res.get("vout").and_then(|v| v.as_u64()).unwrap_or(0)
            );
            println!(
                "  Address:       {}",
                crate::p2p::sanitize_terminal_text(
                    res.get("address").and_then(|v| v.as_str()).unwrap_or("")
                )
            );
            if let Some(fid) = res.get("flux_id").and_then(|v| v.as_str()) {
                println!(
                    "  FluxID (SSP):  {}",
                    crate::p2p::sanitize_terminal_text(fid)
                );
            }
            println!(
                "  Key Source:    {}",
                crate::p2p::sanitize_terminal_text(
                    res.get("key_source").and_then(|v| v.as_str()).unwrap_or("")
                )
            );
            if let Some(advice) = res["key_advice"].as_str() {
                eprintln!("{}", crate::p2p::sanitize_terminal_text(advice));
            }
            if reveal {
                println!(
                    "  Node PrivKey:  {}",
                    yellow(
                        res.get("node_privkey_wif")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                    )
                );
                if let Some(rs) = res.get("redeem_script_hex").and_then(|v| v.as_str()) {
                    println!("  RedeemScript:  {}", yellow(rs));
                }
            } else {
                println!(
                    "  Node PrivKey:  {}",
                    dim("<not fetched — re-run with --reveal to unlock & display WIF>")
                );
                if res
                    .get("has_redeem_script")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    println!(
                        "  RedeemScript:  {}",
                        dim("<not fetched — re-run with --reveal to display P2SH redeemScript>")
                    );
                }
            }
            Ok(())
        }
        "start" => {
            let mut target: Option<String> = None;
            let mut delegates_param: Option<Value> = None;
            let mut i = 0;
            while i < filtered_args.len() {
                if filtered_args[i] == "--delegates" {
                    i += 1;
                    let raw = filtered_args
                        .get(i)
                        .ok_or_else(|| "missing value for --delegates".to_string())?;
                    if delegates_param.is_some() {
                        return Err("Specify --delegates once.".into());
                    }
                    delegates_param = Some(parse_delegates_flag(raw)?);
                } else if target.is_none() {
                    target = Some(filtered_args[i].clone());
                }
                i += 1;
            }
            let Some(t) = target else {
                return Err(
                    "usage: fluxd-rust nodes start <name|txid:vout> [--delegates <all|none|a,b>]"
                        .to_string(),
                );
            };
            let mut params = vec![Value::String(t)];
            if let Some(del) = delegates_param {
                params.push(del);
            }
            let res = rpc_call(&endpoint, "startmanagedfluxnode", Value::Array(params))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
                return Ok(());
            }
            let ok = res
                .get("started")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let name = crate::p2p::sanitize_terminal_text(
                res.get("name").and_then(|v| v.as_str()).unwrap_or("node"),
            );
            if ok {
                let txid = crate::p2p::sanitize_terminal_text(
                    res.get("start_txid").and_then(|v| v.as_str()).unwrap_or(""),
                );
                println!(
                    "{} Started FluxNode '{}' -> txid {}",
                    green("✓"),
                    name,
                    cyan(&txid)
                );
                Ok(())
            } else {
                let err = crate::p2p::sanitize_terminal_text(
                    res.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("failed to start"),
                );
                Err(format!("Could not start FluxNode '{name}': {err}"))
            }
        }
        "start-all" | "startall" => {
            let mut delegates_param: Option<Value> = None;
            let mut i = 0;
            while i < filtered_args.len() {
                if filtered_args[i] == "--delegates" {
                    i += 1;
                    let raw = filtered_args
                        .get(i)
                        .ok_or_else(|| "missing value for --delegates".to_string())?;
                    if delegates_param.is_some() {
                        return Err("Specify --delegates once.".into());
                    }
                    delegates_param = Some(parse_delegates_flag(raw)?);
                }
                i += 1;
            }
            let params = delegates_param.map(|d| vec![d]).unwrap_or_default();
            let res = rpc_call(&endpoint, "startallmanagedfluxnodes", Value::Array(params))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
                return Ok(());
            }
            let total = res.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let started = res.get("started").and_then(|v| v.as_u64()).unwrap_or(0);
            let failed = res.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
            if total == 0 {
                println!("{}", dim("No offline configured FluxNodes ready to start."));
                return Ok(());
            }
            println!(
                "{} Started {started}/{total} FluxNode(s) (failed: {failed})",
                if failed == 0 {
                    green("✓")
                } else {
                    yellow("!")
                }
            );
            if let Some(arr) = res.get("results").and_then(|v| v.as_array()) {
                for item in arr {
                    let name = crate::p2p::sanitize_terminal_text(
                        item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    if item
                        .get("started")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        let txid = crate::p2p::sanitize_terminal_text(
                            item.get("start_txid")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                        );
                        println!("  {} {:<16} {}", green("✓"), name, cyan(&txid));
                    } else {
                        let err = crate::p2p::sanitize_terminal_text(
                            item.get("error").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        println!("  {} {:<16} {}", red("✗"), name, err);
                    }
                }
            }
            Ok(())
        }
        "delete" | "rm" | "remove" => {
            let Some(t) = filtered_args.first() else {
                return Err("usage: fluxd-rust nodes delete <name|txid:vout>".to_string());
            };
            let res = rpc_call(
                &endpoint,
                "deletemanagedfluxnode",
                Value::Array(vec![Value::String(t.clone())]),
            )?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
            } else {
                println!(
                    "{} Removed saved FluxNode '{}' (collateral funds untouched).",
                    green("✓"),
                    crate::p2p::sanitize_terminal_text(
                        res.get("name").and_then(|v| v.as_str()).unwrap_or(t)
                    )
                );
            }
            Ok(())
        }
        "delegates" | "delegate" => {
            let action = filtered_args
                .first()
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "list".to_string());
            let current = rpc_call(
                &endpoint,
                "listmanagedfluxnodedelegates",
                Value::Array(Vec::new()),
            )?;
            let mut delegates: Vec<crate::fluxnode_manager::NamedDelegate> = current
                .get("delegates")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();

            match action.as_str() {
                "list" | "ls" => {
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&current)
                                .unwrap_or_else(|_| current.to_string())
                        );
                        return Ok(());
                    }
                    println!(
                        "{}  {}",
                        bold(&cyan("FluxNode Starting Delegates")),
                        dim(&format!(
                            "({}/{})",
                            delegates.len(),
                            crate::fluxnode_manager::MAX_NAMED_DELEGATES
                        ))
                    );
                    if delegates.is_empty() {
                        println!(
                            "  {}",
                            dim("No delegates saved. Add one with: fluxd-rust nodes delegates add <name> <compressed_pubkey_hex>")
                        );
                    } else {
                        for d in &delegates {
                            let clean_name = crate::p2p::sanitize_terminal_text(&d.name);
                            let clean_pk = crate::p2p::sanitize_terminal_text(&d.pubkey_hex);
                            println!("  {:<24} {}", bold(&clean_name), clean_pk);
                        }
                    }
                    Ok(())
                }
                "add" => {
                    if filtered_args.len() != 3 {
                        return Err(
                            "usage: fluxd-rust nodes delegates add <name> <compressed_pubkey_hex>"
                                .to_string(),
                        );
                    }
                    let validated = crate::fluxnode_manager::validate_named_delegate(
                        &filtered_args[1],
                        &filtered_args[2],
                    )?;
                    delegates.push(validated.clone());
                    let payload: Vec<Value> = delegates
                        .iter()
                        .map(|d| json!({ "name": d.name, "pubkey": d.pubkey_hex }))
                        .collect();
                    let res = rpc_call(
                        &endpoint,
                        "setmanagedfluxnodedelegates",
                        Value::Array(vec![Value::Array(payload)]),
                    )?;
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                        );
                    } else {
                        println!(
                            "{} Added delegate '{}' ({}).",
                            green("✓"),
                            validated.name,
                            validated.pubkey_hex
                        );
                    }
                    Ok(())
                }
                "remove" | "rm" | "delete" => {
                    let Some(target) = filtered_args.get(1) else {
                        return Err("usage: fluxd-rust nodes delegates remove <name|pubkey_hex>"
                            .to_string());
                    };
                    let before = delegates.len();
                    delegates.retain(|d| {
                        !d.name.eq_ignore_ascii_case(target)
                            && !d.pubkey_hex.eq_ignore_ascii_case(target)
                    });
                    if delegates.len() == before {
                        return Err(format!("delegate '{target}' not found"));
                    }
                    let payload: Vec<Value> = delegates
                        .iter()
                        .map(|d| json!({ "name": d.name, "pubkey": d.pubkey_hex }))
                        .collect();
                    let res = rpc_call(
                        &endpoint,
                        "setmanagedfluxnodedelegates",
                        Value::Array(vec![Value::Array(payload)]),
                    )?;
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                        );
                    } else {
                        println!("{} Removed delegate '{target}'.", green("✓"));
                    }
                    Ok(())
                }
                _ => Err(nodes_usage().to_string()),
            }
        }
        _ => Err(format!(
            "unknown nodes subcommand '{subcommand}'\n\n{}",
            nodes_usage()
        )),
    }
}

fn run_fusion_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    let sub = subcommand.to_ascii_lowercase();
    if matches!(sub.as_str(), "help" | "--help" | "-h") {
        println!("{}", fusion_usage());
        return Ok(());
    }
    let endpoint = resolve_rpc_endpoint(opts)?;
    let mut json_out = opts.json;
    let filtered_args: Vec<String> = args
        .iter()
        .filter(|a| {
            if a.as_str() == "--json" {
                json_out = true;
                false
            } else {
                true
            }
        })
        .cloned()
        .collect();

    match sub.as_str() {
        "check" | "status" => {
            let params = filtered_args
                .first()
                .map(|a| vec![Value::String(a.clone())])
                .unwrap_or_default();
            let res = rpc_call(&endpoint, "fusioncheckpa", Value::Array(params))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
                return Ok(());
            }
            println!("{}", bold(&cyan("Fusion Parallel Asset (PA) Rewards")));
            if let Some(api) = res["fusion_api"].as_str() {
                println!("  Server: {}", crate::p2p::sanitize_terminal_text(api));
                if crate::fusion::is_custom_api(api) {
                    eprintln!("{}", crate::fusion::CUSTOM_NOTICE);
                }
            }
            println!("  {}", crate::fusion::SIGNING_NOTICE);
            if let Some(quotes) = res.get("quotes").and_then(|v| v.as_array()) {
                let via = res
                    .get("via_tor_or_proxy")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if via {
                    println!("  Route: {}", green("Tor / SOCKS5 proxy"));
                }
                if quotes.is_empty()
                    && res
                        .get("errors")
                        .and_then(|v| v.as_array())
                        .is_none_or(|e| e.is_empty())
                {
                    println!("  {}", dim("No collateral addresses discovered to check."));
                    return Ok(());
                }
                for q in quotes {
                    let addr = crate::p2p::sanitize_terminal_text(
                        q.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                    );
                    let claim = q
                        .get("total_claim_flux")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let fee = q
                        .get("total_fee_flux")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let net = q
                        .get("total_reward_flux")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    println!(
                        "  {}  Gross {:.4}  Fee {:.4}  Net {} FLUX",
                        addr,
                        claim,
                        fee,
                        if net > 0.0 {
                            green(&format!("{net:.4}"))
                        } else {
                            dim("0.0000")
                        }
                    );
                }
                if let Some(errs) = res.get("errors").and_then(|v| v.as_array()) {
                    for e in errs {
                        let addr = crate::p2p::sanitize_terminal_text(
                            e.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                        );
                        let msg = crate::p2p::sanitize_terminal_text(
                            e.get("error").and_then(|v| v.as_str()).unwrap_or("error"),
                        );
                        println!("  {} {}  {}", red("✗"), addr, msg);
                    }
                }
                let total_net = res
                    .get("total_reward_zat")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                println!(
                    "\n  Total Claimable Net: {} FLUX",
                    if total_net > 0 {
                        green(&crate::format_amount(total_net as i128))
                    } else {
                        dim("0.00000000")
                    }
                );
            } else {
                let addr = crate::p2p::sanitize_terminal_text(
                    res.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                );
                let claim = res
                    .get("total_claim_flux")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let fee = res
                    .get("total_fee_flux")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let net = res
                    .get("total_reward_flux")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let via = res
                    .get("via_tor_or_proxy")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if via {
                    println!("  Route:   {}", green("Tor / SOCKS5 proxy"));
                }
                println!("  Address: {addr}");
                println!("  Gross:   {claim:.4} FLUX");
                println!("  Fee:     {fee:.4} FLUX");
                println!(
                    "  Net:     {} FLUX",
                    if net > 0.0 {
                        green(&format!("{net:.4}"))
                    } else {
                        dim("0.0000")
                    }
                );
            }
            Ok(())
        }
        "claim" => {
            let options = fusion_claim::Options::parse(&filtered_args)?;
            let explicit_addr = options.address;
            // U3: When no explicit address is passed, inspect/claim ALL discovered collateral addresses.
            let targets: Vec<String> = if let Some(a) = explicit_addr.clone() {
                vec![a]
            } else {
                let snap = rpc_call(&endpoint, "listmanagedfluxnodes", Value::Array(Vec::new()))?;
                let addrs: Vec<String> = snap
                    .get("claimable_addresses")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|c| {
                        c.get("address")
                            .and_then(|s| s.as_str())
                            .map(ToString::to_string)
                    })
                    .collect();
                if addrs.is_empty() {
                    return Err(
                        "no collateral address discovered; pass an explicit address: fluxd-rust fusion claim <address>"
                            .to_string(),
                    );
                }
                addrs
            };

            let mut claimable = Vec::new();
            let mut check_errors: Vec<(String, String)> = Vec::new();
            for addr in &targets {
                match rpc_call(
                    &endpoint,
                    "fusioncheckpa",
                    Value::Array(vec![Value::String(addr.clone())]),
                ) {
                    Ok(quote) => {
                        if let Some(claim) = fusion_claim::Candidate::from_quote(addr, &quote)? {
                            claimable.push(claim);
                        }
                    }
                    Err(err) => check_errors.push((addr.clone(), err)),
                }
            }

            if claimable.is_empty() {
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "claimed": [],
                            "errors": check_errors.iter().map(|(a, e)| json!({"address": a, "error": e})).collect::<Vec<_>>(),
                        }))
                        .unwrap_or_default()
                    );
                } else {
                    for (a, e) in &check_errors {
                        println!(
                            "  {} {}  {}",
                            red("✗"),
                            crate::p2p::sanitize_terminal_text(a),
                            crate::p2p::sanitize_terminal_text(e)
                        );
                    }
                    println!(
                        "{}",
                        dim("No claimable Parallel Asset rewards across checked address(es).")
                    );
                }
                return Ok(());
            }

            eprintln!("{}", crate::fusion::SIGNING_NOTICE);
            for claim in &claimable {
                eprintln!("{}", claim.notice());
            }
            if !options.submit {
                println!("{}", bold(&cyan("Fusion Parallel Asset Claim Preview")));
                let mut total_net = 0i128;
                for claim in &claimable {
                    total_net += i128::from(claim.reward);
                    println!(
                        "  {}  Fee {}  Receive {} FLUX (native FLUX)",
                        crate::p2p::sanitize_terminal_text(&claim.address),
                        crate::format_amount(claim.fee.into()),
                        green(&crate::format_amount(claim.reward.into()))
                    );
                }
                for (a, e) in &check_errors {
                    println!(
                        "  {} {}  {}",
                        red("✗"),
                        crate::p2p::sanitize_terminal_text(a),
                        crate::p2p::sanitize_terminal_text(e)
                    );
                }
                if claimable.len() > 1 {
                    println!(
                        "\n  Total Receive: {} FLUX across {} addresses",
                        green(&crate::format_amount(total_net)),
                        claimable.len()
                    );
                }
                let cmd_hint = match explicit_addr {
                    Some(a) => format!(
                        "fluxd-rust fusion claim {} --yes",
                        crate::p2p::sanitize_terminal_text(&a)
                    ),
                    None => "fluxd-rust fusion claim --yes".to_string(),
                };
                let cmd_hint = if claimable.iter().any(|c| c.params(None).is_err()) {
                    format!("{cmd_hint} --expect-api <trusted-url>")
                } else {
                    cmd_hint
                };
                println!(
                    "\n  Re-run with {} to submit Fusion claim(s).",
                    cyan(&cmd_hint)
                );
                return Ok(());
            }

            let mut results: Vec<Value> = Vec::new();
            let mut claim_errors: Vec<Value> = check_errors
                .into_iter()
                .map(|(a, e)| json!({"address": a, "error": e}))
                .collect();
            let confirmed = claimable
                .iter()
                .map(|c| c.params(options.expected_api.as_deref()))
                .collect::<Result<Vec<_>, _>>()?;
            for (claim, params) in claimable.iter().zip(confirmed) {
                let addr = &claim.address;
                match rpc_call(&endpoint, "fusionclaimpa", params) {
                    Ok(res) => {
                        if !json_out {
                            let txid = crate::p2p::sanitize_terminal_text(
                                res.get("txid").and_then(|v| v.as_str()).unwrap_or(""),
                            );
                            println!(
                                "{} Fusion PA claim submitted for {} -> txid {}",
                                green("✓"),
                                crate::p2p::sanitize_terminal_text(addr),
                                cyan(&txid)
                            );
                        }
                        results.push(res);
                    }
                    Err(err) => {
                        if !json_out {
                            println!(
                                "{} Fusion PA claim failed for {}: {}",
                                red("✗"),
                                crate::p2p::sanitize_terminal_text(addr),
                                crate::p2p::sanitize_terminal_text(&err)
                            );
                        }
                        claim_errors.push(json!({"address": addr, "error": err}));
                    }
                }
            }
            if json_out {
                let out = if targets.len() == 1 && results.len() == 1 && claim_errors.is_empty() {
                    results.into_iter().next().unwrap()
                } else {
                    json!({
                        "results": results,
                        "errors": claim_errors,
                    })
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
                );
            }
            Ok(())
        }
        "history" => {
            let params = filtered_args
                .first()
                .map(|a| vec![Value::String(a.clone())])
                .unwrap_or_default();
            let res = rpc_call(&endpoint, "fusionclaimhistory", Value::Array(params))?;
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res).unwrap_or_else(|_| res.to_string())
                );
                return Ok(());
            }
            let addr = crate::p2p::sanitize_terminal_text(
                res.get("address").and_then(|v| v.as_str()).unwrap_or(""),
            );
            println!("{}  {}", bold(&cyan("Fusion PA Claim History")), dim(&addr));
            let claims = res
                .get("claims")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if claims.is_empty() {
                println!("  {}", dim("No claimed Parallel Asset payouts found."));
                return Ok(());
            }
            for item in claims {
                let chain = crate::p2p::sanitize_terminal_text(
                    item.get("chain").and_then(|v| v.as_str()).unwrap_or("flux"),
                );
                let amt = item
                    .get("amount_flux")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let status = crate::p2p::sanitize_terminal_text(
                    item.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                );
                let txid = crate::p2p::sanitize_terminal_text(
                    item.get("txid").and_then(|v| v.as_str()).unwrap_or(""),
                );
                println!(
                    "  {:<10} {:>10.4} FLUX  {:<10} {}",
                    chain, amt, status, txid
                );
            }
            Ok(())
        }
        _ => Err(format!(
            "unknown fusion subcommand '{subcommand}'\n\n{}",
            fusion_usage()
        )),
    }
}

fn run_tx_cli(opts: &ClientOpts, subcommand: &str, args: &[String]) -> Result<(), String> {
    match subcommand.to_ascii_lowercase().as_str() {
        "simulate" | "sim" | "dry-run" => {
            let output = run_tx_simulate_to_string(opts, args, use_color())?;
            println!("{output}");
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("{}", tx_usage());
            Ok(())
        }
        other => Err(format!(
            "unknown tx subcommand '{other}' (expected: simulate)\n\n{}",
            tx_usage()
        )),
    }
}

fn cold_usage() -> String {
    [
        format!("{} — Strictly offline air-gapped QR signer (zero network/DB/RPC access)", bold("fluxd-rust cold")),
        String::new(),
        bold(&cyan("SUBCOMMANDS")),
        format!(
            "  {}  Reassemble FXQR frames and verify destinations, amounts, change, fees, and summary digest",
            green("cold inspect <frames-or-@file> [--network <mainnet|testnet|regtest>] [--json]")
        ),
        format!(
            "  {}  Sign offline using WIF / vault preimage from stdin or file (never CLI argv) after explicit approval",
            green("cold sign <frames-or-@file> --network <mainnet|testnet|regtest> [--key-stdin | --key-file <path>] [--pq-preimage-stdin | --pq-preimage-file <path>] [--confirm-digest <hex>] [--qr] [--out <file>]")
        ),
        format!(
            "  {}  Reassemble signed FXQR frames, verify all scripts, and output raw tx hex",
            green("cold finalize <signed-frames-or-@file> [--network <mainnet|testnet|regtest>] [--out <file>] [--json]")
        ),
        String::new(),
        bold(&cyan("EXAMPLES")),
        "  fluxd-rust cold inspect @unsigned.fxqr --network mainnet".to_string(),
        "  fluxd-rust cold sign @unsigned.fxqr --network mainnet --key-stdin --confirm-digest <sha256> --qr --out signed.fxqr < wif.txt".to_string(),
        "  fluxd-rust cold sign @vault.fxqr --network mainnet --key-stdin --pq-preimage-stdin < secrets.txt".to_string(),
        "  fluxd-rust cold finalize @signed.fxqr --network mainnet".to_string(),
    ]
    .join("\n")
}

fn parse_cold_command(rest: &[String]) -> Result<ColdCommand, String> {
    let Some(first) = rest.first().map(String::as_str) else {
        return Ok(ColdCommand::Help);
    };
    if matches!(first, "help" | "-h" | "--help") {
        return Ok(ColdCommand::Help);
    }
    let tail = &rest[1..];
    match first.to_ascii_lowercase().as_str() {
        "inspect" => {
            let mut frame_sources = Vec::new();
            let mut network: Option<Network> = None;
            let mut target_height: Option<i32> = None;
            let mut key_stdin = false;
            let mut key_file: Option<PathBuf> = None;
            let mut json = false;
            let mut i = 0usize;
            while i < tail.len() {
                let raw = tail[i].as_str();
                let (flag, inline_val) = if raw.starts_with("--") {
                    match raw.split_once('=') {
                        Some((f, v)) => (f, Some(v)),
                        None => (raw, None),
                    }
                } else {
                    (raw, None)
                };
                let take_val = |idx: &mut usize, name: &str| -> Result<String, String> {
                    if let Some(v) = inline_val {
                        return Ok(v.to_string());
                    }
                    *idx += 1;
                    tail.get(*idx)
                        .cloned()
                        .ok_or_else(|| format!("missing value for {name}"))
                };
                match flag {
                    "-h" | "--help" => return Ok(ColdCommand::Help),
                    "--key" | "--privkey" | "--wif" | "--pq-preimage" => {
                        return Err(
                            "refusing to accept secrets on command-line arguments (visible in shell history and ps); use --key-stdin or --key-file / --wif-file <path>"
                                .to_string(),
                        );
                    }
                    "--json" => json = true,
                    "--network" => {
                        let v = take_val(&mut i, "--network")?;
                        network = Some(parse_network_str(&v)?);
                    }
                    "--height" => {
                        let v = take_val(&mut i, "--height")?;
                        let h = v.parse::<i32>().ok().filter(|&h| h >= 0).ok_or_else(|| {
                            format!("invalid --height '{v}' (expected non-negative block height)")
                        })?;
                        target_height = Some(h);
                    }
                    "--key-stdin" => key_stdin = true,
                    "--key-file" | "--wif-file" => {
                        let v = take_val(&mut i, flag)?;
                        key_file = Some(PathBuf::from(v));
                    }
                    other if other.starts_with("--") => {
                        return Err(format!(
                            "unknown option '{other}' for `fluxd-rust cold inspect`"
                        ));
                    }
                    _ => frame_sources.push(tail[i].clone()),
                }
                i += 1;
            }
            if frame_sources.is_empty() {
                return Err(
                    "Missing FXQR frame input.\n  Usage: fluxd-rust cold inspect <fxqr-frames-or-@file> [--network <mainnet|testnet|regtest>] [--height <n>] [--key-stdin | --key-file/--wif-file <path>] [--json]"
                        .to_string(),
                );
            }
            if frame_sources.iter().any(|s| s == "-") && key_stdin {
                return Err(
                    "cannot read both FXQR frames ('-') and secrets from stdin simultaneously; pass frames as arguments or @file"
                        .to_string(),
                );
            }
            Ok(ColdCommand::Inspect {
                frame_sources,
                network,
                target_height,
                key_stdin,
                key_file,
                json,
            })
        }
        "sign" => {
            let mut frame_sources = Vec::new();
            let mut network: Option<Network> = None;
            let mut target_height: Option<i32> = None;
            let mut confirm_digest: Option<String> = None;
            let mut key_stdin = false;
            let mut key_file: Option<PathBuf> = None;
            let mut pq_preimage_stdin = false;
            let mut pq_preimage_file: Option<PathBuf> = None;
            let mut render_qr = false;
            let mut out_path: Option<PathBuf> = None;
            let mut max_chunk_bytes = DEFAULT_FXQR_CHUNK_BYTES;
            let mut json = false;

            let mut i = 0usize;
            while i < tail.len() {
                let raw = tail[i].as_str();
                let (flag, inline_val) = if raw.starts_with("--") {
                    match raw.split_once('=') {
                        Some((f, v)) => (f, Some(v)),
                        None => (raw, None),
                    }
                } else {
                    (raw, None)
                };
                let take_val = |idx: &mut usize, name: &str| -> Result<String, String> {
                    if let Some(v) = inline_val {
                        return Ok(v.to_string());
                    }
                    *idx += 1;
                    tail.get(*idx)
                        .cloned()
                        .ok_or_else(|| format!("missing value for {name}"))
                };

                match flag {
                    "-h" | "--help" => return Ok(ColdCommand::Help),
                    "--key" | "--privkey" | "--wif" | "--pq-preimage" => {
                        return Err(
                            "refusing to accept secrets on command-line arguments (visible in shell history and ps); use --key-stdin, --key-file / --wif-file <path>, --pq-preimage-stdin, or --pq-preimage-file <path>"
                                .to_string(),
                        );
                    }
                    "--network" => {
                        let v = take_val(&mut i, "--network")?;
                        network = Some(parse_network_str(&v)?);
                    }
                    "--height" => {
                        let v = take_val(&mut i, "--height")?;
                        let h = v.parse::<i32>().ok().filter(|&h| h >= 0).ok_or_else(|| {
                            format!("invalid --height '{v}' (expected non-negative block height)")
                        })?;
                        target_height = Some(h);
                    }
                    "--confirm-digest" => {
                        let v = take_val(&mut i, "--confirm-digest")?;
                        confirm_digest = Some(v);
                    }
                    "--key-stdin" => key_stdin = true,
                    "--key-file" | "--wif-file" => {
                        let v = take_val(&mut i, flag)?;
                        key_file = Some(PathBuf::from(v));
                    }
                    "--pq-preimage-stdin" => pq_preimage_stdin = true,
                    "--pq-preimage-file" => {
                        let v = take_val(&mut i, "--pq-preimage-file")?;
                        pq_preimage_file = Some(PathBuf::from(v));
                    }
                    "--qr" => render_qr = true,
                    "--out" | "-o" => {
                        let v = take_val(&mut i, "--out")?;
                        out_path = Some(PathBuf::from(v));
                    }
                    "--max-chunk-bytes" => {
                        let v = take_val(&mut i, "--max-chunk-bytes")?;
                        let parsed = v
                            .parse::<usize>()
                            .map_err(|_| format!("invalid --max-chunk-bytes '{v}'"))?;
                        if !(MIN_FXQR_CHUNK_BYTES..=MAX_FXQR_CHUNK_BYTES).contains(&parsed) {
                            return Err(format!(
                                "--max-chunk-bytes must be between {MIN_FXQR_CHUNK_BYTES} and {MAX_FXQR_CHUNK_BYTES}"
                            ));
                        }
                        max_chunk_bytes = parsed;
                    }
                    "--json" => json = true,
                    other if other.starts_with("--") => {
                        return Err(format!(
                            "unknown option '{other}' for `fluxd-rust cold sign`"
                        ));
                    }
                    _ => frame_sources.push(tail[i].clone()),
                }
                i += 1;
            }

            if frame_sources.is_empty() {
                return Err(
                    "Missing FXQR frame input.\n  Usage: fluxd-rust cold sign <fxqr-frames-or-@file> --network <mainnet|testnet|regtest> [--height <n>] [--key-stdin | --key-file/--wif-file <path>] [--pq-preimage-stdin] [--confirm-digest <hex>] [--qr] [--out <file>]"
                        .to_string(),
                );
            }
            let network = network.ok_or_else(|| {
                "Missing required --network <mainnet|testnet|regtest> on `fluxd-rust cold sign` (never trust network or branch ID from an untrusted online envelope)."
                    .to_string()
            })?;
            if !key_stdin && key_file.is_none() {
                return Err(
                    "Missing signing key source: pass --key-stdin or --key-file / --wif-file <path> (secrets are never passed on CLI argv)."
                        .to_string(),
                );
            }
            if frame_sources.iter().any(|s| s == "-") && (key_stdin || pq_preimage_stdin) {
                return Err(
                    "cannot read both FXQR frames ('-') and secrets from stdin simultaneously; pass frames as arguments or @file"
                        .to_string(),
                );
            }

            Ok(ColdCommand::Sign {
                frame_sources,
                network,
                target_height,
                confirm_digest,
                key_stdin,
                key_file,
                pq_preimage_stdin,
                pq_preimage_file,
                render_qr,
                out_path,
                max_chunk_bytes,
                json,
            })
        }
        "finalize" => {
            let mut frame_sources = Vec::new();
            let mut network: Option<Network> = None;
            let mut target_height: Option<i32> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut json = false;
            let mut i = 0usize;
            while i < tail.len() {
                let raw = tail[i].as_str();
                let (flag, inline_val) = if raw.starts_with("--") {
                    match raw.split_once('=') {
                        Some((f, v)) => (f, Some(v)),
                        None => (raw, None),
                    }
                } else {
                    (raw, None)
                };
                match flag {
                    "-h" | "--help" => return Ok(ColdCommand::Help),
                    "--json" => json = true,
                    "--network" => {
                        let v = if let Some(val) = inline_val {
                            val.to_string()
                        } else {
                            i += 1;
                            tail.get(i)
                                .cloned()
                                .ok_or_else(|| "missing value for --network".to_string())?
                        };
                        network = Some(parse_network_str(&v)?);
                    }
                    "--height" => {
                        let v = if let Some(val) = inline_val {
                            val.to_string()
                        } else {
                            i += 1;
                            tail.get(i)
                                .cloned()
                                .ok_or_else(|| "missing value for --height".to_string())?
                        };
                        let h = v.parse::<i32>().ok().filter(|&h| h >= 0).ok_or_else(|| {
                            format!("invalid --height '{v}' (expected non-negative block height)")
                        })?;
                        target_height = Some(h);
                    }
                    "--out" | "-o" => {
                        let v = if let Some(val) = inline_val {
                            val.to_string()
                        } else {
                            i += 1;
                            tail.get(i)
                                .cloned()
                                .ok_or_else(|| "missing value for --out".to_string())?
                        };
                        out_path = Some(PathBuf::from(v));
                    }
                    other if other.starts_with("--") => {
                        return Err(format!(
                            "unknown option '{other}' for `fluxd-rust cold finalize`"
                        ));
                    }
                    _ => frame_sources.push(tail[i].clone()),
                }
                i += 1;
            }
            if frame_sources.is_empty() {
                return Err(
                    "Missing signed FXQR frame input.\n  Usage: fluxd-rust cold finalize <signed-fxqr-frames-or-@file> [--network <mainnet|testnet|regtest>] [--height <n>] [--out <file>] [--json]"
                        .to_string(),
                );
            }
            Ok(ColdCommand::Finalize {
                frame_sources,
                network,
                target_height,
                out_path,
                json,
            })
        }
        other => Err(format!(
            "unknown cold subcommand '{other}' (expected: inspect | sign | finalize)"
        )),
    }
}

fn read_bounded_utf8<R: Read>(
    mut reader: R,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read {label}: {err}"))?;
    if buf.len() > max_bytes {
        buf.zeroize();
        return Err(format!("{label} exceeds maximum size ({max_bytes} bytes)"));
    }
    String::from_utf8(buf).map_err(|err| {
        let mut raw = err.into_bytes();
        raw.zeroize();
        format!("{label} is not valid UTF-8")
    })
}

fn load_fxqr_frames_from_sources(sources: &[String]) -> Result<Vec<String>, String> {
    const MAX_FRAME_TEXT_BYTES: usize = MAX_FXQR_PAYLOAD_BYTES * 4;
    let mut all_frames = Vec::new();
    for src in sources {
        if src == "-" {
            let text = read_bounded_utf8(std::io::stdin().lock(), MAX_FRAME_TEXT_BYTES, "stdin")?;
            all_frames.extend(extract_fxqr_frames_from_text(&text)?);
        } else if let Some(path) = src.strip_prefix('@') {
            if path.is_empty() {
                return Err("empty file path after '@'".to_string());
            }
            let file = File::open(path)
                .map_err(|err| format!("failed to open FXQR frame file '{path}': {err}"))?;
            let text = read_bounded_utf8(file, MAX_FRAME_TEXT_BYTES, path)?;
            all_frames.extend(extract_fxqr_frames_from_text(&text)?);
        } else {
            all_frames.extend(extract_fxqr_frames_from_text(src)?);
        }
    }
    if all_frames.is_empty() {
        return Err("no FXQR frames supplied".to_string());
    }
    Ok(all_frames)
}

fn parse_secret_material_text(
    raw: &mut String,
    network: Network,
    accept_keys: bool,
    accept_preimages: bool,
    out: &mut SigningMaterial,
) -> Result<(), String> {
    let mut parsed_any = false;
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(wif) = trimmed.strip_prefix("wif:") {
            if !accept_keys {
                return Err("unexpected WIF key line when reading vault preimages".to_string());
            }
            out.keys.push(ZeroizingSecretKey::from_wif(wif, network)?);
            parsed_any = true;
            continue;
        }
        if let Some(hex) = trimmed.strip_prefix("preimage:") {
            if !accept_preimages {
                return Err("unexpected vault preimage line when reading WIF keys".to_string());
            }
            out.pq_preimages.push(ZeroizingPreimage::from_hex(hex)?);
            parsed_any = true;
            continue;
        }

        let is_64_hex = trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
        if accept_keys && accept_preimages {
            if is_64_hex {
                out.pq_preimages.push(ZeroizingPreimage::from_hex(trimmed)?);
            } else {
                out.keys
                    .push(ZeroizingSecretKey::from_wif(trimmed, network)?);
            }
            parsed_any = true;
        } else if accept_keys {
            out.keys
                .push(ZeroizingSecretKey::from_wif(trimmed, network)?);
            parsed_any = true;
        } else if accept_preimages {
            out.pq_preimages.push(ZeroizingPreimage::from_hex(trimmed)?);
            parsed_any = true;
        }
    }
    raw.zeroize();
    if !parsed_any {
        return Err("no non-empty secret lines found".to_string());
    }
    Ok(())
}

fn confirm_cold_sign_from_reader<R: BufRead>(mut reader: R) -> Result<(), String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|err| format!("failed to read confirmation input: {err}"))?;
    if n == 0 {
        return Err("signing aborted: no operator confirmation received".to_string());
    }
    if line.trim() != "SIGN" {
        return Err("signing aborted: operator confirmation did not match 'SIGN'".to_string());
    }
    Ok(())
}

fn require_cold_sign_approval(
    expected_digest: &str,
    confirm_digest: Option<&str>,
    stdin_consumed: bool,
    allow_interactive_tty: bool,
) -> Result<(), String> {
    if let Some(provided) = confirm_digest {
        let trimmed = provided.trim();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid --confirm-digest '{}': expected 64-character SHA-256 hex digest (obtain it from `fluxd-rust cold inspect` using the same signing keys)",
                crate::p2p::sanitize_terminal_text(trimmed)
            ));
        }
        if !trimmed.eq_ignore_ascii_case(expected_digest) {
            return Err(format!(
                "--confirm-digest mismatch (got {}): digest does not match the inspected transaction summary; re-run `fluxd-rust cold inspect` with the same signing keys and verify all inputs, outputs, and fees before signing",
                crate::p2p::sanitize_terminal_text(trimmed)
            ));
        }
        return Ok(());
    }

    if !allow_interactive_tty {
        return Err(
            "refusing to sign blindly without confirmation: inspect the transaction with `fluxd-rust cold inspect` (using the same key options) and re-run with --confirm-digest <sha256>, or confirm interactively in a terminal"
                .to_string(),
        );
    }

    if !stdin_consumed && std::io::stdin().is_terminal() {
        eprint!("Type 'SIGN' to confirm: ");
        let _ = std::io::stderr().flush();
        let stdin = std::io::stdin();
        return confirm_cold_sign_from_reader(stdin.lock());
    }

    #[cfg(unix)]
    if std::io::stderr().is_terminal() {
        let mut tty_out = OpenOptions::new().write(true).open("/dev/tty").map_err(|_| {
            "refusing to sign blindly without an interactive terminal: inspect with `fluxd-rust cold inspect` and re-run with --confirm-digest <sha256>"
                .to_string()
        })?;
        let tty_in = File::open("/dev/tty").map_err(|_| {
            "refusing to sign blindly without an interactive terminal: inspect with `fluxd-rust cold inspect` and re-run with --confirm-digest <sha256>"
                .to_string()
        })?;
        let _ = write!(tty_out, "Type 'SIGN' to confirm: ");
        let _ = tty_out.flush();
        return confirm_cold_sign_from_reader(BufReader::new(tty_in));
    }

    Err(
        "refusing to sign blindly without confirmation: inspect the transaction with `fluxd-rust cold inspect` (using the same key options) and re-run with --confirm-digest <sha256>, or confirm interactively in a terminal"
            .to_string(),
    )
}

fn run_cold_cli(cmd: ColdCommand) -> Result<(), String> {
    run_cold_cli_inner(cmd, true)
}

fn run_cold_cli_inner(cmd: ColdCommand, allow_interactive_tty: bool) -> Result<(), String> {
    const MAX_SECRET_INPUT_BYTES: usize = 64 * 1024;
    match cmd {
        ColdCommand::Help => {
            println!("{}", cold_usage());
            Ok(())
        }
        ColdCommand::Inspect {
            frame_sources,
            network,
            target_height,
            key_stdin,
            key_file,
            json: as_json,
        } => {
            let frames = load_fxqr_frames_from_sources(&frame_sources)?;
            let envelope = reassemble_fxqr_envelope(&frames)?;
            let env_network = envelope.parse_network()?;
            if let Some(expected) = network {
                if env_network != expected {
                    return Err(format!(
                        "envelope network '{}' does not match expected --network '{}'",
                        crate::airgap_qr::AirGapEnvelope::network_str(env_network),
                        crate::airgap_qr::AirGapEnvelope::network_str(expected)
                    ));
                }
            }
            let key_network = network.unwrap_or(env_network);
            let mut material = SigningMaterial::default();
            if let Some(path) = key_file.as_deref() {
                let file = File::open(path).map_err(|err| {
                    format!("failed to open key file '{}': {err}", path.display())
                })?;
                let mut raw = read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, "key file")?;
                let res =
                    parse_secret_material_text(&mut raw, key_network, true, false, &mut material);
                raw.zeroize();
                res?;
            }
            if key_stdin {
                let mut raw =
                    read_bounded_utf8(std::io::stdin().lock(), MAX_SECRET_INPUT_BYTES, "stdin")?;
                let res =
                    parse_secret_material_text(&mut raw, key_network, true, false, &mut material);
                raw.zeroize();
                res?;
            }
            let local_keys = if material.keys.is_empty() {
                None
            } else {
                Some(material.keys.as_slice())
            };
            let inspection =
                inspect_envelope_with_options(&envelope, network, local_keys, target_height)?;
            drop(material);
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&inspection)
                        .map_err(|err| format!("failed to format inspection JSON: {err}"))?
                );
            } else {
                println!("{}", format_inspection_summary(&inspection));
            }
            Ok(())
        }
        ColdCommand::Sign {
            frame_sources,
            network,
            target_height,
            confirm_digest,
            key_stdin,
            key_file,
            pq_preimage_stdin,
            pq_preimage_file,
            render_qr,
            out_path,
            max_chunk_bytes,
            json: as_json,
        } => {
            let frames = load_fxqr_frames_from_sources(&frame_sources)?;
            let mut envelope = reassemble_fxqr_envelope(&frames)?;
            let env_network = envelope.parse_network()?;
            if env_network != network {
                return Err(format!(
                    "envelope network '{}' does not match required --network '{}'",
                    crate::airgap_qr::AirGapEnvelope::network_str(env_network),
                    crate::airgap_qr::AirGapEnvelope::network_str(network)
                ));
            }

            let mut material = SigningMaterial::default();
            if let Some(path) = key_file.as_deref() {
                let file = File::open(path).map_err(|err| {
                    format!("failed to open key file '{}': {err}", path.display())
                })?;
                let mut raw = read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, "key file")?;
                let res = parse_secret_material_text(&mut raw, network, true, false, &mut material);
                raw.zeroize();
                res?;
            }
            if let Some(path) = pq_preimage_file.as_deref() {
                let file = File::open(path).map_err(|err| {
                    format!(
                        "failed to open vault preimage file '{}': {err}",
                        path.display()
                    )
                })?;
                let mut raw =
                    read_bounded_utf8(file, MAX_SECRET_INPUT_BYTES, "vault preimage file")?;
                let res = parse_secret_material_text(&mut raw, network, false, true, &mut material);
                raw.zeroize();
                res?;
            }
            if key_stdin || pq_preimage_stdin {
                let mut raw =
                    read_bounded_utf8(std::io::stdin().lock(), MAX_SECRET_INPUT_BYTES, "stdin")?;
                let res = parse_secret_material_text(
                    &mut raw,
                    network,
                    key_stdin,
                    pq_preimage_stdin,
                    &mut material,
                );
                raw.zeroize();
                res?;
            }

            // Always inspect using the loaded local keys and print the full verification summary
            // to stderr before requiring explicit operator approval.
            let inspection = inspect_envelope_with_options(
                &envelope,
                Some(network),
                Some(&material.keys),
                target_height,
            )?;
            eprintln!("{}", format_inspection_summary(&inspection));

            let stdin_consumed =
                key_stdin || pq_preimage_stdin || frame_sources.iter().any(|s| s == "-");
            require_cold_sign_approval(
                &inspection.summary_digest,
                confirm_digest.as_deref(),
                stdin_consumed,
                allow_interactive_tty,
            )?;

            let outcome = sign_airgap_envelope_with_height(
                &mut envelope,
                Some(network),
                target_height,
                &material,
            )?;
            drop(material);

            let compact = envelope.to_compact_bytes()?;
            let crc32_hex = format!("{:08X}", crc32_ieee(&compact));
            let signed_frames = encode_fxqr_frames(&envelope, max_chunk_bytes)?;

            if let Some(path) = out_path.as_deref() {
                let mut body = signed_frames.join("\n");
                body.push('\n');
                fs::write(path, body).map_err(|err| {
                    format!(
                        "failed to write signed FXQR frames to '{}': {err}",
                        path.display()
                    )
                })?;
            }

            if as_json {
                let payload = json!({
                    "txid": outcome.txid,
                    "summary_digest": inspection.summary_digest,
                    "complete": outcome.complete,
                    "signed_inputs_now": outcome.signed_inputs_now,
                    "verified_inputs": outcome.verified_inputs,
                    "total_inputs": outcome.total_inputs,
                    "frame_count": signed_frames.len(),
                    "crc32": crc32_hex,
                    "frames": signed_frames,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|err| format!("failed to format sign JSON: {err}"))?
                );
            } else if render_qr {
                let ansi = use_color();
                let total = signed_frames.len();
                for (idx, frame) in signed_frames.iter().enumerate() {
                    let rendered = render_fxqr_terminal_styled(frame, idx + 1, total, ansi)?;
                    println!("{rendered}");
                    println!("{frame}");
                    if idx + 1 < total {
                        println!();
                    }
                }
            } else {
                for frame in &signed_frames {
                    println!("{frame}");
                }
            }
            Ok(())
        }
        ColdCommand::Finalize {
            frame_sources,
            network,
            target_height,
            out_path,
            json: as_json,
        } => {
            let frames = load_fxqr_frames_from_sources(&frame_sources)?;
            let envelope = reassemble_fxqr_envelope(&frames)?;
            let (txid, raw_hex) =
                finalize_airgap_envelope_with_height(&envelope, network, target_height)?;
            if let Some(path) = out_path.as_deref() {
                fs::write(path, format!("{raw_hex}\n")).map_err(|err| {
                    format!(
                        "failed to write finalized raw tx hex to '{}': {err}",
                        path.display()
                    )
                })?;
            }
            if as_json {
                let payload = json!({
                    "txid": txid,
                    "hex": raw_hex,
                    "size_bytes": raw_hex.len() / 2,
                    "complete": true,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|err| format!("failed to format finalize JSON: {err}"))?
                );
            } else {
                println!("{raw_hex}");
            }
            Ok(())
        }
    }
}

fn render_completions(shell: &str) -> Result<String, String> {
    let cmds = "start lite tui status stop peers balance ssp pq wallet nodes fusion tx cold fluxnodes logs setup doctor rpc snapshot reindex resync db-info db-integrity completions install-service help version";
    match shell.to_ascii_lowercase().as_str() {
        "bash" => Ok(format!(
            r#"_fluxd_rust_completions() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}"
    if [[ ${{COMP_CWORD}} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "{cmds}" -- "$cur") )
    elif [[ "${{COMP_WORDS[1]}}" == "tx" && ${{COMP_CWORD}} -eq 2 ]]; then
        COMPREPLY=( $(compgen -W "simulate help" -- "$cur") )
    else
        COMPREPLY=( $(compgen -W "--testnet --regtest --lite --explorer --low-ram --fast --headless --daemon --tor --tor-listen --tor-control --allow-remote-tor-control --tor-allow-null-auth --tor-password-file --tor-password --tor-cookie --allow-non-loopback-in-tor --proxy --external-ip --v2transport --no-v2transport --v2-only --expected-checksum --background-verify --assumeutxo-checkpoint --watch --json --offline --prevout --tip-height --tip-time --data-dir --help --help-all" -- "$cur") )
    fi
}}
complete -F _fluxd_rust_completions fluxd-rust
complete -F _fluxd_rust_completions fluxd"#
        )),
        "zsh" => Ok(r#"#compdef fluxd-rust fluxd
_fluxd_rust() {
    local -a commands
    commands=(
        'start:Start your Flux node'
        'lite:Start lightweight pruned node'
        'tui:Open live terminal dashboard'
        'status:Show node sync status'
        'stop:Gracefully stop the running node'
        'peers:List connected peers'
        'balance:Show wallet balance'
        'ssp:Manage 2-of-2 mobile multisig (SSP-compatible)'
        'pq:Manage Hash Vaults'
        'nodes:Manage wallet FluxNodes and delegates'
        'fusion:Check and claim Fusion Parallel Asset rewards'
        'tx:Dry-run raw transactions through consensus VM'
        'cold:Air-gapped offline QR cold signer'
        'fluxnodes:Show FluxNode counts'
        'logs:View node logs'
        'setup:Generate flux.conf'
        'doctor:Run health diagnostics'
        'rpc:Call any JSON-RPC method'
        'reindex:Rebuild indexes from blocks'
        'resync:Resync from network'
        'db-info:Show DB statistics'
        'completions:Generate shell completions'
    )
    _describe 'command' commands
}
compdef _fluxd_rust fluxd-rust fluxd"#
            .to_string()),
        "fish" => {
            let mut out = String::new();
            for (c, desc) in [
                ("start", "Start your Flux node"),
                ("lite", "Start lightweight pruned node"),
                ("tui", "Open live terminal dashboard"),
                ("status", "Show node sync status"),
                ("stop", "Gracefully stop the running node"),
                ("peers", "List connected peers"),
                ("balance", "Show wallet balance"),
                ("ssp", "Manage 2-of-2 mobile multisig (SSP-compatible)"),
                ("pq", "Manage Hash Vaults"),
                (
                    "wallet",
                    "Manage HD seed wallet (info, seed, restore, encrypt, backup, rekey)",
                ),
                ("nodes", "Manage wallet FluxNodes and delegates"),
                ("fusion", "Check and claim Fusion Parallel Asset rewards"),
                ("tx", "Dry-run raw transactions through consensus VM"),
                ("cold", "Air-gapped offline QR cold signer"),
                ("fluxnodes", "Show FluxNode counts"),
                ("logs", "View node logs"),
                ("setup", "Generate flux.conf"),
                ("doctor", "Run health diagnostics"),
                ("rpc", "Call any JSON-RPC method"),
                ("completions", "Generate shell completions"),
            ] {
                out.push_str(&format!(
                    "complete -c fluxd-rust -n '__fish_use_subcommand' -a '{c}' -d '{desc}'\n"
                ));
            }
            for (flag, desc) in [
                ("tor", "Route outbound P2P through Tor SOCKS5"),
                (
                    "tor-listen",
                    "Auto-create a Tor v3 hidden service and join the .onion mesh",
                ),
                (
                    "tor-control",
                    "Tor ControlPort host:port (default 127.0.0.1:9051)",
                ),
                (
                    "allow-remote-tor-control",
                    "Permit non-loopback Tor ControlPort address",
                ),
                (
                    "tor-allow-null-auth",
                    "Allow unauthenticated NULL Tor ControlPort auth",
                ),
                (
                    "tor-password-file",
                    "File containing Tor ControlPort password",
                ),
                ("tor-password", "Tor ControlPort password"),
                ("tor-cookie", "Tor ControlPort SAFECOOKIE file path"),
                (
                    "allow-non-loopback-in-tor",
                    "Permit non-loopback dashboard/Electrum/Esplora bind in Tor mode",
                ),
                ("proxy", "Route outbound P2P through a SOCKS5 proxy"),
                ("external-ip", "Public IP to advertise to P2P peers"),
                ("v2transport", "Enable Flux v2 encrypted P2P transport"),
                ("no-v2transport", "Disable Flux v2 encrypted P2P transport"),
                ("v2-only", "Require Flux v2 encrypted P2P transport"),
            ] {
                out.push_str(&format!("complete -c fluxd-rust -l '{flag}' -d '{desc}'\n"));
            }
            Ok(out.trim_end().to_string())
        }
        other => Err(format!(
            "unsupported shell '{other}' (expected bash, zsh, or fish)"
        )),
    }
}

fn run_completions(shell: &str) -> Result<(), String> {
    let rendered = render_completions(shell)?;
    println!("{rendered}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rpc_param_coerces_json_types_and_preserves_hex_hashes() {
        assert_eq!(parse_rpc_param("true"), json!(true));
        assert_eq!(parse_rpc_param("false"), json!(false));
        assert_eq!(parse_rpc_param("null"), Value::Null);
        assert_eq!(parse_rpc_param("42"), json!(42));
        assert_eq!(parse_rpc_param("-5"), json!(-5));
        assert_eq!(parse_rpc_param("1.25"), json!(1.25));
        assert_eq!(parse_rpc_param("[1,2]"), json!([1, 2]));
        assert_eq!(parse_rpc_param("{\"a\":1}"), json!({"a": 1}));
        // Hex block/tx hashes containing digits + 'e' must remain strings, not floats!
        assert_eq!(
            parse_rpc_param("00000000123e4567"),
            json!("00000000123e4567")
        );
        assert_eq!(parse_rpc_param("t1abc"), json!("t1abc"));
    }

    #[test]
    fn setup_writes_flux_conf_and_refuses_overwrite_without_force() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-cli-setup-test-{}-{nanos}",
            std::process::id()
        ));
        run_setup(
            &dir,
            None,
            Network::Testnet,
            NodeMode::Lite,
            Some(RunProfile::Low),
            false,
        )
        .expect("initial setup");
        let conf_path = dir.join("flux.conf");
        let contents = fs::read_to_string(&conf_path).expect("read conf");
        assert!(contents.contains("testnet=1"));
        assert!(contents.contains("profile=low-ram"));

        assert!(
            run_setup(&dir, None, Network::Mainnet, NodeMode::Full, None, false).is_err(),
            "setup without --force must refuse overwriting existing flux.conf"
        );
        run_setup(
            &dir,
            None,
            Network::Mainnet,
            NodeMode::Full,
            Some(RunProfile::High),
            true,
        )
        .expect("setup with --force");
        let overwritten = fs::read_to_string(&conf_path).expect("read overwritten");
        assert!(overwritten.contains("profile=fast"));
        assert!(!overwritten.contains("testnet=1"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn completions_supports_bash_zsh_fish_and_rejects_unknown() {
        let bash = render_completions("bash").expect("bash completions");
        assert!(bash.contains("ssp"));
        assert!(bash.contains("pq"));
        assert!(bash.contains("tx"));
        assert!(bash.contains("cold"));
        assert!(bash.contains("--offline"));
        assert!(bash.contains("--prevout"));
        let zsh = render_completions("zsh").expect("zsh completions");
        assert!(zsh.contains("'tx:"));
        assert!(zsh.contains("'cold:"));
        let fish = render_completions("fish").expect("fish completions");
        assert!(fish.contains("-a 'tx'"));
        assert!(fish.contains("-a 'cold'"));
        assert!(bash.contains("--tor"));
        assert!(bash.contains("--tor-listen"));
        assert!(bash.contains("--tor-control"));
        assert!(bash.contains("--proxy"));
        assert!(run_completions("zsh").is_ok());
        assert!(run_completions("fish").is_ok());
        assert!(run_completions("powershell").is_err());
    }

    #[test]
    fn install_service_renders_hardened_systemd_unit_and_writes_file() {
        let unit = render_systemd_unit(
            Path::new("/usr/local/bin/fluxd-rust"),
            Path::new("/var/lib/fluxd"),
            true,
            false,
        )
        .expect("render user unit");
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/fluxd-rust start --headless --lite --data-dir /var/lib/fluxd"
        ));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(unit.contains("NoNewPrivileges=true"));
        assert!(unit.contains("ProtectSystem=strict"));
        assert!(unit.contains("UMask=0077"));
        assert!(unit.contains("PrivateDevices=yes"));
        assert!(unit.contains("ProtectKernelTunables=yes"));
        assert!(unit.contains("ProtectKernelModules=yes"));
        assert!(unit.contains("ProtectControlGroups=yes"));
        assert!(unit.contains("RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX"));
        assert!(unit.contains("ReadWritePaths=/var/lib/fluxd"));
        assert!(unit.contains("KillSignal=SIGINT"));

        let sys_unit = render_systemd_unit(
            Path::new("/opt/my bin/fluxd-rust"),
            Path::new("/var/lib/$flux data"),
            false,
            true,
        )
        .expect("render system unit");
        assert!(sys_unit.contains("WantedBy=multi-user.target"));
        assert!(sys_unit.contains("User="));
        assert!(sys_unit.contains("Group="));
        assert!(sys_unit.contains("ProtectHome=read-only"));
        assert!(sys_unit.contains(
            "ExecStart=\"/opt/my bin/fluxd-rust\" start --headless --data-dir \"/var/lib/$$flux data\""
        ));
        assert!(render_systemd_unit(
            Path::new("/usr/local/bin/fluxd-rust"),
            Path::new("/var/lib/bad\nExecStart=/bin/sh"),
            false,
            true,
        )
        .is_err());

        let tmp = std::env::temp_dir().join(format!(
            "fluxd-rust-service-test-{}.service",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);
        run_install_service(Path::new("/tmp/flux-data"), false, false, Some(&tmp), false)
            .expect("install service to custom output");
        let written = fs::read_to_string(&tmp).expect("read written unit");
        assert!(written.contains("start --headless --data-dir /tmp/flux-data"));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn read_tail_lines_streams_last_n_lines_and_setup_lite_writes_lite_flag() {
        let dir = std::env::temp_dir().join(format!("fluxd-cli-tail-lite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let log_path = dir.join("fluxd.log");
        let mut content = String::new();
        for i in 1..=200 {
            content.push_str(&format!("log line {i:04}\n"));
        }
        fs::write(&log_path, content).unwrap();
        let tail = read_tail_lines(&log_path, 5).expect("read tail");
        assert_eq!(
            tail,
            vec![
                "log line 0196",
                "log line 0197",
                "log line 0198",
                "log line 0199",
                "log line 0200",
            ]
        );

        run_setup(&dir, None, Network::Mainnet, NodeMode::Lite, None, true).expect("setup lite");
        let conf = fs::read_to_string(dir.join("flux.conf")).expect("read conf");
        assert!(conf.contains("lite=1"));
        assert!(conf.contains("profile=low-ram"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_ssp_and_pq_simple_commands() {
        let ssp_cmd = try_parse_simple_command(&[
            "ssp".to_string(),
            "relay".to_string(),
            "local".to_string(),
        ])
        .expect("parse ssp")
        .expect("should match ssp");
        match ssp_cmd {
            SimpleCommand::Ssp {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "relay");
                assert_eq!(args, vec!["local"]);
            }
            _ => panic!("expected SimpleCommand::Ssp"),
        }

        let pq_cmd = try_parse_simple_command(&["pq".to_string(), "multisig".to_string()])
            .expect("parse pq")
            .expect("should match pq");
        match pq_cmd {
            SimpleCommand::Pq { subcommand, .. } => assert_eq!(subcommand, "multisig"),
            _ => panic!("expected SimpleCommand::Pq"),
        }

        let inh_cmd = try_parse_simple_command(&[
            "pq".to_string(),
            "inheritance-new".to_string(),
            "--locktime".to_string(),
            "2500000".to_string(),
            "--label".to_string(),
            "estate".to_string(),
        ])
        .expect("parse pq inheritance-new")
        .expect("should match pq");
        match inh_cmd {
            SimpleCommand::Pq {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "inheritance-new");
                assert_eq!(args, vec!["--locktime", "2500000", "--label", "estate"]);
            }
            _ => panic!("expected SimpleCommand::Pq"),
        }

        let claw_cmd = try_parse_simple_command(&[
            "pq".to_string(),
            "clawback-new".to_string(),
            "--delay-blocks".to_string(),
            "144".to_string(),
        ])
        .expect("parse pq clawback-new")
        .expect("should match pq");
        match claw_cmd {
            SimpleCommand::Pq {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "clawback-new");
                assert_eq!(args, vec!["--delay-blocks", "144"]);
            }
            _ => panic!("expected SimpleCommand::Pq"),
        }

        let spend_cmd = try_parse_simple_command(&[
            "pq".to_string(),
            "timelock-spend".to_string(),
            "t3VaultAddr".to_string(),
            "heir".to_string(),
            "t1DestAddr".to_string(),
        ])
        .expect("parse pq timelock-spend")
        .expect("should match pq");
        match spend_cmd {
            SimpleCommand::Pq {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "timelock-spend");
                assert_eq!(args, vec!["t3VaultAddr", "heir", "t1DestAddr"]);
            }
            _ => panic!("expected SimpleCommand::Pq"),
        }

        // M5: pq timelock-spend MUST refuse secrets on CLI argv (--privkey-wif, --preimage).
        assert!(parse_pq_timelock_spend_args(&[
            "t3VaultAddr".to_string(),
            "heir".to_string(),
            "t1DestAddr".to_string(),
            "--privkey-wif".to_string(),
            "L1SecretWif".to_string(),
        ])
        .is_err());
        assert!(parse_pq_timelock_spend_args(&[
            "t3VaultAddr".to_string(),
            "heir".to_string(),
            "t1DestAddr".to_string(),
            "--preimage".to_string(),
            "aa".repeat(32),
        ])
        .is_err());
        assert!(parse_pq_timelock_spend_args(&[
            "t3VaultAddr".to_string(),
            "heir".to_string(),
            "t1DestAddr".to_string(),
            "--privkey-wif=L1SecretWif".to_string(),
        ])
        .is_err());

        // Safe file, stdin, and --redeem-script (@file and inline hex) flows succeed cleanly.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-pq-timelock-spend-cli-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        let wif_path = dir.join("heir.wif");
        let pre_path = dir.join("heir.pre");
        let rs_path = dir.join("kit.json");
        let sample_pre = "ab".repeat(32);
        fs::write(&wif_path, "L1TestWifValue\n").unwrap();
        fs::write(&pre_path, format!("{sample_pre}\n")).unwrap();
        fs::write(&rs_path, "{\"redeem_script_hex\":\"63a820deadbeef\"}\n").unwrap();

        let parsed_files = parse_pq_timelock_spend_args(&[
            "t3VaultAddr".to_string(),
            "heir".to_string(),
            "t1DestAddr".to_string(),
            "--fee".to_string(),
            "15000".to_string(),
            "--privkey-file".to_string(),
            wif_path.display().to_string(),
            "--preimage-file".to_string(),
            pre_path.display().to_string(),
            "--redeem-script".to_string(),
            format!("@{}", rs_path.display()),
        ])
        .expect("parse safe file args");
        let (wif_loaded, pre_loaded, rs_loaded) =
            load_pq_timelock_spend_inputs(&parsed_files, std::io::Cursor::new(b""))
                .expect("load file secrets");
        assert_eq!(
            wif_loaded.as_deref().map(String::as_str),
            Some("L1TestWifValue")
        );
        assert_eq!(
            pre_loaded.as_deref().map(String::as_str),
            Some(sample_pre.as_str())
        );
        assert_eq!(rs_loaded.as_deref(), Some("63a820deadbeef"));

        // Combined --privkey-stdin + --preimage-stdin + inline --redeem-script.
        let parsed_stdin = parse_pq_timelock_spend_args(&[
            "t3VaultAddr".to_string(),
            "emergency".to_string(),
            "t1DestAddr".to_string(),
            "--privkey-stdin".to_string(),
            "--preimage-stdin".to_string(),
            "--redeem-script=63a820cafe".to_string(),
        ])
        .expect("parse stdin args");
        let stdin_buf = format!("L1EmergencyWif\n{sample_pre}\n");
        let (w2, p2, r2) = load_pq_timelock_spend_inputs(
            &parsed_stdin,
            std::io::Cursor::new(stdin_buf.as_bytes()),
        )
        .expect("load stdin secrets");
        assert_eq!(w2.as_deref().map(String::as_str), Some("L1EmergencyWif"));
        assert_eq!(p2.as_deref().map(String::as_str), Some(sample_pre.as_str()));
        assert_eq!(r2.as_deref(), Some("63a820cafe"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_log_stream_chunk_strips_escape_and_bidi_controls() {
        let raw = "ok\tline\n\x1b]52;c;evil\x07\u{202E}spoof\u{009B}31m\r\nnext";
        let safe = sanitize_log_stream_chunk(raw);
        assert!(safe.contains("ok\tline\n"));
        assert!(safe.ends_with("\nnext"));
        assert!(!safe.contains('\x1b'));
        assert!(!safe.contains('\x07'));
        assert!(!safe.contains('\r'));
        assert!(!safe.contains('\u{202E}'));
        assert!(!safe.contains('\u{009B}'));
    }

    #[test]
    fn tx_simulate_cli_offline_supports_inline_hex_file_and_json() {
        use fluxd_primitives::hash::hash160;
        use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
        use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
        use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};

        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[0x44u8; 32]).expect("sk");
        let pk = PublicKey::from_secret_key(&secp, &sk).serialize();
        let h = hash160(&pk);
        let mut spk = vec![0x76, 0xa9, 0x14];
        spk.extend_from_slice(&h);
        spk.extend_from_slice(&[0x88, 0xac]);

        let prev_hash = [0x88u8; 32];
        let mut tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: fluxd_primitives::outpoint::OutPoint {
                    hash: prev_hash,
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 9_990_000,
                script_pubkey: spk.clone(),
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
        let digest =
            signature_hash(&tx, Some(0), &spk, 10_000_000, SighashType(SIGHASH_ALL), 0).unwrap();
        let mut sig = secp.sign_ecdsa(&Message::from_digest(digest), &sk);
        sig.normalize_s();
        let mut sig_bytes = sig.serialize_der().to_vec();
        sig_bytes.push(SIGHASH_ALL as u8);
        let mut script_sig = Vec::new();
        script_sig.push(sig_bytes.len() as u8);
        script_sig.extend_from_slice(&sig_bytes);
        script_sig.push(pk.len() as u8);
        script_sig.extend_from_slice(&pk);
        tx.vin[0].script_sig = script_sig;

        let raw_hex = crate::tx_sim::hex_encode(&tx.consensus_encode().unwrap());
        let prevout_arg = format!(
            "{}:0:10000000:{}",
            crate::stats::hash256_to_hex(&prev_hash),
            crate::tx_sim::hex_encode(&spk)
        );

        // 1. Parse `fluxd-rust tx simulate ...`
        let parsed = try_parse_simple_command(&[
            "tx".to_string(),
            "simulate".to_string(),
            raw_hex.clone(),
            "--offline".to_string(),
            "--regtest".to_string(),
            "--prevout".to_string(),
            prevout_arg.clone(),
        ])
        .expect("parse tx")
        .expect("should match tx");

        let (opts, sub, args) = match parsed {
            SimpleCommand::Tx {
                opts,
                subcommand,
                args,
            } => (opts, subcommand, args),
            _ => panic!("expected SimpleCommand::Tx"),
        };
        assert_eq!(sub, "simulate");

        // Pretty terminal report
        let pretty = run_tx_simulate_to_string(&opts, &args, false).expect("offline pretty");
        assert!(pretty.contains("WOULD_ACCEPT"));
        assert!(pretty.contains("PASS"));
        assert!(pretty.contains("P2PKH"));
        assert!(pretty.contains("10,000 zat"));

        // JSON report from @file
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_file = std::env::temp_dir().join(format!(
            "fluxd-tx-sim-cli-{}-{nanos}.hex",
            std::process::id()
        ));
        fs::write(&tmp_file, format!("{raw_hex}\n")).expect("write hex file");

        let json_out = run_tx_simulate_to_string(
            &ClientOpts::default(),
            &[
                format!("@{}", tmp_file.display()),
                "--offline".to_string(),
                "--regtest".to_string(),
                "--json".to_string(),
                "--prevout".to_string(),
                prevout_arg,
            ],
            false,
        )
        .expect("offline json from @file");
        let parsed_json: Value = serde_json::from_str(&json_out).expect("valid json");
        assert_eq!(parsed_json["verdict"], json!("WOULD_ACCEPT"));
        assert_eq!(parsed_json["fee_zat"], json!(10_000));
        assert_eq!(parsed_json["inputs"][0]["vm_status"], json!("PASS"));

        let _ = fs::remove_file(&tmp_file);
    }

    #[test]
    fn parse_and_run_cold_cli_offline_end_to_end() {
        use crate::airgap_qr::{AirGapEnvelope, AirGapInputMeta, FXPS_VERSION};
        use fluxd_primitives::address::secret_key_to_wif;
        use fluxd_primitives::hash::hash160;
        use fluxd_primitives::outpoint::OutPoint;
        use fluxd_primitives::transaction::{Transaction, TxIn, TxOut, SAPLING_VERSION_GROUP_ID};

        // Refuses secrets passed directly on CLI argv.
        assert!(try_parse_simple_command(&[
            "cold".to_string(),
            "sign".to_string(),
            "@in.fxqr".to_string(),
            "--network".to_string(),
            "mainnet".to_string(),
            "--wif".to_string(),
            "secret".to_string(),
        ])
        .is_err());

        // Refuses `cold sign` without explicit --network <mainnet|testnet|regtest>.
        assert!(try_parse_simple_command(&[
            "cold".to_string(),
            "sign".to_string(),
            "@in.fxqr".to_string(),
            "--key-stdin".to_string(),
        ])
        .is_err());

        // Refuses reading both frames ('-') and secrets from stdin simultaneously.
        assert!(try_parse_simple_command(&[
            "cold".to_string(),
            "sign".to_string(),
            "-".to_string(),
            "--network".to_string(),
            "mainnet".to_string(),
            "--key-stdin".to_string(),
        ])
        .is_err());

        // Interactive confirmation accepts exact 'SIGN' and rejects anything else.
        assert!(confirm_cold_sign_from_reader(std::io::Cursor::new(b"SIGN\n")).is_ok());
        assert!(confirm_cold_sign_from_reader(std::io::Cursor::new(b"sign\n")).is_err());
        assert!(confirm_cold_sign_from_reader(std::io::Cursor::new(b"yes\n")).is_err());
        assert!(confirm_cold_sign_from_reader(std::io::Cursor::new(b"")).is_err());

        // Parses inspect / sign / finalize commands cleanly with --network and --confirm-digest.
        let sample_digest = "a".repeat(64);
        let parsed = try_parse_simple_command(&[
            "cold".to_string(),
            "sign".to_string(),
            "@unsigned.fxqr".to_string(),
            "--network".to_string(),
            "mainnet".to_string(),
            "--confirm-digest".to_string(),
            sample_digest.clone(),
            "--key-stdin".to_string(),
            "--pq-preimage-stdin".to_string(),
            "--qr".to_string(),
            "--out=/tmp/signed.fxqr".to_string(),
        ])
        .expect("parse cold sign")
        .expect("matched cold");
        match parsed {
            SimpleCommand::Cold(cmd) => assert_eq!(
                cmd,
                ColdCommand::Sign {
                    frame_sources: vec!["@unsigned.fxqr".to_string()],
                    network: Network::Mainnet,
                    target_height: None,
                    confirm_digest: Some(sample_digest),
                    key_stdin: true,
                    key_file: None,
                    pq_preimage_stdin: true,
                    pq_preimage_file: None,
                    render_qr: true,
                    out_path: Some(PathBuf::from("/tmp/signed.fxqr")),
                    max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                    json: false,
                }
            ),
            _ => panic!("expected SimpleCommand::Cold"),
        }

        // `cold inspect` accepts `--wif-file` / `--key-file` and `--height` while rejecting raw `--wif`.
        assert!(try_parse_simple_command(&[
            "cold".to_string(),
            "inspect".to_string(),
            "@in.fxqr".to_string(),
            "--wif".to_string(),
            "secret".to_string(),
        ])
        .is_err());
        let parsed_inspect = try_parse_simple_command(&[
            "cold".to_string(),
            "inspect".to_string(),
            "@in.fxqr".to_string(),
            "--network".to_string(),
            "mainnet".to_string(),
            "--wif-file".to_string(),
            "/tmp/k.wif".to_string(),
            "--height".to_string(),
            "2020000".to_string(),
        ])
        .expect("parse cold inspect")
        .expect("matched cold inspect");
        match parsed_inspect {
            SimpleCommand::Cold(cmd) => assert_eq!(
                cmd,
                ColdCommand::Inspect {
                    frame_sources: vec!["@in.fxqr".to_string()],
                    network: Some(Network::Mainnet),
                    target_height: Some(2_020_000),
                    key_stdin: false,
                    key_file: Some(PathBuf::from("/tmp/k.wif")),
                    json: false,
                }
            ),
            _ => panic!("expected SimpleCommand::Cold"),
        }

        // Full offline sign + finalize via temp files (zero network/RPC/DB access).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fluxd-cold-cli-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");

        let sk_raw = [0x19u8; 32];
        let wif = secret_key_to_wif(&sk_raw, Network::Regtest, true);
        let key = ZeroizingSecretKey::from_wif(&wif, Network::Regtest).expect("wif");
        let pkh = hash160(&key.pubkey_bytes().unwrap());
        let mut spk = vec![0x76, 0xa9, 0x14];
        spk.extend_from_slice(&pkh);
        spk.extend_from_slice(&[0x88, 0xac]);

        let attacker_key = ZeroizingSecretKey::from_raw_bytes([0x99u8; 32], true).unwrap();
        let attacker_pkh = hash160(&attacker_key.pubkey_bytes().unwrap());
        let mut attacker_spk = vec![0x76, 0xa9, 0x14];
        attacker_spk.extend_from_slice(&attacker_pkh);
        attacker_spk.extend_from_slice(&[0x88, 0xac]);

        let prev_tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x21; 32],
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 100_000_000,
                script_pubkey: spk.clone(),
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
        let prev_txid = prev_tx.txid().expect("prev txid");
        let prev_tx_hex = crate::airgap_qr::hex_bytes(&prev_tx.consensus_encode().unwrap());
        let prevout = OutPoint {
            hash: prev_txid,
            index: 0,
        };
        let tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: prevout.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 99_990_000,
                script_pubkey: spk.clone(),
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
        let env = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "regtest".to_string(),
            consensus_branch_id: None,
            target_height: None,
            unsigned_tx_hex: crate::airgap_qr::hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: crate::stats::hash256_to_hex(&prevout.hash),
                vout: prevout.index,
                value_zat: 100_000_000,
                script_pubkey_hex: crate::airgap_qr::hex_bytes(&spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: Vec::new(),
        };
        let unsigned_frames = encode_fxqr_frames(&env, DEFAULT_FXQR_CHUNK_BYTES).unwrap();
        let unsigned_path = dir.join("unsigned.fxqr");
        let key_path = dir.join("key.wif");
        let signed_path = dir.join("signed.fxqr");
        let final_path = dir.join("final.hex");
        fs::write(&unsigned_path, unsigned_frames.join("\n")).unwrap();
        fs::write(&key_path, format!("{wif}\n")).unwrap();

        let expected_digest =
            inspect_envelope_with_options(&env, Some(Network::Regtest), Some(&[key]), None)
                .expect("inspect digest")
                .summary_digest;

        // Inspect succeeds with matching --network (and --key-file) and fails on mismatch.
        run_cold_cli_inner(
            ColdCommand::Inspect {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Some(Network::Regtest),
                target_height: None,
                key_stdin: false,
                key_file: Some(key_path.clone()),
                json: true,
            },
            false,
        )
        .expect("cold inspect");
        assert!(run_cold_cli_inner(
            ColdCommand::Inspect {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Some(Network::Mainnet),
                target_height: None,
                key_stdin: false,
                key_file: None,
                json: false,
            },
            false,
        )
        .is_err());

        // Refuses blind signing when neither --confirm-digest nor interactive terminal is provided,
        // and NEVER leaks the expected digest in the error message (M14)!
        let blind_err = run_cold_cli_inner(
            ColdCommand::Sign {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Network::Regtest,
                target_height: None,
                confirm_digest: None,
                key_stdin: false,
                key_file: Some(key_path.clone()),
                pq_preimage_stdin: false,
                pq_preimage_file: None,
                render_qr: false,
                out_path: Some(signed_path.clone()),
                max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                json: false,
            },
            false,
        )
        .expect_err("must refuse blind signing");
        assert!(
            !blind_err.contains(&expected_digest),
            "blind signing error must NEVER print expected summary_digest"
        );

        // Refuses signing when --confirm-digest does not match, and NEVER leaks expected_digest!
        let mismatch_err = run_cold_cli_inner(
            ColdCommand::Sign {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Network::Regtest,
                target_height: None,
                confirm_digest: Some("0".repeat(64)),
                key_stdin: false,
                key_file: Some(key_path.clone()),
                pq_preimage_stdin: false,
                pq_preimage_file: None,
                render_qr: false,
                out_path: Some(signed_path.clone()),
                max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                json: false,
            },
            false,
        )
        .expect_err("must refuse mismatched confirm-digest");
        assert!(
            !mismatch_err.contains(&expected_digest),
            "confirm-digest mismatch error must NEVER print expected summary_digest"
        );

        // Refuses signing when --network mismatches envelope.network!
        assert!(run_cold_cli_inner(
            ColdCommand::Sign {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Network::Mainnet,
                target_height: None,
                confirm_digest: Some(expected_digest.clone()),
                key_stdin: false,
                key_file: Some(key_path.clone()),
                pq_preimage_stdin: false,
                pq_preimage_file: None,
                render_qr: false,
                out_path: Some(signed_path.clone()),
                max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                json: false,
            },
            false,
        )
        .is_err());

        // Succeeds with matching --network and --confirm-digest.
        run_cold_cli_inner(
            ColdCommand::Sign {
                frame_sources: vec![format!("@{}", unsigned_path.display())],
                network: Network::Regtest,
                target_height: None,
                confirm_digest: Some(expected_digest),
                key_stdin: false,
                key_file: Some(key_path.clone()),
                pq_preimage_stdin: false,
                pq_preimage_file: None,
                render_qr: false,
                out_path: Some(signed_path.clone()),
                max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                json: false,
            },
            false,
        )
        .expect("cold sign");

        // Finalize rejects network mismatch and succeeds with matching network.
        assert!(run_cold_cli_inner(
            ColdCommand::Finalize {
                frame_sources: vec![format!("@{}", signed_path.display())],
                network: Some(Network::Mainnet),
                target_height: None,
                out_path: Some(final_path.clone()),
                json: false,
            },
            false,
        )
        .is_err());

        run_cold_cli_inner(
            ColdCommand::Finalize {
                frame_sources: vec![format!("@{}", signed_path.display())],
                network: Some(Network::Regtest),
                target_height: None,
                out_path: Some(final_path.clone()),
                json: false,
            },
            false,
        )
        .expect("cold finalize");

        let final_hex = fs::read_to_string(&final_path).unwrap();
        let final_bytes = crate::airgap_qr::decode_hex(final_hex.trim()).unwrap();
        let decoded_tx = Transaction::consensus_decode(&final_bytes).unwrap();
        assert!(!decoded_tx.vin[0].script_sig.is_empty());

        // Forged change_output_indices pointing to attacker address MUST NOT be trusted as change.
        let mut forged_change_tx = tx.clone();
        forged_change_tx.vout[0].script_pubkey = attacker_spk;
        let forged_env = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "regtest".to_string(),
            consensus_branch_id: None,
            target_height: None,
            unsigned_tx_hex: crate::airgap_qr::hex_bytes(
                &forged_change_tx.consensus_encode().unwrap(),
            ),
            inputs: env.inputs.clone(),
            prev_txs: env.prev_txs.clone(),
            signed: false,
            change_output_indices: vec![0],
        };
        let key_check = ZeroizingSecretKey::from_wif(&wif, Network::Regtest).expect("wif");
        let forged_insp = inspect_envelope_with_options(
            &forged_env,
            Some(Network::Regtest),
            Some(&[key_check]),
            None,
        )
        .expect("inspect forged change");
        assert_eq!(forged_insp.change_outputs.len(), 0);
        assert_eq!(forged_insp.external_outputs.len(), 1);
        assert!(forged_insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #0")));

        // Legacy non-overwintered and shielded transactions MUST be rejected by cold inspect & cold sign.
        let mut legacy_tx = tx.clone();
        legacy_tx.f_overwintered = false;
        legacy_tx.version = 1;
        legacy_tx.version_group_id = 0;
        let legacy_env = AirGapEnvelope {
            unsigned_tx_hex: crate::airgap_qr::hex_bytes(&legacy_tx.consensus_encode().unwrap()),
            ..env.clone()
        };
        let legacy_path = dir.join("legacy.fxqr");
        fs::write(
            &legacy_path,
            encode_fxqr_frames(&legacy_env, DEFAULT_FXQR_CHUNK_BYTES)
                .unwrap()
                .join("\n"),
        )
        .unwrap();
        assert!(run_cold_cli_inner(
            ColdCommand::Inspect {
                frame_sources: vec![format!("@{}", legacy_path.display())],
                network: Some(Network::Regtest),
                target_height: None,
                key_stdin: false,
                key_file: None,
                json: false,
            },
            false,
        )
        .is_err());

        let mut shielded_tx = tx;
        shielded_tx.value_balance = 5000;
        let shielded_env = AirGapEnvelope {
            unsigned_tx_hex: crate::airgap_qr::hex_bytes(&shielded_tx.consensus_encode().unwrap()),
            ..env
        };
        let shielded_path = dir.join("shielded.fxqr");
        fs::write(
            &shielded_path,
            encode_fxqr_frames(&shielded_env, DEFAULT_FXQR_CHUNK_BYTES)
                .unwrap()
                .join("\n"),
        )
        .unwrap();
        assert!(run_cold_cli_inner(
            ColdCommand::Inspect {
                frame_sources: vec![format!("@{}", shielded_path.display())],
                network: Some(Network::Regtest),
                target_height: None,
                key_stdin: false,
                key_file: None,
                json: false,
            },
            false,
        )
        .is_err());
        assert!(run_cold_cli_inner(
            ColdCommand::Sign {
                frame_sources: vec![format!("@{}", shielded_path.display())],
                network: Network::Regtest,
                target_height: None,
                confirm_digest: Some("0".repeat(64)),
                key_stdin: false,
                key_file: Some(key_path),
                pq_preimage_stdin: false,
                pq_preimage_file: None,
                render_qr: false,
                out_path: None,
                max_chunk_bytes: DEFAULT_FXQR_CHUNK_BYTES,
                json: false,
            },
            false,
        )
        .is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_hardening_refuses_stale_cookie_plaintext_remote_rpc_and_sanitizes_output() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-cli-hardening-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(RPC_COOKIE_FILE), "__cookie__:stale-secret").unwrap();

        // 1. M20: Refuses stale cookie when .lock is NOT held by a live daemon process.
        let opts = ClientOpts {
            data_dir: dir.clone(),
            data_dir_set: true,
            ..Default::default()
        };
        let err = resolve_rpc_endpoint(&opts).expect_err("must refuse stale cookie without .lock");
        assert!(err.contains("stale cookie") || err.contains("not actively locked"));

        // Holding an active .lock allows cookie auth on loopback!
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(DATA_DIR_LOCK_FILE_NAME))
            .unwrap();
        lock_file.try_lock().expect("acquire .lock");
        let ep = resolve_rpc_endpoint(&opts).expect("live .lock permits loopback cookie");
        assert_eq!(
            ep.auth,
            Some(("__cookie__".to_string(), "stale-secret".to_string()))
        );
        drop(lock_file);

        // 2. D-L16: Refuses sending credentials over plaintext HTTP to non-loopback endpoint
        //    unless --allow-plaintext-rpc is explicitly set.
        let mut remote_opts = ClientOpts {
            data_dir: dir.clone(),
            rpc_addr: Some("203.0.113.10:16124".parse().unwrap()),
            rpc_user: Some("u".to_string()),
            rpc_pass: Some("p".to_string()),
            ..Default::default()
        };
        let remote_err =
            resolve_rpc_endpoint(&remote_opts).expect_err("must refuse remote plaintext creds");
        assert!(remote_err.contains("--allow-plaintext-rpc"));

        remote_opts.allow_plaintext_rpc = true;
        assert!(resolve_rpc_endpoint(&remote_opts).is_ok());

        // Under tor=1 in flux.conf, even --allow-plaintext-rpc MUST fail closed on non-loopback!
        fs::write(dir.join("flux.conf"), "tor=1\n").unwrap();
        let tor_err = resolve_rpc_endpoint(&remote_opts)
            .expect_err("must fail closed on non-loopback under tor=1");
        assert!(tor_err.contains("Tor/proxy privacy mode"));

        // 3. D-L15: format_cli_rpc_output strips OSC 52, ANSI CSI, and BiDi overrides.
        let dirty = json!("\x1b]52;c;ZWFzdA==\x07\x1b[31mhi\u{202E}ok\nline2");
        let safe_str = format_cli_rpc_output(&dirty, false);
        assert!(!safe_str.contains('\x1b'));
        assert!(!safe_str.contains('\x07'));
        assert!(!safe_str.contains('\u{202E}'));
        assert!(safe_str.contains("hi"));
        assert!(safe_str.contains("\nline2"));
        let safe_json = format_cli_rpc_output(&json!({"msg": "\u{202E}evil"}), true);
        assert!(!safe_json.contains('\u{202E}'));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_explicit_none_requests_revocation_from_the_cli() {
        assert!(parse_delegates_flag("all").unwrap().is_null());
        assert_eq!(parse_delegates_flag(" none ").unwrap(), json!([]));
        assert_eq!(
            parse_delegates_flag("Alice, Bob").unwrap(),
            json!(["Alice", "Bob"])
        );
        for arg in ["", " ", ",", ", ,", "Alice,", ",Bob"] {
            assert!(parse_delegates_flag(arg).is_err());
        }
    }

    #[test]
    fn wallet_and_pq_cli_parse_subcommands_and_secret_methods() {
        let cmd = try_parse_simple_command(&[
            "wallet".to_string(),
            "restore".to_string(),
            "--stdin".to_string(),
            "--gap-limit".to_string(),
            "50".to_string(),
        ])
        .expect("parse wallet restore")
        .expect("SimpleCommand::Wallet");
        match cmd {
            SimpleCommand::Wallet {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "restore");
                assert_eq!(args, vec!["--stdin", "--gap-limit", "50"]);
            }
            _ => panic!("expected SimpleCommand::Wallet"),
        }
        assert!(is_secret_bearing_rpc_method("getwalletseed"));
        assert!(is_secret_bearing_rpc_method("restorewalletseed"));
        assert!(is_secret_bearing_rpc_method("getmanagedfluxnodesetupinfo"));
        assert!(is_secret_bearing_rpc_method("setupmanagedfluxnode"));

        let nodes_cmd = try_parse_simple_command(&[
            "nodes".to_string(),
            "start-all".to_string(),
            "--delegates".to_string(),
            "all".to_string(),
        ])
        .expect("parse nodes start-all")
        .expect("SimpleCommand::Nodes");
        match nodes_cmd {
            SimpleCommand::Nodes {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "start-all");
                assert_eq!(args, vec!["--delegates", "all"]);
            }
            _ => panic!("expected SimpleCommand::Nodes"),
        }

        let fusion_cmd = try_parse_simple_command(&[
            "fusion".to_string(),
            "claim".to_string(),
            "t1abc".to_string(),
            "--yes".to_string(),
        ])
        .expect("parse fusion claim")
        .expect("SimpleCommand::Fusion");
        match fusion_cmd {
            SimpleCommand::Fusion {
                subcommand, args, ..
            } => {
                assert_eq!(subcommand, "claim");
                assert_eq!(args, vec!["t1abc", "--yes"]);
            }
            _ => panic!("expected SimpleCommand::Fusion"),
        }

        let bash = render_completions("bash").unwrap();
        assert!(bash.contains("nodes"));
        assert!(bash.contains("fusion"));
    }
}
