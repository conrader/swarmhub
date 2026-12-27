"""scripts/release-preflight.sh on a small repository: it passes a clean one, and fails with one plain line for each
planted problem (the 0.8.150 kinds: an unpublished Browser Box image and a private host name in a test)."""
import base64
import contextlib
import io
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import unittest

import release_sync

SCRIPTS = Path(__file__).resolve().parent
DIGEST = "ghcr.io/conrader/swarmhub-browser@sha256:" + "ab" * 32


def git(root, *args):
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


class ReleasePreflightTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        root = self.root = Path(self.scratch.name) / "repo"
        (root / "scripts").mkdir(parents=True)
        for name in ("release-preflight.sh", "configure-updates.py", "build-cache.sh", "release_sync.py"):
            shutil.copy(SCRIPTS / name, root / "scripts" / name)
        (root / "Resources").mkdir()
        self.plist("1.0.0", "10")
        (root / "docs/releases").mkdir(parents=True)
        (root / "docs/releases/v1.0.0.md").write_text("- First.\n")
        (root / "README.md").write_text(
            f"## At a Glance (`v0.0.0`)\n{release_sync.START}\n{release_sync.END}\n")
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(release_sync.main(["readme"], root), 0)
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

    def fake(self, name, script):
        tool = self.bin / name
        tool.write_text("#!/bin/sh\n" + script)
        tool.chmod(0o755)

    def run_preflight(self, **env):
        environment = {key: value for key, value in os.environ.items() if not key.startswith("SWARMHUB_")}
        environment.update({"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": self.scratch.name,
                            "SWARMHUB_PREFLIGHT_SKIP": "scripts,resources,swift", "SWARMHUB_PREFLIGHT_OFFLINE": "1"})
        environment.update(env)
        # macOS's own bash 3.2 where there is one: the shell the script must survive (`set -u`, empty arrays).
        shell = "/bin/bash" if Path("/bin/bash").exists() else "bash"
        done = subprocess.run([shell, str(self.root / "scripts/release-preflight.sh")], env=environment,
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
            'let page = "https://github.com/settings/tokens/new?description=build-host-zeta-ghcr-browser-box"\n'
            f'let leaked = "{token}"\n')
        self.commit()
        code, failures, out = self.run_preflight(SWARMHUB_PRIVATE_TERMS_LIST="build-host-zeta, other-host")
        self.assertEqual(code, 1, out)
        self.assertEqual(failures, [
            "FAIL  privacy: Tests/LinkTests.swift:1 holds private word #1 of the list; remove it before the release (the release's privacy gate stops on it).",
            "FAIL  privacy: Tests/LinkTests.swift:2 holds a GitHub token; remove it before the release (the release's privacy gate stops on it).",
        ], out)
        # The word itself is never printed: the output ends up in logs and chats.
        self.assertNotIn("build-host-zeta", out)
        # The word list can also live in a file outside the repository.
        terms = Path(self.scratch.name) / "terms"
        terms.write_text("# hosts\nbuild-host-zeta\n")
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

    def test_a_readme_of_another_version_fails(self):
        readme = self.root / "README.md"
        readme.write_text(readme.read_text().replace("v1.0.0", "v0.9.0"))
        self.commit()
        code, failures, out = self.run_preflight()
        self.assertEqual(code, 1, out)
        self.assertEqual(len(failures), 1, out)
        self.assertTrue(failures[0].startswith("FAIL  version: README.md is not at v1.0.0"), out)
        self.assertIn("release_sync.py readme", failures[0])

    def test_uncommitted_changes_fail_unless_allowed(self):
        (self.root / "Tests/New.swift").write_text("let x = 1\n")
        code, failures, out = self.run_preflight()
        self.assertEqual(code, 1, out)
        self.assertTrue(failures[0].startswith("FAIL  tree: the working tree has uncommitted changes"), out)
        self.assertEqual(self.run_preflight(SWARMHUB_ALLOW_DIRTY="1")[0], 0)

    def test_a_base_git_cannot_read_fails_the_privacy_check(self):
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_BASE="v9.9.9-missing")
        self.assertEqual(code, 1, out)
        self.assertEqual(len(failures), 1, out)
        self.assertTrue(failures[0].startswith("FAIL  privacy: git could not compare with v9.9.9-missing"), out)

    def test_the_swift_step_runs_under_the_macs_bash(self):
        self.fake("swift", 'echo "swift $*" >> "$HOME/swift-args"; exit 0\n')
        self.fake("uname", 'if [ "$1" = -s ]; then echo Darwin; else /usr/bin/uname "$@"; fi\n')
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources")
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("ok    swift: swift build\n", out)
        calls = Path(self.scratch.name) / "swift-args"
        self.assertEqual(calls.read_text().splitlines(), [
            "swift build",
            "swift test --no-parallel --filter BotSwitchBenchmarkTests",
        ])
        calls.unlink()
        code, _, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources", SWARMHUB_PREFLIGHT_SWIFT="release")
        self.assertIn("ok    swift: swift build -c release", out)
        self.assertEqual(calls.read_text().splitlines(), [
            "swift build -c release",
            "swift test -c release --no-parallel --filter BotSwitchBenchmarkTests",
        ])
        self.fake("swift", "echo 'Sources/A.swift:3:1: error: cannot find X in scope'; exit 1\n")
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources")
        self.assertEqual(failures, ["FAIL  swift: swift build failed: Sources/A.swift:3:1: error: cannot find X in scope"], out)

    def test_build_cache_defaults_and_overrides(self):
        cache = Path(self.scratch.name) / "work/Swarmhub/build-cache"
        cache.mkdir(parents=True)
        cache = cache.resolve()
        cargo_target = Path(self.scratch.name) / "cargo-target-path"
        self.fake("cargo", 'printf "%s" "$CARGO_TARGET_DIR" > "$HOME/cargo-target"\n')
        self.fake("swift", 'printf "[%s]" "$@" >> "$HOME/swift-paths"; printf "\\n" >> "$HOME/swift-paths"\n')
        self.fake("uname", 'echo Darwin\n')

        def run(**env):
            calls = Path(self.scratch.name) / "swift-paths"
            calls.write_text("")
            code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources", **env)
            self.assertEqual((code, failures), (0, []), out)
            self.assertRegex(out, r"timing: checks=\d+s cargo=\d+s swift=\d+s bench=\d+s total=\d+s")
            return (Path(self.scratch.name) / "cargo-target").read_text(), calls.read_text()

        target, calls = run(CARGO_TARGET_DIR="")
        self.assertEqual(target, str(cache / "cargo-target"))
        self.assertEqual(calls.count(f"[--scratch-path][{cache / 'swift-build'}]"), 2)
        explicit_cache = cache / "path with spaces"
        target, calls = run(SWARMHUB_NO_BUILD_CACHE="1", SWARMHUB_BUILD_CACHE_DIR=str(explicit_cache),
                            CARGO_TARGET_DIR=str(cargo_target))
        self.assertEqual(target, str(cargo_target))
        self.assertEqual(calls.count(f"[--scratch-path][{explicit_cache / 'swift-build'}]"), 2)
        target, calls = run(CARGO_TARGET_DIR="", SWARMHUB_PREFLIGHT_SWIFT_FLAGS="--scratch-path /tmp/override")
        self.assertEqual(target, str(cache / "cargo-target"))
        self.assertEqual(calls.count("[--scratch-path][/tmp/override]"), 2)
        self.assertNotIn(str(cache), calls)
        target, calls = run(CARGO_TARGET_DIR="", SWARMHUB_NO_BUILD_CACHE="1")
        self.assertEqual(target, "")
        self.assertNotIn("--scratch-path", calls)

    def test_df_failure_warns_under_errexit_and_pipefail(self):
        self.fake("df", "exit 1\n")
        result = subprocess.run(
            ["/bin/bash", "-euo", "pipefail", "-c",
             'source "$1"; report_build_cache; echo continued', "bash",
             str(SCRIPTS / "build-cache.sh")],
            env={**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}",
                 "SWARMHUB_BUILD_CACHE_DIR": self.scratch.name},
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cannot determine free disk space for build cache", result.stderr)
        self.assertEqual(result.stdout.strip(), "continued")

    def test_linux_workspace_uses_cache_and_cargo_target_paths(self):
        shutil.copy(SCRIPTS / "package-workspace.sh", self.root / "scripts")
        (self.root / "scripts/workspace-manifest.py").write_text("")
        self.fake("uname", 'case "$1" in -s) echo Linux;; -m) echo x86_64;; esac\n')
        self.fake("readelf", 'test -x "$3"\n')
        self.fake("cargo", """target="${CARGO_TARGET_DIR:-target}/$5/release"
mkdir -p "$target"
cat > "$target/swarmhub-herdr" <<'PROGRAM'
#!/bin/sh
echo '{"version":"1.0.0","target":"x86_64-linux"}'
PROGRAM
chmod +x "$target/swarmhub-herdr"
""")
        environment = {key: value for key, value in os.environ.items()
                       if not key.startswith("SWARMHUB_") and key != "CARGO_TARGET_DIR"}
        environment.update(PATH=f"{self.bin}:{os.environ['PATH']}", HOME=self.scratch.name,
                           SWARMHUB_BUILD_CACHE_DIR="relative cache")
        repo = self.root.resolve()
        cache = repo / "relative cache"
        for override in ("", str(repo / "external target")):
            with self.subTest(override=override):
                result = subprocess.run(
                    ["/bin/sh", "scripts/package-workspace.sh"], cwd=repo,
                    env={**environment, "CARGO_TARGET_DIR": override}, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                target = Path(override) if override else cache / "cargo-target"
                self.assertTrue((target / "x86_64-unknown-linux-musl/release/swarmhub-herdr").is_file())
                self.assertTrue((repo / "dist/workspace/swarmhub-herdr-1.0.0-x86_64-linux").is_file())
                self.assertFalse((repo / "HerdrWorkspace/relative cache").exists())

    @unittest.skipUnless(shutil.which("zsh"), "release.sh requires zsh")
    def test_release_creates_staging_in_a_clean_checkout(self):
        source = (SCRIPTS / "release.sh").read_text()
        # Run the real staging and EXIT cleanup without signing credentials or build tools.
        staging = source[source.index("CHECKS_SECONDS=$SECONDS"):source.index("# A new workspace release")]
        result = subprocess.run(
            ["zsh", "-c", source[:source.index('[[ $# == 1')] + staging
             + 'test -d "$RELEASE_WORK" && exit 42', str(self.root / "scripts/release.sh")],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 42, result.stderr)
        self.assertTrue((self.root / ".build").is_dir())
        self.assertEqual(list((self.root / ".build").iterdir()), [])

    def test_benchmark_waits_for_cargo_and_both_build_failures_are_reported(self):
        self.fake("cargo", 'sleep 0.2; touch "$HOME/cargo-done"\n')
        self.fake("swift", 'if [ "$1" = test ]; then test -f "$HOME/cargo-done"; fi\n')
        self.fake("uname", 'echo Darwin\n')
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources")
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("ok    swift: BotSwitchBenchmarkTests", out)

        self.fake("cargo", 'echo "error: cargo failure"; exit 1\n')
        self.fake("swift", 'echo "error: swift failure"; exit 2\n')
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources")
        self.assertEqual(code, 1, out)
        self.assertEqual(failures, [
            "FAIL  cargo: cargo build --release --locked failed: error: cargo failure",
            "FAIL  swift: swift build failed: error: swift failure",
        ], out)
        self.assertNotIn("bench=", out)

    def registry(self, token_ok, code, body=""):
        # A curl that answers the token request and then the manifest request as GHCR would.
        token = """echo '{"token":"t"}'""" if token_ok else 'echo "curl: (22) The requested URL returned error: 503" >&2; exit 22'
        self.fake("curl", 'case "$*" in\n'
                  '  *ghcr.io/token*) ' + token + ' ;;\n'
                  '  *) for a in "$@"; do if [ "$prev" = -o ]; then printf %s \'' + body + '\' > "$a"; fi; prev="$a"; done; printf ' + code + ' ;;\n'
                  'esac\n')
        return self.run_preflight(SWARMHUB_PREFLIGHT_OFFLINE="", SWARMHUB_PREFLIGHT_SKIP="scripts,resources,swift,cargo")

    def test_only_a_missing_image_or_architecture_fails_the_registry_check(self):
        both = '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}},{"platform":{"os":"linux","architecture":"arm64"}}]}'
        code, failures, out = self.registry(True, "200", both)
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("is on GHCR (linux/amd64, linux/arm64)", out)
        code, failures, out = self.registry(True, "404")
        self.assertEqual(code, 1, out)
        self.assertTrue(failures[0].startswith("FAIL  image: GHCR has no image conrader/swarmhub-browser@sha256:abab"), out)
        one = '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}}]}'
        code, failures, out = self.registry(True, "200", one)
        self.assertIn("has no image for linux/arm64", failures[0], out)
        for token_ok, status, says in [(True, "500", "GHCR answered HTTP 500"), (True, "401", "GHCR answered HTTP 401"),
                                       (False, "200", "no GHCR pull token"), (True, "000", "GHCR could not be reached")]:
            code, failures, out = self.registry(token_ok, status)
            self.assertEqual((code, failures), (0, []), out)
            self.assertIn("SKIP  image: " , out)
            self.assertIn(says, out)

    def test_ios_gate_runs_when_sdk_is_present_and_skips_when_absent_or_skipped(self):
        (self.root / "Apps/iOS/SwarmHub.xcodeproj").mkdir(parents=True)
        (self.root / "Apps/iOS/SwarmHub.xcodeproj/project.pbxproj").write_text("// stub\n")
        self.commit()
        self.fake("uname", 'echo Darwin\n')
        self.fake("xcrun", 'echo "/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk"\n')
        self.fake("xcodebuild", 'printf "%s\\n" "$*" > "$HOME/xcodebuild-args"; exit 0\n')

        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources,swift,cargo")
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("ok    ios: xcodebuild build-for-testing (iOS Simulator)", out)
        self.assertRegex(out, r"timing: checks=\d+s ios=\d+s total=\d+s")
        args = (Path(self.scratch.name) / "xcodebuild-args").read_text()
        self.assertIn("-scheme SwarmHub", args)
        self.assertIn("generic/platform=iOS Simulator", args)
        self.assertIn("build-for-testing", args)

        # Skip via SWARMHUB_PREFLIGHT_SKIP=ios
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources,swift,cargo,ios")
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("SKIP  ios: left out by SWARMHUB_PREFLIGHT_SKIP", out)

        # Skip cleanly when iOS Simulator SDK is absent (e.g. CommandLineTools-only Mac)
        self.fake("xcrun", "exit 1\n")
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources,swift,cargo")
        self.assertEqual((code, failures), (0, []), out)
        self.assertIn("SKIP  ios: Xcode iOS Simulator SDK is not installed here.", out)

        # Report failure cleanly when xcodebuild fails
        self.fake("xcrun", 'echo "/SDK"\n')
        self.fake("xcodebuild", "echo 'Apps/iOS/SwarmHub/FleetTodosView.swift:12:5: error: cannot find foo in scope'; exit 65\n")
        code, failures, out = self.run_preflight(SWARMHUB_PREFLIGHT_SKIP="scripts,resources,swift,cargo")
        self.assertEqual(code, 1, out)
        self.assertEqual(failures, [
            "FAIL  ios: xcodebuild build-for-testing failed: Apps/iOS/SwarmHub/FleetTodosView.swift:12:5: error: cannot find foo in scope"
        ], out)


if __name__ == "__main__":
    unittest.main()
