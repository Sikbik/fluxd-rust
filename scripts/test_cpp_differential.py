"""Cross-check release daemons on isolated regtest with pre-provisioned public parameters."""

from decimal import Decimal
import hashlib
import json
import os
from pathlib import Path
import secrets
import struct
import subprocess
import sys
import time
import unittest

from shadow_sync_compare import total_amount_zat
from test_daemon import HOST, REGTEST_GENESIS, RegtestCase
from test_validator import sync_validator


def sha256d(data):
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


class ReferenceCase(RegtestCase):
    def setUp(self):
        super().setUp()
        self.cpp_bin = Path(os.environ["FLUX_CPP_BIN_DIR"]).resolve()
        params = Path(os.environ["FLUXD_PARAMS_DIR"]).resolve(strict=True)
        (self.root / ".zcash-params").symlink_to(params, target_is_directory=True)

    def start_cpp(self, name):
        root = self.root / name
        root.mkdir(mode=0o700)
        conf = root / "flux.conf"
        conf.write_text(f"rpcuser=regtest\nrpcpassword={secrets.token_hex(32)}\n")
        conf.chmod(0o600)
        opts = ["-regtest", f"-datadir={root}", f"-conf={conf}", f"-rpcport={self.free_port()}"]
        log = (root / "node.log").open("ab")
        self.addCleanup(log.close)
        proc = subprocess.Popen(
            [self.cpp_bin / "fluxd", *opts, "-daemon=0", "-server=1", "-printtoconsole=1",
             "-showmetrics=0", "-listen=0", "-dnsseed=0", "-discover=0", "-connect=0",
             "-listenonion=0", "-upnp=0", "-dbcache=64", "-par=2", "-rpcbind=127.0.0.1"],
            env=self.env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)

        def cleanup():
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=10)

        self.addCleanup(cleanup)

        def call(*args):
            return subprocess.run([self.cpp_bin / "flux-cli", *opts, *args], env=self.env,
                                  capture_output=True, timeout=90, check=True).stdout.strip()

        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            self.assertIsNone(proc.poll(), f"{name} exited during regtest startup")
            try:
                block = call("getbestblockhash")
            except subprocess.CalledProcessError:
                time.sleep(0.2)
                continue
            self.assertEqual(block.decode(), REGTEST_GENESIS)
            return proc, call
        self.fail("C++ regtest did not become ready")


