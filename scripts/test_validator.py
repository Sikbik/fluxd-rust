"""Exercise the validator-only binary with a fresh regtest data directory."""

import json
import os
from pathlib import Path
import re
import subprocess
import time
import unittest

from test_daemon import REGTEST_GENESIS, RegtestCase


def validator_bin():
    return Path(os.environ["FLUXD_VALIDATOR_BIN"]).resolve(strict=True)


def assert_no_services(case, data):
    for name in ("wallet.dat", "rpc.cookie", ".cookie", "rpc.regtest.cookie", "rpc.info",
                 "dashboard.token", "dashboard.addr", "ssp*.json", "*vault*.json"):
        case.assertFalse(list(data.rglob(name)), name)


def sync_validator(case, height, tip, txouts, peer=None, total_zat=0):
    data = case.root / "validator"
    log = case.root / "validator.log"
    common = ["--regtest", "--headless", "--no-p2p-listen", "--no-v2transport",
              "--tx-peers", "0", "--data-dir", data]
    sync = ["--status-interval", "1"]
    if peer:
        common.extend(["--regtest-pon", "--verify-all-scripts"])
        sync.extend(["--addnode", peer, "--header-peer", peer])
    pattern = re.compile(rb"Status: headers \d+ blocks " + str(height).encode() + rb" ")
    with log.open("wb") as output:
        process = subprocess.Popen([validator_bin(), *common, *sync], env=case.env,
                                   stdin=subprocess.DEVNULL, stdout=output, stderr=output)
        try:
            deadline = time.monotonic() + 90
            while not pattern.search(log.read_bytes()):
                if process.poll() is not None or time.monotonic() > deadline:
                    case.fail(f"validator did not reach {height}: {log.read_bytes()[-1800:]!r}")
                time.sleep(0.1)
            assert_no_services(case, data)
            process.terminate()
            case.assertEqual(process.wait(timeout=30), 0)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=10)

    def offline(*args):
        result = subprocess.run([validator_bin(), *args, *common], env=case.env,
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=45)
        case.assertEqual(result.returncode, 0, result.stderr[-1000:])
        return json.loads(result.stdout)

    info = offline("--db-integrity")
    case.assertTrue(info["verifychain"]["ok"])
    case.assertEqual(info["chain"]["best_block_height"], height)
    case.assertEqual(info["chain"]["best_block_hash"], tip)
    case.assertEqual(info["supply"]["txouts"], txouts)
    case.assertEqual(info["supply"]["transparent_zat"], total_zat)
    # The non-standard PoN regtest history is deliberately ineligible for snapshots.
    if not peer:
        summary = offline("snapshot", "export", case.root / "chain.snapshot")
        case.assertEqual(summary["height"], height)
        case.assertEqual(summary["block_hash"], tip)
        case.assertEqual(summary["utxo_records"], txouts)
    assert_no_services(case, data)


class ValidatorTests(RegtestCase):
    def test_genesis_and_offline_tools(self):
        sync_validator(self, 0, REGTEST_GENESIS, 0)

    def test_disabled_services_are_rejected_before_startup(self):
        data = self.root / "unused"
        conf = self.root / "operator.conf"
        conf.write_text("rpcuser=test\nrpcpassword=dummy-value\n")
        for args in (["--tui"], ["--rpc-addr", "127.0.0.1:0"], ["--fetch-params"],
                     ["--dashboard-addr=127.0.0.1:0"], ["--electrum-addr=127.0.0.1:0"],
                     ["--esplora"], ["--watch-webhook", "http://127.0.0.1/"],
                     ["snapshot", "serve"], ["--conf", conf], ["--rpc-pass=dummy-value"],
                     ["wallet", "help"]):
            with self.subTest(option=args[0]):
                result = subprocess.run([validator_bin(), *args, "--regtest",
                                         "--no-p2p-listen", "--data-dir", data],
                                        env=self.env, stdin=subprocess.DEVNULL,
                                        capture_output=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"operator feature", result.stdout + result.stderr)
                self.assertNotIn(b"dummy-value", result.stdout + result.stderr)
                self.assertFalse(data.exists())


if __name__ == "__main__":
    unittest.main()
