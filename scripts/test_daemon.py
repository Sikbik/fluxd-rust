"""Release binary regression tests. All data and cookies belong to temporary regtest nodes."""

import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import unittest

BIN = Path(os.environ.get("FLUXD_BIN_DIR", "target/release")).resolve()
HOST = "127.0.0.1"
REGTEST_GENESIS = "01998760a88dc2b5715f69d2f18c1d90e0b604612242d9099eaff3048dd1e0ce"
GENESIS_COINBASE = "94c7aed6b2c67f1718006684bfc3b92081a2f19d59075691b189160d6f3aa13a"


class RegtestCase(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="flux-regtest-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = dict(os.environ, HOME=temp.name, XDG_CONFIG_HOME=temp.name)
        self.ports = {}

    @staticmethod
    def free_port():
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            return sock.getsockname()[1]

    def command(self, name, *options):
        if name not in self.ports:
            self.ports[name] = self.free_port()
        listen = [] if "--p2p-addr" in options else ["--no-p2p-listen"]
        return [BIN / "fluxd-rust", *options, "--regtest", "--headless", *listen,
                "--data-dir", self.root / name, "--rpc-addr", f"{HOST}:{self.ports[name]}"]

    def start(self, name, *options):
        log = (self.root / f"{name}.log").open("ab")
        self.addCleanup(log.close)
        proc = subprocess.Popen(self.command(name, *options), env=self.env,
                                stdin=subprocess.DEVNULL, stdout=log, stderr=log)

        def cleanup():
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)

        self.addCleanup(cleanup)
        # Probe the first available listener. Retrying a missing tip would hide
        # a startup race from clients that issue a request as soon as RPC binds.
        # Initial durable keyspace creation can take longer than 10 seconds
        # on a busy disk. Keep probing the first RPC listener throughout.
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            self.assertIsNone(proc.poll(), f"{name} exited during startup")
            if (self.root / name / "rpc.cookie").exists():
                try:
                    with socket.create_connection((HOST, self.ports[name]), timeout=0.2):
                        return proc
                except OSError:
                    pass
            time.sleep(0.001)
        self.fail(f"{name} did not open the RPC listener in 45 seconds")

    def cli(self, name, *args):
        return subprocess.run([BIN / "fluxd-cli", "-regtest", f"-datadir={self.root / name}",
                               f"-rpcport={self.ports[name]}", *args], capture_output=True,
                              timeout=15, env=self.env, check=True).stdout.strip()

    def stop(self, proc, name):
        self.assertIn(b"stopping", self.cli(name, "stop"))
        self.assertEqual(proc.wait(timeout=10), 0)
        for cookie in ("rpc.cookie", ".cookie", "rpc.regtest.cookie"):
            self.assertFalse((self.root / name / cookie).exists())


