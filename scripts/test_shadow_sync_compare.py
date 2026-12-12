"""One-shot parity checks must reject incomplete or mixed-tip observations."""

import contextlib
import io
import sys
import unittest
from decimal import Decimal
from unittest.mock import patch

import shadow_sync_compare as shadow


class Node:
    def __init__(self, height=20, total=0, moved=None, utxo_hash=None, **utxo):
        self.height = height
        self.total = total
        self.moved = moved
        self.utxo_hash = utxo_hash
        self.utxo = utxo
        self.hash = f"{height:064x}"

    def call(self, method, params=None):
        if method == "getblockcount":
            return self.height
        if method == "getblockhash":
            return self.hash if params[0] == self.height else f"{params[0]:064x}"
        if method == "getblockchaininfo":
            return dict(blocks=self.height, bestblockhash=self.hash, valuePools=[
                dict(id=name, chainValueZat=0) for name in ("sapling", "sprout")
            ])
        if method == "getfluxnodecount":
            if self.moved:
                self.height, self.hash = self.moved
            return dict(total=self.total)
        if method in ("viewdeterministicfluxnodelist", "getdoslist", "getstartlist"):
            return []
        if method == "fluxnodecurrentwinner":
            return {}
        if method == "gettxoutsetinfo":
            return dict(height=self.height, bestblock=self.utxo_hash or self.hash,
                        txouts=0, total_amount=0, hash_serialized="1" * 64) | self.utxo
        raise AssertionError(method)


