//! Standalone C++ `flux-cli` drop-in JSON-RPC client for `fluxd-rust` and `fluxd`.
//!
//! Pure synchronous binary (no Tokio node runtime startup) that parses standard
//! `flux-cli` leading flags, resolves `flux.conf` / `zelcash.conf` and `.cookie` /
//! `rpc.cookie` credentials, coerces positional RPC parameters, and executes
//! HTTP Basic-Auth JSON-RPC requests via `minreq`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Value};

const MAINNET_RPC_PORT: u16 = 16_124;
const TESTNET_RPC_PORT: u16 = 26_124;
const REGTEST_RPC_PORT: u16 = 26_124;

const DEFAULT_RPC_TIMEOUT_SECS: u64 = 900;
const RPC_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const RPC_IN_WARMUP_CODE: i64 = -28;

const DATADIR_POINTER_FILE_NAME: &str = "fluxd.datadir";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Network {
    Mainnet,
    Testnet,
    Regtest,
}

impl Network {
    fn default_rpc_port(self) -> u16 {
        match self {
            Network::Mainnet => MAINNET_RPC_PORT,
            Network::Testnet => TESTNET_RPC_PORT,
            Network::Regtest => REGTEST_RPC_PORT,
        }
    }

    fn conf_section_names(self) -> &'static [&'static str] {
        match self {
            Network::Mainnet => &["main", "mainnet"],
            Network::Testnet => &["test", "testnet", "testnet3"],
            Network::Regtest => &["regtest"],
        }
    }

    fn cookie_subdirs(self) -> &'static [&'static str] {
        match self {
            Network::Mainnet => &[],
            Network::Testnet => &["testnet3", "testnet"],
            Network::Regtest => &["regtest"],
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct CliOptions {
    testnet: bool,
    regtest: bool,
    datadir: Option<PathBuf>,
    conf: Option<PathBuf>,
    rpc_connect: Option<String>,
    rpc_port: Option<u16>,
    rpc_user: Option<String>,
    rpc_password: Option<String>,
    rpc_cookie_file: Option<PathBuf>,
    rpc_wait: bool,
    getinfo: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ParsedInvocation {
    Help,
    Version,
    Rpc {
        opts: CliOptions,
        method: String,
        params: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedTarget {
    url: String,
    auth: Option<(String, String)>,
    explicit_auth: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CliError {
    Rpc { code: i64, message: String },
    Other(String),
}

impl CliError {
    fn format_stderr(&self) -> String {
        match self {
            CliError::Rpc { code, message } => {
                format!("error code: {code}\nerror message:\n{message}")
            }
            CliError::Other(msg) => msg.clone(),
        }
    }
}

fn usage_text() -> String {
    format!(
        "fluxd-cli version v{version}\n\
         \n\
         Usage:\n\
         \x20 fluxd-cli [options] <command> [params]   Send command to Flux daemon\n\
         \x20 fluxd-cli [options] -getinfo             Query node summary via getinfo\n\
         \n\
         Options:\n\
         \x20 -?, -h, -help, --help         Print this help message and exit\n\
         \x20 -V, -version, --version       Print version and exit\n\
         \x20 -testnet                      Use the test network (default RPC port {TESTNET_RPC_PORT})\n\
         \x20 -regtest                      Use regression test network (default RPC port {REGTEST_RPC_PORT})\n\
         \x20 -datadir=<dir>                Specify data directory (default: ~/.fluxd-rust)\n\
         \x20 -conf=<file>                  Specify configuration file (default: flux.conf / zelcash.conf)\n\
         \x20 -rpcconnect=<ip|host[:port]>  Send commands to node at <ip> (default: 127.0.0.1)\n\
         \x20 -rpcport=<port>               Connect to JSON-RPC on <port> (default: {MAINNET_RPC_PORT})\n\
         \x20 -rpcuser=<user>               Username for JSON-RPC connections\n\
         \x20 -rpcpassword=<pw>             Password for JSON-RPC connections\n\
         \x20 -rpccookiefile=<path>         Location of the RPC auth cookie file\n\
         \x20 -rpcwait                      Wait for RPC server to start and finish warmup\n\
         \x20 -getinfo                      Shorthand for calling the `getinfo` RPC\n\
         \n\
         Double-dash GNU equivalents (e.g. --datadir, --rpcport) are also accepted.\n",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn version_text() -> String {
    format!("fluxd-cli version v{}", env!("CARGO_PKG_VERSION"))
}

fn parse_bool_flag_value(flag: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        other => Err(format!("invalid boolean value '{other}' for {flag}")),
    }
}

fn parse_args(args: &[String]) -> Result<ParsedInvocation, String> {
    let mut opts = CliOptions::default();
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        if !positional.is_empty() {
            positional.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            positional.extend_from_slice(&args[i + 1..]);
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            positional.push(arg.clone());
            i += 1;
            continue;
        }

        let trimmed = arg.trim_start_matches('-');
        let (raw_key, inline_val) = match trimmed.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (trimmed, None),
        };
        let key = raw_key.to_ascii_lowercase();

        match key.as_str() {
            "?" | "h" | "help" => return Ok(ParsedInvocation::Help),
            "v" | "version" => {
                // Only treat uppercase `-V` or full `version` as version flag.
                if raw_key == "V" || key == "version" {
                    return Ok(ParsedInvocation::Version);
                }
                return Err(format!("unknown option '{arg}'. Use -help for usage."));
            }
            "testnet" => {
                opts.testnet = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "regtest" => {
                opts.regtest = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "rpcwait" | "rpc-wait" => {
                opts.rpc_wait = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "getinfo" => {
                opts.getinfo = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "datadir" | "data-dir" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                if val.is_empty() {
                    return Err(format!("missing value for {arg}"));
                }
                opts.datadir = Some(PathBuf::from(val));
            }
            "conf" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                if val.is_empty() {
                    return Err(format!("missing value for {arg}"));
                }
                opts.conf = Some(PathBuf::from(val));
            }
            "rpcconnect" | "rpc-connect" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                if val.is_empty() {
                    return Err(format!("missing value for {arg}"));
                }
                opts.rpc_connect = Some(val);
            }
            "rpcport" | "rpc-port" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                let port = val
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port '{val}' for {arg}"))?;
                if port == 0 {
                    return Err(format!("invalid port '0' for {arg}"));
                }
                opts.rpc_port = Some(port);
            }
            "rpcuser" | "rpc-user" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                opts.rpc_user = Some(val);
            }
            "rpcpassword" | "rpc-password" | "rpc-pass" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                opts.rpc_password = Some(val);
            }
            "rpccookiefile" | "rpc-cookie-file" => {
                let val = take_flag_value(args, &mut i, arg, inline_val)?;
                if val.is_empty() {
                    return Err(format!("missing value for {arg}"));
                }
                opts.rpc_cookie_file = Some(PathBuf::from(val));
            }
            _ => {
                return Err(format!("unknown option '{arg}'. Use -help for usage."));
            }
        }
        i += 1;
    }

    if opts.testnet && opts.regtest {
        return Err("error: cannot specify both -testnet and -regtest".to_string());
    }

    if opts.getinfo {
        if !positional.is_empty() {
            return Err("error: -getinfo cannot be combined with a command".to_string());
        }
        return Ok(ParsedInvocation::Rpc {
            opts,
            method: "getinfo".to_string(),
            params: Vec::new(),
        });
    }

    let Some((method, params)) = positional.split_first() else {
        return Err(
            "error: too few parameters (need at least a command or -getinfo; try -help)"
                .to_string(),
        );
    };

    Ok(ParsedInvocation::Rpc {
        opts,
        method: method.clone(),
        params: params.to_vec(),
    })
}

fn take_flag_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
    inline_val: Option<&str>,
) -> Result<String, String> {
    if let Some(val) = inline_val {
        return Ok(val.to_string());
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

/// Coerces a CLI positional argument into a JSON-RPC parameter value, matching
/// `flux-cli` and `fluxd-rust rpc` conventions (preserving 64-hex hashes and
/// addresses as JSON strings).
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
    let has_leading_zero_int = (trimmed.len() > 1 && trimmed.starts_with('0'))
        || (trimmed.len() > 2 && trimmed.starts_with("-0"));
    if !has_leading_zero_int {
        if let Ok(int_val) = trimmed.parse::<i64>() {
            return json!(int_val);
        }
        if let Ok(uint_val) = trimmed.parse::<u64>() {
            return json!(uint_val);
        }
    }
    // Only parse floats if a decimal point is present (avoid hex strings with 'e' like `123e4`).
    if trimmed.contains('.') {
        if let Ok(float_val) = trimmed.parse::<f64>() {
            if float_val.is_finite() {
                return json!(float_val);
            }
        }
    }
    Value::String(raw.to_string())
}

fn resolve_default_data_dir() -> PathBuf {
    if let Ok(cwd) = env::current_dir() {
        let pointer = cwd.join(DATADIR_POINTER_FILE_NAME);
        if let Ok(raw) = fs::read_to_string(&pointer) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                return if candidate.is_absolute() {
                    candidate
                } else {
                    cwd.join(candidate)
                };
            }
        }
    }
    if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        if !home.is_empty() {
            return PathBuf::from(home).join(".fluxd-rust");
        }
    }
    PathBuf::from(".fluxd-rust")
}

