#!/usr/bin/env python3
"""Shadow-sync differential parity verifier between fluxd-rust and C++ fluxd v9.1.0.

Compares consensus and FluxNode state over JSON-RPC at a shared block height:
  - Block hash & tip parity (getblockhash, getblockchaininfo)
  - Shielded valuePools (Sprout / Sapling) via getblockchaininfo
  - FluxNode counts (getfluxnodecount)
  - Confirmed FluxNode set, tiers, payment heights, and ranks (viewdeterministicfluxnodelist)
  - Next FluxNode payment winners per tier (fluxnodecurrentwinner)
  - Pending start list and DoS protection list (getstartlist, getdoslist)
  - Optional sampled delegate state (listfluxnodedelegates)
  - Optional UTXO totals, legacy hash and shared V1 commitment (gettxoutsetinfo)

One-shot exit codes are 0 for agreement, 1 for divergence and 2 for an incomplete comparison.
Watch mode exits with code 2 after three consecutive incomplete comparisons by default.
"""

from __future__ import annotations

import argparse
import base64
import json
import re
import sys
import time
import urllib.error
import urllib.request
from decimal import Decimal, DecimalException, Inexact, localcontext
from typing import Any

UTXO_FIELDS = ("txouts", "hash_serialized")
COMMITMENT_FIELD = "utxo_commitment_v1"


def checked_zat(value: Any) -> int:
    if type(value) is not int or not 0 <= value < 2**63:
        raise ValueError("invalid zatoshi amount")
    return value


def total_amount_zat(utxo: dict[str, Any]) -> int:
    # Rust's display amount can be rounded by the JSON serializer. Prefer
    # the exact integer even when both peers also return a display amount.
    if "total_amount_zat" in utxo:
        return checked_zat(utxo["total_amount_zat"])
    amount = utxo.get("total_amount")
    if type(amount) not in (Decimal, int):
        raise ValueError("missing or invalid total_amount")
    try:
        # Trap rounding during *both* scaling and integer conversion. This
        # accepts trailing zeroes and rejects even tiny sub-zatoshi tails.
        with localcontext() as ctx:
            ctx.traps[Inexact] = True
            scaled = Decimal(amount).scaleb(8).to_integral_exact()
            if not scaled.is_finite() or not 0 <= scaled < 2**63:
                raise ValueError("total_amount out of range")
            return int(scaled)
    except DecimalException as exc:
        raise ValueError("inexact total_amount") from exc


def valid_digest(value: Any) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(char in "0123456789abcdefABCDEF" for char in value)
    )


