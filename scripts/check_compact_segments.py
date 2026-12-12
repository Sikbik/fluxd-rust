"""Recompute compact-header commitments from complete, sequential mainnet flatfiles.

Run on an isolated, unpruned copy of public dataNNNNN.dat files. A missing block,
side branch, bad height, or checkpoint mismatch aborts without updating source.
The daemon separately validates the actual Equihash solutions on block receipt.
"""
import argparse
from hashlib import sha256
from pathlib import Path
import re
from struct import unpack_from

ROOT = Path(__file__).resolve().parents[1]
TABLE = ROOT / "crates/chainstate/src/state/mainnet_segments.txt"
DOMAIN = b"FluxCompactHeaders/v1\0"


def header(raw):
    if len(raw) < 141:
        raise ValueError("truncated block")
    if unpack_from("<i", raw)[0] >= 100:
        end = 144  # PoN hash excludes the variable block signature
    else:
        size = raw[140]
        if size < 253:
            end = 141 + size
        elif size == 253:
            size = unpack_from("<H", raw, 141)[0]
            if size < 253:
                raise ValueError("noncanonical solution size")
            end = 143 + size
        else:
            raise ValueError("unexpected solution size")
    if end >= len(raw):
        raise ValueError("incomplete block")
    return raw[:end]


def derive(folder):
    source = (ROOT / "crates/consensus/src/params.rs").read_text()
    body = source.split("fn mainnet_checkpoints()", 1)[1].split("\n}", 1)[0]
    checkpoints = {int(h): bytes.fromhex(d)[::-1]
                   for h, d in re.findall(r'(\d+),\s*"([0-9a-f]{64})",', body)}
    if not checkpoints or 0 not in checkpoints:
        raise ValueError("missing checkpoint table")
    prev = bytes(32)
    height = file_number = 0
    rows = []
    digest = sha256(DOMAIN)
    while True:
        with (folder / f"data{file_number:05d}.dat").open("rb") as blocks:
            while size := blocks.read(4):
                n = unpack_from("<I", size)[0]
                if n > 2_000_000:
                    raise ValueError("invalid block length")
                raw = blocks.read(n)
                if len(raw) != n:
                    raise ValueError("short flatfile record")
                head = header(raw)
                if head[4:36] != prev:
                    raise ValueError(f"noncontiguous archive at {height}")
                block_hash = sha256(sha256(head).digest()).digest()
                if height:
                    digest.update(block_hash)
                    digest.update(head[100:108])  # time and bits, wire order
                if height in checkpoints:
                    if checkpoints[height] != block_hash:
                        raise ValueError(f"checkpoint mismatch at {height}")
                    if height:
                        rows.append(f"{height} {digest.hexdigest()}\n")
                    if unpack_from("<i", head)[0] >= 100:
                        return "".join(rows)
                    digest = sha256(DOMAIN)
                prev = block_hash
                height += 1
        file_number += 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--print", action="store_true", help="write verified digests to stdout")
    options = parser.parse_args()
    computed = derive(options.archive)
    if options.print:
        print(computed, end="")
    elif computed != TABLE.read_text():
        raise SystemExit("compact header commitments differ")
    else:
        print(f"Validated {len(computed.splitlines())} checkpoint intervals")