#[derive(Debug, Default)]
struct ParsedConf {
    global: HashMap<String, Vec<String>>,
    sections: HashMap<String, HashMap<String, Vec<String>>>,
}

impl ParsedConf {
    fn get_last(&self, network: Network, key: &str) -> Option<&str> {
        for sec_name in network.conf_section_names() {
            if let Some(sec) = self.sections.get(*sec_name) {
                if let Some(val) = sec.get(key).and_then(|v| v.last()) {
                    return Some(val.as_str());
                }
            }
        }
        self.global
            .get(key)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn get_global_bool(&self, key: &str) -> bool {
        self.global
            .get(key)
            .and_then(|v| v.last())
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }
}

fn load_conf_file(path: &Path) -> Result<Option<ParsedConf>, String> {
    let contents = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read config {}: {err}", path.display())),
    };

    let mut parsed = ParsedConf::default();
    let mut current_section: Option<String> = None;

    for raw_line in contents.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            if let Some(end) = line.find(']') {
                let sec = line[1..end].trim().to_ascii_lowercase();
                current_section = if sec.is_empty() { None } else { Some(sec) };
                continue;
            }
        }
        if let Some(idx) = line.find('#') {
            line = &line[..idx];
        }
        if let Some(idx) = line.find(';') {
            line = &line[..idx];
        }
        line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (line, "1"),
        };
        if key.is_empty() {
            continue;
        }
        let key = key.to_ascii_lowercase();
        let target = match &current_section {
            Some(sec) => parsed.sections.entry(sec.clone()).or_default(),
            None => &mut parsed.global,
        };
        target.entry(key).or_default().push(value.to_string());
    }

    Ok(Some(parsed))
}