class CompareTest(unittest.TestCase):
    def run_once(self, rust, *args, cpp=None):
        with (
            patch.object(sys, "argv", ["compare", "--check-utxo", *args]),
            patch.object(shadow, "RpcClient", side_effect=[cpp or Node(), rust]),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            return shadow.main()

    def test_agreement_and_stable_divergence(self):
        self.assertEqual(self.run_once(Node()), 0)
        self.assertEqual(self.run_once(Node(total=1)), 1)

    def test_payee_identity_uses_tier_and_complete_outpoint(self):
        class WithPayees(Node):
            def __init__(self, winners):
                super().__init__()
                self.winners = winners

            def call(self, method, params=None):
                if method == "fluxnodecurrentwinner":
                    return {tier: {"collateral": col} for tier, col in self.winners.items()}
                return super().call(method, params)

        txid, other = "1a" * 32, "cb" * 32
        low, high = "CUMULUS Winner", "STRATUS Winner"
        cpp = WithPayees({low: f"COutPoint({txid}, 0)", high: f"COutPoint({other}, 12)"})
        rust = {high: f"{other}:12", low: f"{txid}:0"}
        self.assertEqual(self.run_once(WithPayees(rust), cpp=cpp), 0)
        for different in (rust | {low: f"{txid}:1"}, rust | {low: f"{other}:0"},
                          {low: rust[high], high: rust[low]}, {low: rust[low]}):
            with self.subTest(different=different):
                self.assertEqual(self.run_once(WithPayees(different), cpp=cpp), 1)
        for invalid in (None, "", f"{txid}:-1", f"{txid}:4294967296", f"COutPoint({txid}, )"):
            with self.subTest(invalid=invalid):
                incomplete = WithPayees({low: invalid})
                self.assertEqual(self.run_once(incomplete, cpp=incomplete), 2)

    def test_pending_and_cooldown_outpoints_keep_all_index_bits(self):
        txid = "f2" * 32
        entries = [{"collateral": f"COutPoint({txid}, 4294967295)"}, {"collateral": f"{txid}:0"}]
        self.assertEqual(shadow.normalize_outpoint_set(entries), {f"{txid}:4294967295", f"{txid}:0"})

    def test_inconclusive_exit(self):
        for case in (Node(height=19), Node(moved=(21, "a" * 64), total=1),
                     Node(moved=(20, "b" * 64)), Node(utxo_hash="c" * 64)):
            with self.subTest(case=vars(case)):
                self.assertEqual(self.run_once(case), 2)

    def test_matching_incomplete_utxo_responses_are_inconclusive(self):
        class Incomplete(Node):
            def call(self, method, params=None):
                result = super().call(method, params)
                if method == "gettxoutsetinfo":
                    del result["hash_serialized"]
                return result

        self.assertEqual(self.run_once(Incomplete(), cpp=Incomplete()), 2)

    def test_watch_limits_consecutive_incomplete_attempts(self):
        with patch.object(shadow.time, "sleep", side_effect=[None, None]) as delay:
            self.assertEqual(self.run_once(Node(height=19), "--watch", "1"), 2)
        self.assertEqual(delay.call_count, 2)

    def test_rpc_failure_is_inconclusive(self):
        with patch.object(Node, "call", side_effect=TimeoutError()):
            self.assertEqual(self.run_once(Node()), 2)

    def test_one_zatoshi_difference_survives_rpc_decoding(self):
        rpc = shadow.RpcClient("http://unused.invalid/", "test", "")

        def read_amount(raw):
            reply = io.BytesIO(b'{"result": {"total_amount": ' + raw + b'}}')
            with patch.object(shadow.urllib.request, "urlopen", return_value=reply):
                return rpc.call("gettxoutsetinfo")["total_amount"]

        higher = read_amount(b"433239414.08141937")
        lower = read_amount(b"433239414.08141936")
        self.assertIsInstance(higher, Decimal)
        self.assertEqual(self.run_once(Node(total_amount=lower), cpp=Node(total_amount=higher)), 1)
        exact = Node(total_amount=lower, total_amount_zat=43_323_941_408_141_937)
        wrong = Node(total_amount=higher, total_amount_zat=43_323_941_408_141_936)
        self.assertEqual(self.run_once(exact, cpp=Node(total_amount=higher)), 0)
        self.assertEqual(self.run_once(wrong, cpp=Node(total_amount=higher)), 1)
        self.assertEqual(self.run_once(wrong, cpp=exact), 1)

    def test_exact_amount_validation(self):
        self.assertEqual(shadow.total_amount_zat({"total_amount": Decimal("1.200000000")}), 120000000)
        self.assertEqual(shadow.total_amount_zat({"total_amount": Decimal("1e-8")}), 1)
        exact = 2**53 + 1
        self.assertEqual(shadow.total_amount_zat({"total_amount_zat": exact}), exact)
        for value in (None, False, -1, Decimal("1e-9"), Decimal("1.00000000000000000000000000001"),
                      Decimal("NaN"), Decimal("Infinity"), Decimal("1e999999")):
            with self.subTest(value=value):
                self.assertEqual(self.run_once(Node(total_amount=value)), 2)
        for value in (None, False, -1, 2**63, Decimal("1.1"), "0"):
            with self.subTest(value=value):
                self.assertEqual(self.run_once(Node(total_amount_zat=value)), 2)

    def test_commitment_is_checked_whenever_both_nodes_supply_it(self):
        full = Node(utxo_commitment_v1="a" * 64)
        self.assertEqual(self.run_once(full), 0)  # Legacy C++ peer.
        self.assertEqual(self.run_once(full, "--require-utxo-commitment"), 2)
        self.assertEqual(self.run_once(full, "--require-utxo-commitment", cpp=full), 0)
        self.assertEqual(self.run_once(full, cpp=Node(utxo_commitment_v1="b" * 64)), 1)
        for bad in (None, "", "x" * 64):
            with self.subTest(bad=bad):
                self.assertEqual(self.run_once(Node(utxo_commitment_v1=bad)), 2)

    def test_legacy_and_full_checks_are_labeled(self):
        full = Node(utxo_commitment_v1="0" * 64)
        for peer, label in ((Node(), "utxo=legacy"), (full, "utxo=full-v1")):
            with contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(shadow.compare_once(peer, peer, True, 0), (True, 20))
            self.assertIn(label, output.getvalue())

    def test_rejects_fractional_pool_zatoshis(self):
        pool = {"id": "sprout", "chainValueZat": Decimal("0.1")}
        with self.assertRaises(ValueError):
            shadow.extract_value_pools({"valuePools": [pool]})