class DaemonTests(RegtestCase):
    def test_health_and_shutdown(self):
        # Public test vector for scalar one, with nonexistent collateral.
        # Regtest disables external benchmarks. Never enable the minter here.
        fluxnode = ["--txindex", "--fluxnode", "--no-pon-minter",
                    "--fluxnodeoutpoint", "11" * 32, "--fluxnodeindex", "0",
                    "--fluxnodeprivkey", "cMahea7zqjxrtgAbB7LSGbcQUr1uX1ojuat9jZodMN87JcbXMTcA"]
        for name, flags in (("standard", []), ("lite", ["--lite"]),
                            ("fluxnode", fluxnode), ("index", ["--explorer"])):
            with self.subTest(name=name):
                proc = self.start(name, *flags)
                info = json.loads(self.cli(name, "getblockchaininfo"))
                self.assertEqual(info["pruned"], name == "lite")
                self.assertEqual(info["bestblockhash"], REGTEST_GENESIS)
                self.assertFalse(info["initialblockdownload"])
                # A successful null RPC result produces no CLI output.
                self.assertEqual(self.cli(name, "gettxout", GENESIS_COINBASE, "0"), b"")
                utxo = json.loads(self.cli(name, "gettxoutsetinfo"))
                self.assertEqual(utxo["bestblock"], REGTEST_GENESIS)
                self.assertEqual(utxo["txouts"], 0)
                self.assertEqual(utxo["total_amount_zat"], 0)
                self.assertRegex(utxo["utxo_commitment_v1"], r"^[0-9a-f]{64}$")
                header = json.loads(self.cli(name, "getblockheader", info["bestblockhash"]))
                self.assertEqual(header["hash"], info["bestblockhash"])
                raw = self.cli(name, "getblockheader", info["bestblockhash"], "false")
                self.assertTrue(bytes.fromhex(raw.decode()))
                self.assertEqual(self.cli(name, "verifychain"), b"true")
                if name in ("standard", "lite"):
                    with self.assertRaises(subprocess.CalledProcessError) as error:
                        self.cli(name, "verifychain", "3")
                    self.assertIn(b"txindex", error.exception.stderr)
                self.stop(proc, name)
                output = subprocess.run(self.command(name, "--db-integrity", *flags), env=self.env,
                                        timeout=15, check=True, capture_output=True)
                report = json.loads(output.stdout)["verifychain"]
                self.assertEqual(report["checked_blocks"], 1)
                expected = {"index": [], "fluxnode": ["spentindex", "addressindex"]}
                self.assertEqual(report["skipped_indexes"], expected.get(
                    name, ["txindex", "spentindex", "addressindex"]))

    def test_shutdown_with_regtest_peer(self):
        addr = f"{HOST}:{self.free_port()}"
        listener = self.start("listener", "--lite", "--p2p-addr", addr)
        stats_port = self.free_port()
        client = self.start("peer", "--addnode", addr, "--header-peer", addr,
                            "--header-peers", "1", "--tx-peers", "0",
                            "--dashboard-addr", f"{HOST}:{stats_port}")
        for _ in range(100):
            if (json.loads(self.cli("listener", "getpeerinfo"))
                    and json.loads(self.cli("peer", "getpeerinfo"))):
                break
            time.sleep(0.05)
        else:
            self.fail("manual regtest peers did not pair")
        # A first reply at the same tip is normally empty. A capable
        # peer should then wait for pushed headers until a liveness probe.
        def header_requests():
            conn = http.client.HTTPConnection(HOST, stats_port, timeout=5)
            try:
                conn.request("GET", "/stats")
                response = conn.getresponse()
                self.assertEqual(response.status, 200)
                return json.loads(response.read())["header_request_batches"]
            finally:
                conn.close()

        for _ in range(100):
            if header_requests() > 0:
                break
            time.sleep(0.05)
        else:
            self.fail("no header probe reached the regtest peer")
        time.sleep(0.25)
        self.assertLessEqual(header_requests(), 4, "idle header probes should be paced")
        self.stop(client, "peer")
        self.stop(listener, "listener")

    def test_snapshot_import_and_restart(self):
        proc = self.start("source")
        tip = self.cli("source", "getbestblockhash")
        self.assertEqual(tip, REGTEST_GENESIS.encode())
        self.stop(proc, "source")
        snapshot = self.root / "genesis.snapshot"
        subprocess.run(self.command("source", "snapshot", "export", snapshot),
                       env=self.env, check=True, timeout=15, capture_output=True)
        digest = hashlib.sha256(snapshot.read_bytes()).hexdigest()
        for name, flags in (("offline", []), ("background", ["--background-verify"]),
                            ("lite", ["--lite"]), ("both", ["--lite", "--background-verify"])):
            with self.subTest(name=name):
                subprocess.run(self.command(name, "snapshot", "import", snapshot,
                                            "--expected-checksum", digest, *flags),
                               env=self.env, check=True, timeout=15, capture_output=True)
                self.check_import(name, flags, tip)

        server = self.start("rpc", "snapshot", "serve", "--assumeutxo-checkpoint",
                            f"0:{tip.decode()}:{digest}")
        unauthenticated = http.client.HTTPConnection(HOST, self.ports["rpc"], timeout=5)
        self.addCleanup(unauthenticated.close)
        unauthenticated.request("POST", "/", body=b"{}")
        self.assertEqual(unauthenticated.getresponse().status, 401)
        with self.assertRaises(subprocess.CalledProcessError):
            self.cli("rpc", "getwalletinfo")
        for background in ("false", "true"):
            with self.assertRaises(subprocess.CalledProcessError) as error:
                self.cli("rpc", "loadtxoutset", str(snapshot), "0" * 64, background)
            self.assertIn(b"checkpoint", error.exception.stderr.lower())
        result = json.loads(self.cli("rpc", "loadtxoutset", str(snapshot), digest))
        self.assertEqual(result["tip_hash"].encode(), tip)
        self.assertEqual(result["coins_loaded"], 0)
        self.assertEqual(server.wait(timeout=10), 0)
        self.check_import("rpc", [], tip)
        retry = subprocess.run(self.command("rpc", "snapshot", "serve"), env=self.env,
                               timeout=10, capture_output=True)
        self.assertNotEqual(retry.returncode, 0)
        self.assertIn(b"empty chain database", retry.stderr)

    def check_import(self, name, flags, tip):
        proc = self.start(name, *flags)
        self.assertEqual(self.cli(name, "getbestblockhash"), tip)
        self.assertTrue(json.loads(self.cli(name, "getblockchaininfo"))["pruned"])
        services = json.loads(self.cli(name, "getnetworkinfo"))["localservicesnames"]
        self.assertNotIn("NETWORK", services)
        self.assertNotIn("NETWORK_LIMITED", services)
        self.stop(proc, name)


if __name__ == "__main__":
    unittest.main()