class RpcClient:
    def __init__(self, url: str, user: str, password: str, timeout: float = 30.0) -> None:
        self.url = url
        token = base64.b64encode(f"{user}:{password}".encode("utf-8")).decode("ascii")
        self.auth_header = f"Basic {token}"
        self.timeout = timeout
        self._id = 0

    def call(self, method: str, params: list[Any] | None = None) -> Any:
        self._id += 1
        payload = json.dumps(
            {
                "jsonrpc": "1.0",
                "id": self._id,
                "method": method,
                "params": params or [],
            }
        ).encode("utf-8")
        req = urllib.request.Request(
            self.url,
            data=payload,
            headers={
                "Content-Type": "application/json",
                "Authorization": self.auth_header,
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                data = json.loads(resp.read().decode("utf-8"), parse_float=Decimal)
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"RPC {method} HTTP {exc.code}: {body}") from exc
        if data.get("error") is not None:
            raise RuntimeError(f"RPC {method} error: {data['error']}")
        return data.get("result")


def normalize_fluxnode_list(entries: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Index confirmed FluxNodes by txhash:outidx with consensus-relevant fields."""
    out: dict[str, dict[str, Any]] = {}
    for entry in entries:
        txhash = str(entry.get("txhash", ""))
        outidx = int(entry.get("outidx", -1))
        key = f"{txhash}:{outidx}" if txhash else str(entry.get("collateral", ""))
        out[key] = {
            "tier": str(entry.get("tier", "")).upper(),
            "added_height": int(entry.get("added_height", 0)),
            "confirmed_height": int(entry.get("confirmed_height", 0)),
            "last_confirmed_height": int(entry.get("last_confirmed_height", 0)),
            "last_paid_height": int(entry.get("last_paid_height", 0)),
            "payment_address": str(entry.get("payment_address", "")),
            "rank": int(entry.get("rank", 0)),
        }
    return out


def normalize_outpoint(value: Any) -> str:
    """Compare the same collateral across C++ and Rust display formats."""
    if not isinstance(value, str):
        raise ValueError("missing FluxNode collateral")
    match = (re.fullmatch(r"COutPoint\(([0-9a-fA-F]{64}), *([0-9]{1,10})\)", value)
             or re.fullmatch(r"([0-9a-fA-F]{64}):([0-9]{1,10})", value))
    if not match or int(match[2]) > 0xFFFFFFFF:
        raise ValueError("invalid FluxNode collateral")
    return f"{match[1].lower()}:{int(match[2])}"


def normalize_outpoint_set(entries: list[dict[str, Any]]) -> set[str]:
    return {normalize_outpoint(entry["collateral"]) for entry in entries}


def normalize_winners(winners: dict[str, Any]) -> dict[str, str]:
    return {
        tier: normalize_outpoint(row["collateral"] if isinstance(row, dict) else row)
        for tier, row in winners.items()
    }


def diff_snapshots(
    cpp: dict[str, Any],
    rust: dict[str, Any],
) -> list[str]:
    """Compare two collected state snapshots and return human-readable divergences."""
    diffs: list[str] = []

    if cpp["tip_hash"] != rust["tip_hash"]:
        diffs.append(
            f"tip_hash mismatch at height {cpp['height']}: cpp={cpp['tip_hash']} rust={rust['tip_hash']}"
        )

    if cpp.get("value_pools") != rust.get("value_pools"):
        diffs.append(
            f"valuePools mismatch: cpp={cpp.get('value_pools')} rust={rust.get('value_pools')}"
        )

    for key in ("total", "stable", "cumulus-enabled", "nimbus-enabled", "stratus-enabled"):
        if cpp["fluxnode_count"].get(key) != rust["fluxnode_count"].get(key):
            diffs.append(
                f"getfluxnodecount[{key}] mismatch: cpp={cpp['fluxnode_count'].get(key)} "
                f"rust={rust['fluxnode_count'].get(key)}"
            )

    cpp_nodes = normalize_fluxnode_list(cpp["fluxnode_list"])
    rust_nodes = normalize_fluxnode_list(rust["fluxnode_list"])
    only_cpp = sorted(set(cpp_nodes) - set(rust_nodes))
    only_rust = sorted(set(rust_nodes) - set(cpp_nodes))
    if only_cpp:
        diffs.append(f"confirmed fluxnodes only in C++ ({len(only_cpp)}): {only_cpp[:5]}")
    if only_rust:
        diffs.append(f"confirmed fluxnodes only in Rust ({len(only_rust)}): {only_rust[:5]}")
    for col in sorted(set(cpp_nodes) & set(rust_nodes)):
        if cpp_nodes[col] != rust_nodes[col]:
            diffs.append(
                f"fluxnode {col} field mismatch: cpp={cpp_nodes[col]} rust={rust_nodes[col]}"
            )
            if len(diffs) >= 20:
                break

    cpp_winners = normalize_winners(cpp["winners"])
    rust_winners = normalize_winners(rust["winners"])
    if cpp_winners != rust_winners:
        diffs.append(f"fluxnodecurrentwinner mismatch: cpp={cpp_winners} rust={rust_winners}")

    cpp_starts = normalize_outpoint_set(cpp["start_list"])
    rust_starts = normalize_outpoint_set(rust["start_list"])
    if cpp_starts != rust_starts:
        diffs.append(
            f"getstartlist mismatch: only_cpp={len(cpp_starts - rust_starts)} "
            f"only_rust={len(rust_starts - cpp_starts)}"
        )

    cpp_dos = normalize_outpoint_set(cpp["dos_list"])
    rust_dos = normalize_outpoint_set(rust["dos_list"])
    if cpp_dos != rust_dos:
        diffs.append(
            f"getdoslist mismatch: only_cpp={len(cpp_dos - rust_dos)} "
            f"only_rust={len(rust_dos - cpp_dos)}"
        )

    if "utxo" in cpp and "utxo" in rust:
        cpp_zat = total_amount_zat(cpp["utxo"])
        rust_zat = total_amount_zat(rust["utxo"])
        if cpp_zat != rust_zat:
            diffs.append(f"gettxoutsetinfo[total_amount_zat] mismatch: cpp={cpp_zat} rust={rust_zat}")
        fields = UTXO_FIELDS
        if COMMITMENT_FIELD in cpp["utxo"] and COMMITMENT_FIELD in rust["utxo"]:
            fields += (COMMITMENT_FIELD,)
        for field in fields:
            if cpp["utxo"].get(field) != rust["utxo"].get(field):
                diffs.append(
                    f"gettxoutsetinfo[{field}] mismatch: cpp={cpp['utxo'].get(field)} "
                    f"rust={rust['utxo'].get(field)}"
                )

    if "delegates" in cpp and "delegates" in rust:
        for col, cpp_del in cpp["delegates"].items():
            rust_del = rust["delegates"].get(col)
            if cpp_del != rust_del:
                diffs.append(f"listfluxnodedelegates[{col}] mismatch: cpp={cpp_del} rust={rust_del}")

    return diffs


def extract_value_pools(blockchain_info: dict[str, Any]) -> dict[str, int]:
    pools: dict[str, int] = {}
    for entry in blockchain_info.get("valuePools", []):
        pool_id = entry.get("id")
        if pool_id in ("sprout", "sapling") and "chainValueZat" in entry:
            pools[pool_id] = checked_zat(entry["chainValueZat"])
    return pools


def collect_snapshot(
    client: RpcClient,
    check_utxo: bool,
    delegate_sample: list[tuple[str, str]],
) -> dict[str, Any]:
    info = client.call("getblockchaininfo")
    height = int(info["blocks"])
    tip_hash = str(info["bestblockhash"])
    snap: dict[str, Any] = {
        "height": height,
        "tip_hash": tip_hash,
        "value_pools": extract_value_pools(info),
        "fluxnode_count": client.call("getfluxnodecount"),
        "fluxnode_list": client.call("viewdeterministicfluxnodelist"),
        "winners": client.call("fluxnodecurrentwinner"),
        "start_list": client.call("getstartlist"),
        "dos_list": client.call("getdoslist"),
    }
    if check_utxo:
        snap["utxo"] = client.call("gettxoutsetinfo")
    if delegate_sample:
        snap["delegates"] = {
            f"{txh}:{idx}": client.call("listfluxnodedelegates", [txh, idx])
            for txh, idx in delegate_sample
        }
    return snap


def compare_once(
    cpp_rpc: RpcClient,
    rust_rpc: RpcClient,
    check_utxo: bool,
    delegate_samples: int,
    require_utxo_commitment: bool = False,
) -> tuple[bool | None, int]:
    check_utxo = check_utxo or require_utxo_commitment
    cpp_height = int(cpp_rpc.call("getblockcount"))
    rust_height = int(rust_rpc.call("getblockcount"))
    common = min(cpp_height, rust_height)

    # First verify shared block hash at the minimum height even if tips differ slightly.
    cpp_hash = str(cpp_rpc.call("getblockhash", [common]))
    rust_hash = str(rust_rpc.call("getblockhash", [common]))
    if cpp_hash != rust_hash:
        if (cpp_rpc.call("getblockhash", [common]) != cpp_hash
                or rust_rpc.call("getblockhash", [common]) != rust_hash):
            print("[RETRY] active chain changed during block hash comparison")
            return None, common
        print(
            f"[DIVERGENCE] height={common} blockhash mismatch: cpp={cpp_hash} rust={rust_hash}",
            file=sys.stderr,
        )
        return False, common

    if cpp_height != rust_height:
        print(
            f"[WAIT] tips not aligned yet (cpp={cpp_height}, rust={rust_height}); "
            f"common height {common} hash matches ({cpp_hash[:16]}...)"
        )
        return None, common

    sample_outpoints: list[tuple[str, str]] = []
    if delegate_samples > 0:
        nodes = cpp_rpc.call("viewdeterministicfluxnodelist")
        for node in nodes[:delegate_samples]:
            txh = str(node.get("txhash", ""))
            idx = str(node.get("outidx", ""))
            if len(txh) == 64 and idx.isdigit():
                sample_outpoints.append((txh, idx))

    cpp_snap = collect_snapshot(cpp_rpc, check_utxo, sample_outpoints)
    rust_snap = collect_snapshot(rust_rpc, check_utxo, sample_outpoints)

    # Fence both captures with a fresh tip read. A reorg can change the hash
    # without changing the height, and the UTXO scan has its own tip.
    expected = (common, cpp_hash)
    for client, snap in ((cpp_rpc, cpp_snap), (rust_rpc, rust_snap)):
        end = client.call("getblockchaininfo")
        if ((snap["height"], snap["tip_hash"]) != expected
                or (int(end["blocks"]), end["bestblockhash"]) != expected):
            print("[RETRY] tip changed during state comparison")
            return None, common
        if (not {"sprout", "sapling"}.issubset(snap["value_pools"])
                or snap["fluxnode_count"].get("total") is None):
            print("[RETRY] incomplete value pools or FluxNode count")
            return None, common
        if check_utxo:
            utxo = snap["utxo"]
            if (
                not isinstance(utxo, dict)
                or type(utxo.get("txouts")) is not int
                or utxo["txouts"] < 0
                or not valid_digest(utxo.get("hash_serialized"))
            ):
                print("[RETRY] incomplete UTXO statistics")
                return None, common
            try:
                utxo["total_amount_zat"] = total_amount_zat(utxo)
            except ValueError:
                print("[RETRY] missing or invalid UTXO amount")
                return None, common
            if (
                (require_utxo_commitment or COMMITMENT_FIELD in utxo)
                and not valid_digest(utxo.get(COMMITMENT_FIELD))
            ):
                print("[RETRY] missing or invalid V1 UTXO commitment")
                return None, common
            if (utxo.get("height"), utxo.get("bestblock")) != expected:
                print("[RETRY] UTXO statistics are not pinned to the comparison tip")
                return None, common

    diffs = diff_snapshots(cpp_snap, rust_snap)
    if diffs:
        print(f"[DIVERGENCE] height={cpp_snap['height']} ({len(diffs)} diffs):", file=sys.stderr)
        for line in diffs:
            print(f"  - {line}", file=sys.stderr)
        return False, cpp_snap["height"]

    utxo_scope = ""
    if check_utxo:
        full = all(COMMITMENT_FIELD in snap["utxo"] for snap in (cpp_snap, rust_snap))
        utxo_scope = " utxo=full-v1" if full else " utxo=legacy"
    print(
        f"[OK] height={cpp_snap['height']} hash={cpp_snap['tip_hash'][:16]}... "
        f"confirmed={len(cpp_snap['fluxnode_list'])} "
        f"starts={len(cpp_snap['start_list'])} dos={len(cpp_snap['dos_list'])} "
        f"pools={cpp_snap['value_pools']}{utxo_scope}"
    )
    return True, cpp_snap["height"]


def run_self_test() -> int:
    base = {
        "height": 2_050_000,
        "tip_hash": "a" * 64,
        "value_pools": {"sprout": 100, "sapling": 200},
        "fluxnode_count": {
            "total": 1,
            "stable": 1,
            "cumulus-enabled": 1,
            "nimbus-enabled": 0,
            "stratus-enabled": 0,
        },
        "fluxnode_list": [
            {
                "txhash": "b" * 64,
                "outidx": 0,
                "tier": "CUMULUS",
                "added_height": 2_000_000,
                "confirmed_height": 2_000_001,
                "last_confirmed_height": 2_049_900,
                "last_paid_height": 2_049_500,
                "payment_address": "t1abc",
                "rank": 1,
            }
        ],
        "winners": {"Cumulus Winner": {"collateral": f"COutPoint({'b'*64}, 0)"}},
        "start_list": [{"collateral": f"COutPoint({'c'*64}, 1)"}],
        "dos_list": [],
        "utxo": {"txouts": 10, "total_amount": 500, "hash_serialized": "d" * 64},
    }
    rust_same = json.loads(json.dumps(base))
    rust_same["winners"]["Cumulus Winner"]["collateral"] = f"{'b'*64}:0"
    rust_same["start_list"] = [{"collateral": f"{'c'*64}:1"}]
    assert diff_snapshots(base, rust_same) == [], "expected zero diffs for equivalent snapshots"

    rust_bad = json.loads(json.dumps(base))
    rust_bad["fluxnode_list"][0]["last_paid_height"] = 2_049_501
    rust_bad["utxo"]["txouts"] = 11
    diffs = diff_snapshots(base, rust_bad)
    assert len(diffs) == 2, f"expected 2 diffs, got {diffs}"
    print("shadow_sync_compare.py self-test passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cpp-url", default="http://127.0.0.1:16124")
    parser.add_argument("--cpp-user", default="flux")
    parser.add_argument("--cpp-pass", default="")
    parser.add_argument("--rust-url", default="http://127.0.0.1:26124")
    parser.add_argument("--rust-user", default="flux")
    parser.add_argument("--rust-pass", default="")
    parser.add_argument("--check-utxo", action="store_true", help="Also compare gettxoutsetinfo")
    parser.add_argument(
        "--require-utxo-commitment",
        action="store_true",
        help="Require both peers to return utxo_commitment_v1 (implies --check-utxo)",
    )
    parser.add_argument(
        "--delegate-samples",
        type=int,
        default=0,
        help="Number of confirmed collaterals to cross-check via listfluxnodedelegates",
    )
    parser.add_argument(
        "--watch",
        type=float,
        default=0.0,
        help="Repeat comparison every N seconds (0 = run once)",
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit self-test")
    parser.add_argument("--max-incomplete", type=int, default=3,
                        help="Stop watching after this many consecutive incomplete comparisons")
    args = parser.parse_args()
    if args.max_incomplete < 1:
        parser.error("--max-incomplete must be positive")

    if args.self_test:
        return run_self_test()

    cpp_rpc = RpcClient(args.cpp_url, args.cpp_user, args.cpp_pass)
    rust_rpc = RpcClient(args.rust_url, args.rust_user, args.rust_pass)

    incomplete = 0
    while True:
        try:
            ok, _ = compare_once(
                cpp_rpc, rust_rpc, args.check_utxo, args.delegate_samples, args.require_utxo_commitment
            )
        except (
            OSError, RuntimeError, ValueError, KeyError, TypeError, AttributeError, DecimalException
        ) as exc:
            # An unavailable or incomplete RPC response is not a consensus mismatch.
            # Avoid printing untrusted response bodies or credentials.
            print(f"[RETRY] RPC comparison failed ({type(exc).__name__})", file=sys.stderr)
            ok = None
        if ok is False:
            return 1
        if args.watch <= 0.0:
            return 0 if ok else 2
        incomplete = incomplete + 1 if ok is None else 0
        if incomplete >= args.max_incomplete:
            return 2
        time.sleep(args.watch)


if __name__ == "__main__":
    sys.exit(main())