class Differential(ReferenceCase):
    def assert_snapshot(self, cpp):
        cpp_chain = json.loads(cpp("getblockchaininfo"))
        rust_chain = json.loads(self.cli("rust", "getblockchaininfo"))
        for key in ("chaintip", "nextblock"):
            self.assertEqual(cpp_chain["consensus"][key], rust_chain["consensus"][key], key)
        cpp_info = cpp("gettxoutsetinfo")
        rust_info = self.cli("rust", "gettxoutsetinfo")
        left = json.loads(cpp_info, parse_float=Decimal)
        right = json.loads(rust_info, parse_float=Decimal)
        for key in ("height", "bestblock", "transactions", "txouts", "hash_serialized"):
            self.assertEqual(left[key], right[key], key)
        self.assertEqual(total_amount_zat(left), total_amount_zat(right))
        return cpp_info, rust_info

    def split_reward(self, cpp, parent, height):
        # C++ generate always pays the development address on PoN. Before
        # height 100, regtest permits sharing the 14 FLUX with another payee.
        source = self.cli("rust", "getnewaddress").decode()
        script = bytes.fromhex(json.loads(cpp("validateaddress", source))["scriptPubKey"])
        template = json.loads(self.cli("rust", "getblocktemplate"))
        self.assertEqual(template["previousblockhash"], parent)
        self.assertEqual(template["height"], height)
        self.assertFalse(template["transactions"])
        cb = bytes.fromhex(template["coinbasetxn"]["data"])
        self.assertEqual(cb[:5], bytes.fromhex("0100000001"))
        self.assertLess(cb[41], 253)  # One v1 input with a short scriptSig.
        pos = 42 + cb[41] + 4
        coin = 100_000_000
        outputs, amount = struct.unpack_from("<Bq", cb, pos)
        self.assertEqual(outputs, 1)
        self.assertEqual(amount, 14 * coin if height == 5 else 1_260_000_000)
        self.assertEqual(len(cb), pos + 10 + cb[pos + 9] + 4)
        self.assertEqual(len(script), 25)
        reward = (cb[:pos] + struct.pack("<Bq", 2, amount - 2 * coin) + cb[pos + 9:-4]
                  + struct.pack("<qB", 2 * coin, len(script)) + script + cb[-4:])
        # Use the same on-demand regtest PoN fields as the C++ parent.
        previous = bytes.fromhex(cpp("getblock", parent, "0").decode())
        timestamp = struct.unpack_from("<I", previous, 100)[0] + 1
        self.assertEqual(previous[144], 64)
        self.assertEqual(previous[209], 1)
        root = sha256d(reward)
        header = (struct.pack("<I", template["version"]) + bytes.fromhex(parent)[::-1] + root
                  + bytes.fromhex(template["finalsaplingroothash"])[::-1]
                  + struct.pack("<II", timestamp, int(template["bits"], 16)) + previous[108:209])
        block = (header + b"\x01" + reward).hex()
        if height == 100:
            # The same split is disallowed at the payment activation height.
            for call, reason in ((cpp, b"bad-txns-not-paying-correct-fluxnodes"),
                                 (lambda *args: self.cli("rust", *args), b"coinbase missing dev fund remainder")):
                self.assertEqual(call("submitblock", block), reason)
                self.assertEqual(call("getbestblockhash").decode(), parent)
            self.assert_snapshot(cpp)
            return
        self.assertIn(cpp("submitblock", block), (b"", b"null"))
        self.assertEqual(cpp("getblockcount").decode(), str(height))
        self.assertIn(self.cli("rust", "submitblock", block), (b"", b"null"))
        self.assert_snapshot(cpp)
        return source, {"txid": root[::-1].hex(), "vout": 1}

    def pay_cpp_wallet(self, cpp, source, point):
        destination = cpp("getnewaddress").decode()
        unsigned = self.cli("rust", "createrawtransaction", json.dumps([point]),
                            json.dumps({destination: 0.75, source: 1.2499}))
        # Sign against the local UTXO, without supplying an external prevout.
        signed = json.loads(self.cli("rust", "signrawtransaction", unsigned.decode()))
        self.assertTrue(signed["complete"])
        raw = signed["hex"]
        txid = sha256d(bytes.fromhex(raw))[::-1].hex()
        self.assertEqual(self.cli("rust", "sendrawtransaction", raw).decode(), txid)
        self.assertIn(txid, json.loads(self.cli("rust", "getrawmempool")))
        self.assertEqual(cpp("sendrawtransaction", raw).decode(), txid)
        tip, = json.loads(cpp("generate", "1"))
        receipt = json.loads(cpp("gettransaction", txid), parse_float=Decimal)
        self.assertEqual(receipt["blockhash"], tip)
        self.assertEqual(receipt["confirmations"], 1)
        self.assertEqual(receipt["amount"], Decimal("0.75"))
        self.assertEqual(receipt["hex"], raw)
        block = cpp("getblock", tip, "0").decode()
        self.assertIn(self.cli("rust", "submitblock", block), (b"", b"null"))
        self.assertEqual(self.cli("rust", "getbestblockhash").decode(), tip)
        self.assertNotIn(txid, json.loads(self.cli("rust", "getrawmempool")))
        self.assertEqual(Decimal(self.cli("rust", "getbalance").decode()), Decimal("1.2499"))
        change, = json.loads(self.cli("rust", "listunspent"), parse_float=Decimal)
        self.assertEqual(change["txid"], txid)
        self.assertEqual(change["address"], source)
        self.assertEqual(change["amount"], Decimal("1.2499"))
        self.assertEqual(change["confirmations"], 1)
        return tip, txid

    def check_sapling_rpc(self, cpp):
        def rust(*args):
            return self.cli("rust", *args)

        for owner in (rust, cpp):
            address = owner("z_getnewaddress", "sapling").decode()
            left, right = (json.loads(call("z_validateaddress", address)) for call in (rust, cpp))
            self.assertTrue(left["isvalid"])
            for key in ("address", "type", "diversifier", "diversifiedtransmissionkey"):
                self.assertEqual(left[key], right[key], key)
            self.assertEqual(left["ismine"], owner is rust)
            self.assertEqual(right["ismine"], owner is cpp)

        # Decode-only v4 fixture. Each fixed-size field has distinct bytes so
        # the two RPCs must agree on both field order and byte order.
        spend = bytes(i % 251 for i in range(384))
        output = bytes((23 + i) % 251 for i in range(948))
        raw = (bytes.fromhex("0400008085202f89") + bytes(10) + struct.pack("<q", -123456789)
               + b"\x01" + spend + b"\x01" + output + b"\x00" + bytes(range(64)))
        left, right = (json.loads(call("decoderawtransaction", raw.hex()), parse_float=Decimal)
                       for call in (rust, cpp))
        self.assertEqual(left["txid"], sha256d(raw)[::-1].hex())
        for key in ("txid", "vShieldedSpend", "vShieldedOutput", "valueBalance",
                    "valueBalanceZat", "bindingSig"):
            self.assertEqual(left[key], right[key], key)

    def check_rebuilt_indexes(self, source, point, payment, tip):
        # Exercise nonempty records after rebuilding a standard history.
        indexes = json.loads(self.cli("rust", "getindexinfo"))
        for name in ("txindex", "spentindex", "addressindex", "timestampindex", "blockfilterindex"):
            self.assertTrue(indexes[name]["synced"], name)
            self.assertEqual(indexes[name]["best_block_height"], 106, name)
        spend = json.loads(self.cli("rust", "getspentinfo", point["txid"], str(point["vout"])))
        self.assertEqual(spend, {"txid": payment, "index": 0, "height": 106})
        self.assertEqual(json.loads(self.cli("rust", "getaddressbalance", source)),
                         {"balance": 124990000, "received": 324990000})
        hashes = json.loads(self.cli("rust", "getblockhashes", "4294967295", "0"))
        self.assertEqual(len(hashes), 107)
        self.assertIn(tip, hashes)
        tx = json.loads(self.cli("rust", "getrawtransaction", payment, "1"))
        self.assertEqual(tx["blockhash"], tip)
        self.assertTrue(bytes.fromhex(json.loads(self.cli("rust", "getblockfilter", tip))["filter"]))

    def test_chain_and_reorg(self):
        rust = self.start("rust", "--no-v2transport", "--tx-peers", "0", "--verify-all-scripts", "--regtest-pon")
        reference, cpp = self.start_cpp("reference")
        self.assert_snapshot(cpp)
        self.check_sapling_rpc(cpp)
        # Regtest Sprout payload bytes 0..63. Each 256-bit key has its own
        # display order in the reference RPC.
        address = ("ztJ1GEq3ss9HyHGpFL7xqGfgjtVQzRLgY8zxw91ngv5QkxCB"
                   "mdC4JxmQKHmTbX8nvwXfXTw5EvH7xE2dBAFy4QFpRU7fB5b")
        reference_address = json.loads(cpp("z_validateaddress", address))
        rust_address = json.loads(self.cli("rust", "z_validateaddress", address))
        self.assertTrue(reference_address["isvalid"])
        for field in ("isvalid", "type", "payingkey", "transmissionkey"):
            self.assertEqual(rust_address[field], reference_address[field], field)
        self.assertEqual(self.cli("rust", "getbestblockhash").decode(), REGTEST_GENESIS)
        # The regtest PoN template pays a fixed address and uses the clock
        # to distinguish branches. Keep all generated times in the past.
        base = int(time.time()) - 1200
        cpp("setmocktime", str(base))
        original = json.loads(cpp("generate", "3"))
        self.assertEqual(len(original), 3)
        for block_hash in original:
            raw = cpp("getblock", block_hash, "0").decode()
            self.assertIn(self.cli("rust", "submitblock", raw), (b"", b"null"))
            self.assertEqual(self.cli("rust", "getbestblockhash").decode(), block_hash)
        self.assert_snapshot(cpp)

        # A non-positive compact target cannot extend the current chain. Both
        # clients must reject it and leave their selected chain untouched.
        sample = bytearray.fromhex(cpp("getblock", original[-1], "0").decode())
        sample[4:36] = bytes.fromhex(original[-1])[::-1]
        sample[104:108] = bytes(4)
        for call in (cpp, lambda *args: self.cli("rust", *args)):
            rejection = call("submitblock", sample.hex())
            self.assertNotIn(rejection, (b"", b"null", b"duplicate"))
            self.assertEqual(call("getbestblockhash").decode(), original[-1])
        self.assert_snapshot(cpp)

        # Create a competing branch in C++ and feed just the new bodies
        # through Rust's normal submission and activation paths.
        cpp("invalidateblock", original[1])
        cpp("setmocktime", str(base + 30))
        replacement = json.loads(cpp("generate", "3"))
        self.assertNotEqual(replacement[0], original[1])
        for block_hash in replacement:
            self.cli("rust", "submitblock", cpp("getblock", block_hash, "0").decode())
        self.assertEqual(self.cli("rust", "getbestblockhash").decode(), replacement[-1])
        self.assert_snapshot(cpp)
        source, point = self.split_reward(cpp, replacement[-1], 5)
        # Cross the first difficulty window, payment boundary and maturity.
        for first, count in ((6, 94), (100, 6)):
            extension = json.loads(cpp("generate", str(count)))
            self.assertEqual(len(extension), count)
            for height, block_hash in enumerate(extension, first):
                raw = cpp("getblock", block_hash, "0").decode()
                self.assertIn(self.cli("rust", "submitblock", raw), (b"", b"null"), height)
            self.assertEqual(self.cli("rust", "getbestblockhash").decode(), extension[-1])
            if first == 6:
                self.split_reward(cpp, extension[-1], 100)
        tip, payment = self.pay_cpp_wallet(cpp, source, point)
        cpp_info, rust_info = self.assert_snapshot(cpp)
        cpp("stop")
        self.assertEqual(reference.wait(timeout=45), 0)
        self.stop(rust, "rust")
        # The ordinary regtest daemon must refuse this PoN history.
        mismatch = subprocess.run(self.command("rust", "--db-integrity"), env=self.env,
                                  capture_output=True, timeout=20)
        self.assertNotEqual(mismatch.returncode, 0)
        self.assertIn(b"--regtest-pon", mismatch.stdout + mismatch.stderr)
        # An optional independent validator must sync from this peer over P2P.
        peer = f"{HOST}:{self.free_port()}" if os.environ.get("FLUXD_VALIDATOR_BIN") else None
        listen = ["--p2p-addr", peer] if peer else []
        reopened = self.start("rust", *listen, "--regtest-pon", "--verify-all-scripts",
                              "--no-v2transport", "--tx-peers", "0", "--explorer", "--blockfilterindex",
                              "--reindex-txindex", "--reindex-addressindex", "--reindex-spentindex",
                              "--reindex-timestampindex", "--reindex-blockfilterindex")
        self.assertEqual(self.cli("rust", "getbestblockhash").decode(), tip)
        self.check_rebuilt_indexes(source, point, payment, tip)
        # Keyspace compaction changes allocation at shutdown. Every logical
        # field, including both commitments and the pool balances, must match.
        before = json.loads(rust_info, parse_float=Decimal)
        after = json.loads(self.cli("rust", "gettxoutsetinfo"), parse_float=Decimal)
        for snapshot in (before, after):
            snapshot.pop("disk_size")
        self.assertEqual(after, before)
        if peer:
            sync_validator(self, 106, tip, after["txouts"], peer, after["total_amount_zat"])
        self.stop(reopened, "rust")
        (self.root / "cpp.json").write_bytes(cpp_info)
        (self.root / "rust.json").write_bytes(rust_info)
        subprocess.run([sys.executable, "-B", Path(__file__).with_name("cpp_utxo_commitment.py"),
                        "--reader", Path(os.environ["FLUX_CPP_UTXO_READER"]).resolve(),
                        "--chainstate", self.root / "reference" / "regtest" / "chainstate",
                        "--cpp-info", self.root / "cpp.json", "--rust-info", self.root / "rust.json"],
                       env=self.env, check=True, timeout=30)


if __name__ == "__main__":
    unittest.main()
