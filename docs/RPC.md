# RPC reference

The fluxd-rust daemon (binary `fluxd`) exposes both JSON-RPC and REST-like
`/daemon` endpoints over HTTP with Basic Auth.

## Authentication

RPC uses HTTP Basic Auth.

- If `--rpc-user` and `--rpc-pass` are provided, those credentials are required.
- Otherwise the daemon creates a cookie at `--data-dir/rpc.cookie` with the form `__cookie__:password`.

Example:

```bash
curl -u "$(cat ./data/rpc.cookie)" http://127.0.0.1:16124/daemon/getinfo
```

## JSON-RPC

- Endpoint: `POST /`
- Body: JSON object with `method` and `params` (array).
- Batch requests are not supported.

Example:

```bash
curl -u "$(cat ./data/rpc.cookie)" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"1.0","id":"curl","method":"getblockcount","params":[]}' \
  http://127.0.0.1:16124/
```

## /daemon endpoints

- Endpoint: `GET /daemon/<method>` or `POST /daemon/<method>`.
- Parameters are parsed from the query or body.

Rules:
- If query contains `params=...`, it is parsed as JSON. Use this for arrays and objects.
- Otherwise, each `key=value` becomes a positional parameter, in order of appearance. The key name is ignored.
- POST body can be a JSON array, an object with `params`, or a single object (treated as one parameter).

Examples:

```bash
# Positional query params
curl -u "$(cat ./data/rpc.cookie)" \
  "http://127.0.0.1:16124/daemon/getblockhash?height=1000"

# Explicit params array
curl -g -u "$(cat ./data/rpc.cookie)" \
  "http://127.0.0.1:16124/daemon/getblockhashes?params=[1700000000,1699990000,{\"noOrphans\":true}]"
```

Type notes:
- Some methods require strict booleans (for example `getblockheader` verbose). Use `true`/`false`, not `1`/`0`.
- `verbosity` for `getblock` must be numeric (0, 1, or 2).
- If you pass `params=[...]` in the URL, use `curl -g` (`--globoff`) so `[`/`]` are not treated as URL globs.

## Error codes

- `-1` misc error
- `-32600` invalid request
- `-32601` method not found
- `-32603` internal error
- `-32700` parse error
- `-8` invalid parameter
- `-12` keypool ran out
- `-13` wallet unlock needed
- `-14` wallet passphrase incorrect
- `-15` wrong encryption state
- `-4` wallet error
- `-5` invalid address or key

## Supported methods

### General

- `help [method]`
- `getinfo`
- `ping`
- `stop`
- `restart`
- `reindex`
- `rescanblockchain [start_height] [stop_height]` (populates wallet tx history via the address delta index)
- `getdbinfo`
- `getnetworkinfo`
- `getpeerinfo`
- `getnettotals`
- `getconnectioncount`
- `listbanned`
- `clearbanned`
- `setban <ip|ip:port> <add|remove> [bantime] [absolute]`
- `addnode <node> <add|remove|onetry>`
- `getaddednodeinfo [dns] [node]`
- `disconnectnode <node>`
- `getdeprecationinfo`

### Chain and blocks

- `getblockcount`
- `getbestblockhash`
- `getblockhash <height>`
- `getblockheader <hash> [verbose]`
- `getblock <hash|height> [verbosity]`
- `getblockchaininfo`
- `getdifficulty`
- `getchaintips`
- `getblocksubsidy [height]`
- `getblockhashes <high> <low> [options]`
- `verifychain [checklevel] [numblocks]`

### Transactions and UTXO

- `createrawtransaction <transactions> <addresses> [locktime] [expiryheight]`
- `decoderawtransaction <hexstring>`
- `decodescript <hex>`
- `createmultisig <nrequired> <keys>`
- `getrawtransaction <txid> [verbose]`
- `fundrawtransaction <hexstring>`
- `signrawtransaction <hexstring> [prevtxs] [privkeys] [sighashtype] [branchid]`
- `sendrawtransaction <hexstring> [allowhighfees]`
- `gettxout <txid> <vout> [include_mempool]`
- `gettxoutsetinfo`
- `validateaddress <fluxaddress>`
- `zvalidateaddress <zaddr>` (validates Sprout/Sapling encoding; reports Sapling wallet ownership)
- `verifymessage <fluxaddress> <signature> <message>`

### Wallet (transparent)

Wallet state is stored at `--data-dir/wallet.dat`.

- `getwalletinfo`
- `gettransaction <txid> [include_watchonly]`
- `listtransactions [account] [count] [from] [include_watchonly]`
- `listsinceblock [blockhash] [target_confirmations] [include_watchonly]`
- `addmultisigaddress <nrequired> <keys> [account]` (adds a P2SH redeem script + watch script; `account` must be empty string)
- `listreceivedbyaddress [minconf] [include_empty] [include_watchonly] [address_filter]`
- `keypoolrefill [newsize]`
- `settxfee <amount>`
- `getnewaddress [label]` (label stored as legacy `account`)
- `getrawchangeaddress` (returns a new internal change address)
- `importaddress <address_or_script> [label] [rescan] [p2sh]` (watch-only; `rescan=true` triggers `rescanblockchain`)
- `importprivkey <wif> [label] [rescan]` (label stored; `rescan=true` triggers `rescanblockchain`)
- `importwallet <filename>` (imports WIFs and `label=` fields from a wallet dump; triggers `rescanblockchain`)
- `dumpprivkey <address>`
- `backupwallet <destination>`
- `dumpwallet <filename>` (exports transparent keys with `label=`; refuses to overwrite an existing file)
- `encryptwallet <passphrase>` (encrypts `wallet.dat` private keys; wallet starts locked)
- `walletpassphrase <passphrase> <timeout>` (temporarily unlocks an encrypted wallet)
- `walletpassphrasechange <oldpassphrase> <newpassphrase>`
- `walletlock`
- `signmessage <address> <message>`
- `getbalance [account] [minconf] [include_watchonly]`
- `getunconfirmedbalance`
- `getreceivedbyaddress <address> [minconf]`
- `listunspent [minconf] [maxconf] [addresses]`
- `sendtoaddress <address> <amount> [comment] [comment_to] [subtractfeefromamount] ...`
- `sendmany <fromaccount> <amounts> [minconf] [comment] [subtractfeefrom]`

### Wallet (shielded) (WIP)

Shielded wallet RPCs are registered for parity. The initial Sapling wallet surface is implemented:
`zgetnewaddress`, `zlistaddresses` (supports watch-only via `includeWatchonly=true`), `zexportkey`, `zexportviewingkey`,
`zexportwallet`, `zimportkey`, `zimportviewingkey`, `zimportwallet`, and Sapling ownership detection in `zvalidateaddress`.
Sapling shielded note tracking is implemented for read-only wallet queries via incremental (on-demand) scanning:
`zgetbalance`, `zgettotalbalance`, `zlistunspent`, and `zlistreceivedbyaddress`. The wallet persists a Sapling scan cursor in `wallet.dat` and
advances it during these RPCs; imports reset the scan cursor so historical notes can be discovered (which may require
a full rescan and can be slow on large chains).

Async operation-tracking RPCs expose long-running shielded operations. `z_sendmany` runs asynchronously and is
reported via `zlistoperationids`, `zgetoperationstatus`, and `zgetoperationresult` (lists are empty when no
operations are in-flight or finished).

Migration/coinbase shielding RPCs are deprecated on the Flux fork:
`zsetmigration` and `zshieldcoinbase` return a misc error, and `zgetmigrationstatus` reports migration as disabled.

Other shielded wallet RPCs still return a wallet error (`-4`) while shielded wallet support is WIP.

Consensus note (mainnet): after the Flux rebrand upgrade, transactions with transparent inputs and
Sapling outputs / JoinSplits are rejected (t→z shielding disabled). Existing shielded funds can
still be spent out of the pool (z→t) and moved within the pool (z→z).

- `zgetbalance` / `z_getbalance`
- `zgettotalbalance` / `z_gettotalbalance`
- `zgetnewaddress` / `z_getnewaddress` (Sapling only)
- `zlistaddresses` / `z_listaddresses` (Sapling only)
- `zlistunspent` / `z_listunspent`
- `zsendmany` / `z_sendmany` (shielded sends target the next block and expire 40 blocks after that height)
- `zshieldcoinbase` / `z_shieldcoinbase`
- `zexportkey` / `z_exportkey` (Sapling only)
- `zexportviewingkey` / `z_exportviewingkey`
- `zimportkey` / `z_importkey` (Sapling only; resets Sapling scan cursor so historical notes can be discovered)
- `zimportviewingkey` / `z_importviewingkey` (resets Sapling scan cursor so historical notes can be discovered)
- `zimportwallet` / `z_importwallet` (Sapling only; resets Sapling scan cursor so historical notes can be discovered)
- `zexportwallet` / `z_exportwallet` (exports transparent keys + Sapling spending keys; refuses to overwrite an existing file)
- `zgetoperationstatus` / `z_getoperationstatus`
- `zgetoperationresult` / `z_getoperationresult`
- `zlistoperationids` / `z_listoperationids`
- `zgetmigrationstatus` / `z_getmigrationstatus`
- `zsetmigration` / `z_setmigration`
- `zvalidateaddress` / `z_validateaddress` (Sapling `ismine` and `iswatchonly`)
- `zlistreceivedbyaddress` / `z_listreceivedbyaddress`