fn load_conf_for_options(
    data_dir: &Path,
    explicit_conf: Option<&Path>,
) -> Result<ParsedConf, String> {
    if let Some(conf_path) = explicit_conf {
        let resolved = if conf_path.is_absolute() || conf_path.exists() {
            conf_path.to_path_buf()
        } else {
            data_dir.join(conf_path)
        };
        return Ok(load_conf_file(&resolved)?.unwrap_or_default());
    }

    let flux_conf = data_dir.join("flux.conf");
    if let Some(conf) = load_conf_file(&flux_conf)? {
        return Ok(conf);
    }
    let zelcash_conf = data_dir.join("zelcash.conf");
    Ok(load_conf_file(&zelcash_conf)?.unwrap_or_default())
}

fn read_cookie_file(path: &Path) -> Result<(String, String), String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("failed to read RPC cookie {}: {err}", path.display()))?;
    let trimmed = raw.trim();
    let Some((user, pass)) = trimmed.split_once(':') else {
        return Err(format!("malformed RPC cookie file {}", path.display()));
    };
    Ok((user.to_string(), pass.to_string()))
}

fn split_host_and_optional_port(raw: &str) -> (String, Option<u16>) {
    let trimmed = raw.trim();
    // Handle bracketed IPv6: `[::1]:16124` or `[::1]`
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            if let Some(port_str) = after.strip_prefix(':') {
                if let Ok(port) = port_str.parse::<u16>() {
                    return (host.to_string(), Some(port));
                }
            }
            return (host.to_string(), None);
        }
    }
    // Handle `SocketAddr` directly (covers `127.0.0.1:16124`).
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return (sock.ip().to_string(), Some(sock.port()));
    }
    // Bare IPv6 address without brackets (e.g. `::1` or `2001:db8::1`).
    if trimmed.parse::<Ipv6Addr>().is_ok() {
        return (trimmed.to_string(), None);
    }
    // Hostname or IPv4 with single `:port`.
    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if !host.contains(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return (host.to_string(), Some(port));
            }
        }
    }
    (trimmed.to_string(), None)
}

