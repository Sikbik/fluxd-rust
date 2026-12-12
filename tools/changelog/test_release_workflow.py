"""Guard the order of release side effects without calling GitHub."""
from pathlib import Path
import re
import unittest


WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"


def jobs(name):
    """Read the two-space top-level job blocks used by the release workflows."""
    section = (WORKFLOWS / name).read_text(encoding="utf-8").split("\njobs:\n", 1)[1]
    return dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)", section, re.M | re.S))


class ReleaseWorkflowTests(unittest.TestCase):
    def test_container_build_jobs_keep_a_default_for_empty_overrides(self):
        dockerfile = (WORKFLOWS.parents[1] / "Dockerfile").read_text(encoding="utf-8")
        self.assertLess(dockerfile.index("ARG CARGO_BUILD_JOBS=2"),
                        dockerfile.index('--jobs "${CARGO_BUILD_JOBS:-2}"'))

    def test_only_drafts_build_and_publish(self):
        tag = jobs("release-tag.yml")
        attach = tag["attach-binaries"]
        self.assertIn("needs: tag-release", attach)
        self.assertIn("needs.tag-release.outputs.draft == 'true'", attach.split("uses:")[0])
        self.assertIn("uses: ./.github/workflows/release.yml", attach)
        self.assertIn("needs: [tag-release, attach-binaries]", tag["publish-release"])
        self.assertIn("needs.tag-release.outputs.draft == 'true'", tag["publish-release"])

    def test_attestation_and_upload_wait_for_the_packaged_linux_check(self):
        release = jobs("release.yml")
        self.assertIn("needs: build", release["parity"])
        self.assertIn("inputs.draft", release["parity"].split("uses:")[0])
        self.assertIn("uses: ./.github/workflows/parity.yml", release["parity"])
        self.assertIn("use_release_artifact: true", release["parity"])
        publish = release["publish"]
        self.assertIn("needs: [build, parity]", publish)
        self.assertIn("inputs.draft", publish.split("steps:")[0])
        for action in ("actions/attest-build-provenance@", "softprops/action-gh-release@"):
            self.assertEqual([name for name, body in release.items() if action in body], ["publish"])

    def test_parity_inputs_have_a_separate_content_keyed_cache(self):
        parity = jobs("parity.yml")["parity"]
        self.assertNotIn("cache-directories:", parity)
        self.assertIn("uses: actions/cache@", parity)
        self.assertNotIn("restore-keys:", parity)
        self.assertIn("hashFiles('scripts/parity_inputs.sh')", parity)
        self.assertLess(parity.index("uses: actions/cache@"), parity.index("scripts/parity_inputs.sh --fetch"))
