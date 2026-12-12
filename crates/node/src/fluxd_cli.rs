//! Standalone C++ `flux-cli` drop-in JSON-RPC client for `fluxd-rust` and `fluxd`.
//!
//! Pure synchronous binary (no Tokio node runtime startup) that parses standard
//! `flux-cli` leading flags, resolves `flux.conf` / `zelcash.conf` and `.cookie` /
//! `rpc.cookie` credentials, performs method-aware positional RPC parameter
//! conversion, and executes HTTP Basic-Auth JSON-RPC requests over a bounded
//! stdlib `TcpStream` HTTP/1.1 transport (with a redirect-disabled `minreq`
//! fallback for `https://` URLs).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Value};
use zeroize::Zeroize;

const MAINNET_RPC_PORT: u16 = 16_124;
const TESTNET_RPC_PORT: u16 = 26_124;
const REGTEST_RPC_PORT: u16 = 26_124;

const DEFAULT_RPC_TIMEOUT_SECS: u64 = 900;
const DEFAULT_RPC_CONNECT_TIMEOUT_SECS: u64 = 30;
const RPC_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const RPC_IN_WARMUP_CODE: i64 = -28;
const MAX_RPCWAIT_401_RETRIES: usize = 5;

const RPC_REQUEST_ID: &str = "fluxd-cli";
const MAX_RPC_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_HTTP_STATUS_LINE_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_CHUNK_LINE_BYTES: usize = 8 * 1024;
const MAX_ERROR_PREVIEW_CHARS: usize = 256;
const MAX_STDIN_PASS_BYTES: usize = 16 * 1024;
const MAX_STDIN_PARAMS_BYTES: usize = 1024 * 1024;
const MAX_STDIN_PARAM_LINES: usize = 1024;
const DATA_DIR_LOCK_FILE_NAME: &str = ".lock";

fn is_unsafe_terminal_char(ch: char) -> bool {
    let code = ch as u32;
    code < 0x20
        || (0x7f..=0x9f).contains(&code)
        || matches!(
            code,
            0x061C
                | 0x200E
                | 0x200F
                | 0x202A..=0x202E
                | 0x2066..=0x2069
                | 0xFEFF
        )
        || ch.is_control()
}

fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7E
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... BEL or ST (ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 2-byte ESC sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if !is_unsafe_terminal_char(ch) {
            out.push(ch);
        }
    }
    out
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
            out.push_str(&sanitize_terminal_text(seg));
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
            | "importmulti"
    )
}