fn normalize_bind_host_for_connect(host: String) -> String {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_unspecified() {
            return match ip {
                IpAddr::V4(_) => Ipv4Addr::LOCALHOST.to_string(),
                IpAddr::V6(_) => Ipv6Addr::LOCALHOST.to_string(),
            };
        }
    }
    host
}

fn format_rpc_url(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    if trimmed.contains(':') && !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        format!("http://[{trimmed}]:{port}/")
    } else {
        format!("http://{trimmed}:{port}/")
    }
}

fn resolve_target(opts: &CliOptions) -> Result<ResolvedTarget, String> {
    let data_dir = opts
        .datadir
        .clone()
        .unwrap_or_else(resolve_default_data_dir);
    let conf = load_conf_for_options(&data_dir, opts.conf.as_deref())?;

    let network = if opts.regtest {
        Network::Regtest
    } else if opts.testnet {
        Network::Testnet
    } else if conf.get_global_bool("regtest") {
        Network::Regtest
    } else if conf.get_global_bool("testnet") {
        Network::Testnet
    } else {
        Network::Mainnet
    };

    let mut host = Ipv4Addr::LOCALHOST.to_string();
    let mut port = network.default_rpc_port();

    if let Some(raw_bind) = conf.get_last(network, "rpcbind") {
        let (h, p) = split_host_and_optional_port(raw_bind);
        if !h.is_empty() {
            host = normalize_bind_host_for_connect(h);
        }
        if let Some(bind_port) = p {
            port = bind_port;
        }
    }
    if let Some(raw_connect) = conf.get_last(network, "rpcconnect") {
        let (h, p) = split_host_and_optional_port(raw_connect);
        if !h.is_empty() {
            host = normalize_bind_host_for_connect(h);
        }
        if let Some(conn_port) = p {
            port = conn_port;
        }
    }
    if let Some(raw_port) = conf.get_last(network, "rpcport") {
        if let Ok(parsed) = raw_port.parse::<u16>() {
            if parsed != 0 {
                port = parsed;
            }
        }
    }
    if let Some(cli_connect) = &opts.rpc_connect {
        let (h, p) = split_host_and_optional_port(cli_connect);
        if !h.is_empty() {
            host = h;
        }
        if let Some(conn_port) = p {
            port = conn_port;
        }
    }
    if let Some(cli_port) = opts.rpc_port {
        port = cli_port;
    }

    let url = format_rpc_url(&host, port);

    // Resolve credentials: CLI user/pass > CLI cookiefile > conf user/pass > conf cookiefile > auto cookie discovery.
    let (auth, explicit_auth) = if opts.rpc_user.is_some() || opts.rpc_password.is_some() {
        let user = opts
            .rpc_user
            .clone()
            .or_else(|| conf.get_last(network, "rpcuser").map(ToString::to_string));
        let pass = opts.rpc_password.clone().or_else(|| {
            conf.get_last(network, "rpcpassword")
                .map(ToString::to_string)
        });
        match (user, pass) {
            (Some(u), Some(p)) => (Some((u, p)), true),
            (Some(_), None) => {
                return Err(
                    "error: -rpcuser specified without -rpcpassword (and none in config)"
                        .to_string(),
                );
            }
            (None, Some(_)) => {
                return Err(
                    "error: -rpcpassword specified without -rpcuser (and none in config)"
                        .to_string(),
                );
            }
            (None, None) => (None, false),
        }
    } else if let Some(cookie_override) = &opts.rpc_cookie_file {
        let cookie_path = if cookie_override.is_absolute() || cookie_override.exists() {
            cookie_override.clone()
        } else {
            data_dir.join(cookie_override)
        };
        match read_cookie_file(&cookie_path) {
            Ok(creds) => (Some(creds), true),
            Err(_) if opts.rpc_wait => (None, false),
            Err(err) => return Err(err),
        }
    } else if let (Some(u), Some(p)) = (
        conf.get_last(network, "rpcuser"),
        conf.get_last(network, "rpcpassword"),
    ) {
        (Some((u.to_string(), p.to_string())), true)
    } else {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(conf_cookie) = conf.get_last(network, "rpccookiefile") {
            let p = PathBuf::from(conf_cookie.trim());
            candidates.push(if p.is_absolute() { p } else { data_dir.join(p) });
        }
        for sub in network.cookie_subdirs() {
            candidates.push(data_dir.join(sub).join(".cookie"));
            candidates.push(data_dir.join(sub).join("rpc.cookie"));
        }
        candidates.push(data_dir.join(".cookie"));
        candidates.push(data_dir.join("rpc.cookie"));

        let discovered = candidates
            .into_iter()
            .find_map(|path| read_cookie_file(&path).ok());
        (discovered, false)
    };

    Ok(ResolvedTarget {
        url,
        auth,
        explicit_auth,
    })
}

