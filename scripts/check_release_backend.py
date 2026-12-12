"""Check the active dependency build report from cargo build --message-format=json-render-diagnostics."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tomllib


def check(messages):
    release = subprocess.check_output([os.environ.get("RUSTC", "rustc"), "--version"],
                                      text=True).split()[1]
    with (Path(__file__).resolve().parents[1] / "rust-toolchain.toml").open("rb") as config:
        pinned = tomllib.load(config)["toolchain"]["channel"]
    if "-" in release or release != pinned:
        raise SystemExit(f"Release packaging requires stable Rust {pinned}, found {release}")
    selected = []
    for line in messages:
        message = json.loads(line)
        if message["reason"] != "build-script-executed":
            continue
        package = message["package_id"].rsplit("#", 1)[-1]
        if package.startswith("curve25519-dalek@"):
            selected.append((package, [cfg for cfg in message["cfgs"]
                                       if cfg.startswith("curve25519_dalek_backend=")]))
    if not selected or any(flags != ['curve25519_dalek_backend="serial"'] for _, flags in selected):
        raise SystemExit(f"Expected a serial curve25519-dalek build, found {selected!r}")
    print(f"Verified stable Rust {release} and the serial backend for {selected[0][0]}")


if __name__ == "__main__":
    check(sys.stdin)