fn is_data_dir_lock_held(dir: &Path) -> bool {
    let lock_path = dir.join(DATA_DIR_LOCK_FILE_NAME);
    let Ok(file) = fs::OpenOptions::new().read(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

fn is_literal_loopback_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_loopback_host(host: &str) -> bool {
    is_literal_loopback_host(host) || host.eq_ignore_ascii_case("localhost")
}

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
            Network::Testnet => &["testnet", "testnet3"],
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
    stdin: bool,
    stdin_rpc_pass: bool,
    allow_plaintext_rpc: bool,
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
enum AuthSource {
    ExplicitUserPass,
    Cookie { raw_bytes: Option<Vec<u8>> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedTarget {
    url: String,
    auth: Option<(String, String)>,
    auth_source: AuthSource,
    allow_plaintext_rpc: bool,
}

impl Drop for ResolvedTarget {
    fn drop(&mut self) {
        if let Some((ref mut u, ref mut p)) = self.auth {
            u.zeroize();
            p.zeroize();
        }
        if let AuthSource::Cookie {
            raw_bytes: Some(ref mut raw),
        } = self.auth_source
        {
            raw.zeroize();
        }
    }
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
                format!(
                    "error code: {code}\nerror message:\n{}",
                    sanitize_terminal_multiline(message)
                )
            }
            CliError::Other(msg) => sanitize_terminal_multiline(msg),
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
         \x20 -stdinrpcpass                 Read RPC password from standard input (first line)\n\
         \x20 -stdin                        Read extra RPC arguments from standard input (one per line)\n\
         \x20 -rpccookiefile=<path>         Location of the RPC auth cookie file\n\
         \x20 -allowplaintextrpc            Allow sending credentials/secrets over plaintext HTTP to non-loopback targets\n\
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
            "stdin" => {
                opts.stdin = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "stdinrpcpass" | "stdin-rpc-pass" => {
                opts.stdin_rpc_pass = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
            }
            "allowplaintextrpc" | "allow-plaintext-rpc" => {
                opts.allow_plaintext_rpc = match inline_val {
                    Some(v) => parse_bool_flag_value(arg, v)?,
                    None => true,
                };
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

fn is_string_only_rpc_param(method: &str, index: usize) -> bool {
    match method {
        "walletpassphrase"
        | "encryptwallet"
        | "dumpprivkey"
        | "getblock"
        | "decodescript"
        | "decoderawtransaction"
        | "simulatetransaction"
        | "exportunsignedtx"
        | "sendrawtransaction"
        | "validateaddress"
        | "getreceivedbyaddress"
        | "backupwallet"
        | "dumpwallet"
        | "importwallet"
        | "z_importkey"
        | "z_exportkey"
        | "recoverpqvaults" => index == 0,
        "loadtxoutset"
        | "walletpassphrasechange"
        | "restorewalletseed"
        | "importprivkey"
        | "signmessage"
        | "setlabel"
        | "importaddress" => matches!(index, 0 | 1),
        "verifymessage" => matches!(index, 0..=2),
        "sendtoaddress" => matches!(index, 0 | 2 | 3),
        "createpqinheritancevault" | "createpqclawbackvault" => matches!(index, 1..=3),
        "importpqtimelockvault" => matches!(index, 1 | 2),
        "spendpqtimelockvault" => matches!(index, 0..=2 | 4..=6),
        _ => false,
    }
}

/// Converts a CLI positional argument for a specific RPC method and parameter
/// position, keeping known string-typed positions (passphrases, addresses,
/// hex payloads, labels, comments, block identifiers) as JSON strings while
/// applying heuristic coercion elsewhere.
pub fn parse_rpc_param_for_method(method: &str, index: usize, raw: &str) -> Value {
    if is_string_only_rpc_param(method, index) {
        Value::String(raw.to_string())
    } else {
        parse_rpc_param(raw)
    }
}

fn resolve_default_data_dir() -> PathBuf {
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
        let resolved = if conf_path.is_absolute() {
            conf_path.to_path_buf()
        } else {
            data_dir.join(conf_path)
        };
        return match load_conf_file(&resolved)? {
            Some(conf) => Ok(conf),
            None => Err(format!(
                "error: specified config file does not exist: {}",
                resolved.display()
            )),
        };
    }

    let flux_conf = data_dir.join("flux.conf");
    if let Some(conf) = load_conf_file(&flux_conf)? {
        return Ok(conf);
    }
    let zelcash_conf = data_dir.join("zelcash.conf");
    Ok(load_conf_file(&zelcash_conf)?.unwrap_or_default())
}

fn read_cookie_file_with_bytes(path: &Path) -> Result<((String, String), Vec<u8>), String> {
    let raw_bytes = fs::read(path)
        .map_err(|err| format!("failed to read RPC cookie {}: {err}", path.display()))?;
    let raw = String::from_utf8(raw_bytes.clone())
        .map_err(|err| format!("invalid UTF-8 in RPC cookie {}: {err}", path.display()))?;
    let trimmed = raw.trim();
    let Some((user, pass)) = trimmed.split_once(':') else {
        return Err(format!("malformed RPC cookie file {}", path.display()));
    };
    Ok(((user.to_string(), pass.to_string()), raw_bytes))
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
    let parsed_url = parse_http_url(&url)?;

    // Fail closed when tor= or proxy= is configured in flux.conf: allow ONLY literal loopback
    // IP targets so no non-loopback traffic or OS DNS lookup (even for `localhost`) can occur.
    let tor_configured = conf
        .get_last(network, "tor")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || conf.get_global_bool("tor");
    let proxy_configured = conf
        .get_last(network, "proxy")
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0");
    if (tor_configured || proxy_configured) && !is_literal_loopback_host(&parsed_url.host) {
        return Err(format!(
            "error: refusing non-loopback or hostname RPC target '{url}' while tor/proxy privacy mode is configured in flux.conf (use literal 127.0.0.1 or [::1])"
        ));
    }

    let cookie_lock_active = |cookie_path: &Path| -> bool {
        is_data_dir_lock_held(&data_dir) || cookie_path.parent().is_some_and(is_data_dir_lock_held)
    };

    // Resolve credentials: CLI user/pass > CLI cookiefile > conf user/pass > conf cookiefile > auto cookie discovery.
    let (auth, auth_source) = if opts.rpc_user.is_some() || opts.rpc_password.is_some() {
        let user = opts
            .rpc_user
            .clone()
            .or_else(|| conf.get_last(network, "rpcuser").map(ToString::to_string));
        let pass = opts.rpc_password.clone().or_else(|| {
            conf.get_last(network, "rpcpassword")
                .map(ToString::to_string)
        });
        match (user, pass) {
            (Some(u), Some(p)) => (Some((u, p)), AuthSource::ExplicitUserPass),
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
            (None, None) => (None, AuthSource::Cookie { raw_bytes: None }),
        }
    } else if let Some(cookie_override) = &opts.rpc_cookie_file {
        let cookie_path = if cookie_override.is_absolute() {
            cookie_override.clone()
        } else {
            data_dir.join(cookie_override)
        };
        if cookie_path.exists() && !cookie_lock_active(&cookie_path) {
            if opts.rpc_wait {
                (None, AuthSource::Cookie { raw_bytes: None })
            } else {
                return Err(format!(
                    "error: refusing to send RPC cookie credentials from {} because data-dir .lock is not actively held by a live daemon process (stale cookie protection)",
                    cookie_path.display()
                ));
            }
        } else {
            match read_cookie_file_with_bytes(&cookie_path) {
                Ok((creds, raw_bytes)) => (
                    Some(creds),
                    AuthSource::Cookie {
                        raw_bytes: Some(raw_bytes),
                    },
                ),
                Err(_) if opts.rpc_wait => (
                    None,
                    AuthSource::Cookie {
                        raw_bytes: fs::read(&cookie_path).ok(),
                    },
                ),
                Err(err) => return Err(err),
            }
        }
    } else if let (Some(u), Some(p)) = (
        conf.get_last(network, "rpcuser"),
        conf.get_last(network, "rpcpassword"),
    ) {
        (
            Some((u.to_string(), p.to_string())),
            AuthSource::ExplicitUserPass,
        )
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
        match network {
            Network::Regtest => candidates.push(data_dir.join("rpc.regtest.cookie")),
            Network::Testnet => candidates.push(data_dir.join("rpc.testnet.cookie")),
            Network::Mainnet => {}
        }
        if network == Network::Mainnet {
            candidates.push(data_dir.join(".cookie"));
            candidates.push(data_dir.join("rpc.cookie"));
        }

        let mut resolved = None;
        for path in candidates {
            if !path.exists() {
                continue;
            }
            if !cookie_lock_active(&path) {
                if opts.rpc_wait {
                    break;
                }
                return Err(format!(
                    "error: refusing to send RPC cookie credentials from {} because data-dir .lock is not actively held by a live daemon process (stale cookie protection)",
                    path.display()
                ));
            }
            if let Ok(found) = read_cookie_file_with_bytes(&path) {
                resolved = Some(found);
                break;
            }
        }
        match resolved {
            Some((creds, raw_bytes)) => (
                Some(creds),
                AuthSource::Cookie {
                    raw_bytes: Some(raw_bytes),
                },
            ),
            None => (None, AuthSource::Cookie { raw_bytes: None }),
        }
    };

    if parsed_url.scheme == HttpScheme::Http
        && !is_loopback_host(&parsed_url.host)
        && !opts.allow_plaintext_rpc
        && auth.is_some()
    {
        return Err(format!(
            "error: refusing to send RPC credentials over plaintext HTTP to non-loopback target '{url}'; use https://, an SSH tunnel/loopback, or pass -allowplaintextrpc to override"
        ));
    }

    Ok(ResolvedTarget {
        url,
        auth,
        auth_source,
        allow_plaintext_rpc: opts.allow_plaintext_rpc,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HttpScheme {
    Http,
    Https,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedHttpUrl {
    scheme: HttpScheme,
    host: String,
    port: u16,
    path: String,
}

impl ParsedHttpUrl {
    fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, String> {
    if raw.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(
            "error: invalid RPC URL (contains whitespace or control characters)".to_string(),
        );
    }
    let (scheme, default_port, rest) = if let Some(rest) = raw.strip_prefix("http://") {
        (HttpScheme::Http, 80u16, rest)
    } else if let Some(rest) = raw.strip_prefix("https://") {
        (HttpScheme::Https, 443u16, rest)
    } else {
        return Err(format!("error: unsupported RPC URL scheme in '{raw}'"));
    };

    let (authority, path) = match rest.find(['/', '?']) {
        Some(idx) => {
            let tail = &rest[idx..];
            let path = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (&rest[..idx], path)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err(format!("error: invalid authority in RPC URL '{raw}'"));
    }

    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_host, tail)) = after_open.split_once(']') else {
            return Err(format!("error: unclosed IPv6 bracket in RPC URL '{raw}'"));
        };
        if ipv6_host.parse::<Ipv6Addr>().is_err() {
            return Err(format!(
                "error: invalid IPv6 literal '{ipv6_host}' in RPC URL '{raw}'"
            ));
        }
        let port = if tail.is_empty() {
            default_port
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let parsed = port_str
                .parse::<u16>()
                .map_err(|_| format!("error: invalid port '{port_str}' in RPC URL '{raw}'"))?;
            if parsed == 0 {
                return Err(format!("error: invalid port '0' in RPC URL '{raw}'"));
            }
            parsed
        } else {
            return Err(format!(
                "error: malformed IPv6 authority in RPC URL '{raw}'"
            ));
        };
        (ipv6_host.to_string(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.contains(':') || h.is_empty() {
            return Err(format!("error: invalid host in RPC URL '{raw}'"));
        }
        let parsed = port_str
            .parse::<u16>()
            .map_err(|_| format!("error: invalid port '{port_str}' in RPC URL '{raw}'"))?;
        if parsed == 0 {
            return Err(format!("error: invalid port '0' in RPC URL '{raw}'"));
        }
        (h.to_string(), parsed)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(format!("error: empty host in RPC URL '{raw}'"));
    }

    Ok(ParsedHttpUrl {
        scheme,
        host,
        port,
        path,
    })
}

#[derive(Debug)]
struct HttpResponse {
    status_code: u16,
    body: Vec<u8>,
}

#[derive(Debug)]
enum HttpTransportError {
    /// Failure before any request bytes were sent (TCP connect / DNS).
    Connect { message: String, retryable: bool },
    /// Failure while writing the request or reading the response after send.
    PostSend { message: String },
    /// Invalid URL, malformed HTTP framing, or response exceeded size limits.
    Protocol { message: String },
}

enum LineReadError {
    TooLong,
    UnexpectedEof,
    Io(io::Error),
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<Vec<u8>>, LineReadError> {
    let mut out = Vec::new();
    loop {
        let avail = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(LineReadError::Io(err)),
        };
        if avail.is_empty() {
            return if out.is_empty() {
                Ok(None)
            } else {
                Err(LineReadError::UnexpectedEof)
            };
        }
        let nl_pos = avail.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(avail.len(), |idx| idx + 1);
        if out.len().saturating_add(take) > max_len {
            return Err(LineReadError::TooLong);
        }
        out.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if nl_pos.is_some() {
            return Ok(Some(out));
        }
    }
}

fn read_exact_bounded<R: Read>(
    reader: &mut R,
    dst: &mut Vec<u8>,
    mut remaining: usize,
) -> Result<(), io::Error> {
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        match reader.read(&mut buf[..to_read]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "server closed connection before full HTTP body was received",
                ));
            }
            Ok(n) => {
                dst.extend_from_slice(&buf[..n]);
                remaining -= n;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

enum ReadCappedError {
    TooLarge,
    Io(io::Error),
}

fn read_to_end_capped<R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadCappedError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(ReadCappedError::TooLarge);
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(ReadCappedError::Io(err)),
        }
    }
}

fn trim_crlf(line: &[u8]) -> &[u8] {
    let without_lf = line.strip_suffix(b"\n").unwrap_or(line);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpTransportError> {
    let mut body = Vec::new();
    loop {
        let size_line = match read_line_bounded(reader, MAX_HTTP_CHUNK_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(LineReadError::UnexpectedEof) => {
                return Err(HttpTransportError::PostSend {
                    message: "unexpected EOF while reading chunked HTTP response".to_string(),
                });
            }
            Err(LineReadError::Io(err)) => {
                return Err(HttpTransportError::PostSend {
                    message: format!("I/O error while reading chunked HTTP response: {err}"),
                });
            }
            Err(LineReadError::TooLong) => {
                return Err(HttpTransportError::Protocol {
                    message: "error: HTTP chunk size header exceeded limit".to_string(),
                });
            }
        };
        let size_str = std::str::from_utf8(trim_crlf(&size_line)).map_err(|_| {
            HttpTransportError::Protocol {
                message: "error: invalid UTF-8 in HTTP chunk size".to_string(),
            }
        })?;
        let hex_part = size_str.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() {
            return Err(HttpTransportError::Protocol {
                message: "error: empty HTTP chunk size".to_string(),
            });
        }
        let chunk_size =
            usize::from_str_radix(hex_part, 16).map_err(|_| HttpTransportError::Protocol {
                message: format!("error: invalid HTTP chunk size '{hex_part}'"),
            })?;

        if chunk_size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let trailer = match read_line_bounded(reader, MAX_HTTP_HEADER_BYTES) {
                    Ok(Some(line)) => line,
                    Ok(None) | Err(LineReadError::UnexpectedEof) => {
                        return Err(HttpTransportError::PostSend {
                            message: "unexpected EOF while reading HTTP chunk trailers".to_string(),
                        });
                    }
                    Err(LineReadError::Io(err)) => {
                        return Err(HttpTransportError::PostSend {
                            message: format!("I/O error while reading HTTP chunk trailers: {err}"),
                        });
                    }
                    Err(LineReadError::TooLong) => {
                        return Err(HttpTransportError::Protocol {
                            message: "error: HTTP chunk trailers exceeded header limit".to_string(),
                        });
                    }
                };
                trailer_bytes = trailer_bytes.saturating_add(trailer.len());
                if trailer_bytes > MAX_HTTP_HEADER_BYTES {
                    return Err(HttpTransportError::Protocol {
                        message: "error: HTTP chunk trailers exceeded header limit".to_string(),
                    });
                }
                if trim_crlf(&trailer).is_empty() {
                    break;
                }
            }
            return Ok(body);
        }

        if body
            .len()
            .checked_add(chunk_size)
            .is_none_or(|total| total > max_bytes)
        {
            return Err(HttpTransportError::Protocol {
                message: format!("error: RPC response exceeded {max_bytes}-byte size limit"),
            });
        }

        read_exact_bounded(reader, &mut body, chunk_size).map_err(|err| {
            HttpTransportError::PostSend {
                message: format!("connection error while reading HTTP chunk data: {err}"),
            }
        })?;

        let trailing = match read_line_bounded(reader, 2) {
            Ok(Some(line)) => line,
            Ok(None) | Err(LineReadError::UnexpectedEof) => {
                return Err(HttpTransportError::PostSend {
                    message: "unexpected EOF after HTTP chunk data".to_string(),
                });
            }
            Err(LineReadError::Io(err)) => {
                return Err(HttpTransportError::PostSend {
                    message: format!("I/O error after HTTP chunk data: {err}"),
                });
            }
            Err(LineReadError::TooLong) => {
                return Err(HttpTransportError::Protocol {
                    message: "error: malformed HTTP chunk delimiter".to_string(),
                });
            }
        };
        if !trim_crlf(&trailing).is_empty() {
            return Err(HttpTransportError::Protocol {
                message: "error: missing CRLF after HTTP chunk data".to_string(),
            });
        }
    }
}

fn parse_http_status_line(line: &[u8]) -> Result<u16, HttpTransportError> {
    let text = std::str::from_utf8(trim_crlf(line)).map_err(|_| HttpTransportError::Protocol {
        message: "error: invalid UTF-8 in HTTP status line".to_string(),
    })?;
    let mut parts = text.split_ascii_whitespace();
    let Some(version) = parts.next() else {
        return Err(HttpTransportError::Protocol {
            message: "error: empty HTTP status line".to_string(),
        });
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpTransportError::Protocol {
            message: format!(
                "error: invalid HTTP version in response status line: {}",
                truncate_str_preview(text, MAX_ERROR_PREVIEW_CHARS)
            ),
        });
    }
    let Some(code_str) = parts.next() else {
        return Err(HttpTransportError::Protocol {
            message: "error: missing HTTP status code".to_string(),
        });
    };
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HttpTransportError::Protocol {
            message: format!("error: invalid HTTP status code '{code_str}'"),
        });
    }
    code_str
        .parse::<u16>()
        .map_err(|_| HttpTransportError::Protocol {
            message: format!("error: invalid HTTP status code '{code_str}'"),
        })
}

fn read_http_response<R: BufRead>(
    reader: &mut R,
    max_body_bytes: usize,
) -> Result<HttpResponse, HttpTransportError> {
    let mut informational_count = 0usize;
    loop {
        let status_line = match read_line_bounded(reader, MAX_HTTP_STATUS_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(LineReadError::UnexpectedEof) => {
                return Err(HttpTransportError::PostSend {
                    message: "server closed connection before sending HTTP response".to_string(),
                });
            }
            Err(LineReadError::Io(err)) => {
                return Err(HttpTransportError::PostSend {
                    message: format!("I/O error while reading HTTP status line: {err}"),
                });
            }
            Err(LineReadError::TooLong) => {
                return Err(HttpTransportError::Protocol {
                    message: "error: HTTP status line exceeded limit".to_string(),
                });
            }
        };
        let status_code = parse_http_status_line(&status_line)?;

        let mut total_header_bytes = 0usize;
        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
        let mut unsupported_te = false;

        loop {
            let line = match read_line_bounded(reader, MAX_HTTP_HEADER_BYTES) {
                Ok(Some(line)) => line,
                Ok(None) | Err(LineReadError::UnexpectedEof) => {
                    return Err(HttpTransportError::PostSend {
                        message: "unexpected EOF while reading HTTP response headers".to_string(),
                    });
                }
                Err(LineReadError::Io(err)) => {
                    return Err(HttpTransportError::PostSend {
                        message: format!("I/O error while reading HTTP response headers: {err}"),
                    });
                }
                Err(LineReadError::TooLong) => {
                    return Err(HttpTransportError::Protocol {
                        message: "error: HTTP response headers exceeded size limit".to_string(),
                    });
                }
            };
            total_header_bytes = total_header_bytes.saturating_add(line.len());
            if total_header_bytes > MAX_HTTP_HEADER_BYTES {
                return Err(HttpTransportError::Protocol {
                    message: "error: HTTP response headers exceeded size limit".to_string(),
                });
            }
            let trimmed = trim_crlf(&line);
            if trimmed.is_empty() {
                break;
            }
            let header_str =
                std::str::from_utf8(trimmed).map_err(|_| HttpTransportError::Protocol {
                    message: "error: invalid UTF-8 in HTTP response header".to_string(),
                })?;
            let Some((name, value)) = header_str.split_once(':') else {
                return Err(HttpTransportError::Protocol {
                    message: "error: malformed HTTP response header".to_string(),
                });
            };
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(HttpTransportError::Protocol {
                        message: format!("error: invalid Content-Length header '{value}'"),
                    });
                }
                let parsed_len =
                    value
                        .parse::<usize>()
                        .map_err(|_| HttpTransportError::Protocol {
                            message: format!("error: invalid Content-Length header '{value}'"),
                        })?;
                if let Some(prev) = content_length {
                    if prev != parsed_len {
                        return Err(HttpTransportError::Protocol {
                            message: "error: conflicting Content-Length headers in HTTP response"
                                .to_string(),
                        });
                    }
                } else {
                    content_length = Some(parsed_len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    if token.eq_ignore_ascii_case("chunked") {
                        is_chunked = true;
                    } else if !token.eq_ignore_ascii_case("identity") {
                        unsupported_te = true;
                    }
                }
            }
        }

        if (100..=199).contains(&status_code) {
            informational_count += 1;
            if informational_count > 4 {
                return Err(HttpTransportError::Protocol {
                    message: "error: too many 1xx informational HTTP responses".to_string(),
                });
            }
            continue;
        }

        // Never follow redirects and never waste time/memory buffering a redirect body.
        if (300..=399).contains(&status_code) || status_code == 204 {
            return Ok(HttpResponse {
                status_code,
                body: Vec::new(),
            });
        }

        let body = if is_chunked {
            read_chunked_body(reader, max_body_bytes)?
        } else if unsupported_te {
            return Err(HttpTransportError::Protocol {
                message: "error: unsupported Transfer-Encoding in RPC HTTP response".to_string(),
            });
        } else if let Some(len) = content_length {
            if len > max_body_bytes {
                return Err(HttpTransportError::Protocol {
                    message: format!(
                        "error: RPC response exceeded {max_body_bytes}-byte size limit"
                    ),
                });
            }
            let mut body = Vec::new();
            read_exact_bounded(reader, &mut body, len).map_err(|err| {
                HttpTransportError::PostSend {
                    message: format!("connection error while reading HTTP response body: {err}"),
                }
            })?;
            body
        } else {
            read_to_end_capped(reader, max_body_bytes).map_err(|err| match err {
                ReadCappedError::TooLarge => HttpTransportError::Protocol {
                    message: format!(
                        "error: RPC response exceeded {max_body_bytes}-byte size limit"
                    ),
                },
                ReadCappedError::Io(io_err) => HttpTransportError::PostSend {
                    message: format!("connection error while reading HTTP response body: {io_err}"),
                },
            })?
        };

        return Ok(HttpResponse { status_code, body });
    }
}

fn is_retryable_connect_io_kind(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
            | ErrorKind::AddrNotAvailable
    )
}

