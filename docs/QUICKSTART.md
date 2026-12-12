# Quickstart

This guide covers a clean local run of the Rust daemon and basic sanity checks.

## Prereqs

- Rustup with the toolchain in `rust-toolchain.toml`, C/C++ build tools, make, Perl and CMake for native dependencies.
- Disk space for chain data.
- Network access to Flux peers.

## Build

From the repository root:

```bash
cargo build -p fluxd --release --locked --bins
```

## First run (mainnet)

```bash
./target/release/fluxd \
  --network mainnet \
  --backend fjall \
  --data-dir ./data \
  --dashboard-addr 127.0.0.1:18080
```

Optional performance presets:
- `--profile high` for faster sync on larger hosts.
- `--profile low` for constrained hosts (reduces DB + worker defaults).

What this does:
- Creates `./data/db` (Fjall) and `./data/blocks` (flatfiles).
- Uses embedded shielded verification keys. Wallet proving needs separate parameter files. `--fetch-params` can fetch them on a direct connection. With Tor or a proxy, preinstall verified files offline.
- Starts RPC on `127.0.0.1:16124` by default.
- Starts a local dashboard at `http://127.0.0.1:18080/`.

## RPC authentication

If you do not set `--rpc-user` and `--rpc-pass`, a cookie is generated:

```bash
cat ./data/rpc.cookie
# __cookie__:hexpass
```

Use it directly with curl:

```bash
curl -u "$(cat ./data/rpc.cookie)" http://127.0.0.1:16124/daemon/getinfo
```

## JSON-RPC example

```bash
curl -u "$(cat ./data/rpc.cookie)" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"1.0","id":"curl","method":"getblockcount","params":[]}' \
  http://127.0.0.1:16124/
```

## /daemon example

```bash
curl -u "$(cat ./data/rpc.cookie)" \
  http://127.0.0.1:16124/daemon/getblockheader?params=["<blockhash>",true]
```

Note: `/daemon` expects parameters as a JSON array via the `params` query key. See `RPC.md` for details.

## Dashboard

- `GET /` - HTML dashboard
- `GET /stats` - JSON stats
- `GET /healthz` - simple liveness probe

Example:

```bash
curl http://127.0.0.1:18080/healthz
```

## Quick sanity checks

- `getblockcount` and `getblockchaininfo` should increase over time.
- Status logs should show increasing headers and blocks.
- `getpeerinfo` should show active peers.

## Clean resync

Stop the daemon, delete the data dir, and restart:

```bash
# Prefer a graceful shutdown.
curl -u "$(cat ./data/rpc.cookie)" http://127.0.0.1:16124/daemon/stop
# Or send SIGTERM directly (equivalent):
pkill -TERM -x fluxd

rm -rf ./data
./target/release/fluxd --network mainnet --backend fjall --data-dir ./data --fetch-params
```

## Testnet or regtest

```bash
./target/release/fluxd --network testnet --data-dir ./data-testnet
```

RPC defaults to port `26124` for testnet/regtest.

## Docker

See [Running fluxd-rust in Docker](CONTAINERS.md) for storage setup and commands for Compose and Docker. The image publishes no ports. Use `docker compose exec fluxd fluxd-cli -datadir=/data getblockchaininfo` for local RPC and check `http://127.0.0.1:18080/healthz` inside the container.
