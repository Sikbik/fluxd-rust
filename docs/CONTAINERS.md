# Running fluxd-rust in Docker

The [image](../Dockerfile) and [Compose service](../docker-compose.yml) run a headless mainnet node as UID 10001. They make outbound peer connections, disable inbound P2P and publish no ports. RPC and the dashboard listen on the container's loopback interface. Use the commands below from the repository root.

## Prepare storage

Both examples mount `./data` at `/data`. Use a private directory writable by the container user. Compose refuses a missing source directory. On Linux with ordinary Docker UID mapping, this command creates a fresh directory for the node.

```sh
test ! -e ./data && sudo install -d -o 10001 -m 0700 ./data
```

For rootless Docker or remapped UIDs, grant access to the host UID mapped to container UID 10001. Review the [upgrade guide](UPGRADING.md) before reusing data. Keep the directory private and run only one node against it.

## Start and check the node

With Compose, start the service and run the checks once startup completes.

```sh
docker compose up --build -d
docker compose exec fluxd fluxd-cli -datadir=/data getblockchaininfo
docker compose exec fluxd curl --noproxy '*' -fsS http://127.0.0.1:18080/healthz
```

Stop it with `docker compose stop`. For Docker without Compose, build and start the container, then run the same checks once the node starts. The build uses two Cargo jobs by default. On hosts with more memory, pass `--build-arg CARGO_BUILD_JOBS=4` to `docker build` to increase parallelism.

```sh
docker build -t fluxd-rust:local .
docker run --detach --name fluxd --stop-timeout 45 \
  --mount type=bind,source="$PWD/data",target=/data fluxd-rust:local
docker exec fluxd fluxd-cli -datadir=/data getblockchaininfo
docker exec fluxd curl --noproxy '*' -fsS http://127.0.0.1:18080/healthz
```

Stop this container with `docker stop fluxd` and restart it with `docker start fluxd`. The CLI reads the daemon's cookie inside the container. The health check measures dashboard liveness. Use `getblockchaininfo` to check sync progress.

## Changing the defaults

Compose inherits the image command. A Compose `command` or arguments after the image name in `docker run` replace the entire command. Start from these defaults and keep the dashboard address in sync with the image health check.

```yaml
services:
  fluxd:
    command:
      - --headless
      - --network
      - mainnet
      - --data-dir
      - /data
      - --params-dir
      - /data/params
      - --no-p2p-listen
      - --rpc-addr
      - 127.0.0.1:16124
      - --dashboard-addr
      - 127.0.0.1:18080
```

- **Inbound mainnet P2P** requires replacing `--no-p2p-listen` with `--p2p-listen` and publishing TCP port `16125` on the intended host interface. Leave RPC and the dashboard private.
- **Host RPC** is usually unnecessary with `docker compose exec`. If required, use a dedicated, trusted bridge. Publish only `127.0.0.1:16124:16124`, change the container bind to `--rpc-addr 0.0.0.0:16124` and add `--rpc-allow-ip` with the exact client source IP seen by the daemon. For example, use `--rpc-allow-ip 172.30.0.1/32` only if that is the verified source. A forwarded connection can appear to come from the bridge gateway. The default allowlist admits only loopback. Review any additional `rpcallowip` entries in `/data/flux.conf`. Authentication still applies, and RPC uses plaintext HTTP. Keep the dashboard on loopback.
- **Shielded verification** uses embedded keys. For wallet proving, install verified parameter files in `/data/params` or opt in to `--fetch-params` on a direct connection. With Tor or a proxy, install the files offline.

## Build pins

The Dockerfile pins the official Rust and Debian multi-platform indexes. Refresh the pins with the top-level digests reported by `docker buildx imagetools inspect rust:1.99.1-bookworm` and `docker buildx imagetools inspect debian:bookworm-slim`. Verify each index contains both `linux/amd64` and `linux/arm64`. Keep the Rust tag and compiler versions in [release](../.github/workflows/release.yml), [CI](../.github/workflows/ci.yml) and [parity](../.github/workflows/parity.yml) aligned with [rust-toolchain.toml](../rust-toolchain.toml).

The build uses the locked dependencies, checks the compiler and active serial curve backend, then compares the daemon version with `VERSION`. The final stage runs all three binaries with `--version` as the service user. Debian package repositories and hosted runner images can still change. These checks do not guarantee byte-identical artifacts.