fn is_retryable_connect_error(err: &minreq::Error) -> bool {
    match err {
        minreq::Error::IoError(io_err) => matches!(
            io_err.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
                | ErrorKind::TimedOut
        ),
        _ => false,
    }
}

fn execute_rpc_once(
    target: &ResolvedTarget,
    method: &str,
    params: &[Value],
) -> Result<Value, (CliError, bool)> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "1.0",
        "id": "fluxd-cli",
        "method": method,
        "params": params,
    }))
    .map_err(|err| {
        (
            CliError::Other(format!("error: failed to serialize RPC request: {err}")),
            false,
        )
    })?;

    let mut req = minreq::post(&target.url)
        .with_timeout(DEFAULT_RPC_TIMEOUT_SECS)
        .with_header("Content-Type", "application/json")
        .with_body(body);

    if let Some((user, pass)) = &target.auth {
        let encoded = BASE64_STANDARD.encode(format!("{user}:{pass}"));
        req = req.with_header("Authorization", format!("Basic {encoded}"));
    }

    let resp = req.send().map_err(|err| {
        let retryable = is_retryable_connect_error(&err);
        (
            CliError::Other(format!(
                "error: couldn't connect to server {}: {err}",
                target.url
            )),
            retryable,
        )
    })?;

    if resp.status_code == 401 {
        let retryable = !target.explicit_auth;
        return Err((
            CliError::Other(
                "error: Authorization failed: Incorrect rpcuser or rpcpassword".to_string(),
            ),
            retryable,
        ));
    }

    let raw_bytes = resp.as_bytes();
    let parsed: Value = match serde_json::from_slice(raw_bytes) {
        Ok(v) => v,
        Err(err) => {
            let body_preview = String::from_utf8_lossy(raw_bytes);
            return Err((
                CliError::Other(format!(
                    "error: server returned HTTP {} with non-JSON response ({err}): {}",
                    resp.status_code,
                    body_preview.trim()
                )),
                false,
            ));
        }
    };

    if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown RPC error")
            .to_string();
        let retryable = code == RPC_IN_WARMUP_CODE;
        return Err((CliError::Rpc { code, message }, retryable));
    }

    if resp.status_code < 200 || resp.status_code >= 300 {
        return Err((
            CliError::Other(format!("error: server returned HTTP {}", resp.status_code)),
            false,
        ));
    }

    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

fn execute_rpc(opts: &CliOptions, method: &str, raw_params: &[String]) -> Result<Value, CliError> {
    let params: Vec<Value> = raw_params.iter().map(|p| parse_rpc_param(p)).collect();
    loop {
        let target = resolve_target(opts).map_err(CliError::Other)?;
        match execute_rpc_once(&target, method, &params) {
            Ok(val) => return Ok(val),
            Err((_err, true)) if opts.rpc_wait => {
                thread::sleep(RPC_WAIT_POLL_INTERVAL);
                continue;
            }
            Err((err, _)) => return Err(err),
        }
    }
}

fn format_rpc_result(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())),
    }
}