Joinsplit helper RPCs are implemented for Sprout parity (deprecated on Flux mainnet; useful for tooling/regtest):
- `zcrawjoinsplit` (splice a Sprout JoinSplit into a raw tx; requires shielded params)
- `zcrawreceive` (decrypt a Sprout encrypted note and check witness existence; requires shielded params)
- `zcrawkeygen` (generate a Sprout zcaddr + spending key + viewing key)

### Mining and mempool

- `getmempoolinfo`
- `getrawmempool [verbose]`
- `getmininginfo`
- `getblocktemplate` (includes deterministic fluxnode payouts + priority/fee mempool tx selection)
- `submitblock <hexdata>`
- `getnetworkhashps [blocks] [height]` (implemented; chainwork/time estimate)
- `getnetworksolps [blocks] [height]` (implemented; chainwork/time estimate)
- `getlocalsolps` (reports local POW header validation throughput; returns 0.0 when idle)
- `prioritisetransaction <txid> <priority_delta> <fee_delta_sat>` (mining selection hint)
- `estimatefee <nblocks>`
- `estimatepriority <nblocks>` (estimated priority for a zero-fee tx; returns `-1.0` when insufficient samples are available)

### Fluxnode

- [Managed FluxNodes](#managed-fluxnodes) for wallet-owned collateral, operator keys and delegate updates
- [Fusion claims](#fusion-claims) for on-demand Parallel Asset rewards

- `createfluxnodekey` / `createzelnodekey`
- `createdelegatekeypair`
- `createp2shstarttx <redeemscript_hex> <vpspubkey_hex> <txid> <index> [delegates]`
- `signp2shstarttx <rawtransactionhex> [privatekey_wif]`
- `sendp2shstarttx <rawtransactionhex>`
- `listfluxnodeconf [filter]` / `listzelnodeconf [filter]`
- `getfluxnodeoutputs` / `getzelnodeoutputs`
- `startfluxnode <all|alias> <lockwallet> [alias]` / `startzelnode ...` (wallet-less supported)
- `startdeterministicfluxnode <alias> <lockwallet> [collateral_privkey_wif] [redeem_script_hex]` / `startdeterministiczelnode ...` (wallet-less supported)
- `startfluxnodewithdelegates <alias> <delegates> <lockwallet>`
- `startfluxnodeasdelegate <txid> <outputindex> <delegatekey_wif> <vpspubkey_hex>`
- `startp2shasdelegate <redeemscript_hex> <txid> <outputindex> <delegatekey_wif> <vpspubkey_hex>`
- `getfluxnodecount` / `getzelnodecount`
- `listfluxnodes` / `listzelnodes`
- `viewdeterministicfluxnodelist [filter]` / `viewdeterministiczelnodelist [filter]`
- `fluxnodecurrentwinner` / `zelnodecurrentwinner`
- `getfluxnodestatus [alias|txid:vout]` / `getzelnodestatus ...` (uses `--data-dir/fluxnode.conf` when called with no params)
- `getdoslist`
- `getstartlist`
- `getbenchmarks` (Fluxnode-only)
- `getbenchstatus` (Fluxnode-only)
- `startbenchmark` / `startfluxbenchd` / `startzelbenchd` (Fluxnode-only)
- `stopbenchmark` / `stopfluxbenchd` / `stopzelbenchd` (Fluxnode-only)
- `zcbenchmark` (supports `sleep`)

### Indexer endpoints (insight-style)

- `getblockdeltas`
- `getspentinfo`
- `getaddressutxos`
- `getaddressbalance`
- `getaddressdeltas`
- `getaddresstxids`
- `getaddressmempool`
- `gettxoutproof ["txid", ...] (blockhash)`
- `verifytxoutproof <proof>`

## Method details

### help

- Params: optional `method` string.
- Result: list of supported methods or confirmation string.

### getinfo

Returns a summary similar to the C++ daemon:

Fields:
- `version` - numeric version from crate version.
- `protocolversion`
- `walletversion` - wallet file format version.
- `balance` - confirmed wallet balance (mature coinbase only; excludes locked coins).
- `blocks` - best block height.
- `timeoffset` - currently 0.
- `connections`
- `proxy` - active SOCKS5 proxy address (`host:port`) when `--tor` or `--proxy` is enabled, otherwise empty string.
- `difficulty`
- `testnet` - boolean.
- `keypoololdest` - unix timestamp of oldest pre-generated key (0 when empty).
- `keypoolsize` - number of pre-generated keys.
- `unlocked_until` - unix timestamp (only present for encrypted wallets).
- `paytxfee` - wallet fee-rate in FLUX/kB.
- `relayfee` - min relay fee-rate in FLUX/kB (from `--minrelaytxfee`).
- `errors` - empty string.

### ping

- Result: `null`

### stop

- Result: string (`"fluxd stopping"`)

### restart

- Result: string (`"fluxd restarting ..."`).
- Note: this requests process exit; actual restart depends on your supervisor (systemd, docker, etc).

### reindex

- Result: string (`"fluxd reindex requested ..."`).
- Note: writes `--data-dir/reindex.flag` and requests process exit; on next start the daemon wipes `db/` and rebuilds indexes from existing flatfiles under `blocks/` (no network). Use `--resync` (or remove `--data-dir`) to wipe `blocks/` too.

### rescanblockchain

- Params: optional `start_height`, `stop_height`.
- Result: object `{ "start_height": number, "stop_height": number }`.

Notes:
- This scans the address delta index for wallet scripts and stores discovered txids in `wallet.dat` (used by `getwalletinfo.txcount`).

### getwalletinfo

- Result: basic wallet summary (balances are computed from the address index; keypool fields reflect the persisted keypool).

Notes:
- `unconfirmed_balance` is derived from spendable mempool outputs paying to the wallet.
- `txcount` is backed by persisted wallet txids (populated by `rescanblockchain` and wallet send RPCs).
- `unlocked_until` is a unix epoch seconds timestamp for encrypted wallets (0 when unencrypted or locked).

### getnewaddress

- Result: new transparent P2PKH address (persisted to `wallet.dat`).

### getrawchangeaddress

- Params: none (an optional unused argument is accepted and ignored for `fluxd` compatibility).
- Result: new transparent P2PKH address (persisted to `wallet.dat`, marked as internal change).

### importaddress

- Params: `<address_or_script> [label] [rescan] [p2sh]`.
- Result: `null`

Notes:
- Accepts a base58 transparent address or a hex-encoded scriptPubKey.
- Imports the script as watch-only; balances are derived from the address index.
- When `rescan=true` (default), triggers `rescanblockchain` to populate wallet tx history (`txcount`).
- `p2sh` is accepted but currently ignored.

### importprivkey

- Params: `<wif> [label] [rescan]` (`label` accepted; when `rescan=true` triggers `rescanblockchain`).
- Result: `null`

Notes:
- Rescan is address-delta-index driven and persists wallet tx history in `wallet.dat`.

### importwallet

- Params: `<filename>` (wallet dump file path).
- Result: `null`

Notes:
- Imports WIFs and optional `label=` metadata from `dumpwallet` output.
- Triggers `rescanblockchain` to populate wallet tx history (`txcount`).

### dumpprivkey

- Params: `<address>` (P2PKH).
- Result: WIF private key if present; error `-4` if the address is not in the wallet.

### backupwallet

`backupwallet <destination>` creates a new, private recovery **directory** on the node host and returns `null`. The destination must not exist. Keep all payloads, `manifest.json` and `COMPLETE` together. See [offline restore and limitations](UPGRADING.md#wallet-backup-and-restore).

### Single-use vault status

Use `createpqinheritancevault`, `createpqclawbackvault`, `importpqtimelockvault`, `listpqtimelockvaults` and `spendpqtimelockvault` for timelocks. Running `fluxd-rust pq` lists timelocks.

Keep the wallet unlocked through import and signing. A clawback delay must produce an unlock height below 500,000,000. If `spendpqtimelockvault` reports that the tip changed while checking inputs, it stopped before signing. Check the current balance and retry the withdrawal.

For existing ordinary Hash Vaults, use `listpqvaults`, `recoverpqvaults`, `spendpqvault` or `spendpqmultisigvault`. The [upgrade guide](UPGRADING.md#single-use-vaults) covers withdrawal and backup. The creation methods `createpqvault` and `createpqmultisigvault`, and the seed replacement method `alignpqtohd`, are retired. `getpqseed` only exports an existing seed. It rejects rotation and forced replacement. On an unencrypted wallet, the explicit export opt-in remains `[false, false, true]`. Keep the response private.

`listpqvaults` and `listpqtimelockvaults` report `pendingSpendTxid`, `spentTxid`, `spentHeight`, `spentBlockHash` and `preimageExposed`. Disclosure can be recorded before submission and survives reorgs. Confirmation requires evidence of the actual spender on the active chain. The scripts still use ECDSA.

Both lists include `attemptHeight`, `reuseWarning` and `spendVerificationPending`. When a previous confirmation cannot be verified locally, the node keeps a locator for a later retry and clears the current confirmation fields. A pending verification does not establish that the funds are still spendable. Each pass schedules up to 4,096 distinct spend heights, including a recent fallback of up to 64 blocks for unanchored records. If the history exceeds this limit, later calls start with deferred records in the same running node. Unconfirmed sweeps without live funding can show pending verification until checked. The scan order resets on restart or when the set of scripts changes. `recoverpqvaults` and `listpqvaults` report `exposureUnknown` when recovery lacks a complete address index or reaches the scan limit. The wallet saves this warning for each recovered address, even when the balance is zero. A known exposure stays recorded. Retire addresses with a reuse warning.

Use `pq recover --count N` (RPC `force_count`, capped at 500) to search past a gap in a legacy wallet. The count extends the search in both derivation paths. The wallet only retains addresses with a local record, live coins or indexed history. An empty search cannot create a new vault file or replace the saved seed.

On a clean standard or lite node without a complete address index, recovery can return zero addresses if no live coins are found. Rebuild the address index to find spent deposits, or restore the complete wallet backup. A saved unknown-history warning can remain after a later scan. `pq balance` flags reuse and incomplete spend verification in the displayed set.

`checkpqvaultalarms` reports the count of unavailable blocks in `unreadableHeights`. The scan reserves the last 500 blocks for all tracked timelock vaults. `historyLimited` flags a limit on additional index searches or older candidate heights. Repeat the call to check deferred vaults. A single address with more than 4,096 deltas can still have incomplete history. The text output of `pq alarms` distinguishes confirmed spends, pending spends, unverified openings and incomplete scans. Each alert includes `prevoutVerified`. A script opening can disclose a preimage even when the referenced output cannot be verified. Such an alert alone does not prove that the vault was spent.

### dumpwallet

- Params: `<filename>` (string path; relative paths are resolved under `--data-dir`).
- Result: string (the full path of the destination file).

Notes:
- Writes a wallet dump compatible with the legacy `dumpwallet` format (transparent keys only).
- Includes `label=<percent-encoded>` metadata (C++ `EncodeDumpString`-style) for labeled addresses.
- Refuses to overwrite an existing file.

### encryptwallet

- Params: `<passphrase>` (string).
- Result: `null`

Notes:
- Encrypts wallet private keys in `wallet.dat` and locks the wallet.
- Unlock the wallet via `walletpassphrase` before calling RPCs that require private keys (e.g. `dumpprivkey`, `signmessage`, and `send*`).

### walletpassphrase

- Params: `<passphrase> <timeout>` (timeout in seconds).
- Result: `null`

### walletlock

- Result: `null`

### walletpassphrasechange

- Params: `<oldpassphrase> <newpassphrase>`.
- Result: `null`

### signmessage

- Params: `<address> <message>` (P2PKH).
- Result: base64 signature string (compatible with `verifymessage`).

### getbalance

- Params: `[account] [minconf] [include_watchonly]` (`account` must be `""` or `"*"` like `fluxd`; `minconf` is enforced).
- Result: wallet balance (mature + not spent by mempool).

Notes:
- If `minconf=0`, includes spendable mempool outputs paying to the wallet.

### getunconfirmedbalance

- Result: sum of spendable mempool outputs paying to the wallet.

### getreceivedbyaddress

- Params: `<address> [minconf]`.
- Result: total amount received by the address with at least `minconf` confirmations.

Notes:
- The address must be present in the wallet (owned, multisig, or watch-only), matching `fluxd` behavior.
- If `minconf=0`, includes mempool outputs paying to the address.

### gettransaction

- Params: `<txid> [include_watchonly]` (`include_watchonly=true` includes watch-only scripts imported via `importaddress`).
- Result: wallet view of a transaction (confirmed txs via address deltas + tx index; mempool txs via script matching; wallet-created txs can be served from the wallet store when not in chain and not in mempool).

Notes:
- `involvesWatchonly` is set when the transaction touches watch-only scripts.
- If the wallet spends inputs, the response includes `fee` / `fee_zat` (negative) and `amount` / `amount_zat` excludes the fee (matches `fluxd` behavior).
- Coinbase transactions include `generated=true` (matches `fluxd`).
- `vJoinSplit` is included for Sprout JoinSplits (usually empty on modern Flux transactions).
- Confirmed transactions include `expiryheight` (0 on non-Overwinter transactions).
- For confirmed transactions, `time` / `timereceived` uses the wallet’s recorded first-seen timestamp when available (otherwise falls back to block time).
- Transactions that are not in chain and not in mempool return `confirmations=-1` (matches `fluxd`).
- Wallet tx metadata (`comment`, `to`) is included when set via `sendtoaddress` / `sendfrom` / `sendmany` (matches `fluxd` wallet `mapValue` behavior).
- `rescanblockchain` persists raw bytes for discovered wallet transactions, which allows `gettransaction` to answer after a reorg or mempool eviction.
- Change outputs (to addresses reserved via `getrawchangeaddress` / `fundrawtransaction`) are omitted from `details` on outgoing transactions (closer to C++ wallet RPC behavior).
- Coinbase transaction `details[].category` follows `fluxd` wallet semantics: `orphan` (not in main chain), `immature` (not yet matured), or `generate` (matured).
- `details[]` ordering matches `fluxd`: `send` entries appear first, then receive/generate entries.

### listtransactions

- Params: `[account] [count] [from] [include_watchonly]` (`account="*"` returns all, otherwise filters entries by wallet label/account; `include_watchonly` is honored).
- Result: array of wallet transaction entries (ordered oldest → newest; unconfirmed entries appear last). Each entry corresponds to a wallet-relevant output (send/receive/generate/etc), similar to `fluxd`.

Notes:
- `involvesWatchonly` is set when the transaction touches watch-only scripts.
- `fee` / `fee_zat` is included for `send` entries when available.
- `vout` is included per entry (index of the referenced output in the transaction).
- `size` is included (transaction size in bytes) and is repeated across entries for the same `txid`.
- For coinbase wallet receives, `category` may be `orphan` / `immature` / `generate` (matches `fluxd`).
- Wallet-known transactions that are not in chain and not in mempool are served from the wallet tx store and appear with `confirmations=-1`.
- Includes `walletconflicts`, `generated`, `expiryheight`, and `vJoinSplit` when available (closer to `fluxd`’s `WalletTxToJSON`).
- Includes wallet tx metadata (`comment`, `to`) when present.

### listsinceblock

- Params: `[blockhash] [target_confirmations] [include_watchonly]` (`include_watchonly` is honored).
- Result: object `{ "transactions": array, "lastblock": string }`.

Notes:
- If `blockhash` is omitted, unknown, or invalid, returns all wallet transactions (matches `fluxd`’s lenient `SetHex` parsing).
- `lastblock` is the best block at depth `target_confirmations` (1 = chain tip).
- `fee` / `fee_zat` is included for `send` entries when available.
- `vout` is included per entry (index of the referenced output in the transaction).
- `size` is included (transaction size in bytes) and is repeated across entries for the same `txid`.
- For coinbase wallet receives, `category` may be `orphan` / `immature` / `generate` (matches `fluxd`).
- Wallet-known transactions that are not in chain and not in mempool are served from the wallet tx store and appear with `confirmations=-1`.
- Includes `walletconflicts`, `generated`, `expiryheight`, and `vJoinSplit` when available (closer to `fluxd`’s `WalletTxToJSON`).
- Includes wallet tx metadata (`comment`, `to`) when present.

### addmultisigaddress

- Params: `<nrequired> <keys> [account]` (`account` is a legacy label, stored by the wallet).
- Result: string (P2SH address).

Notes:
- `keys` entries may be hex public keys or P2PKH wallet addresses (the address must be present in the wallet).
- Adds the resulting P2SH redeem script + `scriptPubKey` to the wallet; `validateaddress`/`listunspent` can resolve the script as spendable when the wallet has enough keys.

### listreceivedbyaddress

- Params: `[minconf] [include_empty] [include_watchonly] [address_filter]` (`include_watchonly` is honored).
- Result: array of wallet addresses with received totals.

Notes:
- `txids` is derived from the address delta index (and includes mempool txids when `minconf=0`).
- `account`/`label` reflect the wallet address label set via `getnewaddress`/`importaddress`/`addmultisigaddress`.

### keypoolrefill

- Params: `[newsize]`.
- Result: `null`

Notes:
- Fills the wallet keypool to at least `newsize` keys (persisted in `wallet.dat`).
- Does not create new addresses; addresses are reserved from the keypool by `getnewaddress` / `getrawchangeaddress`.

### settxfee

- Params: `<amount>` (fee rate in FLUX/kB).
- Result: boolean.

Notes:
- Persists the wallet `paytxfee` setting in `wallet.dat` and uses it for `fundrawtransaction` / `send*` fee selection.

### listunspent

- Params: `[minconf] [maxconf] [addresses]`
- Result: array of unspent outputs owned by the wallet.

Notes:
- If `minconf=0`, includes spendable mempool outputs paying to the wallet (with `confirmations=0`).
- Includes `account` when the wallet has a label for the address (Flux `fluxd` compatibility).

### sendtoaddress

- Params: `<address> <amount> [comment] [comment_to] [subtractfeefromamount]`
- Result: transaction id hex string.

Notes:
- Builds a transparent transaction, funds it from wallet UTXOs, signs it, and submits it to the local mempool.
- Funds from spendable wallet UTXOs (P2PKH + wallet-known P2SH).
- Uses fee-sniping-discouragement locktime (`best_height-10`, occasionally further back) with `sequence=MAX-1` (legacy `fluxd` behavior).
- Rejects dust outputs when standardness is enabled.
- Supports `subtractfeefromamount=true` (fee is deducted from the destination output).

### sendfrom

- Params: `<fromaccount> <tofluxaddress> <amount> [minconf] [comment] [comment_to]` (deprecated)
- Result: transaction id hex string.

Notes:
- `fromaccount` is interpreted as a wallet address filter (Flux `fluxd` behavior):
  - empty string (`""`) spends from any spendable wallet UTXO and uses a wallet change address.
  - non-empty taddr restricts funding to UTXOs paying to that address and sends change back to it.
- Uses fee-sniping-discouragement locktime (`best_height-10`, occasionally further back) with `sequence=MAX-1` (legacy `fluxd` behavior).

### sendmany

- Params: `<fromaccount> <amounts> [minconf] [comment] [subtractfeefrom]`
  - `fromaccount` is interpreted as a wallet address filter (Flux `fluxd` behavior):
    - empty string (`""`) spends from any spendable wallet UTXO and uses a wallet change address.
    - non-empty taddr restricts funding to UTXOs paying to that address and sends change back to it.
  - `amounts` is a JSON object mapping `"taddr": amount`.
- Result: transaction id hex string.

Notes:
- Builds a transparent transaction with multiple outputs, funds it from wallet UTXOs, signs it, and submits it to the local mempool.
- Funds from spendable wallet UTXOs (P2PKH + wallet-known P2SH).
- Uses fee-sniping-discouragement locktime (`best_height-10`, occasionally further back) with `sequence=MAX-1` (legacy `fluxd` behavior).
- Supports `subtractfeefrom` (fee is split across the selected destination outputs).

### getdbinfo

- Result: object containing a disk usage breakdown (`db/`, `blocks/`, per-partition sizes), flatfile meta vs filesystem cross-check, and (when using Fjall) current Fjall telemetry.

### getdeprecationinfo

- Result: object with `deprecated`, `version`, `subversion`, and `warnings`.

### getblockcount

- Result: best block height as integer.

### getbestblockhash

- Result: hex hash of the best block.

### getblockhash

- Params: `height` (number).
- Result: block hash at height on the best chain.

### getblockheader

- Params:
  - `hash` (hex string)
  - `verbose` (boolean, default true)
- Result:
  - If `verbose=false`, hex-encoded header bytes.
  - If `verbose=true`, object with:
    - `hash`, `confirmations`, `height`, `version`
    - `merkleroot`, `finalsaplingroot`
    - `time`, `bits` (hex string), `difficulty`, `chainwork`
    - `type` ("POW" or "PON")
    - PoW: `nonce`, `solution`
    - PoN: `collateral`, `blocksig`
    - `previousblockhash`, `nextblockhash` (if known)

### getblock

- Params:
  - `hash` (hex) or `height` (number)
  - `verbosity` (0, 1, or 2; default 1)
- Result:
  - `verbosity=0`: hex-encoded block bytes.
  - `verbosity=1`: block object with `tx` as array of txids.
  - `verbosity=2`: block object with `tx` as full transaction objects.

Block fields include `hash`, `confirmations`, `size`, `height`, `version`, `merkleroot`,
`finalsaplingroot`, `time`, `bits`, `difficulty`, `chainwork`, and type-specific
PoW/PoN fields as in `getblockheader`.

### getblockchaininfo

Returns chain metadata:

- `chain` - network name.
- `blocks` - best block height.
- `headers` - best header height.
- `bestblockhash`
- `difficulty`
- `verificationprogress` - block height / header height.
- `chainwork`
- `pruned` - always false.
- `size_on_disk` - total size of `--data-dir`.
- `commitments` - current number of Sprout note commitments in the commitment tree.
- `softforks` - BIP34/66/65 version-majority status objects (enforce/reject windows).
- `valuePools` - Sprout/Sapling value pool totals (with `chainValue` and `chainValueZat`).
- `total_supply` / `total_supply_zat` - transparent UTXOs + shielded value pools.
- `upgrades` - network upgrades with activation heights and status.
- `consensus` - current and next branch ids.

### getdifficulty

- Result: floating point network difficulty.

### getchaintips

- Params: optional `blockheight` (number, default 0) - earliest height to consider for tip discovery (out of range is treated as `0`, matching `fluxd`).
- Result: array of tip objects with `height`, `hash`, `branchlen`, and `status`.
- `status` is one of `active`, `valid-fork`, `valid-headers`, `headers-only`, or `invalid`.

### getblocksubsidy

- Params: optional `height`.
- Result: `{ "miner": <amount> }` based on consensus rules.

### getblockhashes

- Params:
  - `high` (number) - exclusive upper bound timestamp.
  - `low` (number) - inclusive lower bound timestamp.
  - optional `options` object:
    - `noOrphans` (boolean) - include only main chain blocks.
    - `logicalTimes` (boolean) - return logical timestamps.
- Result:
  - If `logicalTimes=false`, array of block hashes.
  - If `logicalTimes=true`, array of objects `{ blockhash, logicalts }`.

Notes:
- Logical timestamps are monotonic; they may be greater than the block header time
  when multiple blocks share the same second.
- Timestamp index entries are created on block connect; a fresh sync is required
  to populate older data.

### createrawtransaction

- Params:
  - `transactions` (array) - `[{"txid":"...","vout":n,"sequence":n?}, ...]`
  - `addresses` (object) - `{"taddr": amount, ...}`
  - optional `locktime` (number, default 0)
  - optional `expiryheight` (number, Sapling-era only)
- Result: hex-encoded raw transaction bytes.

Notes:
- The transaction is unsigned; inputs have empty `scriptSig`.
- If Sapling is active for the next block, `expiryheight` defaults to `next_height + 20`.
- If `locktime != 0`, input sequences default to `u32::MAX - 1` (unless overridden).

### decoderawtransaction

- Params: `hexstring` (string)
- Result: decoded transaction object (same shape as `getrawtransaction` verbose output, without block metadata).
- Sapling v4 transactions include `valueBalance`, the signed integer `valueBalanceZat`, `vShieldedSpend` and `vShieldedOutput`. A nonempty shielded bundle also includes `bindingSig`. Use the integer field for exact comparisons.

### decodescript

- Params: `hex` (string)
- Result: decoded script object with `asm`, `hex`, `type`, optional `reqSigs`/`addresses`, and `p2sh`.

### validateaddress

- Params: `fluxaddress` (string)
- Result:
  - If invalid: `{ "isvalid": false }`
  - If valid: `{ "isvalid": true, "address": "...", "scriptPubKey": "...", "ismine": <bool>, "iswatchonly": <bool>, "isscript": <bool>, ... }`

Notes:
- `ismine` is true when the wallet has a private key for the address; `iswatchonly` is true for imported watch-only scripts (e.g., `importaddress` / `addmultisigaddress`).
- Wallet-known addresses include `account` (legacy label); for unlabeled wallet addresses this is an empty string.
- Wallet-owned P2PKH addresses include `pubkey` and `iscompressed`.
- For P2SH addresses with a known redeem script (e.g., created via `addmultisigaddress`), includes `script`, `hex` (redeem script), `addresses`, and `sigsrequired` (for multisig).

### zvalidateaddress

- Params: `zaddr` (string)
- Result:
  - If invalid: `{ "isvalid": false }`
  - If valid Sprout: `{ "isvalid": true, "address": "...", "type": "sprout", "ismine": false, "iswatchonly": false, "payingkey": "<hex>", "transmissionkey": "<hex>" }`
  - If valid Sapling: `{ "isvalid": true, "address": "...", "type": "sapling", "ismine": <bool>, "iswatchonly": <bool>, "diversifier": "<hex>", "diversifiedtransmissionkey": "<hex>" }`

Notes:
- Uses Flux network HRPs (mainnet `za`, testnet `ztestacadia`, regtest `zregtestsapling`).
- In 0.5.0, Sprout `payingkey` and `transmissionkey`, and Sapling `diversifiedtransmissionkey`, follow the C++ 256-bit display order. Reverse each key separately when reconstructing the raw address payload. The Sapling diversifier stays in payload order.
- For Sapling addresses, `ismine=true` when the wallet has a spending key for the address, and `iswatchonly=true` when the wallet has an imported viewing key (watch-only) for the address.

### createmultisig

- Params:
  - `nrequired` (number) - required signatures
  - `keys` (array) - Flux addresses or hex-encoded public keys
- Result: `{ "address": "<p2sh>", "redeemScript": "<hex>" }`

Notes:
- Address inputs must refer to keys that the wallet can resolve to full public keys (matches C++ behavior).
- Works while the wallet is locked (public keys are stored unencrypted).

### verifymessage

- Params: `<fluxaddress> <signature> <message>`
  - `signature` is base64-encoded (as produced by `signmessage` in the C++ daemon).
- Result: boolean.

Notes:
- Only supports P2PKH (key) addresses; P2SH addresses return an error (matches C++).

### getrawtransaction

- Params:
  - `txid` (hex string)
  - `verbose` (boolean or numeric; default false)
- Result:
  - If `verbose=false`, hex-encoded transaction bytes.
  - If `verbose=true`, transaction object with:
    - `txid`, `version`, `size`, `overwintered`, `locktime`
    - optional `versiongroupid`, `expiryheight`
    - `vin` and `vout` with decoded script fields
    - `hex` - raw transaction bytes
    - `blockhash`, `confirmations`, `time`, `blocktime`, `height` if known

Notes:
- Mempool lookup is supported; confirmed transactions include `blockhash`/`confirmations` fields.

### fundrawtransaction

- Params:
  - `hexstring` (string)
- optional `options` (object):
  - `minconf` (number, default 1)
  - `subtractFeeFromOutputs` (array of output indices; fee is split and subtracted across these outputs)
  - `changeAddress` (string; explicit change destination address)
  - `changePosition` (number; `-1`/omitted = randomized change placement, otherwise 0..N)
  - `lockUnspents` (boolean, default false)
  - `includeWatching` (boolean, default false)
- Result: `{ "hex": "<funded_tx_hex>", "fee": <amount>, "fee_zat": <n>, "changepos": <n> }`

Notes:
- Selects spendable wallet UTXOs via the address index and adds inputs + a change output when needed.
- Supports funding with spendable P2PKH and P2SH (multisig) wallet UTXOs.
- Change output position is randomized by default (matches legacy `fluxd` wallet behavior); override with `options.changePosition`.
- `subtractFeeFromOutputs` disables change randomization; `changePosition` cannot be used unless it keeps change at the final index.
- `lockUnspents` locks newly-selected inputs in the wallet.
- `includeWatching` allows selecting watch-only UTXOs (requires external signing to fully sign these inputs).
- Fee selection matches legacy `fluxd` wallet behavior:
  - If wallet `paytxfee` is set (`settxfee`), it is used.
  - Otherwise uses the fee estimator for the configured confirm target (`txconfirmtarget`, default 2; falls back to a hard-coded minimum).
  - Always enforces the min relay fee and clamps to a max fee (0.1 FLUX).

### signrawtransaction

- Params:
  - `hexstring` (string)
  - optional `prevtxs` (array) - `[{"txid":"...","vout":n,"scriptPubKey":"...","amount":<amount>?,"redeemScript":"...?"}, ...]`
  - optional `privkeys` (array) - `["<wif>", ...]`
  - optional `sighashtype` (string, default `ALL`)
  - optional `branchid` (string, hex u32; overrides auto-selected consensus branch id)
- Result: `{ "hex": "<signed_tx_hex>", "complete": <bool>, "errors": [...]? }`

Notes:
- Supports signing P2PKH inputs and P2SH inputs with either a multisig redeem script or a P2PKH redeem script.
- For P2SH inputs, the redeem script is loaded from the wallet when known; otherwise provide `prevtxs[].redeemScript`.
- `prevtxs[].amount` is optional and defaults to `0` (legacy `fluxd` behavior).
- Wallet keys/redeem scripts are consulted when available; `privkeys` provides additional WIF keys (useful when the wallet is locked or missing a key).

### sendrawtransaction

- Params:
  - `hexstring` (string)
  - `allowhighfees` (boolean, optional; default false) - when true, disables the absurd-fee safety check.
- Result: transaction id hex string.

Notes:
- Inserts into the local in-memory mempool.
- The node queues transaction IDs for [paced P2P announcements](CONFIGURATION.md#mempool) to eligible peers. Setting `--tx-peers 0` disables dedicated outbound transaction peers.
- Supports spending mempool parents (parents must already be present in the local mempool).

#### Local transaction replacement

Local submission through `sendrawtransaction`, Electrum `blockchain.transaction.broadcast` or Esplora `POST /tx` can replace a transaction if the conflicts signal opt-in replacement directly or through an unconfirmed ancestor and the replacement meets fee and dependency rules. This policy applies to local admission. Ordinary P2P conflicts are rejected. C++ Flux peers do not relay replacements. Seeing the new transaction in the local mempool gives no assurance that peers or miners accepted it. The original can still confirm.

### gettxout

Confirmed outputs are available without a transaction index. The unspendable genesis coinbase returns `null`. The `version` field of an older unspent coin can be `null` when its source block is no longer available. Newly stored coins retain the originating transaction version.

- Params:
  - `txid` (hex string)
  - `vout` (number)
  - `include_mempool` (boolean or numeric, default true)
- Result:
  - `null` if the output is spent.
  - Otherwise: `bestblock`, `confirmations`, `value`, `scriptPubKey`, `version`, `coinbase`.

Notes:
- If `include_mempool=true`, returns `null` when the output is spent by a mempool transaction.
- If `include_mempool=true`, can also return outputs created by a mempool transaction (`confirmations=0`, `coinbase=false`).

### gettxoutsetinfo

Returns the tip, UTXOs and shielded pool amounts from one database snapshot. The separate disk size estimate is cached and may lag the snapshot.

Fields:
- `height`, `bestblock`
- `transactions` - number of transactions with at least one unspent output
- `txouts` - number of unspent outputs
- `bytes_serialized` - serialized size of the canonical UTXO stream (see notes)
- `hash_serialized` retains the legacy serialization for compatibility.
- `utxo_commitment_v1` commits to every spendable coin and the active tip. It is a separate digest from the legacy hash and the AssumeUTXO commitment.
- `total_amount` - sum of all unspent output values (transparent only)
- `sprout_pool`, `sapling_pool` - shielded pool totals
- `shielded_amount` - `sprout_pool + sapling_pool`
- `total_supply` - `total_amount + shielded_amount`
- `disk_size` - byte size of the `db/` directory

Notes:
- This call scans the full UTXO set and may take time (like the C++ daemon).
- `bytes_serialized` is computed from the canonical UTXO stream and may differ from the
  legacy C++ `coins` LevelDB value sizes.
- UTXO stats are maintained incrementally in the chainstate `Meta` column under `utxo_stats_v1`.
- Shielded value pools are maintained incrementally in the chainstate `Meta` column under `value_pools_v1`.
- Use `total_amount_zat`, `sprout_pool_zat` and `sapling_pool_zat` for exact integer comparisons.
- V1 is SHA-256 in normal digest byte order over ASCII `FLUXD-UTXO-COMMIT-V1`, signed 32-bit height, raw tip hash, all coins and an unsigned 64-bit coin count. Sort lexicographically by the raw 36-byte outpoint key. For each coin append the raw txid, unsigned 32-bit output index, signed 64-bit value in zatoshis, CompactSize-prefixed script, unsigned 32-bit creation height and a 0 or 1 coinbase byte. Integers use little-endian order. The optional originating transaction version is excluded.

### verifychain

Checks local block and index consistency without replaying scripts or rebuilding the UTXO set.

- Params: `(checklevel numblocks)`
  - `checklevel` (optional number, 0–5, default 3)
  - `numblocks` (optional number, default 288, 0=all)
- Result: boolean

Notes:
- With no arguments the node checks local blocks and merkle roots, plus the transaction index when enabled.
- An explicit level requires all indexes for that level and lower levels. Error `-8` lists missing indexes. Use level 2 for a block check without secondary indexes. Level 3 adds the transaction index.
- A request for all blocks stops at the imported snapshot base or a confirmed prune boundary. If the snapshot has no newer local blocks, the RPC reports that no blocks can be checked. Missing retained data fails verification.
- `checklevel=4` also verifies that every non-coinbase input has a matching spent-index entry pointing back to the
  spending tx (`outpoint → (txid, vin, height)`).
- `checklevel=5` also verifies `address_delta` (credits/spends) and `address_outpoint` (UTXO) index consistency for
  scripts tracked by the address index; spend-side checks require spent-index details (P2PKH/P2SH).

### sspstatus

`initialized` describes the mobile multisig wallet. Legacy Hash Vault records are tracked independently. `pqStorePresent` distinguishes absent storage from an empty store. `pqVaultCount` includes all registered vaults, including the `pqArchivedCount` archived or spent entries. Each public row in `pqVaults` includes its `archived` flag. `walletLocked` reports the wallet lock state. An unreadable store returns an error.

### getblockdeltas

Returns an insight-style block+transaction summary with per-input/per-output balance deltas.

- Params: `<blockhash>` (hex string) or `<height>` (number).
- Result: object with `hash`, `confirmations`, `size`, `height`, `version`, `merkleroot`, `deltas`, `time`, `mediantime`,
  `nonce`, `bits`, `difficulty`, `chainwork`, `previousblockhash`, `nextblockhash`.

### getspentinfo

- Params: either `{"txid":"...","index":n}` or positional `<txid> <index>`.
- Result: `{ "txid": "<spending_txid>", "index": <vin>, "height": <spending_height> }`.

### getaddressutxos

Returns all unspent outputs for one or more transparent addresses.

- Params: either `"taddr"` or `{"addresses":["taddr", ...], "chainInfo": true|false}`.
- Result:
  - If `chainInfo=false` (default): array of UTXO objects.
  - If `chainInfo=true`: `{ "utxos": [...], "hash": "<best_block_hash>", "height": <best_height> }`.

Each UTXO object includes: `address`, `txid`, `outputIndex`, `script`, `satoshis`, `height`.

### getaddressbalance

Returns the balance summary for one or more transparent addresses.

- Params: either `"taddr"` or `{"addresses":["taddr", ...]}`.
- Result: `{ "balance": <zatoshis>, "received": <zatoshis> }` where `received` is the sum of positive deltas (includes change).

### getaddressdeltas

Returns all balance deltas for one or more transparent addresses.

- Params: either `"taddr"` or `{"addresses":["taddr", ...], "start": n, "end": n, "chainInfo": true|false}`.
  - Height range filtering is only applied if both `start` and `end` are provided.
- Result:
  - Default: array of delta objects.
  - If `chainInfo=true` and a height range is provided: `{ "deltas": [...], "start": {...}, "end": {...} }`.

Each delta object includes: `address`, `blockindex` (tx index within block), `height`, `index` (vin/vout), `satoshis`, `txid`.

### getaddresstxids

Returns the transaction ids for one or more transparent addresses.

- Params: either `"taddr"` or `{"addresses":["taddr", ...], "start": n, "end": n}`.
  - Height range filtering is only applied if both `start` and `end` are provided.
- Result: array of txid strings, sorted by height.

### getnetworkhashps / getnetworksolps / getlocalsolps

- `getnetworksolps` and `getnetworkhashps` return a chainwork/time-based estimate, modeled after the legacy C++ daemon.
  - `blocks` defaults to `120`. If `blocks <= 0`, the Digishield averaging window is used.
  - `height` defaults to `-1` (current tip).
- `getlocalsolps` reports local POW header validation throughput; it returns `0.0` when idle.

### getmininginfo

`ponminter_halted` and `ponminter_halt_reason` distinguish a persistence failure from waiting for a slot. See [operator recovery](UPGRADING.md#minting-halt).

Returns a summary of mining state (modeled after the legacy C++ daemon).

- Params: none
- Result: object with keys including:
  - `blocks` (best block height)
  - `currentblocksize`, `currentblocktx` (from the last connected block)
  - `difficulty` (derived from best header bits)
  - `pooledtx` (mempool transaction count)
  - `testnet`, `chain`
  - Various rate fields (`networkhashps`/`networksolps` are chainwork/time estimates; `localsolps` reports local POW header validation throughput)

### getblocktemplate

Returns a block template suitable for pools/miners, modeled after the C++ daemon output.

- Params: optional request object.
  - Template mode (default):
    - `{"mineraddress":"t1..."}`
    - `{"address":"t1..."}` (alias)
    - If omitted, the daemon uses the configured `--miner-address` / `flux.conf` `mineraddress=...` (if set),
      otherwise it uses the first wallet key (creating one in `wallet.dat` if the wallet is empty).
  - Longpoll: include `longpollid` from a previous response to wait for a template update.
  - Proposal mode: `{"mode":"proposal","data":"<blockhex>"}`
- Result: object including standard BIP22-style fields:
  - `version`, `previousblockhash`, `finalsaplingroothash`
  - `transactions` (array of hex txs + fee/depends/sigops)
  - `coinbasetxn` (hex coinbase tx + `fee` as negative total block fees)
  - `longpollid`, `target`, `mintime`, `mutable`, `noncerange`, `sigoplimit`, `sizelimit`
  - `curtime`, `bits`, `height`, `miner_reward`
- Flux-specific payout fields (when applicable):
  - `cumulus_fluxnode_address` / `cumulus_fluxnode_payout`
  - `nimbus_fluxnode_address` / `nimbus_fluxnode_payout`
  - `stratus_fluxnode_address` / `stratus_fluxnode_payout`
  - Legacy aliases: `basic_zelnode_*`, `super_zelnode_*`, `bamf_zelnode_*`, plus `cumulus_zelnode_*`, `nimbus_zelnode_*`, `stratus_zelnode_*`.
  - Funding events: `flux_creation_address` / `flux_creation_amount` at exchange/foundation/swap heights.

Notes:
- Longpoll waits until either the best block changes or the mempool revision changes.
- Proposal mode returns `null` when the block would be accepted, otherwise a string reason (BIP22-style).
- Template mode requires a miner address; if none is provided, the daemon falls back to `--miner-address` and then the wallet.
- Template transaction selection follows the C++ daemon model: a priority window (roughly half the max block bytes)
  is filled first, then remaining space is filled by modified fee-rate; low-fee txs below `minrelaytxfee`
  are skipped in the fee-sorted phase unless `prioritisetransaction` has applied a delta.

### submitblock

Submits a block for validation.

- If it extends the current best chain, it is validated and connected.
- If it does not extend the best tip but the previous header is known, it is accepted as a side-chain/stale block and stored as unconnected block bytes.
  - If the submitted block (or previously submitted unconnected blocks) forms a better-by-work header chain, `fluxd` will disconnect to the common ancestor and connect any now-available unconnected blocks along the best-header chain.

- Params:
  - `hexdata` (string) - raw block bytes in hex
  - optional `parameters` (object) - accepted for parity but currently ignored
- Result:
  - `null` when accepted (connected or stored) and the block hash was not already known
  - string when rejected or when the block was already known (BIP22-style), e.g.:
    - `"duplicate"`
    - `"duplicate-invalid"`
    - `"duplicate-inconclusive"`
    - `"inconclusive"`
    - `"rejected"` (or a validation failure reason string)

### estimatefee

Estimates an approximate fee per kilobyte (kB) needed for a transaction to begin confirmation
within `nblocks` blocks.

- Params: `nblocks` (numeric).
- Result: fee-per-kB as a numeric FLUX value.
  - Returns `-1.0` when insufficient data is available.

Notes:
- Confirmation-based estimator modeled after the C++ daemon `CBlockPolicyEstimator`
  (decaying bucket stats fed by mempool accepts + connected blocks).
- Estimates are only updated when the node is near-tip synced; during initial sync they may remain `-1.0`.
- Estimator state is persisted to `fee_estimates.dat` in `--data-dir`.
- Returns `-1.0` for `nblocks > 25` (matching C++ `fluxd`'s `MAX_BLOCK_CONFIRMS` limit).

### estimatepriority

Estimates the approximate priority a zero-fee transaction needs to begin confirmation within
`nblocks` blocks.

- Params: `nblocks` (numeric).
- Result: numeric priority estimate.
  - Returns `-1.0` when insufficient data is available.

Notes:
- Confirmation-based estimator modeled after the C++ daemon `CBlockPolicyEstimator`
  (decaying bucket stats fed by mempool accepts + connected blocks).
- Estimates are only updated when the node is near-tip synced; during initial sync they may remain `-1.0`.
- Estimator state is persisted to `fee_estimates.dat` in `--data-dir`.
- Returns `-1.0` for `nblocks > 25` (matching C++ `fluxd`'s `MAX_BLOCK_CONFIRMS` limit).

### prioritisetransaction

Adds a fee/priority delta for an in-mempool transaction (or stores it for later if the tx is
not yet in the mempool). This affects *mining selection only*; it does not change the fee that
would actually be paid on-chain.

- Params:
  - `txid` (string)
  - `priority_delta` (numeric)
  - `fee_delta_sat` (numeric) - delta in zatoshis/satoshis (can be negative)
- Result: `true`
 
Notes:
- The deltas affect `getblocktemplate` selection: `fee_delta_sat` changes effective fee-rate ordering, while a
  positive `priority_delta` can keep an otherwise-free tx from being skipped in the fee-sorted phase.

### getconnectioncount

Returns the number of active peers.

### getnettotals

Returns:
- `totalbytesrecv`
- `totalbytessent`
- `timemillis`

### getnetworkinfo

Returns a summary of networking state including version, subversion, protocol
version, connection count, and network reachability.

### getpeerinfo

Returns per-peer details:
- `addr`, `subver`, `version`, `services`, `servicesnames`, `startingheight`
- `conntime`, `lastsend`, `lastrecv`
- `bytessent`, `bytesrecv`
- `inbound` (true for inbound connections)
- `kind` ("block", "header", or "relay")

### listbanned

Returns banned header peers (if any):
- `address`
- `banned_until`

### clearbanned

Clears the in-memory/persisted banlist.

- Result: `null`

### setban

Adds or removes a ban for a peer address.

- Params:
  - `ip|ip:port` (string)
  - `add|remove` (string)
  - `bantime` (optional integer; seconds unless `absolute=true`)
  - `absolute` (optional boolean; treat `bantime` as a unix timestamp)
- Notes:
  - If you pass an IP with no port, the network default P2P port is assumed.
  - `add` also requests an immediate disconnect if currently connected.

### addnode

Adds/removes a manual peer address, similar to the C++ daemon.

- Params: `<node> <add|remove|onetry>`
- Notes:
  - `<node>` accepts either a numeric IP (`ip` / `ip:port`) or a hostname (`host` / `host:port`).
  - Hostname resolution is best-effort and only used to seed the address book; the added-node list stores the raw `<node>` string (like the C++ daemon).
  - `add` updates an in-memory added-node list (used by `getaddednodeinfo`) and seeds the address manager.
  - `onetry` seeds the address manager but does not add to the persistent added-node list.
  - Error parity:
    - Adding a duplicate node returns `code=-23` (`RPC_CLIENT_NODE_ALREADY_ADDED` in C++).
    - Removing a node that was never added returns `code=-24` (`RPC_CLIENT_NODE_NOT_ADDED` in C++).

### getaddednodeinfo

Returns information about the current added-node list, matching the C++ daemon shape.

- Params: `[dns] [node]`
  - When `dns=false`, returns only the `addednode` list (C++ behavior).
  - When `dns=true` (default), includes:
    - top-level `connected` boolean
    - `addresses[]` with per-resolved-address `connected` values (`"inbound"`, `"outbound"`, or `"false"`)
  - If `node` is provided but is not in the added-node list, returns `code=-24` (`RPC_CLIENT_NODE_NOT_ADDED` in C++).

### disconnectnode

Requests disconnect of an active peer connection.

- Params: `<node>`
- Result: `null`
- If the peer is not currently connected, returns `code=-29` (`RPC_CLIENT_NODE_NOT_CONNECTED` in C++).

### Managed FluxNodes

Use `listmanagedfluxnodes` for discovered collateral and `getmanagedfluxnodesetupinfo <name|txid:vout> [reveal]` to inspect the key source and optional `key_advice`. Leave `reveal` off for metadata only.

`setupmanagedfluxnode [txid, vout, name, ip?, key_option?]` keeps a saved key when the fifth argument is omitted. A first SSP setup requires an explicit choice. Use `null` for a missing IP when specifying a key. If the node has yet to see the collateral and no custom key is saved, `key_source` is `unconfigured`. Check `getmanagedfluxnodesetupinfo` after sync before configuring the host.

| Key option | CLI option for `fluxd-rust nodes setup` | Effect |
|---|---|---|
| `{"source":"generate"}` | `--generate-key` | Save a new independent operator key as a custom key. Back up the complete wallet bundle. |
| `{"source":"ssp-bip48"}` | `--use-ssp-key` | Use the compatible identity for SSP collateral. Treat the VPS as a wallet device. |
| Network WIF string | Prefer the masked field in TUI Setup | Import an existing operator key. Avoid command-line secrets. |
| `null` | `--clear-key` | Remove the saved custom key and return to the wallet-derived identity. |

The first two options refuse to overwrite a saved custom key. Blank strings are rejected. To clear a key intentionally, use `null` or `--clear-key`. A setup response never contains the private key. Encrypt the wallet before saving a custom key. Changing an operator key requires [coordinating the VPS update](UPGRADING.md#from-050).

`startmanagedfluxnode [name_or_txid_vout, delegates?]` and `startallmanagedfluxnodes [delegates?]` use the same delegate rules when the network supports delegate updates.

| Delegates argument | CLI option | Effect on each started node |
|---|---|---|
| Omitted or `null` | Default or `--delegates all` | Use all saved delegates if any. Otherwise preserve the current on-chain list. |
| Nonempty array | `--delegates Alice,Bob` | Replace the current list with the selected keys. |
| `[]` | `--delegates none` | Revoke every delegate. |

Both commands accept a saved delegate by name or public key. Only a single start can also use an unsaved compressed public key. An empty name is invalid. The TUI also lets you keep all current on-chain assignments by unchecking every box, even with saved local keys.

### Fusion claims

`fusioncheckpa [address?]` checks one address or the discovered collateral addresses. It returns `fusion_api`, `custom_endpoint` and `signing_notice`. Use the integer `total_claim_zat`, `total_fee_zat` and `total_reward_zat` amounts for decisions. Each quote also reports `total_mining_fees_zat` and `total_swap_fees_zat`. Components round independently. Numeric and decimal string amounts round to the nearest zatoshi, with halves rounded up. The corresponding FLUX numbers are for display.

`fusionclaimpa [address, expected_api?]` signs a server message for a wallet-owned address. Use a dedicated address separate from your FluxOS login. For paired SSP claims, the wallet signs with its local key and includes the FluxID. A custom server requires the exact trusted base URL as the second argument. Verify it independently before signing. Trailing slashes are ignored. An unexpected URL stops the request before signing.

Preview with `fluxd-rust fusion claim <address>`. Review the server, address, fee and reward. Add `--yes` to sign and `--expect-api URL` to approve a trusted custom server. Omitting the address targets all eligible collateral addresses. `fusionclaimhistory` queries prior claims. Its `amount_zat` field is null for missing or unreadable amounts.

### createfluxnodekey / createzelnodekey

Generates a new fluxnode private key (WIF), matching the C++ daemon.

- Params: none
- Result: WIF-encoded secp256k1 private key string (uncompressed)
- Notes:
  - Use this value as the `privkey` field in `fluxnode.conf`.

### createdelegatekeypair

Generates a delegate keypair (private key + compressed/uncompressed pubkeys), matching the C++ daemon.

- Params: none
- Result: object:
  - `private_key` - WIF-encoded secp256k1 private key string (compressed)
  - `public_key_compressed` - hex-encoded compressed pubkey (33 bytes)
  - `public_key_uncompressed` - hex-encoded uncompressed pubkey (65 bytes)

### createp2shstarttx

Creates an unsigned deterministic fluxnode START transaction for P2SH collateral, matching the C++ daemon shape.

- Params:
  - `redeemscript_hex` (string) - multisig redeem script (hex)
  - `vpspubkey_hex` (string) - fluxnode operator pubkey (hex, compressed or uncompressed)
  - `txid` (string) - collateral transaction id
  - `index` (number) - collateral vout index
  - `delegates` (optional array of strings) - compressed delegate pubkeys (hex, up to 4; duplicates rejected)
- Notes:
  - Validates that the redeem script hash matches the referenced collateral output script hash.
  - Does not sign or broadcast; use `signp2shstarttx` then `sendp2shstarttx`.
- Result: hex string of the raw transaction.

### signp2shstarttx

Signs a P2SH deterministic fluxnode START transaction, matching the C++ daemon behavior.

- Params:
  - `rawtransactionhex` (string)
  - `privatekey_wif` (optional string; if omitted, the wallet must contain one of the multisig keys and be unlocked)
- Notes:
  - Sets `sigTime` to the current time, signs the tx hash (excluding signatures), and verifies the signature against the redeem script pubkeys.
- Result: hex string of the signed transaction.

### sendp2shstarttx

Broadcasts a signed multisig fluxnode START transaction.

- Params: `rawtransactionhex` (string)
- Notes: wrapper around `sendrawtransaction` for parity.
- Result: txid string.

### listfluxnodeconf / listzelnodeconf

Returns `fluxnode.conf` entries in a JSON array, augmented with best-effort on-chain fluxnode index data.

- Params: optional `filter` string (case-insensitive substring match on alias/address/txhash/status)
- Notes:
  - Fields follow the C++ daemon shape (`alias`, `status`, `privateKey`, `address`, etc.).

### getfluxnodeoutputs / getzelnodeoutputs

Returns candidate fluxnode collateral outputs.

- Params: none
- Notes:
  - This method currently reads `fluxnode.conf` and returns entries whose collateral outpoint is present in the current UTXO set and matches a valid tier amount.

### startdeterministicfluxnode / startdeterministiczelnode

Attempts to create, sign, and broadcast a deterministic fluxnode START transaction.

- Params:
  - `alias` (string)
  - `lockwallet` (boolean; locks the wallet before returning when the wallet is encrypted)
  - `collateral_privkey_wif` (optional string; WIF private key controlling the collateral UTXO; if omitted, the wallet is used)
  - `redeem_script_hex` (optional string; required for P2SH collateral; multisig redeem script hex)
- Notes:
  - Collateral key selection order:
    1) `collateral_privkey_wif` param (if provided)
    2) `fluxnode.conf` optional extra column `collateral_privkey_wif` (if present)
    3) wallet key controlling the collateral UTXO (requires an unlocked encrypted wallet)
  - For P2SH collateral, the redeem script is required; it can be provided as `redeem_script_hex`, specified in `fluxnode.conf`, or loaded from wallet-known redeem scripts.
  - P2PKH collateral: pubkey compression is inferred by matching the collateral output script hash.
  - P2SH collateral: the redeem script must hash to the collateral output script hash, and the provided key must correspond to a pubkey in the redeem script.
- Result:
  - Object with `overall` and `detail` (array).
  - Each `detail` entry includes `alias`, `outpoint`, `result`, `transaction_built`, `transaction_signed`, `transaction_commited`, and `errorMessage`.
  - Entries may include `reason`/`error` on failure, and `txid` on success.

### startfluxnode / startzelnode

Starts fluxnodes from `fluxnode.conf`.

- Params: `set` (string) `lockwallet` (boolean) `[alias]` (string)
  - `set` must be `"all"` or `"alias"`. When `"alias"`, the 3rd param is required.
  - `lockwallet` locks the wallet before returning when the wallet is encrypted.
- Notes:
  - Collateral key resolution follows the same order as `startdeterministicfluxnode`; `fluxnode.conf` can include optional extra columns for wallet-less starts.
- Result:
  - Object with `overall` and `detail` (array).
  - Each `detail` entry includes `alias`, `outpoint`, `result`, `transaction_built`, `transaction_signed`, `transaction_commited`, and `errorMessage`.
  - Entries may include `reason` for pre-check failures, and `txid` when broadcast succeeds.

### startfluxnodewithdelegates

Builds and broadcasts a deterministic fluxnode START transaction for a `fluxnode.conf` alias with a delegates UPDATE payload.

- Params:
  - `alias` (string)
  - `delegates` (array of strings) - compressed delegate pubkeys (hex, up to 4; duplicates rejected)
  - `lockwallet` (boolean)
- Notes:
  - Requires PoN activation (delegates feature bit is post-PoN).
  - P2PKH/P2SH collateral resolution follows `startdeterministicfluxnode`.
- Result: object:
  - `result` - `"success"` or `"failed"`
  - `txid` (string; on success)
  - `delegates_count` (number; on success)
  - `delegates` (array; on success)
  - `error` (string; on failure)

### startfluxnodeasdelegate

Builds and broadcasts a delegate-signed deterministic fluxnode START transaction for P2PKH collateral.

- Params:
  - `txid` (string)
  - `outputindex` (number)
  - `delegatekey_wif` (string; compressed WIF)
  - `vpspubkey_hex` (string; hex pubkey)
- Notes:
  - Requires delegates to have been set on-chain for this collateral outpoint via a prior delegates UPDATE.
- Result: object:
  - `result` - `"success"` or `"failed"`
  - `txid` (string; on success)
  - `delegate` (string; on success; delegate P2PKH address)
  - `error` (string; on failure)

### startp2shasdelegate

Builds and broadcasts a delegate-signed deterministic fluxnode START transaction for P2SH collateral.

- Params:
  - `redeemscript_hex` (string)
  - `txid` (string)
  - `outputindex` (number)
  - `delegatekey_wif` (string; compressed WIF)
  - `vpspubkey_hex` (string; hex pubkey)
- Notes:
  - Validates the redeemscript hash against the referenced collateral output.
  - Requires delegates to have been set on-chain for this collateral outpoint via a prior delegates UPDATE.
- Result: object:
  - `result` - `"success"` or `"failed"`
  - `txid` (string; on success)
  - `delegate` (string; on success; delegate P2PKH address)
  - `p2sh` (string; on success; collateral P2SH address)
  - `error` (string; on failure)

### getfluxnodecount / getzelnodecount

Returns counts of confirmed fluxnodes by tier (Cumulus/Nimbus/Stratus) using the same keys as C++:

- `total`, `stable`
- `basic-enabled`, `super-enabled`, `bamf-enabled`
- `cumulus-enabled`, `nimbus-enabled`, `stratus-enabled` (aliases)
- `ipv4`, `ipv6`, `onion` (derived from stored fluxnode confirm IPs)

### listfluxnodes / listzelnodes / viewdeterministicfluxnodelist / viewdeterministiczelnodelist

Returns a list of confirmed FluxNodes. Rust displays `collateral` as
`txid:vout` and returns `outidx` as a number. C++ v9.1.0 displays
`COutPoint(txid, vout)` and returns the index as a decimal string.

- `collateral`, `txhash`, `outidx`
- `ip`, `network`
- `added_height`, `confirmed_height`, `last_confirmed_height`, `last_paid_height`
- `tier`, `payment_address`, `pubkey`, `rank`
- optional `amount` (string, C++ `FormatMoney`)

Note: `activesince` and `lastpaid` follow C++ behavior: either a string unix timestamp, or `0`.

### fluxnodecurrentwinner / zelnodecurrentwinner

Returns the deterministic next payee for each tier. As in the confirmed list,
`collateral` identifies the same transaction and output in the two display
formats. The shadow comparison checks both parts of the outpoint for each tier.

Note: keys like `"CUMULUS Winner"` are only present when a payee exists.

### getstartlist

Returns unconfirmed fluxnode start entries that have not yet expired.

Fields:
- `collateral` (`txid:vout`)
- `added_height`
- `payment_address`
- `expires_in` (blocks remaining before it expires)
- `amount` (string, collateral amount, FLUX)

### getdoslist

Returns unconfirmed fluxnode start entries that have expired, but are still in the DoS cooldown.

Fields:
- `collateral` (`txid:vout`)
- `added_height`
- `payment_address`
- `eligible_in` (blocks remaining until it can be started again)
- `amount` (string, collateral amount, FLUX)

### getfluxnodestatus / getzelnodestatus

Parity implementation.

- Params:
  - no params: attempts to read the first entry in `fluxnode.conf` under `--data-dir`
  - one param: either an alias from `fluxnode.conf` or an explicit `txid:vout`
- Result:
  - object with collateral fields, tier, payment address, and time/height metadata
  - `ip` / `network` are populated from stored confirm IPs (with a config fallback)

`fluxnode.conf` parsing uses the standard C++ layout: `<alias> <ip:port> <privkey> <txid> <vout>`.

For wallet-less start RPCs, `fluxd-rust` also supports optional extra columns:
`<collateral_privkey_wif> [redeem_script_hex]`.

### getbenchmarks

- Fluxnode-only benchmark query.
- If `fluxbenchd` is online, proxies to `fluxbench-cli getbenchmarks`.

- Params: none
- Result:
  - string (`"Benchmark not running"`) when `fluxbenchd` is offline/unavailable
  - string containing the `fluxbench-cli` output when online (JSON-encoded string)

### getbenchstatus

- Fluxnode-only benchmark status.
- If `fluxbenchd` is online, proxies to `fluxbench-cli getstatus`.

- Params: none
- Result:
  - string (`"Benchmark not running"`) when `fluxbenchd` is offline/unavailable
  - string containing the `fluxbench-cli` output when online (JSON-encoded string)

### startbenchmark / startfluxbenchd / startzelbenchd

Fluxnode-only benchmark daemon control.

- Params: none
- Result:
  - string (`"Already running"`) when `fluxbenchd` is already online
  - string (`"Starting process"`) when the daemon is spawned successfully
  - error when the benchmark daemon binary cannot be found

### stopbenchmark / stopfluxbenchd / stopzelbenchd

Fluxnode-only benchmark daemon control.

- Params: none
- Result:
  - string (`"Not running"`) when `fluxbenchd` is offline/unavailable
  - string (`"Stopping process"`) when `fluxbenchd` is online (best-effort `fluxbench-cli stop`)

### zcbenchmark

Zcash benchmark RPC (supports `sleep`; other benchmark types return an error).

- Params:
  - `benchmarktype` (string)
  - `samplecount` (numeric)
- Result:
  - array of objects for `benchmarktype="sleep"` (each entry has `runningtime`)
  - error for other benchmark types (e.g. `"Invalid benchmarktype"`)
