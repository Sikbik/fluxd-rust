//! Options for builds with the consensus node and no operator services.
use super::{parse_conf_bool, Config, HashMap, SnapshotAction};

pub(super) const REQUIRES_OPERATOR: &str = "this option requires a build with the operator feature";
pub(super) const HELP: &str = "Usage: fluxd-rust [start] [options]
  --data-dir PATH       Store chain data in PATH
  --network NETWORK     mainnet, testnet or regtest
  --headless            Run in the foreground (default)
  --addnode HOST:PORT   Add a peer
  --no-p2p-listen       Disable inbound peer connections
  --tor                 Route P2P traffic over Tor
  --lite                Prune old block data
  --verify-all-scripts  Check all historical transparent scripts
  --version             Print the node version

Wallet, RPC, dashboard and TUI services require the operator feature.";

pub(super) fn check_option(arg: &str) -> Result<(), String> {
    let name = arg.split('=').next().unwrap_or(arg);
    if name.starts_with("--rpc-")
        || name.starts_with("--tui")
        || name.starts_with("--watch-")
        || name.starts_with("--ssp-")
        || name.starts_with("--esplora")
        || matches!(
            name,
            "wallet"
                | "cold"
                | "rpc"
                | "tui"
                | "pq"
                | "ssp"
                | "fusion"
                | "doctor"
                | "setup"
                | "init"
                | "nodes"
                | "tx"
                | "status"
                | "stop"
                | "peers"
                | "balance"
                | "fluxnodes"
                | "logs"
                | "install-service"
                | "completions"
                | "--attach"
                | "--server"
                | "--export-dir"
                | "--exportdir"
                | "--miner-address"
                | "--mineraddress"
                | "-d"
                | "--daemon"
                | "--background"
                | "--dashboard-addr"
                | "--electrum-addr"
                | "--fusion-api"
                | "--fetch-params"
                | "--txconfirmtarget"
                | "--tx-confirm-target"
        )
    {
        return Err(REQUIRES_OPERATOR.into());
    }
    Ok(())
}

pub(super) fn check_file(conf: &HashMap<String, Vec<String>>) -> Result<(), String> {
    for key in [
        "rpcuser",
        "rpcpassword",
        "rpcbind",
        "rpcport",
        "rpcallowip",
        "rpccookiefile",
        "rpcinfofile",
        "dashboardaddr",
        "exportdir",
        "mineraddress",
        "esplora",
        "ssprelay",
        "ssprelayserver",
        "fusionapi",
        "watchfluxnode",
        "watchwebhook",
        "watchwebhookformat",
        "watchconfirmwarnblocks",
        "electrumaddr",
        "esploraaddr",
        "txconfirmtarget",
        "server",
        "daemon",
    ] {
        if let Some(value) = conf.get(key).and_then(|values| values.last()) {
            if matches!(key, "server" | "daemon" | "esplora")
                && parse_conf_bool(value) == Some(false)
            {
                continue;
            }
            return Err(format!("{key} requires a build with the operator feature"));
        }
    }
    Ok(())
}

pub(super) fn check(config: &Config) -> Result<(), String> {
    if config.rpc_addr.is_some()
        || config.rpc_user.is_some()
        || config.rpc_pass.is_some()
        || !config.rpc_allow_ips.is_empty()
        || config.rpc_info_file.is_some()
        || config.rpc_cookie_file.is_some()
        || config.dashboard_addr.is_some()
        || config.esplora_enabled
        || config.electrum_addr.is_some()
        || config.esplora_addr.is_some()
        || config.tui
        || config.tui_start_in_setup
        || config.export_dir.is_some()
        || config.miner_address.is_some()
        || (config.fetch_params && !config.no_fetch_params)
        || config.tx_confirm_target != super::DEFAULT_TX_CONFIRM_TARGET
        || config.snapshot_action == Some(SnapshotAction::Serve)
    {
        return Err(REQUIRES_OPERATOR.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_args_from, CliAction};

    fn parse(flags: &[&str], conf: &str) -> Result<CliAction, String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("flux.conf"), conf).unwrap();
        let mut args = vec!["--data-dir".into(), dir.path().display().to_string()];
        args.extend(flags.iter().map(|s| s.to_string()));
        parse_args_from(args, false)
    }

    #[test]
    fn unsupported_services_fail_before_parsing_operator_values() {
        for arg in [
            "--server",
            "-server",
            "-server=1",
            "--export-dir=",
            "-exportdir=x",
            "--miner-address=invalid",
            "-mineraddress=invalid",
            "--esplora",
        ] {
            assert!(
                matches!(parse(&[arg], ""), Err(err) if err == REQUIRES_OPERATOR),
                "{arg}"
            );
        }
        for setting in [
            "server=1",
            "daemon=1",
            "mineraddress=invalid",
            "esplora=1",
            "esplora=invalid",
            "exportdir=anything",
        ] {
            assert!(
                matches!(parse(&[], setting), Err(err) if err.contains("operator feature")),
                "{setting}"
            );
        }
    }

    #[test]
    fn explicitly_disabled_services_are_compatible() {
        for arg in [
            "--no-daemon",
            "-daemon=0",
            "--background=false",
            "-server=0",
            "--server=false",
            "--no-esplora",
        ] {
            assert!(
                matches!(
                    parse(&[arg], "daemon=0\nserver=false\nesplora=0\n"),
                    Ok(CliAction::Run(_))
                ),
                "{arg}"
            );
        }
    }
}
