"""Check that test isolation catches reads in the dummy HOME on Linux."""
import sys
import unittest

from test_isolated import run


class HomeGuard(unittest.TestCase):
    def child(self, statement):
        return run([sys.executable, "-I", "-B", "-c", "from pathlib import Path\n" + statement])

    def test_unrelated_access_preserves_exit_status(self):
        self.assertEqual(self.child("(Path.home() / 'other').touch()\nraise SystemExit(7)"), 7)

    @unittest.skipUnless(sys.platform.startswith("linux"), "requires inotify")
    def test_default_file_read(self):
        with self.assertRaisesRegex(SystemExit, r"\.fluxd-rust \(file, mask") as exc:
            self.child("(Path.home() / '.fluxd-rust/flux.conf').read_bytes()")
        self.assertNotIn("flux.conf", str(exc.exception))

    @unittest.skipUnless(sys.platform.startswith("linux"), "requires inotify")
    def test_directory_walk(self):
        with self.assertRaisesRegex(SystemExit, r"\.config/fluxd-rust \(directory, mask"):
            self.child("list((Path.home() / '.config/fluxd-rust').iterdir())")


if __name__ == "__main__":
    unittest.main()
