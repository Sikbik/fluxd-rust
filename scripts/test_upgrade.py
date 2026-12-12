"""Upgrade a disposable 0.4.0 database and its snapshots with two release builds."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import time
import unittest
from unittest.mock import patch

import test_daemon
from test_daemon import GENESIS_COINBASE, REGTEST_GENESIS, RegtestCase


@unittest.skipUnless(os.environ.get("FLUXD_OLD_BIN_DIR"), "set FLUXD_OLD_BIN_DIR to the 0.4.0 binaries")
class UpgradeTests(RegtestCase):
    def setUp(self):
        super().setUp()
        self.old = Path(os.environ["FLUXD_OLD_BIN_DIR"]).resolve(strict=True)
        self.assertEqual(subprocess.check_output(
            [self.old / "fluxd-rust", "--version"], env=self.env).strip(), b"fluxd-rust 0.4.0")

    def offline(self, name, *args):
        process = subprocess.run(self.command(name, *args), env=self.env, timeout=45,
                                 capture_output=True)
        self.assertEqual(process.returncode, 0, process.stderr[-1024:])
        return json.loads(process.stdout)

    def assert_genesis(self, name):
        self.assertEqual(self.cli(name, "getbestblockhash"), REGTEST_GENESIS.encode())
        coins = json.loads(self.cli(name, "gettxoutsetinfo"))
        self.assertEqual((coins["txouts"], coins["total_amount_zat"]), (0, 0))
        return coins["utxo_commitment_v1"]

    def test_explorer_rebuild(self):
        name = "old-explorer"
        options = ("--explorer", "--blockfilterindex")
        indexes = ("txindex", "addressindex", "spentindex", "timestampindex", "blockfilterindex")
        with patch.object(test_daemon, "BIN", self.old):
            proc = self.start(name, *options)
            self.assertEqual(self.cli(name, "getbestblockhash"), REGTEST_GENESIS.encode())
            legacy = json.loads(self.cli(name, "gettxoutsetinfo"))
            self.assertEqual(legacy["txouts"], 1)
            unused = self.cli(name, "getnewaddress").decode()
            self.stop(proc, name)
        responses = {}
        checks = {
            "txindex": ("getrawtransaction", GENESIS_COINBASE, "1"),
            "addressindex": ("getaddressbalance", unused),
            "spentindex": ("getspentinfo", GENESIS_COINBASE, "0"),
            "timestampindex": ("getblockhashes", "4294967295", "0"),
            "blockfilterindex": ("getblockfilter", REGTEST_GENESIS),
        }
        for stage in ("first", "rebuild", "restart"):
            with self.subTest(stage=stage):
                rebuild = [f"--reindex-{index}" for index in indexes] if stage == "rebuild" else []
                proc = self.start(name, *options, *rebuild)
                self.assert_genesis(name)
                result = json.loads(self.cli(name, "getindexinfo"))
                self.assertEqual(set(result), set(indexes))
                for index, entry in result.items():
                    expected = stage != "first"
                    self.assertEqual(entry["synced"], expected, index)
                    self.assertEqual(entry["best_block_height"], 0 if expected else -1, index)
                for index, args in checks.items():
                    if stage == "first":
                        with self.assertRaises(subprocess.CalledProcessError) as error:
                            self.cli(name, *args)
                        self.assertIn(f"{index} unavailable".encode(), error.exception.stderr)
                        continue
                    if index == "spentindex":
                        # The index is now available, but genesis has no spend.
                        with self.assertRaises(subprocess.CalledProcessError) as error:
                            self.cli(name, *args)
                        self.assertIn(b"Unable to get spent info", error.exception.stderr)
                        continue
                    record = json.loads(self.cli(name, *args))
                    if index == "txindex":
                        self.assertEqual(record["txid"], GENESIS_COINBASE)
                        self.assertEqual(record["blockhash"], REGTEST_GENESIS)
                    elif index == "addressindex":
                        self.assertEqual(record, {"balance": 0, "received": 0})
                    elif index == "timestampindex":
                        self.assertEqual(record, [REGTEST_GENESIS])
                    else:
                        self.assertEqual(len(bytes.fromhex(record["header"])), 32)
                        self.assertTrue(bytes.fromhex(record["filter"]))
                    if stage == "rebuild":
                        responses[index] = record
                    else:
                        self.assertEqual(record, responses[index])
                self.stop(proc, name)
                # Table placement changes on compaction, so do not use an
                # exact byte count as a proxy for the configured policy.
                info = self.offline(name, *options, "--db-info")["fjall"]
                for counter in ("pinned_filter_bytes", "pinned_index_bytes"):
                    self.assertIs(type(info[counter]), int)
                    self.assertGreaterEqual(info[counter], 0)

    def test_v3_upgrade_and_pinned_snapshot_import(self):
        snapshot = self.root / "legacy.snapshot"
        with patch.object(test_daemon, "BIN", self.old):
            proc = self.start("source")
            self.assertEqual(self.cli("source", "getbestblockhash"), REGTEST_GENESIS.encode())
            self.stop(proc, "source")
            self.offline("source", "snapshot", "export", snapshot)
            digest = hashlib.sha256(snapshot.read_bytes()).hexdigest()
            legacy = self.offline("inflight", "snapshot", "import", snapshot,
                                  "--expected-checksum", digest, "--background-verify")
        v3 = legacy["state_commitment"]
        pin = f"0:{REGTEST_GENESIS}:{digest}:{v3}"
        current = self.offline("new", "snapshot", "import", snapshot,
                               "--assumeutxo-checkpoint", pin, "--background-verify")
        self.assertNotEqual(v3, current["state_commitment"])
        commitments = []
        for name in ("inflight", "new"):
            proc = self.start(name)
            commitments.append(self.assert_genesis(name))
            deadline = time.monotonic() + 30
            while True:
                states = json.loads(self.cli(name, "getchainstates"))["chainstates"]
                if states[0].get("status") == "verified":
                    break
                if time.monotonic() >= deadline or states[0].get("mismatch_reason"):
                    self.fail(f"{name} background verification incomplete: {states}")
                time.sleep(0.2)
            self.assertTrue(states[0]["validated"])
            self.stop(proc, name)
        self.assertEqual(commitments[0], commitments[1])


if __name__ == "__main__":
    unittest.main()
