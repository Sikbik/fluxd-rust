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
  --dashboard-addr 127.0.0.1:8080
```

Optional performance presets:
- `--profile high` for faster sync on larger hosts.
- `--profile low` for constrained hosts (reduces DB + worker defaults).

What this does:
- Creates `./data/db` (Fjall) and `./data/blocks` (flatfiles).
- Uses embedded shielded verification keys. Wallet proving needs separate parameter files. `--fetch-params` can fetch them on a direct connection. With Tor or a proxy, preinstall verified files offline.
- Starts RPC on `127.0.0.1:16124` by default.
- Starts a local dashboard at `http://127.0.0.1:8080/`.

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
curl http://127.0.0.1:8080/healthz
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

Build the image from the repo root:

```bash
docker build -t fluxd-rust .
```

Run (P2P public, RPC/dashboard localhost-only):

```bash
docker run --rm -it \
  -v "$(pwd)/data:/data" \
  -p 16125:16125 \
  -p 127.0.0.1:16124:16124 \
  -p 127.0.0.1:8080:8080 \
  fluxd-rust
```

Read the RPC cookie from the volume:

```bash
cat ./data/rpc.cookie
```

Or with `docker compose`:

```bash
docker compose up --build
```