fn send_http_post_tcp(
    parsed: &ParsedHttpUrl,
    url: &str,
    body: &str,
    auth: Option<&(String, String)>,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<HttpResponse, HttpTransportError> {
    let addrs: Vec<SocketAddr> = if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, parsed.port)]
    } else {
        (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|err| HttpTransportError::Connect {
                message: format!("error: couldn't resolve server {url}: {err}"),
                retryable: false,
            })?
            .collect()
    };

    if addrs.is_empty() {
        return Err(HttpTransportError::Connect {
            message: format!("error: couldn't resolve server {url}: no addresses returned"),
            retryable: false,
        });
    }

    let connect_timeout = timeout.min(Duration::from_secs(DEFAULT_RPC_CONNECT_TIMEOUT_SECS));
    let mut connected: Option<TcpStream> = None;
    let mut last_err: Option<io::Error> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, connect_timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }

    let mut stream = match connected {
        Some(s) => s,
        None => {
            let err = last_err.unwrap_or_else(|| {
                io::Error::new(ErrorKind::NotConnected, "failed to connect to RPC server")
            });
            return Err(HttpTransportError::Connect {
                message: format!("error: couldn't connect to server {url}: {err}"),
                retryable: is_retryable_connect_io_kind(err.kind()),
            });
        }
    };

    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| HttpTransportError::Connect {
            message: format!("error: failed to configure socket read timeout: {err}"),
            retryable: false,
        })?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| HttpTransportError::Connect {
            message: format!("error: failed to configure socket write timeout: {err}"),
            retryable: false,
        })?;

    let mut raw_req = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        parsed.path,
        parsed.host_header(),
        body.len()
    );
    if let Some((user, pass)) = auth {
        let mut creds = format!("{user}:{pass}");
        let mut encoded = BASE64_STANDARD.encode(&creds);
        creds.zeroize();
        raw_req.push_str("Authorization: Basic ");
        raw_req.push_str(&encoded);
        encoded.zeroize();
        raw_req.push_str("\r\n");
    }
    raw_req.push_str("\r\n");
    raw_req.push_str(body);

    let write_res = stream
        .write_all(raw_req.as_bytes())
        .and_then(|()| stream.flush());
    raw_req.zeroize();
    write_res.map_err(|err| HttpTransportError::PostSend {
        message: format!("failed to write RPC request to {url}: {err}"),
    })?;

    let mut reader = BufReader::new(stream);
    read_http_response(&mut reader, max_body_bytes)
}

