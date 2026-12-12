# Configuration reference

This document describes CLI flags for the fluxd-rust daemon (binary `fluxd`)
and how they affect behavior.

## Validator-only build

Build the `fluxd` package with `--no-default-features --bin fluxd-rust` to omit
the default `operator` feature. This daemon runs in the foreground with the same
consensus rules, indexes, peer transport, Tor support and storage formats as
the full build. The historical script policy is unchanged. Use
`--verify-all-scripts` to verify every transparent script. Shielded verification
uses embedded keys in either build.

The validator keeps the mempool, ZMQ notifications, FluxNode operation and PoN
minting code. It has no wallet, local signing commands, TUI, remote dashboard,
RPC, light-wallet servers, watchtower or snapshot server. Use a separate
configuration without service credentials or bind settings for those features.
The validator rejects requests to start them, including `-server=1`. Explicit
`-server=0`, `-daemon=0` and `--no-daemon` remain compatible. The HTTP client
for proving parameter downloads is omitted. Use an external process manager
and SIGTERM for normal shutdown. To inspect a stopped database, run the same
binary with the same network and data directory and `--db-integrity`. The JSON
includes `chain.best_block_hash`, `chain.best_block_height`, `supply.txouts` when
supply data is available, and the verification result under `verifychain`.
Offline snapshot export, inspection and import remain available for supported
networks.

## Storage and data

- `--backend fjall|memory`
  - `fjall` is the default persistent store.
  - `memory` is non-persistent and only intended for testing.
- `--node-mode full|lite`
  - `full` (default) stores full block/undo flatfiles; secondary explorer indexes (`--txindex`,
    `--spentindex`, `--addressindex`, `--timestampindex`) and BIP 157/158 compact block filters
    (`--blockfilterindex`) are opt-in and off by default.
  - `lite` enables aggressive pruning of on-disk flatfiles (blocks + undo) and disables
    disk-heavy secondary indexes (txindex/spentindex/address/timestamp/blockfilter).
    Headers are retained. Older lite databases can recover headers from remaining blocks.
    Headers already discarded with pruned blocks require a fresh sync to recover.
  - `lite` mode is intended for transaction relay and tip-focused operation; historical RPCs will
    be limited and peers may receive `notfound` for pruned blocks.
- `--data-dir PATH`
  - Base data directory (default: `./data`).
  - Layout:
    - `db/` - Fjall keyspace.
    - `blocks/` - flatfile block store.
    - `assumeutxo-verify/` - isolated temporary verification store while background AssumeUTXO validation is active (automatically removed once verified).
    - `peers.dat` - persisted peer address manager (success/fail stats, last-seen, last-height).
    - `onion_peers.dat` - isolated Tor v3 `.onion` peer book learned via BIP 155 `addrv2` (Tor/proxy mode only; mode `0600`).
    - `onion_v3_private_key` - persistent Ed25519-V3 Tor hidden service key created by `--tor-listen` (mode `0600`).
    - `banlist.dat` - persisted peer bans (best-effort).
    - `mempool.dat` - persisted mempool transactions (when enabled).
    - `fee_estimates.dat` - persisted fee estimator samples (when enabled).
    - `watchtower.json` - persisted FluxNode watchtower targets added via RPC (mode `0600`).
    - `rpc.cookie` - RPC auth cookie when not using `--rpc-user`/`--rpc-pass`.
- `--conf PATH`
  - Config file path (default: `<data-dir>/flux.conf`).
- `--db-info`, `--db-info-keys`, `--db-integrity`
  - Print JSON diagnostics and exit. Stop the node first and use an existing Fjall data directory.
    These commands and the offline scans leave peer files, pending reindex requests, schema markers
    and unpublished flatfile tails in place. A tail mismatch makes `--db-integrity` exit nonzero.
    Normal startup can repair a tail. The directory lock and Fjall journal recovery still apply,
    so use a copy when preserving the files byte for byte.
  - Run reindex, resync and snapshot operations separately from inspection.
  - `--db-integrity` checks up to 288 recent local blocks and enabled transaction, spent and address indexes.
    Read `verifychain.checked_blocks`, `skipped_indexes` and `history_boundary` in the JSON output to see what was covered.
    Use the same index flags as the running node.
  - `--db-info-keys` scans every key in the DB and can be slow on mainnet.

## Logging

- `--log-level error|warn|info|debug|trace` (default: `info`)
- `--log-format text|json` (default: `text`)
- `--log-timestamps` / `--no-log-timestamps` (text logs only; default: timestamps enabled)

