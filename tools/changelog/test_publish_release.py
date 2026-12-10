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

    def test_creates_draft_release_then_finalizes_after_assets_uploaded(self):
        calls = []

        def fake_api(method, path, payload=None):
            calls.append((method, path, payload))
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 404, {"message": "Not Found"}
            if method == "GET" and path == "releases?per_page=100&page=1":
                return 200, []
            if method == "POST" and path == "releases":
                return 201, {
                    "id": 42,
                    "html_url": "https://github.com/Sikbik/fluxd-rust/releases/tag/untagged-draft",
                    "draft": True,
                }
            if method == "GET" and path == "releases/42":
                return 200, {
                    "id": 42,
                    "tag_name": "v0.1.0",
                    "target_commitish": SHA_A,
                    "name": "v0.1.0 - Pure-Rust Flux Full Node",
                    "draft": True,
                    "html_url": "https://github.com/Sikbik/fluxd-rust/releases/tag/untagged-draft",
                    "assets": [
                        {"name": "fluxd-rust-linux-x86_64.tar.gz"},
                        {"name": "SHA256SUMS.txt"},
                    ],
                }
            if method == "PATCH" and path == "releases/42":
                return 200, {
                    "id": 42,
                    "html_url": "https://github.com/Sikbik/fluxd-rust/releases/tag/v0.1.0",
                    "draft": False,
                }
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        draft_res = publish_release.publish(
            "refs/heads/main",
            SHA_A,
            "0.1.0\n",
            SAMPLE_CHANGELOG,
            fake_api,
            say=lambda _: None,
            draft=True,
        )
        self.assertTrue(draft_res["created"])
        self.assertTrue(draft_res["draft"])
        self.assertEqual(draft_res["release_id"], 42)
        post_payload = [c[2] for c in calls if c[0] == "POST"][0]
        self.assertTrue(post_payload["draft"])
        self.assertNotIn("make_latest", post_payload)

        fin_res = publish_release.finalize_release(
            "refs/heads/main",
            SHA_A,
            "v0.1.0",
            42,
            fake_api,
            say=lambda _: None,
        )
        self.assertTrue(fin_res["published"])
        self.assertEqual(fin_res["url"], "https://github.com/Sikbik/fluxd-rust/releases/tag/v0.1.0")
        patch_payload = [c[2] for c in calls if c[0] == "PATCH"][0]
        self.assertFalse(patch_payload["draft"])
        self.assertEqual(patch_payload["make_latest"], "true")

    def test_reuses_existing_draft_release_idempotently(self):
        def fake_api(method, path, payload=None):
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 404, {"message": "Not Found"}
            if method == "GET" and path == "releases?per_page=100&page=1":
                return 200, [
                    {
                        "id": 77,
                        "tag_name": "v0.1.0",
                        "target_commitish": SHA_A,
                        "name": "v0.1.0 - Pure-Rust Flux Full Node",
                        "body": "Version 0.1.0 introduces the pure-Rust Flux full node.\n\n### Added\n\n- **Full Sync:** Sync Flux mainnet from genesis to tip.",
                        "draft": True,
                        "html_url": "https://github.com/Sikbik/fluxd-rust/releases/edit/77",
                    }
                ]
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        res = publish_release.publish(
            "refs/heads/main",
            SHA_A,
            "0.1.0\n",
            SAMPLE_CHANGELOG,
            fake_api,
            say=lambda _: None,
            draft=True,
        )
        self.assertFalse(res["created"])
        self.assertTrue(res["draft"])
        self.assertEqual(res["release_id"], 77)

    def test_finalize_refuses_draft_without_binaries_or_checksums(self):
        def fake_api(method, path, payload=None):
            if method == "GET" and path == "git/ref/tags/v0.1.0":
                return 404, {"message": "Not Found"}
            if method == "GET" and path == "releases/42":
                return 200, {
                    "id": 42,
                    "tag_name": "v0.1.0",
                    "target_commitish": SHA_A,
                    "name": "v0.1.0 - Pure-Rust Flux Full Node",
                    "draft": True,
                    "assets": [{"name": "SHA256SUMS.txt"}],
                }
            raise AssertionError("Unexpected API call: %s %s" % (method, path))

        with self.assertRaises(publish_release.PublishError) as ctx:
            publish_release.finalize_release(
                "refs/heads/main",
                SHA_A,
                "v0.1.0",
                42,
                fake_api,
                say=lambda _: None,
            )
        self.assertIn("Refusing to publish draft release", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