fn send_https_post_minreq(
    url: &str,
    body: &str,
    auth: Option<&(String, String)>,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<HttpResponse, HttpTransportError> {
    let mut req = minreq::post(url)
        .with_timeout(timeout.as_secs().max(1))
        .with_follow_redirects(false)
        .with_max_redirects(0)
        .with_max_headers_size(Some(MAX_HTTP_HEADER_BYTES))
        .with_max_status_line_length(Some(MAX_HTTP_STATUS_LINE_BYTES))
        .with_header("Content-Type", "application/json")
        .with_body(body);

    if let Some((user, pass)) = auth {
        let encoded = BASE64_STANDARD.encode(format!("{user}:{pass}"));
        req = req.with_header("Authorization", format!("Basic {encoded}"));
    }

    let mut resp = req.send_lazy().map_err(|err| match err {
        minreq::Error::TooManyRedirections | minreq::Error::RedirectLocationMissing => {
            HttpTransportError::Protocol {
                message:
                    "error: server returned HTTP redirect (redirects are disabled for RPC requests)"
                        .to_string(),
            }
        }
        minreq::Error::IoError(io_err)
            if matches!(
                io_err.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::AddrNotAvailable
            ) =>
        {
            HttpTransportError::Connect {
                message: format!("error: couldn't connect to server {url}: {io_err}"),
                retryable: true,
            }
        }
        minreq::Error::IoError(io_err) => HttpTransportError::PostSend {
            message: format!("connection error communicating with {url}: {io_err}"),
        },
        other => HttpTransportError::Connect {
            message: format!("error: couldn't connect to server {url}: {other}"),
            retryable: false,
        },
    })?;

    let status_code = resp.status_code;
    if (300..=399).contains(&status_code) || status_code == 204 {
        return Ok(HttpResponse {
            status_code,
            body: Vec::new(),
        });
    }

    let body = read_to_end_capped(&mut resp, max_body_bytes).map_err(|err| match err {
        ReadCappedError::TooLarge => HttpTransportError::Protocol {
            message: format!("error: RPC response exceeded {max_body_bytes}-byte size limit"),
        },
        ReadCappedError::Io(io_err) => HttpTransportError::PostSend {
            message: format!("connection error while reading HTTP response body: {io_err}"),
        },
    })?;

    Ok(HttpResponse { status_code, body })
}

fn send_http_post(
    url: &str,
    body: &str,
    auth: Option<&(String, String)>,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<HttpResponse, HttpTransportError> {
    let parsed = parse_http_url(url).map_err(|message| HttpTransportError::Protocol { message })?;
    match parsed.scheme {
        HttpScheme::Http => send_http_post_tcp(&parsed, url, body, auth, timeout, max_body_bytes),
        HttpScheme::Https => send_https_post_minreq(url, body, auth, timeout, max_body_bytes),
    }
}

fn truncate_str_preview(text: &str, max_chars: usize) -> String {
    let sanitized = sanitize_terminal_text(text);
    let trimmed = sanitized.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = trimmed.chars().take(keep).collect();
    if max_chars >= 3 {
        out.push_str("...");
    }
    out
}

fn truncate_bytes_preview(raw: &[u8], max_chars: usize) -> String {
    let start = raw
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(raw.len());
    let slice = &raw[start..];
    let byte_cap = max_chars.saturating_mul(4).saturating_add(32);
    let truncated_bytes = slice.len() > byte_cap;
    let window = &slice[..slice.len().min(byte_cap)];
    let lossy = String::from_utf8_lossy(window);
    let sanitized = sanitize_terminal_text(&lossy);
    let trimmed = sanitized.trim();
    if !truncated_bytes && trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = trimmed.chars().take(keep).collect();
    if max_chars >= 3 {
        out.push_str("...");
    }
    out
}

#[derive(Debug)]
enum RpcFailure {
    Connect { error: CliError, retryable: bool },
    Indeterminate { error: CliError },
    Unauthorized { error: CliError },
    Warmup { error: CliError },
    Fatal { error: CliError },
}

impl RpcFailure {
    fn into_cli_error(self) -> CliError {
        match self {
            RpcFailure::Connect { error, .. }
            | RpcFailure::Indeterminate { error }
            | RpcFailure::Unauthorized { error }
            | RpcFailure::Warmup { error }
            | RpcFailure::Fatal { error } => error,
        }
    }
}

fn parse_rpc_response(status_code: u16, raw_bytes: &[u8]) -> Result<Value, RpcFailure> {
    if (300..=399).contains(&status_code) {
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: server returned HTTP redirect {status_code} (redirects are disabled for RPC requests)"
            )),
        });
    }

    if status_code == 401 {
        return Err(RpcFailure::Unauthorized {
            error: CliError::Other(
                "error: Authorization failed: Incorrect rpcuser or rpcpassword".to_string(),
            ),
        });
    }

    let parsed: Value = match serde_json::from_slice(raw_bytes) {
        Ok(v) => v,
        Err(err) => {
            let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
            return Err(RpcFailure::Fatal {
                error: CliError::Other(format!(
                    "error: server returned HTTP {status_code} with non-JSON response ({err}): {preview}"
                )),
            });
        }
    };

    let Some(obj) = parsed.as_object() else {
        let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: malformed JSON-RPC response (expected JSON object): {preview}"
            )),
        });
    };

    let id_matches = obj
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| id == RPC_REQUEST_ID);
    if !id_matches {
        let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: malformed JSON-RPC response (missing or mismatched 'id'): {preview}"
            )),
        });
    }

    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    if !has_result && !has_error {
        let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: malformed JSON-RPC response (missing 'result' and 'error'): {preview}"
            )),
        });
    }

    if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
        if let Some(err_obj) = err_val.as_object() {
            let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown RPC error")
                .to_string();
            let rpc_err = CliError::Rpc { code, message };
            if status_code == 500 && code == RPC_IN_WARMUP_CODE {
                return Err(RpcFailure::Warmup { error: rpc_err });
            }
            return Err(RpcFailure::Fatal { error: rpc_err });
        }
        let preview = truncate_str_preview(&err_val.to_string(), MAX_ERROR_PREVIEW_CHARS);
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: malformed JSON-RPC error payload: {preview}"
            )),
        });
    }

    if !(200..300).contains(&status_code) {
        let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
        let suffix = if preview.is_empty() {
            String::new()
        } else {
            format!(": {preview}")
        };
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!("error: server returned HTTP {status_code}{suffix}")),
        });
    }

    let Some(result) = obj.get("result") else {
        let preview = truncate_bytes_preview(raw_bytes, MAX_ERROR_PREVIEW_CHARS);
        return Err(RpcFailure::Fatal {
            error: CliError::Other(format!(
                "error: malformed JSON-RPC response (missing 'result' key): {preview}"
            )),
        });
    };

    Ok(result.clone())
}

fn execute_rpc_once(
    target: &ResolvedTarget,
    method: &str,
    params: &[Value],
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<Value, RpcFailure> {
    if let Ok(parsed_url) = parse_http_url(&target.url) {
        if parsed_url.scheme == HttpScheme::Http
            && !is_loopback_host(&parsed_url.host)
            && !target.allow_plaintext_rpc
            && (target.auth.is_some() || is_secret_bearing_rpc_method(method))
        {
            return Err(RpcFailure::Fatal {
                error: CliError::Other(format!(
                    "error: refusing plaintext HTTP RPC call '{}' with credentials or secrets to non-loopback target '{}'; use https://, an SSH tunnel/loopback, or pass -allowplaintextrpc to override",
                    sanitize_terminal_text(method),
                    target.url
                )),
            });
        }
    }
    let mut body = serde_json::to_string(&json!({
        "jsonrpc": "1.0",
        "id": RPC_REQUEST_ID,
        "method": method,
        "params": params,
    }))
    .map_err(|err| RpcFailure::Fatal {
        error: CliError::Other(format!("error: failed to serialize RPC request: {err}")),
    })?;

    let resp_res = send_http_post(
        &target.url,
        &body,
        target.auth.as_ref(),
        timeout,
        max_body_bytes,
    );
    body.zeroize();
    let resp = resp_res.map_err(|err| match err {
        HttpTransportError::Connect { message, retryable } => RpcFailure::Connect {
            error: CliError::Other(message),
            retryable,
        },
        HttpTransportError::PostSend { message } => RpcFailure::Indeterminate {
            error: CliError::Other(format!(
                "error: connection lost after sending '{method}' request to {} ({message}); outcome is indeterminate — check node state before retrying",
                target.url
            )),
        },
        HttpTransportError::Protocol { message } => RpcFailure::Fatal {
            error: CliError::Other(message),
        },
    })?;

    parse_rpc_response(resp.status_code, &resp.body)
}

fn wait_for_rpc_ready(
    opts: &CliOptions,
    timeout: Duration,
    poll_interval: Duration,
    max_body_bytes: usize,
) -> Result<(ResolvedTarget, Value), CliError> {
    let mut consecutive_401 = 0usize;
    let mut current_target: Option<ResolvedTarget> = None;

    loop {
        let target = match current_target.take() {
            Some(t) => t,
            None => resolve_target(opts).map_err(CliError::Other)?,
        };

        match execute_rpc_once(&target, "getblockcount", &[], timeout, max_body_bytes) {
            Ok(val) => return Ok((target, val)),
            Err(RpcFailure::Connect {
                retryable: true, ..
            })
            | Err(RpcFailure::Warmup { .. }) => {
                consecutive_401 = 0;
                thread::sleep(poll_interval);
            }
            Err(RpcFailure::Unauthorized { error }) => {
                let AuthSource::Cookie {
                    raw_bytes: prev_bytes,
                } = &target.auth_source
                else {
                    return Err(error);
                };
                if consecutive_401 >= MAX_RPCWAIT_401_RETRIES {
                    return Err(error);
                }
                thread::sleep(poll_interval);
                let next_target = resolve_target(opts).map_err(CliError::Other)?;
                let next_bytes = match &next_target.auth_source {
                    AuthSource::Cookie { raw_bytes } => raw_bytes,
                    AuthSource::ExplicitUserPass => return Err(error),
                };
                if next_bytes == prev_bytes {
                    return Err(error);
                }
                consecutive_401 += 1;
                current_target = Some(next_target);
            }
            Err(other) => return Err(other.into_cli_error()),
        }
    }
}

fn execute_rpc_with_config(
    opts: &CliOptions,
    method: &str,
    raw_params: &[String],
    timeout: Duration,
    poll_interval: Duration,
    max_body_bytes: usize,
) -> Result<Value, CliError> {
    let params: Vec<Value> = raw_params
        .iter()
        .enumerate()
        .map(|(idx, p)| parse_rpc_param_for_method(method, idx, p))
        .collect();

    let target = if opts.rpc_wait {
        let (ready_target, block_count_result) =
            wait_for_rpc_ready(opts, timeout, poll_interval, max_body_bytes)?;
        if method == "getblockcount" && params.is_empty() {
            return Ok(block_count_result);
        }
        ready_target
    } else {
        resolve_target(opts).map_err(CliError::Other)?
    };

    // Execute the user's actual RPC command EXACTLY ONCE with no automatic retry after send.
    execute_rpc_once(&target, method, &params, timeout, max_body_bytes)
        .map_err(RpcFailure::into_cli_error)
}

fn execute_rpc(opts: &CliOptions, method: &str, raw_params: &[String]) -> Result<Value, CliError> {
    execute_rpc_with_config(
        opts,
        method,
        raw_params,
        Duration::from_secs(DEFAULT_RPC_TIMEOUT_SECS),
        RPC_WAIT_POLL_INTERVAL,
        MAX_RPC_RESPONSE_BYTES,
    )
}

fn format_rpc_result(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(sanitize_terminal_multiline(s)),
        other => {
            let pretty = serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string());
            Some(sanitize_terminal_multiline(&pretty))
        }
    }
}