Logs are written to stderr by default. CLI commands that return machine-readable output (like
`--db-info`, `--db-info-keys`, and `--db-integrity`) print to stdout.

When `--log-format json` is enabled, each line is a JSON object with keys like `ts_ms`, `level`,
`target`, `file`, `line`, and `msg`.

## flux.conf

The daemon optionally reads a `flux.conf` config file.

- Default path: `<data-dir>/flux.conf`
- Override path: `--conf PATH`
- Format: `key=value` (repeatable keys are allowed; `#` and `;` start comments)
- CLI flags override config values. See [Run profiles](#run-profiles) for how `--profile auto` works.

Currently supported keys:
- `profile` selects a [run profile](#run-profiles).
- `ibdbatchmb` sets the write batching threshold in MiB (`--ibd-batch-mb`).
- `dbcache` (MiB; maps to `--db-cache-mb`)
- `maxconnections` (max peer connections; maps to `--maxconnections`)
- `maxmempool` (MiB; maps to `--mempool-max-mb`)
- `minrelaytxfee` (fee rate; maps to `--minrelaytxfee`)
- `limitfreerelay` (thousand-bytes-per-minute; maps to `--limitfreerelay`)
- `txconfirmtarget` (blocks; wallet fee estimator target when `paytxfee` is unset; maps to `--txconfirmtarget`)
- `headerlead` sets `--header-lead` in blocks (`0` uses the automatic PoN limit only).
- `listen` (`1|0`; enables/disables inbound P2P listener; automatically disabled when `tor=1` or `proxy=` is set unless explicitly overridden)
- `bind` (IP or IP:PORT; binds inbound P2P listener; defaults to network P2P port)
- `port` (TCP port for inbound P2P listener)
- `externalip` (public IPv4/IPv6 to advertise to clearnet P2P peers; ignored under `tor`/`proxy`)
- `tor` (`1|0`; fail-closed Tor SOCKS5 privacy mode auto-detecting `127.0.0.1:9050` / `9150`)
- `torlisten` (`1|0`; implies `tor=1`, binds inbound P2P strictly to `127.0.0.1`, registers a persistent Tor v3 hidden service via ControlPort, and participates in the BIP 155 `addrv2` `.onion` mesh)
- `torcontrol` (`host:port`; Tor ControlPort endpoint for `torlisten=1`, default `127.0.0.1:9051`; must be loopback `127.0.0.1` or `::1` unless `allowremotetorcontrol=1`)
- `allowremotetorcontrol` (`1|0`; explicitly permits non-loopback `torcontrol` endpoints, default `0`; use only over a trusted encrypted tunnel)
- `torallownullauth` (`1|0`; explicitly permits unauthenticated `NULL` Tor ControlPort auth, default `0`)
- `torpasswordfile` (path to file containing Tor ControlPort `HASHEDPASSWORD` credential; bounded read, zeroized on drop, and preferred over `torpassword`)
- `torpassword` (optional `HASHEDPASSWORD` credential for Tor ControlPort authentication; prefer `torpasswordfile` or `SAFECOOKIE`)
- `torcookie` (optional explicit path to Tor's `SAFECOOKIE` auth cookie file)
- `allownonloopbackintor` (`1|0`; explicitly permits non-loopback `--dashboard-addr`, `--electrum-addr`, and `--esplora-addr` binds while `tor=1` or `proxy=` is active, default `0`)
- `v2transport` (`1|0`; enables opportunistic Flux v2 encrypted P2P transport using ephemeral compressed secp256k1 ECDH, HKDF-SHA256, and ChaCha20-Poly1305 AEAD framing, default `1`)
- `v2only` (`1|0`; requires Flux v2 encrypted P2P transport for all peers with no v1 cleartext fallback, default `0`)
- `proxy` (`host:port`) routes outbound P2P through SOCKS5. A proxy accepting only unauthenticated connections gets a warning and no per-connection stream isolation. DNS seeds, external-IP gossip, remote SSP relay calls and direct proving parameter downloads stay disabled.
- `explorer` / `insightexplorer` (`1|0`; enables `txindex`, `spentindex`, `addressindex`, `timestampindex`, and `blockfilterindex`)
- `txindex`, `spentindex`, `addressindex`, `timestampindex` (`1|0`; optional secondary indexes, off by default)
- `blockfilterindex` (`1|0|basic`; enables BIP 157/158 basic compact block filter index, advertises `NODE_COMPACT_FILTERS`, serves `getcfilters`/`getcfheaders`/`getcfcheckpt` over P2P, and enables `getblockfilter` RPC; off by default)
- `lite` / `prune` (`1|0` or MB; enables lightweight pruned node mode)
- `daemon` (`1|0`; starts plain `fluxd-rust start` in background mode when not running under systemd / `--headless`)
- `rpcuser`, `rpcpassword`
- `rpcbind`, `rpcport`
- `rpcallowip` (repeatable; IP or CIDR, e.g. `127.0.0.1`, `10.0.0.0/8`)
- `loglevel` (`error|warn|info|debug|trace`)
- `logformat` (`text|json`)
- `logtimestamps` (`1|0`)
- `addnode` (repeatable; `ip`/`ip:port` or `host`/`host:port`)
- `assumeutxocheckpoint` (repeatable; `<height>:<blockhash>:<file_sha256>[:<state_commitment>]` pinned AssumeUTXO snapshot checkpoint)
- `watchfluxnode` (repeatable; `<txid>:<vout>`, `<ip>[:port]`, `<t-address>`, or `<label>=<spec>`)
- `watchwebhook` (HTTPS webhook URL for watchtower alerts; loopback `http://` allowed for local relays; under `tor`/`proxy`, only literal loopback IPs `127.0.0.1` and `[::1]` are allowed)
- `watchwebhookformat` (`auto|discord|slack|generic`; default `auto`)
- `watchconfirmwarnblocks` (blocks remaining before confirmation expiry triggers a warning; default `60`)
- `mineraddress` (default coinbase/miner address for `getblocktemplate`)
- `electrumaddr` (`host:port`; enables built-in Electrum 1.4 JSON-RPC TCP server; maps to `--electrum-addr`)
- `esploraaddr` (`host:port`; enables standalone Esplora-compatible REST API server; maps to `--esplora-addr`)
- `testnet=1` / `regtest=1` (network selection; CLI `--network ...` overrides)

RPC allowlist notes:
- By default, RPC only allows connections from `127.0.0.1` and `::1` (localhost).
- Use `rpcallowip=...` (or CLI `--rpc-allow-ip ...`) to permit non-local RPC clients.

Unsupported keys are ignored; `fluxd` prints a warning listing the ignored keys to help catch
misconfigurations.

`addnode` notes:
- Values are stored as raw strings and can be inspected via `getaddednodeinfo`.
- Hostnames are resolved best-effort at startup to seed the address book.

## Run profiles

Use `--profile auto|low-ram|balanced|fast`. Omitting the flag or choosing `auto`
uses `profile` from `flux.conf` if set. With no named profile, lite mode selects
`low-ram`. Full mode selects `low-ram` at 4096 MiB of host RAM or less and `fast`
at 16384 MiB or more. It selects `balanced` between those thresholds or when
the RAM size is unknown. The node reads total host RAM from `/proc/meminfo`.

A named CLI profile overrides `profile` in the file. `--low-ram` and `--fast`
are shortcuts. Individual CLI settings take precedence over `flux.conf` values,
which take precedence over the selected preset. The startup log shows the
active profile under `Resource profile`.

The table shows the effective defaults after [Fjall tuning](#fjall-tuning).
The names in parentheses are aliases. `--profile default` selects `balanced`.

| Setting | `low-ram` (`low`) | `balanced` (`default`) | `fast` (`high`) |
| --- | ---: | ---: | ---: |
| `--db-cache-mb` (MiB) | 48 | 128 | 384 |
| `--db-memtable-mb` (MiB) | 16 | 32 | 64 |
| `--db-write-buffer-mb` (MiB) | 186 | 320 | 640 |
| `--db-journal-mb` (MiB) | 372 | 640 | 1280 |
| `--utxo-cache-entries` | 40000 | 120000 | 350000 |
| `--ibd-batch-mb` (MiB) | 16 | 32 | 64 |
| `--getdata-batch` (blocks) | 64 | 128 | 256 |
| `--block-peers` | 3 | 6 | 8 |
| `--header-peers` | 4 | 6 | 10 |
| `--tx-peers` | 1 | 2 | 3 |
| `--inflight-per-peer` | 2 | 2 | 3 |
| `--verify-queue` (automatic depth) | 384 | 1536 | 6144 |
| `--mempool-max-mb` (MiB) | 64 | 200 | 300 |
| `--mempool-persist-interval` (seconds) | 0 | 60 | 60 |
| `--fee-estimates-persist-interval` (seconds) | 0 | 300 | 300 |
| `--status-interval` (seconds, headless) | 30 | 15 | 15 |

[Worker counts](#validation-and-workers) depend on the profile and available CPUs.
The TUI disables status logs unless you set `--status-interval` explicitly.

## Fjall tuning

`--db-cache-mb` sets the block cache size. `--db-memtable-mb` sets the base memtable
size for 23 keyspaces. Seven use the full size, seven cap it at 8 MiB each and
nine cap it at 2 MiB each. The total memtable budgets for `low-ram`, `balanced`
and `fast` are 186, 298 and 522 MiB.

The minimum `--db-write-buffer-mb` is the total budget rounded up to whole MiB
(at least 1 MiB). The minimum `--db-journal-mb` is twice the write buffer
minimum or 64 MiB, whichever is larger. At startup the node raises smaller
values and warns if you set them explicitly. For `low-ram` the write buffer
rises from 160 to 186 MiB and the journal from 320 to 372 MiB.

The write buffer is a flush threshold. When usage exceeds it, the node can
rotate a memtable for flushing. Check `db_max_write_buffer_bytes` and
`db_max_journal_bytes` in `/stats` for the effective settings.

By default Fjall synchronizes its journal on every published batch. Setting
`--db-fsync-ms N` to a positive interval (milliseconds) allows buffered writes
between syncs. Passing `0` disables automatic journal sync. Either override
can lose recent batches if the machine loses power.

At a quiet tip the node can rotate up to four active memtables per poll when Fjall estimates
more than 16 MiB of retained memtables. It defers work while a snapshot, write batch or flush
is active. This preserves the configured read cache and sync budgets. The threshold controls
when to try a flush and does not cap the memory used by the process.

New UTXO, header index and height index keyspaces keep unpartitioned filter
and index blocks resident. Deeper levels can split large tables into smaller
pieces, keeping the top-level indexes resident and fetching pieces through
the read cache. This avoids repeated reads of large lookup tables on machines
with many CPU cores, especially with a small read cache. This metadata consumes
memory outside `--db-cache-mb` and grows with the database. Existing keyspaces
keep their original settings when reopened. Upgrading requires no rebuild.
To adopt the new policy on an older database, start a fresh sync or run a full
`--reindex` with all block files available. A selective index rebuild leaves
the coin and header keyspaces in place.

Allow room for these tables even with `--lite` or `--profile low-ram`. On two
copies of mainnet state at height 2,070,000, the resident filter and index
estimates totaled 11.4 MiB with UTXO pinning alone and 19.3 MiB with the
header and height indexes pinned as well. Actual sizes vary with table
layout, chain height and compaction. Use the [Fjall counters](TELEMETRY.md)
and process RSS to size a running node.

## Chainstate caching

`--utxo-cache-entries N` limits the number of recently accessed UTXOs kept in
memory. See [Run profiles](#run-profiles) for defaults. Set `0` to disable
the cache. This setting does not affect consensus rules.

## Shielded parameters

- `--params-dir PATH` - directory for shielded params (default: `~/.zcash-params`).
- `--fetch-params` - download shielded params into `--params-dir` on startup.

## Network selection

- `--network mainnet|testnet|regtest` (default: mainnet).

Default listener addresses depend on the network.

| Network | P2P | JSON-RPC (operator build) |
| --- | --- | --- |
| mainnet | `0.0.0.0:16125` | `127.0.0.1:16124` |
| testnet | `0.0.0.0:26125` | `127.0.0.1:26124` |
| regtest | `0.0.0.0:26126` | `127.0.0.1:26124` |

Use an explicit port when setting `--p2p-addr`. With an IP alone the CLI uses
the network selected so far. For example, `--network regtest --p2p-addr 127.0.0.1`
uses port `26125`. Use `--p2p-addr 127.0.0.1:26126` to bind the regtest port on loopback.

## Sync and peer behavior

The log and TUI, including attached sessions, show a version advisory if a majority of at least three distinct outbound hosts advertise a newer protocol in two consecutive 30-second samples. A newer block version at the synced active tip also raises the advisory. Check official release notes when you see `UPGRADE?`. Version signals alone cannot identify a hard fork or detect every upgrade. They never change validation, install software or disconnect peers.

- `--p2p-addr IP:PORT` sets the inbound P2P [listener address](#network-selection).
- `--no-p2p-listen` - disable inbound P2P listener (useful for running multiple local instances).
- `--tor` - route all outbound P2P through a local Tor SOCKS5 proxy (`127.0.0.1:9050` / `9150`, fail-closed).
- `--tor-listen` - automatically create/reload a persistent Tor v3 hidden service via Tor ControlPort (`ADD_ONION`), bind inbound P2P strictly to `127.0.0.1`, and exchange `.onion` peers via BIP 155 `addrv2` (implies `--tor`).
- `--tor-control IP:PORT` - Tor ControlPort address for `--tor-listen` (default: `127.0.0.1:9051`; restricted to loopback `127.0.0.1` or `::1` unless `--allow-remote-tor-control` is set).
- `--allow-remote-tor-control` - explicitly allow a non-loopback `--tor-control` endpoint (use only over a trusted tunnel so ControlPort credentials and onion private keys never cross cleartext networks).
- `--tor-allow-null-auth` - explicitly opt in to unauthenticated `NULL` Tor ControlPort authentication (disabled by default; `SAFECOOKIE` and `HASHEDPASSWORD` are preferred).
- `--tor-password-file PATH` - read the Tor ControlPort `HASHEDPASSWORD` credential from a file (4 KiB max, zeroized on drop, preferred over `--tor-password`).
- `--tor-password PASS` - Tor ControlPort `HASHEDPASSWORD` credential (optional; prefer `--tor-password-file` or `SAFECOOKIE` to avoid exposing credentials in process listings).
- `--tor-cookie PATH` - explicit path to Tor's `SAFECOOKIE` authentication cookie file (optional).
- `--allow-non-loopback-in-tor` - explicitly allow non-loopback `--dashboard-addr`, `--electrum-addr`, and `--esplora-addr` binds while `--tor` or `--proxy` is active (refused by default).
- `--v2transport` / `--no-v2transport` toggle the experimental Flux v2 encrypted transport. It is enabled by default. The node tries encryption with peers advertising `FLUX_V2` (service bit 40) and permits plaintext v1 with legacy peers. Outbound onion connections try Flux v2 even without a prior capability hint. The handshake uses 33-byte compressed secp256k1 keys, HKDF-SHA256 and Flux-specific ChaCha20-Poly1305 framing. It is incompatible with Bitcoin BIP 324. It neither hides traffic patterns nor authenticates a peer's identity.
- `--v2-only` requires Flux v2 for all connections. This prevents cleartext fallback and excludes v1-only peers. Earlier releases advertised bit 11. It no longer signals support, so opportunistic connections to older versions can use v1. Peer RPCs report `transport_protocol_type` as `flux-v2` or `v1`. The `v2_session_id` field keeps its name.
- `--proxy IP:PORT` routes outbound P2P through a SOCKS5 proxy. Generic proxies may select no authentication. The node warns in this case and the proxy can reuse a stream identity. Use `--tor` to require RFC 1929 stream isolation. Both modes refuse direct fallback.
- `--addnode HOST[:PORT]` - add a manual peer (repeatable; can also be set via `flux.conf` `addnode=...`).
  On regtest without a proxy, an explicit loopback socket such as `127.0.0.1:29100` is a local connection only. It stays out of the public address book and address gossip.
- `--maxconnections N` - maximum total peer connections (inbound + outbound) (default: 125).
- `--getdata-batch N` sets the maximum blocks per getdata request.
- `--block-peers N` sets the target number of parallel block download peers.
- `--header-peers N` sets the number of peers to probe for header sync.
- `--header-peer HOST[:PORT]` - pin a specific header peer (repeatable; hostnames are resolved best-effort).
- `--header-lead N` sets the target lead in blocks. All profiles default to `0`,
  which leaves the lead uncapped until PoN is active and the tip reaches the last
  checkpoint. The automatic limit then becomes 256 blocks.
- `--tx-peers N` sets the number of transaction relay peers. Set `0` to disable.
- `--inflight-per-peer N` sets the number of concurrent getdata requests per peer.
- `--ibd-batch-mb N` sets the flush threshold for buffered writes during initial
  block download and flatfile reindexing. Download batches need at least eight
  blocks to use buffering. Set `0` to disable write batching.
- `--status-interval SECS` sets the status log interval. Set `0` to disable.

See [Run profiles](#run-profiles) for sync and mempool defaults.

## Mempool

Transaction announcements use independent randomized rounds of 0.5 to 2.5 seconds per peer. Each connection holds at most 512 pending transaction IDs, waits at least 0.5 seconds for each queued hint and sends up to 64 IDs per message in shuffled order. An outbound peer can receive up to 16 IDs after its first delay. Every 5 to 15 minutes, either peer direction can sample up to 16 transactions that are at least a minute old and appear unknown to the peer.

Requests for the mempool share the paced batches and cover up to 50,000 entries in a changing pool. Delivery is best effort. Queue limits, peer fee filters, reorganization checks and recent peer inventory can suppress a hint. Block announcements follow their own schedule.

Local submission through RPC, Electrum or Esplora supports opt-in replacement under the mempool rules. C++ Flux peers do not relay these replacements. See [sendrawtransaction](RPC.md#sendrawtransaction) before relying on a fee increase.

- `--mempool-max-mb N` (alias: `--maxmempool N`)
  - Maximum mempool size in MiB.
  - Set to `0` to disable the size cap.
  - When the cap is exceeded, the daemon evicts transactions by lowest fee-rate first (tie-break:
    oldest first).
- `--mempool-persist-interval SECS`
  - Persist mempool to `mempool.dat` every N seconds.
  - Set to `0` to disable mempool persistence (no load and no save).
- `--minrelaytxfee <rate>` (alias: `--min-relay-tx-fee`)
  - Minimum relay fee-rate used for standardness (dust), fee filtering, and free-tx rate limiting.
  - Matches C++ behavior: most small transactions can still relay with 0 fee ("free area"), but are rate-limited via `--limitfreerelay`.
  - Accepts either:
    - an integer zatoshi-per-kB value (example: `100`), or
    - a decimal FLUX-per-kB value (example: `0.00000100`).
  - Default: `100` (0.00000100 FLUX/kB).
- `--limitfreerelay N`
  - Continuously rate-limit free (very-low-fee) transactions to `N*1000` bytes per minute (default: `500`).
  - Set to `0` to reject free transactions entirely.
- `--accept-non-standard`
  - Disable standardness checks (script template policy, dust, scriptSig push-only, etc.).
  - Default: standardness is required on mainnet/testnet and disabled on regtest.
- `--require-standard`
  - Force standardness checks even on regtest.
- `--fee-estimates-persist-interval SECS`
  - Save fee estimator samples to `fee_estimates.dat` every N seconds.
  - Set `0` to disable periodic saves. Existing samples still load at startup.

Practical notes:
- Increase `--header-peers` and `--header-verify-workers` to boost header throughput.
- Increase `--getdata-batch` and `--inflight-per-peer` to raise block download parallelism.

## Validation and workers

- `--skip-script` - disable script validation (testing only).

Automatic worker counts use the number of available logical CPUs `C` (fallback 4).
Verification uses `V = C - 1` when at least three CPUs are available and `V = C`
otherwise. Round divisions down and keep each result within the range shown.

| Worker setting | `low-ram` | `balanced` | `fast` |
| --- | --- | --- | --- |
| `--header-verify-workers` and `--verify-workers` (each) | V (1 to 4) | V (1 to 16) | V (1 to 32) |
| `--shielded-workers` | V / 2 (1 to 2) | V (1 to 8) | V (1 to 16) |
| `--db-flush-workers` | 1 | C / 4 (1 to 3) | C / 3 (2 to 4) |
| `--db-compaction-workers` | C / 2 (1 to 2) | C / 2 (2 to 6) | 2 × C / 3 (3 to 8) |

The PoW header, block and shielded verification flags default to `0` for
automatic sizing. Omit the two database flags for automatic sizing or set
positive counts. Fjall adds both counts to size one shared pool.

`--verify-queue N` sets the verification queue depth. The default `0` uses
`--getdata-batch` × `--inflight-per-peer` × `--block-peers` with a minimum
depth of 64. The calculation treats `--block-peers 0` as one peer.

## Fusion server

The operator build uses `https://fusion.runonflux.io` for on-demand Parallel Asset queries. Set `--fusion-api <URL>` or `fusionapi=<URL>` in `flux.conf` only for a server you trust. Remote endpoints require HTTPS. A non-default URL triggers a startup warning and an [additional check when signing](RPC.md#fusion-claims). Keep claim and FluxOS login addresses separate.

## RPC

- `--rpc-addr IP:PORT` - bind address (defaults per network).
- `--rpc-user USER` and `--rpc-pass PASS` - explicit RPC credentials.

If you do not specify user/pass, the daemon writes `rpc.cookie` into `--data-dir`.
With default cookie paths it also writes `rpc.regtest.cookie` or `rpc.testnet.cookie` on those networks.
Use the matching `-regtest` or `-testnet` flag and `-datadir` with `fluxd-cli`. For a custom cookie location, supply `-rpccookiefile=/absolute/path/to/cookie`.

## Mining

- `--miner-address TADDR`
  - Default miner address used by `getblocktemplate` when the request does not include
    `mineraddress` / `address`.
  - If unset and the request omits `mineraddress`, the daemon uses the first wallet key
    (creating one in `wallet.dat` if the wallet is empty).
  - Equivalent `flux.conf` key: `mineraddress=t1...` (CLI overrides config file).

## Dashboard

- `--dashboard-addr IP:PORT` - enable HTTP dashboard server.

Endpoints:
- `/` - HTML dashboard.
- `/stats` - JSON stats (intentionally omits `local_onion` so an unauthenticated endpoint cannot link a clearnet IP to the node's `.onion` hidden service; use authenticated `getnetworkinfo` RPC or the in-process TUI to inspect `local_onion`).
- `/metrics` - Prometheus-style plaintext metrics (derived from `/stats`).
- `/healthz` - simple liveness probe.
- `/esplora/...` is available only when `--esplora` is also enabled.

## Light-wallet servers (Electrum & Esplora)

- `--electrum-addr IP:PORT` (`flux.conf`: `electrumaddr=IP:PORT`)
  - Opt-in built-in Electrum Protocol 1.4 JSON-RPC TCP server (for example `127.0.0.1:50001`).
  - Supports single and batch JSON-RPC 2.0 requests (capped at 64 items per batch, 256 KiB max line length), header & scripthash subscriptions, transaction lookup/merkle proof/broadcast, fee estimation, and mempool fee histograms.
- `--esplora` enables the dashboard's `/esplora/...` routes. They are off by default.
- `--esplora-addr IP:PORT` (`flux.conf`: `esploraaddr=IP:PORT`)
  - Starts a separate HTTP server with the same API at its root. This listener is independent of dashboard routing.
  - Endpoints:
    - `GET /blocks/tip/height`, `GET /blocks/tip/hash`, `GET /block/:hash`, `GET /block-height/:height`
    - `GET /tx/:txid`, `GET /tx/:txid/hex`, `GET /tx/:txid/status`, `POST /tx`
    - `GET /address/:address`, `GET /address/:address/utxo`, `GET /address/:address/txs`
    - `GET /scripthash/:scripthash`, `GET /scripthash/:scripthash/utxo`, `GET /scripthash/:scripthash/txs`
    - `GET /fee-estimates`, `GET /mempool`
- Index requirements:
  - Start the node with `--explorer` (or `--txindex --addressindex`) for confirmed transaction lookups and scripthash/address queries; without those indexes enabled, affected endpoints return a clear error rather than scanning the full UTXO set.
- Privacy note:
  - When `--tor` or `--proxy` privacy mode is enabled, `--electrum-addr`, `--esplora-addr`, and `--dashboard-addr` must bind to loopback (`127.0.0.1` or `[::1]`). Binding to a non-loopback address is refused at startup unless `--allow-non-loopback-in-tor` (`allownonloopbackintor=1`) is explicitly set.

## Verification and index coverage

The default checkpoint policy can skip transparent scripts in authenticated history. Shielded verification remains enabled. Use `--verify-all-scripts` from genesis for a full script replay. Enabling the flag on a previously synced node acts prospectively.

No AssumeUTXO checkpoints are built in. The operator supplies an independently trusted checksum or checkpoint. A snapshot cannot establish coverage of optional indexes. Review [migration, trust and rebuild instructions](UPGRADING.md) before changing settings.

## Secondary indexes & BIP 157/158 compact block filters

- `--explorer` (alias: `--insightexplorer`) - enable all Insight block-explorer indexes (`txindex`, `spentindex`, `addressindex`, `timestampindex`) and `blockfilterindex`.
- `--txindex`, `--spentindex`, `--addressindex`, `--timestampindex` - enable individual secondary indexes (off by default).
- `--blockfilterindex` (also accepts `-blockfilterindex=1` / `-blockfilterindex=basic` or `blockfilterindex=1` in `flux.conf`)
  - Builds and maintains BIP 158 basic compact block filters (`Column::BlockFilter`) and chained BIP 157 filter headers (`Column::BlockFilterHeader`) atomically during block connect/disconnect.
  - Advertises the `NODE_COMPACT_FILTERS` (`1 << 6`) service bit in P2P `version` handshakes, serves `getcfilters`, `getcfheaders`, and `getcfcheckpt` to light clients, and enables the `getblockfilter <blockhash> [filtertype]` RPC.
  - Disabled by default. Advertisement and serving require coverage at the active tip.
- `--reindex-txindex`, `--reindex-spentindex`, `--reindex-addressindex`, `--reindex-timestampindex`, `--reindex-blockfilterindex`
  - Selectively rebuild an individual secondary index from local block flatfiles under `--data-dir/blocks` (requires full mode, not `--lite`).

## FluxNode Watchtower

Monitor your FluxNode fleet directly from the local deterministic FluxNode list without external APIs:

- `--watch-fluxnode SPEC` (repeatable; `flux.conf`: `watchfluxnode=...`)
  - Accepts a collateral outpoint (`<txid>:<vout>`), FluxNode IP (`<ip>` or `<ip>:<port>`), payment address (`t1...`/`t3...`), or labeled target (`<label>=<spec>`).
  - Targets added at runtime via `watchfluxnode "add" <target> [label]` are persisted atomically to `<data-dir>/watchtower.json` and merged with CLI/conf entries.
- `--watch-webhook URL` (`flux.conf`: `watchwebhook=...`)
  - Sends asynchronous JSON notifications (5-second timeout) on DOS entry, list removal, low confirmation TTL, payout receipt, PoN block minting, and recovery to confirmed status.
  - Enforces `https://` for non-loopback endpoints (`http://127.0.0.1` / `http://[::1]` / `http://localhost` permitted for local relays).
  - **Fail-closed under Tor/proxy:** when `--tor` or `--proxy` is active, only literal loopback IP addresses (`127.0.0.1` / `[::1]`) are accepted; non-loopback URLs and hostnames (including `localhost`) are refused to prevent OS DNS resolution and clearnet IP leaks.
- `--watch-webhook-format auto|discord|slack|generic` (`flux.conf`: `watchwebhookformat=...`, default `auto`)
  - Auto-detects Discord (`{"content": ...}`) and Slack (`{"text": ...}`) endpoints, falling back to structured JSON for generic/ntfy receivers.
- `--watch-confirm-warn-blocks N` (`flux.conf`: `watchconfirmwarnblocks=...`, default `60`)
  - Emits a `confirm_expiring_soon` alert when remaining confirmation blocks fall below `N` (`0` disables expiry warnings).

RPC methods:
- `watchfluxnode <"add"|"remove"|"list"|"status"> [target] [label]`
- `getwatchtowerstatus`

## Maintenance modes

- `--scan-flatfiles` - scan flatfiles for index mismatches, then exit.
- `--scan-supply` - scan blocks in the local DB and print coinbase totals, then exit.
- `--scan-fluxnodes` - scan fluxnode records in the local DB and print summary stats, then exit.

## Snapshots and AssumeUTXO

- `snapshot export <file>` - export a consistent `FLUXSNAP` v2 state snapshot and print `file_sha256`.
- `snapshot import <file> --expected-checksum <sha256> [--background-verify] [--assumeutxo-checkpoint <spec>] [--allow-unverified-snapshot]`
  - Imports a snapshot into an empty database while verifying the full-file SHA-256 checksum in a single pass.
  - Requires `--expected-checksum <sha256>` or a matching `--assumeutxo-checkpoint` by default so unauthenticated snapshot files are refused before touching the database.
  - `--allow-unverified-snapshot` explicitly opts out of checksum authentication for trusted local or regtest tooling only (refused when combined with `--background-verify`).
  - `--background-verify` activates AssumeUTXO mode: records the deterministic V4 UTXO, shielded, and FluxNode state commitment atomically alongside tip publication so the daemon serves tip sync, RPCs, and mempool immediately while validating blocks `0..=snapshot_height` from genesis in an isolated background store.
- `--assumeutxo-checkpoint <height>:<blockhash>:<file_sha256>[:<state_commitment>]`
  - Repeatable operator-pinned AssumeUTXO checkpoint (also configurable via `assumeutxocheckpoint=` in `flux.conf`).
- RPCs:
  - `getchainstates` - inspect active chainstate status, `snapshot_blockhash`, `background_validation_height`, `background_validation_progress`, and verification status (`active_validating`, `verified`, or `mismatch`).
  - `loadtxoutset <path> <expected_sha256> [background_verify=true]` imports an authenticated snapshot over local JSON-RPC. Start [snapshot serve](OPERATIONS.md#local-snapshot-import-over-rpc) on an empty data directory first.

## Build and cryptographic backend notes

- The workspace sets `curve25519_dalek_backend="serial"` as a target flag so it combines with target-specific linker settings. The daemon build checks this flag. Release packaging also checks for stable Rust and verifies the backend selected by the dependency.
- Custom `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` can replace the workspace flags. Include `--cfg curve25519_dalek_backend="serial"` explicitly when setting them.
