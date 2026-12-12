#!/usr/bin/env python3
"""Independently calculate FLUXD-UTXO-COMMIT-V1 from a stopped C++ Flux database."""

import argparse
from decimal import Decimal
import hashlib
import io
import json
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

from shadow_sync_compare import total_amount_zat


def take(source, size):
    data = source.read(size)
    if len(data) != size:
        raise ValueError("truncated coin record")
    return data


def varint(source):
    """Flux's subtract-one base-128 integer, distinct from CompactSize."""
    value = 0
    while True:
        byte = take(source, 1)[0]
        value = (value << 7) | (byte & 127)
        if value >= 1 << 64:
            raise ValueError("VARINT overflow")
        if byte < 128:
            return value
        value += 1


def amount(code):
    if not code:
        return 0
    digits, exponent = divmod(code - 1, 10)
    if exponent < 9:
        high, low = divmod(digits, 9)
        digits = high * 10 + low
    return (digits + 1) * 10**exponent


def script(source):
    code = varint(source)
    if code == 0:
        return b"\x76\xa9\x14" + take(source, 20) + b"\x88\xac"
    if code == 1:
        return b"\xa9\x14" + take(source, 20) + b"\x87"
    if code in (2, 3):
        return bytes([33, code]) + take(source, 32) + b"\xac"
    if code in (4, 5):
        x = int.from_bytes(take(source, 32), "big")
        prime = 2**256 - 2**32 - 977
        rhs = (x**3 + 7) % prime
        y = pow(rhs, (prime + 1) // 4, prime)
        if x >= prime or y * y % prime != rhs:
            raise ValueError("invalid uncompressed public key")
        if (y ^ code) & 1:
            y = prime - y
        return b"\x41\x04" + x.to_bytes(32, "big") + y.to_bytes(32, "big") + b"\xac"
    if code - 6 > 16 << 20:
        raise ValueError("script exceeds coin record limit")
    return take(source, code - 6)


def compact(size):
    if size < 253:
        return bytes([size])
    if size <= 65535:
        return b"\xfd" + struct.pack("<H", size)
    return b"\xfe" + struct.pack("<I", size)


def decode_coins(raw):
    """Decode one v9.1.0 CCoins row, retaining at most a single transaction."""
    reader = io.BytesIO(raw)
    varint(reader)  # transaction version is deliberately outside V1
    code = varint(reader)
    indices = [i for i in range(2) if code & (2 << i)]
    nonempty = (code >> 3) + int(not indices)
    start = 2
    while nonempty:
        mask = take(reader, 1)[0]
        if mask:
            indices.extend(start + j for j in range(8) if mask & (1 << j))
            nonempty -= 1
        start += 8
    outputs = [(struct.pack("<I", i), amount(varint(reader)), script(reader)) for i in indices]
    created = varint(reader)
    if reader.read(1):
        raise ValueError("trailing bytes in CCoins")
    # The database orders complete 36-byte keys lexicographically. The
    # numerical index 256 therefore comes before 1 for a shared txid.
    return created, code & 1, sorted(outputs)


def calculate(stream, rpc):
    tip = take(stream, 32)
    height = rpc["height"]
    if type(height) is not int or not 0 <= height < 2**31 or tip[::-1].hex() != rpc["bestblock"]:
        raise ValueError("LevelDB tip differs from gettxoutsetinfo or invalid height")
    digest = hashlib.sha256(b"FLUXD-UTXO-COMMIT-V1" + struct.pack("<i", height) + tip)
    transactions = count = total = 0
    previous = b""
    while txid := stream.read(32):
        if len(txid) != 32 or txid <= previous:
            raise ValueError("invalid or unordered txid")
        previous = txid
        size, = struct.unpack("<I", take(stream, 4))
        if not 0 < size <= 16 << 20:
            raise ValueError("invalid coin row length")
        created, coinbase, outputs = decode_coins(take(stream, size))
        if created > height:
            raise ValueError("coin created after snapshot height")
        suffix = struct.pack("<IB", created, coinbase)
        for index, value, pubkey in outputs:
            digest.update(txid + index + struct.pack("<q", value) + compact(len(pubkey)) + pubkey + suffix)
            total += value
            count += 1
        transactions += 1
    digest.update(struct.pack("<Q", count))
    if (transactions, count, total) != (rpc["transactions"], rpc["txouts"], total_amount_zat(rpc)):
        raise ValueError("decoded C++ coin totals differ from gettxoutsetinfo")
    return dict(height=height, bestblock=tip[::-1].hex(), transactions=transactions, txouts=count,
                total_amount_zat=total, utxo_commitment_v1=digest.hexdigest())


def copy_closed_database(source, dest):
    import fcntl
    # Hold LevelDB's POSIX record lock only while copying. Never open the
    # original database through LevelDB or follow links to files outside it.
    if source.is_symlink() or (source / "LOCK").is_symlink():
        raise ValueError("expected a local chainstate directory")
    with (source / "LOCK").open("r+b") as lock:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        dest.mkdir(mode=0o700)
        for entry in source.iterdir():
            if entry.name == "CURRENT" or entry.name.startswith("MANIFEST-") or entry.suffix in {
                    ".ldb", ".log", ".sst"}:
                if entry.is_symlink() or not entry.is_file():
                    raise ValueError("unexpected chainstate directory entry")
                shutil.copyfile(entry, dest / entry.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reader", required=True, type=Path, help="compiled cpp_utxo_stream executable")
    parser.add_argument("--chainstate", required=True, type=Path, help="closed C++ chainstate directory")
    parser.add_argument("--cpp-info", required=True, type=Path, help="C++ gettxoutsetinfo JSON at this tip")
    parser.add_argument("--rust-info", type=Path, help="compare the Rust gettxoutsetinfo JSON at the same tip")
    args = parser.parse_args()
    rpc = json.loads(args.cpp_info.read_text(), parse_float=Decimal)
    with tempfile.TemporaryDirectory(prefix="flux-coins-") as work:
        copy_closed_database(args.chainstate, Path(work) / "chainstate-copy")
        with subprocess.Popen([args.reader.resolve(), "--read-temporary-copy"], cwd=work,
                              stdout=subprocess.PIPE) as proc:
            result = calculate(proc.stdout, rpc)
            if proc.wait() != 0:
                raise ValueError("C++ LevelDB reader failed before completing the snapshot")
    print(json.dumps(result, sort_keys=True))
    if args.rust_info:
        rust = json.loads(args.rust_info.read_text(), parse_float=Decimal)
        mismatch = [field for field, value in result.items() if rust.get(field) != value]
        if mismatch:
            raise SystemExit("Rust snapshot differs on " + ", ".join(mismatch))


if __name__ == "__main__":
    main()