fn apply_stdin_inputs<R: BufRead>(
    opts: &mut CliOptions,
    params: &mut Vec<String>,
    reader: &mut R,
) -> Result<(), String> {
    if opts.stdin_rpc_pass {
        let mut line_bytes = Vec::new();
        let n = reader
            .by_ref()
            .take((MAX_STDIN_PASS_BYTES as u64).saturating_add(1))
            .read_until(b'\n', &mut line_bytes)
            .map_err(|err| format!("error: failed reading -stdinrpcpass: {err}"))?;
        if n == 0 {
            return Err(
                "error: -stdinrpcpass specified but standard input closed before reading a password"
                    .to_string(),
            );
        }
        if line_bytes.len() > MAX_STDIN_PASS_BYTES {
            line_bytes.zeroize();
            return Err(format!(
                "error: -stdinrpcpass password exceeded maximum length ({MAX_STDIN_PASS_BYTES} bytes)"
            ));
        }
        let mut trimmed = trim_crlf(&line_bytes).to_vec();
        line_bytes.zeroize();
        let pass = String::from_utf8(trimmed.clone()).map_err(|_| {
            trimmed.zeroize();
            "error: -stdinrpcpass input is not valid UTF-8".to_string()
        })?;
        trimmed.zeroize();
        if pass.is_empty() {
            return Err("error: -stdinrpcpass password must not be empty".to_string());
        }
        opts.rpc_password = Some(pass);
    }

    if opts.stdin {
        let mut total_bytes = 0usize;
        let mut line_count = 0usize;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .map_err(|err| format!("error: failed reading -stdin parameters: {err}"))?;
            if n == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(n);
            line_count = line_count.saturating_add(1);
            if total_bytes > MAX_STDIN_PARAMS_BYTES || line_count > MAX_STDIN_PARAM_LINES {
                buf.zeroize();
                return Err("error: -stdin parameter input exceeded maximum size limit".to_string());
            }
            let line = trim_crlf(&buf);
            let s = String::from_utf8(line.to_vec()).map_err(|_| {
                buf.zeroize();
                "error: -stdin parameter line is not valid UTF-8".to_string()
            })?;
            params.push(s);
        }
        buf.zeroize();
    }
    Ok(())
}

fn run_with_reader<R: BufRead>(
    args: &[String],
    reader: &mut R,
) -> Result<Option<String>, CliError> {
    match parse_args(args).map_err(CliError::Other)? {
        ParsedInvocation::Help => Ok(Some(usage_text())),
        ParsedInvocation::Version => Ok(Some(version_text())),
        ParsedInvocation::Rpc {
            mut opts,
            method,
            mut params,
        } => {
            if opts.rpc_password.is_some() && !opts.stdin_rpc_pass {
                eprintln!(
                    "Warning: passing -rpcpassword on the command line exposes secrets in process listings and shell history; use -stdinrpcpass, cookie authentication, or flux.conf."
                );
            }
            if !params.is_empty() && !opts.stdin && is_secret_bearing_rpc_method(&method) {
                eprintln!(
                    "Warning: passing secrets to '{}' via CLI arguments exposes them in process listings and shell history; use -stdin instead.",
                    sanitize_terminal_text(&method)
                );
            }
            apply_stdin_inputs(&mut opts, &mut params, reader).map_err(CliError::Other)?;
            let result = execute_rpc(&opts, &method, &params)?;
            if let Some(ref mut pw) = opts.rpc_password {
                pw.zeroize();
            }
            for p in &mut params {
                p.zeroize();
            }
            Ok(format_rpc_result(&result))
        }
    }
}

fn run(args: &[String]) -> Result<Option<String>, CliError> {
    let stdin = io::stdin();
    let mut locked = stdin.lock();
    run_with_reader(args, &mut locked)
}

