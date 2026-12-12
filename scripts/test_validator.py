"""Exercise the validator-only binary with a fresh regtest data directory."""

import json
import os
from pathlib import Path
import re
import socket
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


def assert_no_listener(case, process):
    # Restrict the check to descriptors held by the child we just started.
    proc = Path(f"/proc/{process.pid}")
    if not (proc / "net/tcp").is_file():
        return
    sockets = set()
    for fd in (proc / "fd").iterdir():
        try:
            target = os.readlink(fd)
        except FileNotFoundError:
            continue
        if target.startswith("socket:["):
            sockets.add(target[8:-1])
    for name in ("tcp", "tcp6"):
        table = proc / "net" / name
        if table.is_file():
            for line in table.read_text().splitlines()[1:]:
                fields = line.split()
                if fields[3] == "0A":
                    case.assertNotIn(fields[9], sockets, "validator opened a TCP listener")


def sync_validator(case, height, tip, txouts, peer=None, total_zat=0):
    data = case.root / "validator"
    log = case.root / "validator.log"
    common = ["--regtest", "--headless", "--no-p2p-listen", "--no-v2transport",
              "--tx-peers", "0", "--data-dir", data]
    conf = case.root / "validator.conf"
    conf.write_text("daemon=0\nserver=0\nesplora=0\n")
    sync = ["--status-interval", "1", "--no-daemon", "-daemon=0", "-server=0", "--conf", conf]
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
            assert_no_listener(case, process)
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
    # Inspection must report an unpublished flatfile tail without repairing it,
    # firing a pending reindex or consuming the next startup's peer files.
    sentinels = {}
    for name in ("anchors.dat", "peers.dat", "banlist.dat", "reindex.flag"):
        path = data / name
        sentinels[path] = b"offline inspection fixture"
        path.write_bytes(sentinels[path])
    block_file = sorted((data / "blocks").glob("data*.dat"))[-1]
    with block_file.open("ab") as stream:
        stream.write(b"unpublished tail")
    sentinels[block_file] = block_file.read_bytes()
    for options in (["--db-info"], ["--db-integrity"], ["--scan-flatfiles"],
                    ["--db-info", "--reindex"], ["--db-integrity", "--resync"]):
        result = subprocess.run([validator_bin(), *options, *common], env=case.env,
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=45)
        if len(options) > 1:
            case.assertNotEqual(result.returncode, 0, options)
        elif options[0] == "--scan-flatfiles":
            case.assertEqual(result.returncode, 0, result.stderr[-1000:])
        else:
            case.assertEqual(result.returncode, int(options[0] == "--db-integrity"),
                             result.stderr[-1000:])
            report = json.loads(result.stdout)
            case.assertEqual(report["chain"]["best_block_hash"], tip)
            case.assertFalse(report["integrity"]["ok"])
            case.assertIn("blocks bytes", str(report["integrity"]["issues"]))
        for path, content in sentinels.items():
            case.assertTrue(path.is_file(), (options, path))
            case.assertEqual(path.read_bytes(), content, (options, path))
    assert_no_services(case, data)


class ValidatorTests(RegtestCase):
    def test_genesis_and_offline_tools(self):
        sync_validator(self, 0, REGTEST_GENESIS, 0)

    def test_offline_inspection_requires_an_existing_database(self):
        data = self.root / "missing"
        result = subprocess.run([validator_bin(), "--regtest", "--data-dir", data, "--db-info"],
                                env=self.env, capture_output=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(data.exists())

    @unittest.skipUnless(hasattr(socket, "if_nameindex") and
                         [name for _, name in socket.if_nameindex()] == ["lo"],
                         "requires a private loopback-only network namespace")
    def test_unavailable_proxy_stops_startup(self):
        with socket.socket() as closed:
            closed.bind(("127.0.0.1", 0))
            for args in (["--tor"], ["--proxy", f"127.0.0.1:{closed.getsockname()[1]}"]):
                with self.subTest(flag=args[0]):
                    result = subprocess.run([validator_bin(), *args, "--regtest", "--no-p2p-listen",
                                             "--data-dir", self.root / args[0]], env=self.env,
                                            stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b"Refusing to fall back to clearnet", result.stdout + result.stderr)

    def test_disabled_services_are_rejected_before_startup(self):
        data = self.root / "unused"
        conf = self.root / "operator.conf"
        conf.write_text("rpcuser=test\nrpcpassword=dummy-value\n")
        miner = self.root / "miner.conf"
        miner.write_text("mineraddress=invalid\n")
        explorer = self.root / "explorer.conf"
        explorer.write_text("esplora=1\n")
        for args in (["-server"], ["--server"], ["-server=1"], ["--conf", miner],
                     ["--conf", explorer], ["--miner-address=invalid"], ["--export-dir", data],
                     ["--tui"], ["--rpc-addr", "127.0.0.1:0"], ["--fetch-params"],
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
