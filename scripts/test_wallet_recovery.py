"""Check the offline restore command against an independently encoded regtest bundle."""

import hashlib
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import tempfile
import unittest

BINARY = Path(os.environ.get("FLUXD_BIN_DIR", "target/release")).resolve() / "fluxd-rust"


class WalletRecoveryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="flux-recovery-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dest = self.root / "restored"
        self.bundle = self.root / "bundle"
        self.bundle.mkdir(mode=0o700)
        # Wallet v1, regtest, one synthetic compressed transparent key.
        self.payloads = {
            "wallet.dat": struct.pack("<IBB", 1, 2, 1) + b"\x42" * 32 + b"\x01",
            "ssp_vault.json.bak.123.1": b"synthetic historical SSP backup",
            "pq_vault.json.bak.123": b"synthetic historical vault backup",
        }
        files = []
        for name, data in sorted(self.payloads.items()):
            (self.bundle / name).write_bytes(data)
            files.append(dict(name=name, bytes=len(data), sha256=hashlib.sha256(data).hexdigest()))
        manifest = json.dumps(dict(version=1, network="regtest", files=files)).encode()
        (self.bundle / "manifest.json").write_bytes(manifest)
        (self.bundle / "COMPLETE").write_text(hashlib.sha256(manifest).hexdigest() + "\n")

    def restore(self):
        return subprocess.run(
            [BINARY, "wallet", "--network", "regtest", "--data-dir", self.dest,
             "--json", "restore-bundle", self.bundle],
            cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
            env=dict(os.environ, HOME=str(self.root), XDG_CONFIG_HOME=str(self.root)),
        )

    def test_offline_restore(self):
        result = self.restore()
        self.assertEqual(result.returncode, 0)
        self.assertEqual(json.loads(result.stdout),
                         {"version": 1, "network": "regtest", "restored": True})
        self.assertEqual(stat.S_IMODE(self.dest.stat().st_mode), 0o700)
        self.assertEqual(set(os.listdir(self.dest)), set(self.payloads))
        self.assertNotEqual(self.restore().returncode, 0)
        for name, expected in self.payloads.items():
            path = self.dest / name
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            self.assertTrue(path.read_bytes() == expected)

    def test_damaged_bundle(self):
        (self.bundle / "ssp_vault.json.bak.123.1").write_bytes(b"synthetic damaged backup")
        result = self.restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.dest.exists())
        self.assertFalse(b"synthetic" in result.stdout + result.stderr)
        self.assertEqual(os.listdir(self.root), ["bundle"])


if __name__ == "__main__":
    unittest.main()
