#!/usr/bin/env python3
"""Unit tests for tools/changelog/publish_release.py."""

import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import publish_release  # noqa: E402


SHA_A = "a" * 40
SHA_B = "b" * 40

SAMPLE_CHANGELOG = """# Changelog

## [0.1.0] - 2026-12-10 - Pure-Rust Flux Full Node

Version 0.1.0 introduces the pure-Rust Flux full node.

### Added

- **Full Sync:** Sync Flux mainnet from genesis to tip.
"""


class PublishReleaseTests(unittest.TestCase):
    def test_publishes_new_release(self):
        calls = []

        def fake_api(method, path, payload=None):
            calls.append((method, path, payload))
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 404, {"message": "Not Found"}
            if method == "POST" and path == "releases":
                return 201, {"html_url": "https://github.com/Sikbik/fluxd-rust/releases/tag/v0.1.0"}
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        res = publish_release.publish("refs/heads/main", SHA_A, "0.1.0\n", SAMPLE_CHANGELOG, fake_api, say=lambda _: None)
        self.assertTrue(res["created"])
        self.assertEqual(res["tag"], "v0.1.0")
        self.assertEqual(calls[-1][2]["name"], "v0.1.0 - Pure-Rust Flux Full Node")

    def test_idempotent_when_same_commit_already_published(self):
        def fake_api(method, path, payload=None):
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 200, {"object": {"type": "commit", "sha": SHA_A}}
            if method == "GET" and path == "releases/tags/v0.1.0":
                return 200, {"html_url": "https://github.com/Sikbik/fluxd-rust/releases/tag/v0.1.0"}
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        res = publish_release.publish("refs/heads/main", SHA_A, "0.1.0\n", SAMPLE_CHANGELOG, fake_api, say=lambda _: None)
        self.assertFalse(res["created"])
        self.assertEqual(res["tag"], "v0.1.0")

    def test_refuses_tag_on_different_commit(self):
        def fake_api(method, path, payload=None):
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 200, {"object": {"type": "commit", "sha": SHA_B}}
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        with self.assertRaises(publish_release.PublishError) as ctx:
            publish_release.publish("refs/heads/main", SHA_A, "0.1.0\n", SAMPLE_CHANGELOG, fake_api, say=lambda _: None)
        self.assertIn("already exists at commit", str(ctx.exception))

    def test_refuses_non_main_ref(self):
        with self.assertRaises(publish_release.PublishError):
            publish_release.publish(
                "refs/heads/development",
                SHA_A,
                "0.1.0\n",
                SAMPLE_CHANGELOG,
                lambda *_: (500, {}),
                say=lambda _: None,
            )


if __name__ == "__main__":
    unittest.main()
