"""Exercise the dashboard helper with fixed, offline curl responses."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("stats_delta.sh").resolve()


class DashboardDeltaTests(unittest.TestCase):
    def sample(self, second, *flags):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            curl = root / "curl"
            curl.write_text("""#!/bin/sh
set -eu
for url do :; done
test "$url" = "http://127.0.0.1:18080/stats"
if test -f first; then
    cat first
    rm first
else
    cat second
fi
""", encoding="utf-8")
            curl.chmod(0o700)
            (root / "first").write_text('{"db_block_cache_bytes": 7}', encoding="utf-8")
            (root / "second").write_text(json.dumps(second), encoding="utf-8")
            return subprocess.check_output(
                ["bash", str(SCRIPT), "--window-secs", "0", *flags],
                env={**os.environ, "PATH": temp + os.pathsep + os.environ["PATH"]},
                cwd=temp, text=True,
            )

    def test_latest_cache_sample_and_legacy_dashboard(self):
        fields = {"db_block_cache_bytes": 42, "db_block_cache_capacity_bytes": 64,
                  "db_pinned_filter_bytes": 17, "db_pinned_index_bytes": 31}
        result = json.loads(self.sample(fields, "--json"))["db"]
        self.assertEqual((result["block_cache_bytes"], result["block_cache_capacity_bytes"]), (42, 64))
        self.assertEqual((result["pinned_filter_bytes"], result["pinned_index_bytes"]), (17, 31))
        text = self.sample(fields)
        self.assertIn("block_cache=42/64 bytes", text)
        self.assertIn("pinned_filters=17 bytes pinned_indexes=31 bytes", text)
        legacy = json.loads(self.sample({}, "--json"))["db"]
        self.assertIsNone(legacy["block_cache_bytes"])
        self.assertIsNone(legacy["block_cache_capacity_bytes"])
        self.assertIsNone(legacy["pinned_filter_bytes"])
        self.assertIsNone(legacy["pinned_index_bytes"])
        text = self.sample({})
        self.assertNotIn("block_cache=", text)
        self.assertNotIn("pinned_filters=", text)


if __name__ == "__main__":
    unittest.main()