fn main() {
    fluxd::crypto_rng::disable_core_dumps();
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
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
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

    fn hold_test_lock(dir: &Path) -> fs::File {
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(DATA_DIR_LOCK_FILE_NAME))
            .expect("open test .lock");
        lock_file.try_lock().expect("acquire test .lock");
        lock_file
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
                    stdin: false,
                    stdin_rpc_pass: false,
                    allow_plaintext_rpc: false,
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
                    stdin: false,
                    stdin_rpc_pass: false,
                    allow_plaintext_rpc: false,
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

        // 2. Fallback to zelcash.conf and testnet3/.cookie (with live .lock held).
        let dir2 = TempDirGuard::new("cookie");
        let _lock2 = hold_test_lock(&dir2.path);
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

        // 3. Fallback to data_dir/rpc.cookie on mainnet when .cookie is absent (with live .lock).
        let dir3 = TempDirGuard::new("rpccookie");
        let _lock3 = hold_test_lock(&dir3.path);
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
        let rpc_dir = TempDirGuard::new("mock-rpc");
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
            format!("-datadir={}", rpc_dir.path.display()),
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
        let rpc_dir = TempDirGuard::new("mock-rpc");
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
            format!("-datadir={}", rpc_dir.path.display()),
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

    fn read_http_request_text(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end: Option<usize> = None;
        let mut content_len: usize = 0;

        loop {
            let n = stream.read(&mut tmp).expect("read mock http request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn parse_rpc_body_from_http(raw_req: &str) -> Value {
        let (_, body) = raw_req
            .split_once("\r\n\r\n")
            .expect("http request has body delimiter");
        serde_json::from_str(body).expect("valid json-rpc request body")
    }

    #[test]
    fn rejects_http_redirects_without_following_or_leaking_auth() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        let sink_listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
        let sink_port = sink_listener.local_addr().expect("sink addr").port();
        sink_listener
            .set_nonblocking(true)
            .expect("set sink nonblocking");

        let sink_hit = Arc::new(AtomicBool::new(false));
        let sink_hit_clone = Arc::clone(&sink_hit);
        let sink_done = Arc::new(AtomicBool::new(false));
        let sink_done_clone = Arc::clone(&sink_done);

        let sink_handle = thread::spawn(move || {
            while !sink_done_clone.load(Ordering::Relaxed) {
                match sink_listener.accept() {
                    Ok(_) => {
                        sink_hit_clone.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect");
        let redirect_port = redirect_listener
            .local_addr()
            .expect("redirect addr")
            .port();

        let redirect_handle = thread::spawn(move || {
            for status in ["307 Temporary Redirect", "301 Moved Permanently"] {
                let (mut stream, _) = redirect_listener.accept().expect("accept redirect");
                let _ = read_http_request_text(&mut stream);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:{sink_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).expect("write redirect");
            }
        });

        for expected_code in ["307", "301"] {
            let err = run(&[
                format!("-datadir={}", rpc_dir.path.display()),
                format!("-rpcport={redirect_port}"),
                "-rpcuser=secretuser".to_string(),
                "-rpcpassword=secretpass".to_string(),
                "getinfo".to_string(),
            ])
            .expect_err("redirect must fail");
            let msg = err.format_stderr();
            assert!(
                msg.contains("redirect") && msg.contains(expected_code),
                "unexpected redirect error message: {msg}"
            );
        }

        redirect_handle.join().expect("redirect server thread");
        sink_done.store(true, Ordering::SeqCst);
        sink_handle.join().expect("sink thread");

        assert!(
            !sink_hit.load(Ordering::SeqCst),
            "redirect destination must NEVER be contacted"
        );
    }

    #[test]
    fn rpcwait_polls_getblockcount_then_sends_mutating_rpc_exactly_once_on_midflight_eof() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let port = listener.local_addr().expect("local addr").port();
        let send_count = Arc::new(AtomicUsize::new(0));
        let send_count_clone = Arc::clone(&send_count);

        let handle = thread::spawn(move || {
            // 1. Readiness poll: warmup -28.
            let (mut s1, _) = listener.accept().expect("accept 1");
            let req1 = parse_rpc_body_from_http(&read_http_request_text(&mut s1));
            assert_eq!(req1["method"], "getblockcount");
            let b1 = r#"{"result":null,"error":{"code":-28,"message":"Loading block index..."},"id":"fluxd-cli"}"#;
            let r1 = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b1}",
                b1.len()
            );
            s1.write_all(r1.as_bytes()).expect("write r1");
            drop(s1);

            // 2. Readiness poll: succeeds.
            let (mut s2, _) = listener.accept().expect("accept 2");
            let req2 = parse_rpc_body_from_http(&read_http_request_text(&mut s2));
            assert_eq!(req2["method"], "getblockcount");
            let b2 = r#"{"result":500,"error":null,"id":"fluxd-cli"}"#;
            let r2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b2}",
                b2.len()
            );
            s2.write_all(r2.as_bytes()).expect("write r2");
            drop(s2);

            // 3. Actual mutating RPC arrives, server drops connection mid-flight (EOF).
            let (mut s3, _) = listener.accept().expect("accept 3");
            let req3 = parse_rpc_body_from_http(&read_http_request_text(&mut s3));
            assert_eq!(req3["method"], "sendtoaddress");
            assert_eq!(req3["params"], json!(["t1dest", 1.5, "12345"]));
            send_count_clone.fetch_add(1, Ordering::SeqCst);
            drop(s3);
        });

        let opts = CliOptions {
            datadir: Some(rpc_dir.path.clone()),
            rpc_port: Some(port),
            rpc_user: Some("u".to_string()),
            rpc_password: Some("p".to_string()),
            rpc_wait: true,
            ..CliOptions::default()
        };
        let err = execute_rpc_with_config(
            &opts,
            "sendtoaddress",
            &s(&["t1dest", "1.5", "12345"]),
            Duration::from_secs(2),
            Duration::from_millis(20),
            MAX_RPC_RESPONSE_BYTES,
        )
        .expect_err("mid-flight EOF must error without retrying");

        handle.join().expect("server thread");
        assert_eq!(
            send_count.load(Ordering::SeqCst),
            1,
            "mutating RPC must be sent exactly once"
        );
        let msg = err.format_stderr().to_ascii_lowercase();
        assert!(
            msg.contains("indeterminate") && msg.contains("sendtoaddress"),
            "expected indeterminate outcome message, got: {msg}"
        );
    }

    #[test]
    fn rpcwait_does_not_retry_mutating_rpc_on_midflight_timeout() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind timeout mock");
        let port = listener.local_addr().expect("local addr").port();
        let send_count = Arc::new(AtomicUsize::new(0));
        let send_count_clone = Arc::clone(&send_count);

        let handle = thread::spawn(move || {
            // 1. Readiness probe succeeds immediately.
            let (mut s1, _) = listener.accept().expect("accept probe");
            let req1 = parse_rpc_body_from_http(&read_http_request_text(&mut s1));
            assert_eq!(req1["method"], "getblockcount");
            let b1 = r#"{"result":1,"error":null,"id":"fluxd-cli"}"#;
            let r1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b1}",
                b1.len()
            );
            s1.write_all(r1.as_bytes()).expect("write probe ok");
            drop(s1);

            // 2. Actual mutating RPC arrives; server hangs past client's read timeout.
            let (mut s2, _) = listener.accept().expect("accept sendtoaddress");
            let req2 = parse_rpc_body_from_http(&read_http_request_text(&mut s2));
            assert_eq!(req2["method"], "sendtoaddress");
            send_count_clone.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(350));
            drop(s2);
        });

        let opts = CliOptions {
            datadir: Some(rpc_dir.path.clone()),
            rpc_port: Some(port),
            rpc_user: Some("u".to_string()),
            rpc_password: Some("p".to_string()),
            rpc_wait: true,
            ..CliOptions::default()
        };
        let err = execute_rpc_with_config(
            &opts,
            "sendtoaddress",
            &s(&["t1dest", "2.0"]),
            Duration::from_millis(120),
            Duration::from_millis(20),
            MAX_RPC_RESPONSE_BYTES,
        )
        .expect_err("mid-flight timeout must error without retrying");

        handle.join().expect("server thread");
        assert_eq!(send_count.load(Ordering::SeqCst), 1);
        let msg = err.format_stderr().to_ascii_lowercase();
        assert!(
            msg.contains("indeterminate") && msg.contains("sendtoaddress"),
            "expected indeterminate outcome message, got: {msg}"
        );
    }

    #[test]
    fn rpcwait_401_retries_only_on_cookie_change_and_caps_at_five() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        let write_401 = |stream: &mut TcpStream| {
            let resp =
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).expect("write 401");
        };

        // A. Unchanged cookie (e.g. wrong datadir) stops after 1 attempt.
        {
            let dir = TempDirGuard::new("401-static");
            let _lock = hold_test_lock(&dir.path);
            fs::write(dir.path.join(".cookie"), "__cookie__:stale\n").expect("write stale cookie");
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind static 401");
            let port = listener.local_addr().expect("addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&hits);
            let h = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request_text(&mut stream);
                hits_c.fetch_add(1, Ordering::SeqCst);
                write_401(&mut stream);
            });
            let opts = CliOptions {
                datadir: Some(dir.path.clone()),
                rpc_port: Some(port),
                rpc_wait: true,
                ..CliOptions::default()
            };
            let err = execute_rpc_with_config(
                &opts,
                "getblockcount",
                &[],
                Duration::from_secs(2),
                Duration::from_millis(20),
                MAX_RPC_RESPONSE_BYTES,
            )
            .expect_err("static cookie 401 must stop");
            h.join().expect("server");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(err.format_stderr().contains("Authorization failed"));
        }

        // B. Missing cookie (empty datadir) stops after 1 attempt.
        {
            let dir = TempDirGuard::new("401-missing");
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind missing 401");
            let port = listener.local_addr().expect("addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&hits);
            let h = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request_text(&mut stream);
                hits_c.fetch_add(1, Ordering::SeqCst);
                write_401(&mut stream);
            });
            let opts = CliOptions {
                datadir: Some(dir.path.clone()),
                rpc_port: Some(port),
                rpc_wait: true,
                ..CliOptions::default()
            };
            let err = execute_rpc_with_config(
                &opts,
                "getblockcount",
                &[],
                Duration::from_secs(2),
                Duration::from_millis(20),
                MAX_RPC_RESPONSE_BYTES,
            )
            .expect_err("missing cookie 401 must stop");
            h.join().expect("server");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(err.format_stderr().contains("Authorization failed"));
        }

        // C. Cookie rotates once during daemon startup -> retries once and succeeds.
        {
            let dir = TempDirGuard::new("401-rotate-ok");
            let _lock = hold_test_lock(&dir.path);
            let cookie_path = dir.path.join(".cookie");
            fs::write(&cookie_path, "__cookie__:old_token\n").expect("write old cookie");
            let cookie_for_srv = cookie_path.clone();

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind rotate ok");
            let port = listener.local_addr().expect("addr").port();
            let expected_new_auth = format!(
                "authorization: basic {}",
                BASE64_STANDARD
                    .encode("__cookie__:new_token")
                    .to_ascii_lowercase()
            );
            let h = thread::spawn(move || {
                let (mut s1, _) = listener.accept().expect("accept 1");
                let _ = read_http_request_text(&mut s1);
                fs::write(&cookie_for_srv, "__cookie__:new_token\n").expect("rotate cookie");
                write_401(&mut s1);
                drop(s1);

                let (mut s2, _) = listener.accept().expect("accept 2");
                let req2 = read_http_request_text(&mut s2);
                assert!(req2.to_ascii_lowercase().contains(&expected_new_auth));
                let body = r#"{"result":77,"error":null,"id":"fluxd-cli"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s2.write_all(resp.as_bytes()).expect("write ok");
            });

            let opts = CliOptions {
                datadir: Some(dir.path.clone()),
                rpc_port: Some(port),
                rpc_wait: true,
                ..CliOptions::default()
            };
            let val = execute_rpc_with_config(
                &opts,
                "getblockcount",
                &[],
                Duration::from_secs(2),
                Duration::from_millis(20),
                MAX_RPC_RESPONSE_BYTES,
            )
            .expect("rotated cookie must succeed");
            h.join().expect("server");
            assert_eq!(val, json!(77));
        }

        // D. Continuously rotating cookie is capped at MAX_RPCWAIT_401_RETRIES (5 retries = 6 total tries).
        {
            let dir = TempDirGuard::new("401-rotate-cap");
            let _lock = hold_test_lock(&dir.path);
            let cookie_path = dir.path.join(".cookie");
            fs::write(&cookie_path, "__cookie__:tok0\n").expect("write tok0");
            let cookie_for_srv = cookie_path.clone();

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind cap");
            let port = listener.local_addr().expect("addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&hits);

            let h = thread::spawn(move || {
                for i in 1..=(MAX_RPCWAIT_401_RETRIES + 1) {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_http_request_text(&mut stream);
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    fs::write(&cookie_for_srv, format!("__cookie__:tok{i}\n"))
                        .expect("rotate cookie");
                    write_401(&mut stream);
                }
            });

            let opts = CliOptions {
                datadir: Some(dir.path.clone()),
                rpc_port: Some(port),
                rpc_wait: true,
                ..CliOptions::default()
            };
            let err = execute_rpc_with_config(
                &opts,
                "getblockcount",
                &[],
                Duration::from_secs(2),
                Duration::from_millis(15),
                MAX_RPC_RESPONSE_BYTES,
            )
            .expect_err("must stop after 5 consecutive 401 retries");
            h.join().expect("server");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                MAX_RPCWAIT_401_RETRIES + 1,
                "expected 1 initial attempt + 5 retries"
            );
            assert!(err.format_stderr().contains("Authorization failed"));
        }

        // E. Explicit -rpcuser/-rpcpassword 401 never retries.
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind explicit 401");
            let port = listener.local_addr().expect("addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&hits);
            let h = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request_text(&mut stream);
                hits_c.fetch_add(1, Ordering::SeqCst);
                write_401(&mut stream);
            });
            let opts = CliOptions {
                datadir: Some(rpc_dir.path.clone()),
                rpc_port: Some(port),
                rpc_user: Some("baduser".to_string()),
                rpc_password: Some("badpass".to_string()),
                rpc_wait: true,
                ..CliOptions::default()
            };
            let err = execute_rpc_with_config(
                &opts,
                "getblockcount",
                &[],
                Duration::from_secs(2),
                Duration::from_millis(20),
                MAX_RPC_RESPONSE_BYTES,
            )
            .expect_err("explicit auth 401 must fail immediately");
            h.join().expect("server");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert!(err.format_stderr().contains("Authorization failed"));
        }
    }

    #[test]
    fn explicit_conf_resolves_relative_to_datadir_and_errors_when_missing() {
        let dir = TempDirGuard::new("explicit-conf");
        fs::write(
            dir.path.join("custom.conf"),
            "rpcport=29111\nrpcuser=cu\nrpcpassword=cp\n",
        )
        .expect("write custom.conf");

        // Relative -conf resolves inside selected data_dir.
        let target = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            conf: Some(PathBuf::from("custom.conf")),
            ..CliOptions::default()
        })
        .expect("resolve relative -conf in datadir");
        assert_eq!(target.url, "http://127.0.0.1:29111/");
        assert_eq!(target.auth, Some(("cu".to_string(), "cp".to_string())));

        // Missing explicit -conf must return an explicit error instead of falling back to defaults.
        let missing_err = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            conf: Some(PathBuf::from("does-not-exist.conf")),
            ..CliOptions::default()
        })
        .expect_err("missing explicit -conf must fail");
        assert!(
            missing_err.contains("does not exist"),
            "unexpected missing conf error: {missing_err}"
        );

        // Relative -conf MUST NOT fall back to CWD even if a file with that name exists in CWD.
        assert!(
            Path::new("Cargo.toml").exists(),
            "test expects Cargo.toml to exist in cargo test CWD"
        );
        let cwd_err = load_conf_for_options(&dir.path, Some(Path::new("Cargo.toml")))
            .expect_err("relative -conf must not read from CWD");
        assert!(
            cwd_err.contains("does not exist"),
            "unexpected cwd conf error: {cwd_err}"
        );

        // Default datadir resolution ignores CWD pointer files and resolves to $HOME/.fluxd-rust.
        let default_dir = resolve_default_data_dir();
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            if !home.is_empty() {
                assert_eq!(default_dir, PathBuf::from(home).join(".fluxd-rust"));
            }
        }
    }

    #[test]
    fn strict_json_rpc_envelope_and_truncated_error_previews() {
        // Legitimate null result is preserved.
        assert_eq!(
            parse_rpc_response(200, br#"{"result":null,"error":null,"id":"fluxd-cli"}"#)
                .expect("valid null result"),
            Value::Null
        );

        // Legitimate JSON-RPC 2.0 response without error key is preserved.
        assert_eq!(
            parse_rpc_response(200, br#"{"result":42,"id":"fluxd-cli"}"#)
                .expect("valid 2.0 result"),
            json!(42)
        );

        // Empty object `{}` MUST be rejected as malformed (never silent null success).
        let err_empty = parse_rpc_response(200, b"{}").expect_err("empty object must fail");
        assert!(err_empty
            .into_cli_error()
            .format_stderr()
            .contains("malformed JSON-RPC response"));

        // Missing id MUST be rejected.
        let err_no_id = parse_rpc_response(200, br#"{"result":1,"error":null}"#)
            .expect_err("missing id must fail");
        assert!(err_no_id
            .into_cli_error()
            .format_stderr()
            .contains("missing or mismatched 'id'"));

        // Mismatched id MUST be rejected.
        let err_bad_id = parse_rpc_response(200, br#"{"result":1,"error":null,"id":"other"}"#)
            .expect_err("mismatched id must fail");
        assert!(err_bad_id
            .into_cli_error()
            .format_stderr()
            .contains("missing or mismatched 'id'"));

        // Object with matching id but neither result nor error MUST be rejected.
        let err_no_keys =
            parse_rpc_response(200, br#"{"id":"fluxd-cli"}"#).expect_err("missing keys must fail");
        assert!(err_no_keys
            .into_cli_error()
            .format_stderr()
            .contains("missing 'result' and 'error'"));

        // Object with matching id and `"error": null` but missing `"result"` MUST be rejected.
        let err_no_result = parse_rpc_response(200, br#"{"error":null,"id":"fluxd-cli"}"#)
            .expect_err("missing result key must fail");
        assert!(err_no_result
            .into_cli_error()
            .format_stderr()
            .contains("missing 'result' key"));

        // Non-JSON diagnostic preview is truncated to <= 256 chars.
        let huge_non_json = "X".repeat(2000);
        let preview = truncate_bytes_preview(huge_non_json.as_bytes(), MAX_ERROR_PREVIEW_CHARS);
        assert_eq!(preview.chars().count(), MAX_ERROR_PREVIEW_CHARS);
        assert!(preview.ends_with("..."));

        let err_non_json = parse_rpc_response(502, huge_non_json.as_bytes())
            .expect_err("non-json must fail")
            .into_cli_error()
            .format_stderr();
        assert!(err_non_json.contains("non-JSON response"));
        assert!(
            err_non_json.len() < 400,
            "expected truncated error diagnostic, got len={}",
            err_non_json.len()
        );
    }

    #[test]
    fn http_transport_chunked_encoding_and_response_size_cap() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        // 1. Chunked Transfer-Encoding across multiple chunks + chunk extension over real TCP.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind chunked server");
        let port = listener.local_addr().expect("addr").port();
        let h = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept chunked");
            let _ = read_http_request_text(&mut stream);
            let c1 = r#"{"result":"chunked""#;
            let c2 = r#","error":null,"id":"fluxd-cli"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n\
                 {:x};ext=1\r\n{c1}\r\n\
                 {:x}\r\n{c2}\r\n\
                 0\r\n\r\n",
                c1.len(),
                c2.len()
            );
            stream.write_all(resp.as_bytes()).expect("write chunked");
        });

        let out = run(&[
            format!("-datadir={}", rpc_dir.path.display()),
            format!("-rpcport={port}"),
            "-rpcuser=u".to_string(),
            "-rpcpassword=p".to_string(),
            "getbestblockhash".to_string(),
        ])
        .expect("chunked rpc succeeds");
        h.join().expect("chunked server");
        assert_eq!(out, Some("chunked".to_string()));

        // 2. Content-Length exceeding 64 MiB cap is rejected immediately without buffering.
        let oversized_len = MAX_RPC_RESPONSE_BYTES + 1;
        let raw_oversized = format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized_len}\r\n\r\n");
        let mut cursor = Cursor::new(raw_oversized.as_bytes());
        match read_http_response(&mut cursor, MAX_RPC_RESPONSE_BYTES) {
            Err(HttpTransportError::Protocol { message }) => {
                assert!(message.contains("size limit"), "got: {message}");
            }
            other => panic!("expected Protocol size-limit error, got: {other:?}"),
        }

        // 3. Chunked body exceeding cap is rejected cleanly.
        let raw_chunked_overflow =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n20\r\n0123456789abcdef0123456789abcdef\r\n0\r\n\r\n";
        let mut cursor2 = Cursor::new(&raw_chunked_overflow[..]);
        match read_http_response(&mut cursor2, 16) {
            Err(HttpTransportError::Protocol { message }) => {
                assert!(message.contains("size limit"), "got: {message}");
            }
            other => panic!("expected Protocol size-limit error, got: {other:?}"),
        }
    }

    #[test]
    fn ipv6_loopback_http_rpc_roundtrip() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        let listener = TcpListener::bind("[::1]:0").expect("bind IPv6 loopback [::1]:0");
        let port = listener.local_addr().expect("ipv6 local addr").port();

        let expected_host = format!("host: [::1]:{port}");
        let expected_auth = format!(
            "authorization: basic {}",
            BASE64_STANDARD.encode("v6user:v6pass").to_ascii_lowercase()
        );

        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept ipv6");
                let req = read_http_request_text(&mut stream);
                let lower = req.to_ascii_lowercase();
                assert!(
                    lower.contains(&expected_host),
                    "expected Host header '{expected_host}' in:\n{req}"
                );
                assert!(
                    lower.contains(&expected_auth),
                    "expected Basic Auth header in:\n{req}"
                );
                let rpc = parse_rpc_body_from_http(&req);
                assert_eq!(rpc["method"], "getblockcount");
                let body = r#"{"result":123456,"error":null,"id":"fluxd-cli"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).expect("write ipv6 resp");
            }
        });

        // Bracketed IPv6 with port in -rpcconnect=[::1]:PORT.
        let out1 = run(&[
            format!("-datadir={}", rpc_dir.path.display()),
            format!("-rpcconnect=[::1]:{port}"),
            "-rpcuser=v6user".to_string(),
            "-rpcpassword=v6pass".to_string(),
            "getblockcount".to_string(),
        ])
        .expect("bracketed ipv6 rpc");
        assert_eq!(out1, Some("123456".to_string()));

        // Bare IPv6 in -rpcconnect=::1 with separate -rpcport=PORT.
        let out2 = run(&[
            "-rpcconnect=::1".to_string(),
            format!("-datadir={}", rpc_dir.path.display()),
            format!("-rpcport={port}"),
            "-rpcuser=v6user".to_string(),
            "-rpcpassword=v6pass".to_string(),
            "getblockcount".to_string(),
        ])
        .expect("bare ipv6 rpc");
        assert_eq!(out2, Some("123456".to_string()));

        handle.join().expect("ipv6 server thread");
    }

    #[test]
    fn method_aware_param_conversion_preserves_string_positions() {
        // Passphrases, keys, scripts, raw hex, addresses, messages, comments, paths stay JSON strings.
        assert_eq!(
            parse_rpc_param_for_method("walletpassphrase", 0, "123456"),
            Value::String("123456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("walletpassphrase", 0, "true"),
            Value::String("true".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("walletpassphrase", 1, "60"),
            json!(60)
        );
        assert_eq!(
            parse_rpc_param_for_method("walletpassphrasechange", 0, "111111"),
            Value::String("111111".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("walletpassphrasechange", 1, "222222"),
            Value::String("222222".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("encryptwallet", 0, "999999"),
            Value::String("999999".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importprivkey", 0, "12345"),
            Value::String("12345".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importprivkey", 1, "42"),
            Value::String("42".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importprivkey", 2, "false"),
            Value::Bool(false)
        );
        assert_eq!(
            parse_rpc_param_for_method("dumpprivkey", 0, "12345"),
            Value::String("12345".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("getblock", 0, "100"),
            Value::String("100".to_string())
        );
        assert_eq!(parse_rpc_param_for_method("getblock", 1, "2"), json!(2));
        assert_eq!(
            parse_rpc_param_for_method("decodescript", 0, "51"),
            Value::String("51".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("decoderawtransaction", 0, "123456"),
            Value::String("123456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("simulatetransaction", 0, "123456"),
            Value::String("123456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendrawtransaction", 0, "123456"),
            Value::String("123456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendrawtransaction", 1, "true"),
            Value::Bool(true)
        );
        assert_eq!(
            parse_rpc_param_for_method("validateaddress", 0, "12345"),
            Value::String("12345".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("signmessage", 0, "123"),
            Value::String("123".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("signmessage", 1, "456"),
            Value::String("456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("verifymessage", 0, "1"),
            Value::String("1".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("verifymessage", 1, "2"),
            Value::String("2".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("verifymessage", 2, "3"),
            Value::String("3".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendtoaddress", 0, "123"),
            Value::String("123".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendtoaddress", 1, "1.5"),
            json!(1.5)
        );
        assert_eq!(
            parse_rpc_param_for_method("sendtoaddress", 2, "456"),
            Value::String("456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendtoaddress", 3, "789"),
            Value::String("789".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("sendtoaddress", 4, "true"),
            Value::Bool(true)
        );
        assert_eq!(
            parse_rpc_param_for_method("getreceivedbyaddress", 0, "123"),
            Value::String("123".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("getreceivedbyaddress", 1, "6"),
            json!(6)
        );
        assert_eq!(
            parse_rpc_param_for_method("setlabel", 0, "123"),
            Value::String("123".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("setlabel", 1, "456"),
            Value::String("456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importaddress", 0, "123"),
            Value::String("123".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importaddress", 1, "456"),
            Value::String("456".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importaddress", 2, "false"),
            Value::Bool(false)
        );
        for method in [
            "backupwallet",
            "dumpwallet",
            "importwallet",
            "z_importkey",
            "z_exportkey",
            "recoverpqvaults",
        ] {
            assert_eq!(
                parse_rpc_param_for_method(method, 0, "123456"),
                Value::String("123456".to_string()),
                "method {method} arg 0 must remain a string"
            );
        }

        // Heuristic coercion remains active for other methods/positions.
        assert_eq!(
            parse_rpc_param_for_method("createpqinheritancevault", 0, "2500000"),
            json!(2500000)
        );
        assert_eq!(
            parse_rpc_param_for_method("createpqinheritancevault", 3, "12345"),
            Value::String("12345".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("spendpqtimelockvault", 3, "10000"),
            json!(10000)
        );
        assert_eq!(
            parse_rpc_param_for_method("spendpqtimelockvault", 5, "00001234"),
            Value::String("00001234".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("spendpqtimelockvault", 6, "63a820"),
            Value::String("63a820".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method("importpqtimelockvault", 1, "12345"),
            Value::String("12345".to_string())
        );
        assert_eq!(
            parse_rpc_param_for_method(
                "importpqtimelockvault",
                0,
                "{\"redeem_script_hex\":\"63\"}"
            ),
            json!({"redeem_script_hex": "63"})
        );
        assert_eq!(
            parse_rpc_param_for_method("getblockhash", 0, "100"),
            json!(100)
        );
    }

    #[test]
    fn testnet_cookie_prefers_testnet_over_testnet3_and_blocks_mainnet_fallthrough() {
        // 1. Both testnet/.cookie and testnet3/.cookie exist -> testnet/.cookie wins.
        let dir1 = TempDirGuard::new("testnet-order");
        let _lock1 = hold_test_lock(&dir1.path);
        fs::create_dir_all(dir1.path.join("testnet")).expect("mkdir testnet");
        fs::create_dir_all(dir1.path.join("testnet3")).expect("mkdir testnet3");
        fs::write(
            dir1.path.join("testnet").join(".cookie"),
            "__cookie__:flux_testnet_cookie\n",
        )
        .expect("write testnet cookie");
        fs::write(
            dir1.path.join("testnet3").join(".cookie"),
            "__cookie__:btc_testnet3_cookie\n",
        )
        .expect("write testnet3 cookie");
        fs::write(dir1.path.join(".cookie"), "__cookie__:mainnet_cookie\n")
            .expect("write mainnet cookie");

        let t1 = resolve_target(&CliOptions {
            datadir: Some(dir1.path.clone()),
            testnet: true,
            ..CliOptions::default()
        })
        .expect("resolve testnet");
        assert_eq!(
            t1.auth,
            Some(("__cookie__".to_string(), "flux_testnet_cookie".to_string()))
        );

        // 2. Explicit -testnet or -regtest MUST NOT fall through to base mainnet .cookie / rpc.cookie.
        let dir2 = TempDirGuard::new("no-mainnet-fallthrough");
        let _lock2 = hold_test_lock(&dir2.path);
        fs::write(dir2.path.join(".cookie"), "__cookie__:mainnet_secret\n")
            .expect("write mainnet .cookie");
        fs::write(dir2.path.join("rpc.cookie"), "__cookie__:mainnet_rpc\n")
            .expect("write mainnet rpc.cookie");

        let t_testnet = resolve_target(&CliOptions {
            datadir: Some(dir2.path.clone()),
            testnet: true,
            ..CliOptions::default()
        })
        .expect("resolve explicit testnet without subdir cookie");
        assert_eq!(t_testnet.auth, None);

        let t_regtest = resolve_target(&CliOptions {
            datadir: Some(dir2.path.clone()),
            regtest: true,
            ..CliOptions::default()
        })
        .expect("resolve explicit regtest without subdir cookie");
        assert_eq!(t_regtest.auth, None);

        fs::write(
            dir2.path.join("rpc.regtest.cookie"),
            "__cookie__:regtest_only\n",
        )
        .unwrap();
        let resolve = |regtest| {
            resolve_target(&CliOptions {
                datadir: Some(dir2.path.clone()),
                regtest,
                testnet: !regtest,
                ..CliOptions::default()
            })
            .unwrap()
            .auth
            .clone()
        };
        assert_eq!(
            resolve(true),
            Some(("__cookie__".into(), "regtest_only".into()))
        );
        assert_eq!(resolve(false), None);

        // Mainnet still discovers the base .cookie.
        let t_mainnet = resolve_target(&CliOptions {
            datadir: Some(dir2.path.clone()),
            ..CliOptions::default()
        })
        .expect("resolve mainnet");
        assert_eq!(
            t_mainnet.auth,
            Some(("__cookie__".to_string(), "mainnet_secret".to_string()))
        );
    }

    #[test]
    fn fluxd_cli_hardening_stale_cookie_plaintext_tor_stdin_and_sanitization() {
        let rpc_dir = TempDirGuard::new("mock-rpc");
        // 1. M20: Refuses stale .cookie when .lock is NOT held by a live daemon process.
        let dir = TempDirGuard::new("stale-cookie");
        fs::write(dir.path.join(".cookie"), "__cookie__:stale_token\n").expect("write cookie");
        let stale_err = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            ..CliOptions::default()
        })
        .expect_err("must refuse stale cookie without .lock");
        assert!(stale_err.contains("stale cookie"));

        // With -rpcwait, stale cookie is NOT sent (auth = None) instead of leaking it.
        let wait_target = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            rpc_wait: true,
            ..CliOptions::default()
        })
        .expect("rpcwait tolerates missing live lock");
        assert_eq!(wait_target.auth, None);

        // 2. D-L16: Refuses plaintext HTTP credentials to non-loopback without -allowplaintextrpc.
        let remote_err = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            rpc_connect: Some("203.0.113.5".to_string()),
            rpc_user: Some("alice".to_string()),
            rpc_password: Some("secret".to_string()),
            ..CliOptions::default()
        })
        .expect_err("must refuse non-loopback plaintext HTTP creds");
        assert!(remote_err.contains("-allowplaintextrpc"));

        let remote_ok = resolve_target(&CliOptions {
            datadir: Some(dir.path.clone()),
            rpc_connect: Some("203.0.113.5".to_string()),
            rpc_user: Some("alice".to_string()),
            rpc_password: Some("secret".to_string()),
            allow_plaintext_rpc: true,
            ..CliOptions::default()
        })
        .expect("override permits non-loopback plaintext");
        assert_eq!(remote_ok.url, "http://203.0.113.5:16124/");

        // Under tor=1 in flux.conf, fail closed on BOTH remote IP and `localhost` hostname (no OS DNS).
        let tor_dir = TempDirGuard::new("tor-conf");
        fs::write(tor_dir.path.join("flux.conf"), "tor=1\n").expect("write tor conf");
        assert!(resolve_target(&CliOptions {
            datadir: Some(tor_dir.path.clone()),
            rpc_connect: Some("203.0.113.5".to_string()),
            allow_plaintext_rpc: true,
            ..CliOptions::default()
        })
        .is_err());
        assert!(resolve_target(&CliOptions {
            datadir: Some(tor_dir.path.clone()),
            rpc_connect: Some("localhost".to_string()),
            ..CliOptions::default()
        })
        .is_err());
        assert!(resolve_target(&CliOptions {
            datadir: Some(tor_dir.path.clone()),
            rpc_connect: Some("127.0.0.1".to_string()),
            ..CliOptions::default()
        })
        .is_ok());
        assert!(resolve_target(&CliOptions {
            datadir: Some(tor_dir.path.clone()),
            rpc_connect: Some("::1".to_string()),
            ..CliOptions::default()
        })
        .is_ok());

        // 3. D-L17: -stdinrpcpass and -stdin read password and extra params cleanly from reader.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stdin mock");
        let port = listener.local_addr().expect("addr").port();
        let expected_auth = format!(
            "authorization: basic {}",
            BASE64_STANDARD
                .encode("alice:stdin-secret-pw")
                .to_ascii_lowercase()
        );
        let h = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_http_request_text(&mut stream);
            assert!(req.to_ascii_lowercase().contains(&expected_auth));
            assert!(req.contains("\"params\":[\"my-passphrase\",60]"));
            let body = r#"{"result":null,"error":null,"id":"fluxd-cli"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).expect("write ok");
        });
        let mut cursor = Cursor::new(b"stdin-secret-pw\nmy-passphrase\n60\n".as_slice());
        let out = run_with_reader(
            &s(&[
                &format!("-datadir={}", rpc_dir.path.display()),
                &format!("-rpcport={port}"),
                "-rpcuser=alice",
                "-stdinrpcpass",
                "-stdin",
                "walletpassphrase",
            ]),
            &mut cursor,
        )
        .expect("stdinrpcpass + stdin RPC succeeds");
        assert_eq!(out, None);
        h.join().expect("server");

        // 4. D-L15: Sanitize OSC 52, ANSI CSI, and BiDi overrides in results, errors, and previews.
        let dirty_str = json!("\x1b]52;c;ZWFzdA==\x07\x1b[31mhello\u{202E}world\nnext");
        let clean = format_rpc_result(&dirty_str).expect("string");
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\x07'));
        assert!(!clean.contains('\u{202E}'));
        assert!(clean.contains("helloworld\nnext"));

        let dirty_err = CliError::Rpc {
            code: -1,
            message: "\x1b]52;c;evil\x07bad\u{202E}msg".to_string(),
        };
        let clean_err = dirty_err.format_stderr();
        assert!(!clean_err.contains('\x1b'));
        assert!(!clean_err.contains('\u{202E}'));
        assert!(clean_err.contains("badmsg"));

        let clean_prev = truncate_bytes_preview(b"\x1b[31m\x1b]52;c;aa\x07preview", 64);
        assert_eq!(clean_prev, "preview");
    }
}
