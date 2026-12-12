"""Linux regtest drill for a real ENOSPC on a private flatfile filesystem."""

import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import time
import unittest

from test_cpp_differential import ReferenceCase
from test_daemon import HOST, REGTEST_GENESIS


COMMON = ("--regtest-pon", "--no-v2transport", "--tx-peers", "0", "--verify-all-scripts")


class FullDisk(ReferenceCase):
    def setUp(self):
        # Check isolation before launching either daemon. The drill requires
        # an unprivileged, single-user namespace and the loopback interface.
        mapping = Path("/proc/self/uid_map").read_text().split()
        self.assertEqual(len(mapping), 3)
        self.assertEqual((os.geteuid(), mapping[0], mapping[2]), (0, "0", "1"))
        self.assertNotEqual(mapping[1], "0")
        self.assertEqual([n for _, n in socket.if_nameindex()], ["lo"])
        self.assertEqual(os.sysconf("SC_PAGE_SIZE"), 4096)
        super().setUp()

    def mount_blocks(self, name):
        # Let the daemon create its PoN marker and genesis on a fresh directory.
        self.stop(self.start(name, *COMMON), name)
        directory = self.root / name / "blocks"
        genesis = self.root / f"{name}-genesis"
        directory.rename(genesis)
        directory.mkdir(mode=0o700, parents=True)
        subprocess.run(["mount", "-t", "tmpfs", "-o", "size=8k,mode=0700", "tmpfs", directory],
                       check=True)
        self.addCleanup(subprocess.run, ["umount", directory], check=True)
        self.assertTrue(directory.is_mount())
        self.assertNotEqual(directory.stat().st_dev, self.root.stat().st_dev)
        shutil.copytree(genesis, directory, dirs_exist_ok=True)
        return directory

    def state(self, name):
        info = json.loads(self.cli(name, "gettxoutsetinfo"))
        return (info["height"], info["bestblock"], info["txouts"],
                info["total_amount_zat"], info["utxo_commitment_v1"])

    def check_recovery(self, name, blocks, states, peer=None):
        directory = self.mount_blocks(name)
        options = ("--addnode", peer, "--header-peer", peer) if peer else ()
        node = self.start(name, *COMMON, *options)
        attempted = None
        if not peer:
            for attempted, block in enumerate(blocks, 1):
                try:
                    result = self.cli(name, "submitblock", block)
                except subprocess.CalledProcessError:
                    break  # Shutdown can close RPC before the reply.
                if result not in (b"", b"null"):
                    break
            else:
                self.fail("flatfile limit was never reached")
        self.assertEqual(node.wait(timeout=60), 1)
        log = (self.root / f"{name}.log").read_text()
        self.assertIn("Storage durability failure", log)
        self.assertIn("os error 28", log)
        self.assertEqual(os.statvfs(directory).f_bavail, 0)

        # Restore space in place, preserving any partial tail. No peers are
        # available during the first reopen to hide a missing committed block.
        subprocess.run(["mount", "-o", "remount,size=2m", "tmpfs", directory], check=True)
        reopened = self.start(name, *COMMON)
        recovered = self.state(name)
        height = recovered[0]
        self.assertLess(height, len(blocks))
        if attempted is not None:
            self.assertEqual(height, attempted - 1)
        self.assertEqual(recovered, states[height])
        self.assertEqual(self.cli(name, "verifychain"), b"true")
        self.stop(reopened, name)

        resumed = self.start(name, *COMMON, *options)
        if peer:
            deadline = time.monotonic() + 60
            while int(self.cli(name, "getblockcount")) < len(blocks):
                self.assertLess(time.monotonic(), deadline, "peer sync did not resume")
                time.sleep(0.1)
        else:
            for block in blocks[height:]:
                self.assertIn(self.cli(name, "submitblock", block), (b"", b"null"))
        self.assertEqual(self.state(name), states[-1])
        self.assertEqual(self.cli(name, "verifychain"), b"true")
        self.stop(resumed, name)
        print(f"{name} reopened at {height} and reached {len(blocks)} with matching UTXOs")

    def test_flatfile_space(self):
        peer = f"{HOST}:{self.free_port()}"
        source = self.start("source", *COMMON, "--p2p-addr", peer)
        reference, cpp = self.start_cpp("reference")
        cpp("setmocktime", str(int(time.time()) - 1200))
        blocks = []
        states = [self.state("source")]
        self.assertEqual(states[0][1], REGTEST_GENESIS)
        for height, block_hash in enumerate(json.loads(cpp("generate", "80")), 1):
            block = cpp("getblock", block_hash, "0").decode()
            self.assertIn(self.cli("source", "submitblock", block), (b"", b"null"))
            blocks.append(block)
            states.append(self.state("source"))
            self.assertEqual(states[-1][:2], (height, block_hash))
        cpp("stop")
        self.assertEqual(reference.wait(timeout=45), 0)
        self.check_recovery("tip", blocks, states)
        self.check_recovery("ibd", blocks, states, peer)
        self.stop(source, "source")


if __name__ == "__main__":
    unittest.main()
