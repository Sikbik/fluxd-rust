"""One-shot parity checks must reject incomplete or mixed-tip observations."""

import contextlib
import io
import sys
import unittest
from unittest.mock import patch

import shadow_sync_compare as shadow


class Node:
    def __init__(self, height=20, total=0, moved=None, utxo_hash=None):
        self.height = height
        self.total = total
        self.moved = moved
        self.utxo_hash = utxo_hash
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
                        txouts=0, total_amount=0, hash_serialized="1" * 64)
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
