#!/usr/bin/env python3
"""Unit tests for tools/changelog/changelog.py."""

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import changelog  # noqa: E402


VALID_V1 = """# Changelog

## [0.1.0] - 2026-12-10 - Initial Pure-Rust Release

Version 0.1.0 establishes the pure-Rust Flux node baseline.

### Added

- **Full Sync:** Sync Flux mainnet from genesis with full consensus validation.
"""

VALID_V2 = """# Changelog

## [0.2.0] - 2026-12-12 - Tor Mesh and Privacy

Version 0.2.0 adds automatic Tor onion services and encrypted peer transport.

### Added

- **Tor Hidden Services:** Automatically create a Tor v3 onion endpoint for inbound peers.

## [0.1.0] - 2026-12-10 - Initial Pure-Rust Release

Version 0.1.0 establishes the pure-Rust Flux node baseline.

### Added

- **Full Sync:** Sync Flux mainnet from genesis with full consensus validation.
"""


class ChangelogValidationTests(unittest.TestCase):
    def test_valid_single_and_multi_release(self):
        self.assertEqual(changelog.validate("0.1.0\n", VALID_V1), [])
        self.assertEqual(changelog.validate("0.2.0\n", VALID_V2), [])

    def test_rejects_version_mismatch_and_invalid_semver(self):
        errs = changelog.validate("0.2.0\n", VALID_V1)
        self.assertTrue(any("does not match top CHANGELOG.md heading" in e for e in errs))
        errs_bad = changelog.validate("v0.1.0\n", VALID_V1)
        self.assertTrue(any("strict MAJOR.MINOR.PATCH" in e for e in errs_bad))

    def test_rejects_style_violations(self):
        bad_dash = VALID_V1.replace("full consensus", "full — consensus")
        self.assertTrue(any("em dash" in e for e in changelog.validate("0.1.0\n", bad_dash)))

        bad_cliche = VALID_V1.replace("full consensus", "seamless consensus")
        self.assertTrue(any("cliche" in e for e in changelog.validate("0.1.0\n", bad_cliche)))

        bad_jargon = VALID_V1.replace("full consensus", "tokio consensus")
        self.assertTrue(any("engineering jargon" in e for e in changelog.validate("0.1.0\n", bad_jargon)))

        bad_todo = VALID_V1.replace("full consensus", "TODO consensus")
        self.assertTrue(any("placeholder" in e for e in changelog.validate("0.1.0\n", bad_todo)))

    def test_rejects_subsection_order_and_empty_sections(self):
        bad_order = VALID_V1 + "\n### Fixed\n\n- **Sync:** Fixed stall.\n\n### Updated\n\n- **TUI:** Updated layout.\n"
        errs = changelog.validate("0.1.0\n", bad_order)
        self.assertTrue(any("out of order" in e for e in errs))

    def test_require_entry_and_bump_rules_for_development_and_main(self):
        # PR into main requires VERSION > main
        errs_same = changelog.validate(
            "0.1.0\n",
            VALID_V1,
            base_version_text="0.1.0\n",
            base_changelog_text=VALID_V1,
            require_bump=True,
        )
        self.assertTrue(any("matches base VERSION" in e for e in errs_same))

        # Valid PR into main from development
        self.assertEqual(
            changelog.validate(
                "0.2.0\n",
                VALID_V2,
                base_version_text="0.1.0\n",
                base_changelog_text=VALID_V1,
                require_bump=True,
            ),
            [],
        )

        # PR into development requires a new or updated bullet
        errs_no_bullet = changelog.validate(
            "0.2.0\n",
            VALID_V2,
            base_version_text="0.2.0\n",
            base_changelog_text=VALID_V2,
            main_version_text="0.1.0\n",
            main_changelog_text=VALID_V1,
            require_entry=True,
        )
        self.assertTrue(any("add or update at least one bullet" in e for e in errs_no_bullet))

        # Adding a bullet under [0.2.0] passes development PR check
        v2_plus = VALID_V2.replace(
            "- **Tor Hidden Services:** Automatically create a Tor v3 onion endpoint for inbound peers.\n",
            "- **Tor Hidden Services:** Automatically create a Tor v3 onion endpoint for inbound peers.\n"
            "- **Encrypted P2P:** Support BIP 324 encrypted transport between compatible nodes.\n",
        )
        self.assertEqual(
            changelog.validate(
                "0.2.0\n",
                v2_plus,
                base_version_text="0.2.0\n",
                base_changelog_text=VALID_V2,
                main_version_text="0.1.0\n",
                main_changelog_text=VALID_V1,
                require_entry=True,
            ),
            [],
        )

    def test_in_place_promotion_from_patch_to_minor(self):
        v1_1 = VALID_V2.replace("0.2.0", "0.1.1")
        promoted = changelog.promote_top_section(v1_1, "0.1.1", "0.2.0", "2026-12-13", "Feature Release")
        self.assertIn("## [0.2.0] - 2026-12-13 - Feature Release", promoted)
        self.assertIn("Version 0.2.0 adds automatic Tor onion services", promoted)
        self.assertEqual(
            changelog.validate(
                "0.2.0\n",
                promoted + "\n",
                base_version_text="0.1.1\n",
                base_changelog_text=v1_1,
                main_version_text="0.1.0\n",
                main_changelog_text=VALID_V1,
            ),
            [],
        )

    def test_rejects_mutating_already_shipped_release(self):
        mutated = VALID_V2.replace("Sync Flux mainnet from genesis", "Edited shipped bullet")
        errs = changelog.validate(
            "0.2.0\n",
            mutated,
            base_version_text="0.1.0\n",
            base_changelog_text=VALID_V1,
            main_version_text="0.1.0\n",
            main_changelog_text=VALID_V1,
            require_entry=True,
        )
        self.assertTrue(any("modified already-shipped release [0.1.0]" in e for e in errs))

    def test_bump_semver_variants(self):
        self.assertEqual(changelog.bump_semver("0.1.0", "patch"), "0.1.1")
        self.assertEqual(changelog.bump_semver("0.1.0", "minor"), "0.2.0")
        self.assertEqual(changelog.bump_semver("0.1.0", "major"), "1.0.0")
        self.assertEqual(changelog.bump_semver("0.1.0", "0.3.2"), "0.3.2")
        with self.assertRaises(ValueError):
            changelog.bump_semver("0.2.0", "0.1.9")

    def test_git_show_optional_blocks_escaping_symlink(self):
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=tmp, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=tmp, check=True)
            os.symlink("/etc/passwd", os.path.join(tmp, "VERSION"))
            subprocess.run(["git", "add", "VERSION"], cwd=tmp, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "add symlink"], cwd=tmp, check=True)
            with self.assertRaises(RuntimeError):
                changelog.git_show_optional("HEAD", "VERSION", cwd=tmp)

    def test_git_helpers_reject_leading_dash_option_injection(self):
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=tmp, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=tmp, check=True)
            with open(os.path.join(tmp, "VERSION"), "w", encoding="utf-8") as handle:
                handle.write("0.1.0\n")
            subprocess.run(["git", "add", "VERSION"], cwd=tmp, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=tmp, check=True)

            # Leading-dash remotes must be rejected before invoking git fetch (blocking --upload-pack injection).
            marker = os.path.join(tmp, "pwned")
            ok, detail = changelog._git_fetch_main_ref_result(
                "--upload-pack=touch %s" % marker,
                cwd=tmp,
            )
            self.assertFalse(ok)
            self.assertIn("invalid git remote", detail)
            self.assertFalse(os.path.exists(marker))

            # Leading-dash local_ref must also be rejected.
            ok_ref, detail_ref = changelog._git_fetch_main_ref_result(
                "origin",
                local_ref="--all",
                cwd=tmp,
            )
            self.assertFalse(ok_ref)
            self.assertIn("invalid local git ref", detail_ref)

            # Leading-dash refs must be rejected by _git_ref_exists, git_show_optional, and git_changed_files.
            self.assertFalse(changelog._git_ref_exists("--all", cwd=tmp))
            with self.assertRaises(RuntimeError):
                changelog.git_show_optional("--all", "VERSION", cwd=tmp)
            self.assertEqual(changelog.git_changed_files("--output=" + marker, "HEAD", cwd=tmp), [])
            self.assertFalse(os.path.exists(marker))

    def test_cargo_workspace_version_validation_and_bump_sync(self):
        with tempfile.TemporaryDirectory() as tmp:
            version_path = os.path.join(tmp, "VERSION")
            changelog_path = os.path.join(tmp, "CHANGELOG.md")
            cargo_path = os.path.join(tmp, "Cargo.toml")
            lock_path = os.path.join(tmp, "Cargo.lock")
            member_dir = os.path.join(tmp, "crates", "node")
            os.makedirs(member_dir, exist_ok=True)
            member_cargo = os.path.join(member_dir, "Cargo.toml")

            with open(version_path, "w", encoding="utf-8") as handle:
                handle.write("0.1.0\n")
            with open(changelog_path, "w", encoding="utf-8") as handle:
                handle.write(VALID_V1)
            with open(cargo_path, "w", encoding="utf-8") as handle:
                handle.write(
                    '[workspace]\nmembers = [\n  "crates/node",\n]\n\n'
                    '[workspace.package]\nversion = "0.1.0" # synced\nedition = "2021"\n'
                )
            with open(member_cargo, "w", encoding="utf-8") as handle:
                handle.write('[package]\nname = "fluxd"\nversion.workspace = true\n')
            with open(lock_path, "w", encoding="utf-8") as handle:
                handle.write(
                    'version = 4\n\n'
                    '[[package]]\nname = "fluxd"\nversion = "0.1.0"\n\n'
                    '[[package]]\nname = "fluxd"\nversion = "0.0.1"\n'
                    'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
                )

            # Matching workspace manifests and Cargo.lock pass cleanly.
            self.assertEqual(changelog.validate_cargo_workspace_version("0.1.0", cargo_path), [])

            # Workspace version drift is rejected.
            errs_ws = changelog.validate_cargo_workspace_version("0.1.1", cargo_path)
            self.assertTrue(any("[workspace.package] version (0.1.0) does not match VERSION (0.1.1)" in e for e in errs_ws))
            self.assertTrue(any("Cargo.lock package 'fluxd' has version 0.1.0, expected 0.1.1" in e for e in errs_ws))

            # Hardcoded stale member crate version is rejected.
            with open(member_cargo, "w", encoding="utf-8") as handle:
                handle.write('[package]\nname = "fluxd"\nversion = "0.0.9"\n')
            errs_member = changelog.validate_cargo_workspace_version("0.1.0", cargo_path)
            self.assertTrue(any("pins version 0.0.9" in e for e in errs_member))

            # Restore workspace inheritance and run cmd_bump end-to-end.
            with open(member_cargo, "w", encoding="utf-8") as handle:
                handle.write('[package]\nname = "fluxd"\nversion.workspace = true\n')
            with contextlib.redirect_stdout(io.StringIO()):
                rc = changelog.main(
                    [
                        "--version-file",
                        version_path,
                        "--changelog-file",
                        changelog_path,
                        "--cargo-toml",
                        cargo_path,
                        "bump",
                        "patch",
                        "--title",
                        "Synced Workspace Version",
                        "--date",
                        "2026-12-11",
                        "--summary",
                        "Version 0.1.1 keeps binary versions aligned with releases.",
                    ]
                )
            self.assertEqual(rc, 0)
            with open(version_path, "r", encoding="utf-8") as handle:
                self.assertEqual(handle.read().strip(), "0.1.1")
            with open(cargo_path, "r", encoding="utf-8") as handle:
                updated_cargo = handle.read()
                self.assertIn('version = "0.1.1" # synced', updated_cargo)
            with open(lock_path, "r", encoding="utf-8") as handle:
                updated_lock = handle.read()
                self.assertIn('name = "fluxd"\nversion = "0.1.1"\n', updated_lock)
                # External registry package with source = ... must remain untouched.
                self.assertIn(
                    'name = "fluxd"\nversion = "0.0.1"\nsource = "registry+https://github.com/rust-lang/crates.io-index"',
                    updated_lock,
                )
            self.assertEqual(changelog.validate_cargo_workspace_version("0.1.1", cargo_path), [])

    def test_cargo_workspace_rejects_escaping_member_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            cargo_path = os.path.join(tmp, "Cargo.toml")
            with open(cargo_path, "w", encoding="utf-8") as handle:
                handle.write(
                    '[workspace]\nmembers = ["../outside"]\n\n'
                    '[workspace.package]\nversion = "0.1.0"\n'
                )
            errs = changelog.validate_cargo_workspace_version("0.1.0", cargo_path)
            self.assertTrue(any("escapes workspace root" in e for e in errs))


if __name__ == "__main__":
    unittest.main()
