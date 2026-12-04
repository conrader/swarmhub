"""scripts/release-preflight.sh on a small repository: it passes a clean one, and fails with one plain line for each
planted problem (the 0.8.150 kinds: an unpublished Browser Box image and a private host name in a test)."""
import base64
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
DIGEST = "ghcr.io/conrader/swarmhub-browser@sha256:" + "ab" * 32


def git(root, *args):
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


class ReleasePreflightTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        root = self.root = Path(self.scratch.name) / "repo"
        (root / "scripts").mkdir(parents=True)
        for name in ("release-preflight.sh", "configure-updates.py"):
            shutil.copy(SCRIPTS / name, root / "scripts" / name)
        (root / "Resources").mkdir()
        self.plist("1.0.0", "10")
        (root / "docs/releases").mkdir(parents=True)
        (root / "docs/releases/v1.0.0.md").write_text("- First.\n")
        (root / "HerdrWorkspace/browser-box").mkdir(parents=True)
        (root / "HerdrWorkspace/browser-box/IMAGE").write_text(DIGEST + "\n")
        (root / "Tests").mkdir()
        (root / "Tests/LinkTests.swift").write_text('let page = "https://example.com"\n')
        git(root, "init", "-q")
        git(root, "add", "-A")
        git(root, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "release")
        git(root, "tag", "v1.0.0")
        # A cargo that fails as a release build that panics in build.rs would; replaced per test where needed.
        self.bin = Path(self.scratch.name) / "bin"
        self.bin.mkdir()
        self.cargo(ok=True)

    def tearDown(self):
        self.scratch.cleanup()

    def plist(self, version, build):
        info = {"CFBundleShortVersionString": version, "CFBundleVersion": build,
                "SUFeedURL": "https://example.com/appcast.xml", "SUVerifyUpdateBeforeExtraction": True,
                "SUPublicEDKey": base64.b64encode(b"k" * 32).decode()}
        with open(self.root / "Resources/Info.plist", "wb") as file:
            plistlib.dump(info, file)

    def cargo(self, ok):
        fake = self.bin / "cargo"
        fake.write_text("#!/bin/sh\n" + ("exit 0\n" if ok else
            "echo '   Compiling swarmhub-herdr v0.2.70'\n"
            "echo \"thread 'main' panicked at build.rs:121:5: browser-box/IMAGE must pin ghcr.io/conrader/swarmhub-browser\"\n"
            "echo 'error: failed to run custom build command for `swarmhub-herdr`'\nexit 101\n"))
        fake.chmod(0o755)

    def run_preflight(self, **env):
        environment = {key: value for key, value in os.environ.items() if not key.startswith("SWARMHUB_")}
        environment.update({"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": self.scratch.name,
                            "SWARMHUB_PREFLIGHT_SKIP": "scripts,resources,swift", "SWARMHUB_PREFLIGHT_OFFLINE": "1"})
        environment.update(env)
        done = subprocess.run(["bash", str(self.root / "scripts/release-preflight.sh")], env=environment,
                              capture_output=True, text=True)
        return done.returncode, [line for line in done.stdout.splitlines() if line.startswith("FAIL")], done.stdout

    def commit(self):
        git(self.root, "add", "-A")
        git(self.root, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "change")

    def test_a_clean_commit_passes(self):
        code, failures, out = self.run_preflight()
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("a release would build from this commit", out)

    def test_an_unpublished_browser_box_image_fails_like_0_8_150(self):
        (self.root / "HerdrWorkspace/browser-box/IMAGE").write_text("local/swarmhub-browser:dev\n")
        self.cargo(ok=False)
        self.commit()
        code, failures, out = self.run_preflight()
        self.assertEqual(code, 1, out)
        self.assertEqual(len(failures), 2, out)
        self.assertTrue(failures[0].startswith("FAIL  image: HerdrWorkspace/browser-box/IMAGE is 'local/swarmhub-browser:dev'"), out)
        self.assertIn("FAIL  cargo: cargo build --release --locked failed: thread 'main' panicked at build.rs", out)
        self.assertIn("Do not merge into main", out)

    def test_a_private_host_name_or_a_secret_added_since_the_release_fails(self):
        token = "ghp_" + "A1b2C3d4" * 5
        (self.root / "Tests/LinkTests.swift").write_text(
            'let page = "https://github.com/settings/tokens/new?description=serwerDMT-ghcr-browser-box"\n'
            f'let leaked = "{token}"\n')
        self.commit()
        code, failures, out = self.run_preflight(SWARMHUB_PRIVATE_TERMS_LIST="serwerDMT, other-host")
        self.assertEqual(code, 1, out)
        self.assertEqual(failures, [
            "FAIL  privacy: Tests/LinkTests.swift:1 holds the private word 'serwerDMT'; remove it before the release (the release's privacy gate stops on it).",
            "FAIL  privacy: Tests/LinkTests.swift:2 holds a GitHub token; remove it before the release (the release's privacy gate stops on it).",
        ], out)
        # The word list can also live in a file outside the repository.
        terms = Path(self.scratch.name) / "terms"
        terms.write_text("# hosts\nserwerDMT\n")
        code, failures, _ = self.run_preflight(SWARMHUB_PRIVATE_TERMS=str(terms))
        self.assertEqual((code, len(failures)), (1, 2))

    def test_a_raised_version_needs_notes_and_a_raised_build(self):
        self.plist("1.0.1", "10")
        self.commit()
        code, failures, out = self.run_preflight()
        self.assertEqual(code, 1, out)
        self.assertEqual([line.split(";")[0] for line in failures], [
            "FAIL  version: docs/releases/v1.0.1.md is missing or empty",
            "FAIL  version: the version is raised to 1.0.1 but CFBundleVersion 10 is not above 10 of v1.0.0",
        ], out)

    def test_uncommitted_changes_fail_unless_allowed(self):
        (self.root / "Tests/New.swift").write_text("let x = 1\n")
        code, failures, out = self.run_preflight()
        self.assertEqual(code, 1, out)
        self.assertTrue(failures[0].startswith("FAIL  tree: the working tree has uncommitted changes"), out)
        self.assertEqual(self.run_preflight(SWARMHUB_ALLOW_DIRTY="1")[0], 0)


if __name__ == "__main__":
    unittest.main()
