"""C++ CCoins decoding and commitment cross-checks without a LevelDB dependency."""

from decimal import Decimal
import io
import struct
import unittest

import cpp_utxo_commitment as coins


class CommitmentTests(unittest.TestCase):
    # One transaction, vouts 0, 1 and 256. The mask has 31 empty bytes and
    # one nonempty byte. The P2SH value is 100,000,000 zatoshis.
    tip = bytes(range(32))
    txid = b"\x11" * 32
    row = bytes.fromhex("010f" + "00" * 31 + "40" + "010751" + "0006" + "0901" + "33" * 20 + "07")
    rpc = dict(height=42, bestblock=tip[::-1].hex(), transactions=1, txouts=3,
               total_amount=Decimal("1.00000001"))

    def stream(self):
        return self.tip + self.txid + struct.pack("<I", len(self.row)) + self.row

    def test_utxo_commitment_matches_cpp_coins_vector(self):
        # Paired with state/publication_tests.rs. The C++ row presents outputs
        # in numeric order, while the commitment sorts serialized outpoints.
        result = coins.calculate(io.BytesIO(self.stream()), self.rpc)
        self.assertEqual(result["total_amount_zat"], 100000001)
        self.assertEqual(result["utxo_commitment_v1"],
                         "aef2605559ee5ad7da001b5cc206a744d299919fe291215d6abbeef42eaf99d7")

    def test_non_coinbase_with_only_second_output(self):
        height, coinbase, outputs = coins.decode_coins(
            bytes.fromhex("0104835800" + "ab" * 20 + "8100"))
        self.assertEqual((height, coinbase), (256, 0))
        self.assertEqual(outputs, [(struct.pack("<I", 1), 60000000000,
                                    bytes.fromhex("76a914" + "ab" * 20 + "88ac"))])

    def test_compressed_public_keys_and_script_sizes(self):
        gx = bytes.fromhex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
        gy = bytes.fromhex("483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8")
        self.assertEqual(coins.script(io.BytesIO(b"\x02" + gx)), b"\x21\x02" + gx + b"\xac")
        self.assertEqual(coins.script(io.BytesIO(b"\x04" + gx)), b"\x41\x04" + gx + gy + b"\xac")
        self.assertEqual(coins.compact(253).hex(), "fdfd00")
        self.assertEqual(coins.compact(65536).hex(), "fe00000100")

    def test_wrong_snapshot_or_totals_do_not_produce_a_commitment(self):
        for override in [dict(bestblock="00" * 32), dict(height=6), dict(txouts=1), dict(transactions=2),
                         dict(total_amount=Decimal("1.00000002"))]:
            with self.subTest(override=override), self.assertRaises(ValueError):
                coins.calculate(io.BytesIO(self.stream()), self.rpc | override)
        raw = self.stream()
        for data in (raw[:-1], raw + b"\x11", raw + raw[32:]):
            with self.assertRaises(ValueError):
                coins.calculate(io.BytesIO(data), self.rpc)


if __name__ == "__main__":
    unittest.main()