fn run(args: &[String]) -> Result<Option<String>, CliError> {
    match parse_args(args).map_err(CliError::Other)? {
        ParsedInvocation::Help => Ok(Some(usage_text())),
        ParsedInvocation::Version => Ok(Some(version_text())),
        ParsedInvocation::Rpc {
            opts,
            method,
            params,
        } => {
            let result = execute_rpc(&opts, &method, &params)?;
            Ok(format_rpc_result(&result))
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(Some(output)) => println!("{output}"),
        Ok(None) => {}
        Err(err) => {
            eprintln!("{}", err.format_stderr());
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = env::temp_dir().join(format!(
                "fluxd-cli-test-{label}-{}-{n}-{nanos}",
                process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parses_flux_cli_flags_and_positional_args() {
        let parsed = parse_args(&s(&[
            "-testnet",
            "-datadir=/var/lib/flux",
            "-rpcport=26999",
            "-rpcuser=alice",
            "-rpcpassword=secret",
            "-rpcconnect=10.0.0.5",
            "-rpcwait",
            "prioritisetransaction",
            "deadbeef",
            "0",
            "-1000",
        ]))
        .expect("parse args");

        assert_eq!(
            parsed,
            ParsedInvocation::Rpc {
                opts: CliOptions {
                    testnet: true,
                    regtest: false,
                    datadir: Some(PathBuf::from("/var/lib/flux")),
                    conf: None,
                    rpc_connect: Some("10.0.0.5".to_string()),
                    rpc_port: Some(26999),
                    rpc_user: Some("alice".to_string()),
                    rpc_password: Some("secret".to_string()),
                    rpc_cookie_file: None,
                    rpc_wait: true,
                    getinfo: false,
                },
                method: "prioritisetransaction".to_string(),
                params: s(&["deadbeef", "0", "-1000"]),
            }
        );

        // Space-separated and double-dash variants also work.
        let parsed2 = parse_args(&s(&[
            "--regtest",
            "--datadir",
            "/tmp/reg",
            "--conf",
            "/tmp/reg/custom.conf",
            "--rpcport",
            "18443",
            "--rpccookiefile",
            "/tmp/reg/.cookie",
            "getblockcount",
        ]))
        .expect("parse double-dash args");
        assert_eq!(
            parsed2,
            ParsedInvocation::Rpc {
                opts: CliOptions {
                    testnet: false,
                    regtest: true,
                    datadir: Some(PathBuf::from("/tmp/reg")),
                    conf: Some(PathBuf::from("/tmp/reg/custom.conf")),
                    rpc_connect: None,
                    rpc_port: Some(18443),
                    rpc_user: None,
                    rpc_password: None,
                    rpc_cookie_file: Some(PathBuf::from("/tmp/reg/.cookie")),
                    rpc_wait: false,
                    getinfo: false,
                },
                method: "getblockcount".to_string(),
                params: Vec::new(),
            }
        );

        // -getinfo shorthand maps to `getinfo`.
        let getinfo = parse_args(&s(&["-testnet", "-getinfo"])).expect("parse -getinfo");
        match getinfo {
            ParsedInvocation::Rpc {
                opts,
                method,
                params,
            } => {
                assert!(opts.testnet);
                assert!(opts.getinfo);
                assert_eq!(method, "getinfo");
                assert!(params.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Conflicting network flags and -getinfo + command must fail.
        assert!(parse_args(&s(&["-testnet", "-regtest", "getinfo"])).is_err());
        assert!(parse_args(&s(&["-getinfo", "getblockcount"])).is_err());
        assert!(parse_args(&s(&[])).is_err());

        // Help and version flags.
        assert_eq!(parse_args(&s(&["-help"])).unwrap(), ParsedInvocation::Help);
        assert_eq!(parse_args(&s(&["--help"])).unwrap(), ParsedInvocation::Help);
        assert_eq!(parse_args(&s(&["-h"])).unwrap(), ParsedInvocation::Help);
        assert_eq!(
            parse_args(&s(&["-version"])).unwrap(),
            ParsedInvocation::Version
        );
        assert_eq!(
            parse_args(&s(&["--version"])).unwrap(),
            ParsedInvocation::Version
        );
        assert_eq!(parse_args(&s(&["-V"])).unwrap(), ParsedInvocation::Version);
    }

    #[test]
    fn coerces_rpc_params_without_corrupting_hashes_or_addresses() {
        assert_eq!(parse_rpc_param("true"), Value::Bool(true));
        assert_eq!(parse_rpc_param("false"), Value::Bool(false));
        assert_eq!(parse_rpc_param("null"), Value::Null);
        assert_eq!(parse_rpc_param("0"), json!(0));
        assert_eq!(parse_rpc_param("1000"), json!(1000));
        assert_eq!(parse_rpc_param("-1"), json!(-1));
        assert_eq!(parse_rpc_param("0.125"), json!(0.125));
        assert_eq!(parse_rpc_param("[1, \"two\"]"), json!([1, "two"]));
        assert_eq!(
            parse_rpc_param("{\"txid\":\"abc\",\"vout\":0}"),
            json!({"txid": "abc", "vout": 0})
        );

        // 64-hex hashes, hex strings with 'e', leading-zero strings, and Flux addresses stay strings.
        let block_hash = "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f";
        assert_eq!(
            parse_rpc_param(block_hash),
            Value::String(block_hash.to_string())
        );
        let all_digit_hash = "0000000000000000000000000000000000000000000000000000000000000001";
        assert_eq!(
            parse_rpc_param(all_digit_hash),
            Value::String(all_digit_hash.to_string())
        );
        assert_eq!(
            parse_rpc_param("1234567890e1234"),
            Value::String("1234567890e1234".to_string())
        );
        assert_eq!(parse_rpc_param("00123"), Value::String("00123".to_string()));
        assert_eq!(
            parse_rpc_param("t1VJL2dPUy3F5d4nZ8vX1234567890abcdef"),
            Value::String("t1VJL2dPUy3F5d4nZ8vX1234567890abcdef".to_string())
        );
    }

    #[test]
    fn resolves_flux_conf_zelcash_conf_and_cookie_fallbacks() {
        // 1. flux.conf with rpcuser/rpcpassword/rpcbind/rpcport/testnet.
        let dir1 = TempDirGuard::new("conf");
        fs::write(
            dir1.path.join("flux.conf"),
            "# sample config\n\
             testnet=1\n\
             rpcbind=0.0.0.0\n\
             rpcport=26555\n\
             rpcuser=fluxadmin\n\
             rpcpassword=supersecret\n",
        )
        .expect("write flux.conf");

        let target1 = resolve_target(&CliOptions {
            datadir: Some(dir1.path.clone()),
            ..CliOptions::default()
        })
        .expect("resolve conf target");
        assert_eq!(target1.url, "http://127.0.0.1:26555/");
        assert_eq!(
            target1.auth,
            Some(("fluxadmin".to_string(), "supersecret".to_string()))
        );

        // CLI overrides win over flux.conf.
        let target1_cli = resolve_target(&CliOptions {
            datadir: Some(dir1.path.clone()),
            rpc_connect: Some("::1".to_string()),
            rpc_port: Some(19999),
            rpc_user: Some("override".to_string()),
            rpc_password: Some("override_pw".to_string()),
            ..CliOptions::default()
        })
        .expect("resolve cli override");
        assert_eq!(target1_cli.url, "http://[::1]:19999/");
        assert_eq!(
            target1_cli.auth,
            Some(("override".to_string(), "override_pw".to_string()))
        );

        // 2. Fallback to zelcash.conf and testnet3/.cookie.
        let dir2 = TempDirGuard::new("cookie");
        fs::write(dir2.path.join("zelcash.conf"), "testnet=1\n").expect("write zelcash.conf");
        fs::create_dir_all(dir2.path.join("testnet3")).expect("mkdir testnet3");
        fs::write(
            dir2.path.join("testnet3").join(".cookie"),
            "__cookie__:testnet_cookie_token\n",
        )
        .expect("write testnet3 cookie");
        fs::write(
            dir2.path.join("rpc.cookie"),
            "__cookie__:root_cookie_token\n",
        )
        .expect("write root cookie");

        let target2 = resolve_target(&CliOptions {
            datadir: Some(dir2.path.clone()),
            ..CliOptions::default()
        })
        .expect("resolve testnet cookie");
        assert_eq!(target2.url, format!("http://127.0.0.1:{TESTNET_RPC_PORT}/"));
        assert_eq!(
            target2.auth,
            Some(("__cookie__".to_string(), "testnet_cookie_token".to_string()))
        );

        // 3. Fallback to data_dir/rpc.cookie on mainnet when .cookie is absent.
        let dir3 = TempDirGuard::new("rpccookie");
        fs::write(
            dir3.path.join("rpc.cookie"),
            "__cookie__:mainnet_rpc_cookie\n",
        )
        .expect("write rpc.cookie");
        let target3 = resolve_target(&CliOptions {
            datadir: Some(dir3.path.clone()),
            ..CliOptions::default()
        })
        .expect("resolve mainnet rpc.cookie");
        assert_eq!(target3.url, format!("http://127.0.0.1:{MAINNET_RPC_PORT}/"));
        assert_eq!(
            target3.auth,
            Some(("__cookie__".to_string(), "mainnet_rpc_cookie".to_string()))
        );
    }

    #[test]
    fn rpc_http_roundtrip_formats_strings_json_null_and_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let port = listener.local_addr().expect("local addr").port();

        let expected_auth = format!(
            "authorization: basic {}",
            BASE64_STANDARD.encode("user1:pass1").to_ascii_lowercase()
        );

        let handle = thread::spawn(move || {
            for idx in 0..5 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).expect("read req");
                let req_str = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req_str.to_ascii_lowercase().contains(&expected_auth),
                    "missing/wrong Basic Auth header in request {idx}: {req_str}"
                );
                let (status, body) = match idx {
                    0 => (
                        "200 OK",
                        r#"{"result":"000000000019d6689c085ae165831e93","error":null,"id":"fluxd-cli"}"#,
                    ),
                    1 => (
                        "200 OK",
                        r#"{"result":{"blocks":1234,"chain":"main"},"error":null,"id":"fluxd-cli"}"#,
                    ),
                    2 => ("200 OK", r#"{"result":null,"error":null,"id":"fluxd-cli"}"#),
                    3 => (
                        "500 Internal Server Error",
                        r#"{"result":null,"error":{"code":-5,"message":"Block not found"},"id":"fluxd-cli"}"#,
                    ),
                    // Warmup (-28) followed by wait-retry not tested here; test direct 200 number:
                    _ => ("200 OK", r#"{"result":42,"error":null,"id":"fluxd-cli"}"#),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).expect("write resp");
            }
        });

        let base_args = [
            format!("-rpcport={port}"),
            "-rpcuser=user1".to_string(),
            "-rpcpassword=pass1".to_string(),
        ];

        // 0: raw string (no surrounding quotes).
        let mut a0 = base_args.to_vec();
        a0.push("getbestblockhash".to_string());
        assert_eq!(
            run(&a0).expect("string rpc"),
            Some("000000000019d6689c085ae165831e93".to_string())
        );

        // 1: JSON object pretty-printed.
        let mut a1 = base_args.to_vec();
        a1.push("getinfo".to_string());
        let out1 = run(&a1).expect("object rpc").expect("some output");
        let parsed1: Value = serde_json::from_str(&out1).expect("valid json");
        assert_eq!(parsed1["blocks"], 1234);
        assert!(out1.contains('\n'), "expected pretty-printed JSON");

        // 2: null prints nothing.
        let mut a2 = base_args.to_vec();
        a2.push("clearbanned".to_string());
        assert_eq!(run(&a2).expect("null rpc"), None);

        // 3: RPC error formatted per flux-cli.
        let mut a3 = base_args.to_vec();
        a3.push("getblock".to_string());
        a3.push("deadbeef".to_string());
        let err3 = run(&a3).expect_err("rpc error");
        assert_eq!(
            err3.format_stderr(),
            "error code: -5\nerror message:\nBlock not found"
        );

        // 4: integer result.
        let mut a4 = base_args.to_vec();
        a4.push("getblockcount".to_string());
        assert_eq!(run(&a4).expect("int rpc"), Some("42".to_string()));

        handle.join().expect("server thread");
    }

    #[test]
    fn rpcwait_retries_through_warmup_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock warmup rpc");
        let port = listener.local_addr().expect("local addr").port();

        let handle = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let (status, body) = if attempt == 0 {
                    (
                        "500 Internal Server Error",
                        r#"{"result":null,"error":{"code":-28,"message":"Loading block index..."},"id":"fluxd-cli"}"#,
                    )
                } else {
                    ("200 OK", r#"{"result":100,"error":null,"id":"fluxd-cli"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).expect("write resp");
            }
        });

        let args = vec![
            format!("-rpcport={port}"),
            "-rpcuser=u".to_string(),
            "-rpcpassword=p".to_string(),
            "-rpcwait".to_string(),
            "getblockcount".to_string(),
        ];
        assert_eq!(
            run(&args).expect("rpcwait succeeds"),
            Some("100".to_string())
        );
        handle.join().expect("server thread");
    }
}
