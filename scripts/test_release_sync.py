"""scripts/release_sync.py: README.md and the Homebrew cask follow Resources/Info.plist, and never half-way."""
import contextlib
import hashlib
import io
from pathlib import Path
import plistlib
import tempfile
import unittest

import release_sync

README = f"""# App

## At a Glance (`v0.9.0`)

{release_sync.START}
### [SwarmHub 0.9.0](docs/releases/v0.9.0.md) *(build 9)*
- Old.
{release_sync.END}

### Earlier
- **v0.8.0:** kept
"""
CASK = '''cask "swarmhub" do
  version "0.9.0,9,000000000000"
  sha256 "00"

  url "https://example.com/v#{version.csv.first}/SwarmHub.dmg"
end
'''


class ReleaseSyncTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        (self.root / "Resources").mkdir()
        with open(self.root / "Resources/Info.plist", "wb") as file:
            plistlib.dump({"CFBundleShortVersionString": "1.0.0", "CFBundleVersion": "10"}, file)
        (self.root / "docs/releases").mkdir(parents=True)
        self.notes = self.root / "docs/releases/v1.0.0.md"
        self.notes.write_text("- One.\n- Two,\n  over two lines.\n" + "".join(f"- More {i}.\n" for i in range(9)))
        self.readme = self.root / "README.md"
        self.readme.write_text(README)

    def run_sync(self, *arguments):
        said = io.StringIO()
        with contextlib.redirect_stdout(said), contextlib.redirect_stderr(said):
            code = release_sync.main([str(argument) for argument in arguments], self.root)
        return code, said.getvalue()

    def test_the_readme_follows_the_version_and_its_notes(self):
        code, said = self.run_sync("readme", "--check")
        self.assertEqual(code, 1)
        self.assertIn("not at v1.0.0", said)
        self.assertEqual(self.readme.read_text(), README, "a check changes nothing")

        self.assertEqual(self.run_sync("readme")[0], 0)
        text = self.readme.read_text()
        self.assertIn("## At a Glance (`v1.0.0`)", text)
        self.assertIn("### [SwarmHub 1.0.0](docs/releases/v1.0.0.md) *(build 10)*\n- One.\n- Two,\n  over two lines.\n", text)
        self.assertIn("- More 2.\n", text)
        self.assertNotIn("- More 3.", text)
        self.assertNotIn("0.9.0", text)
        self.assertIn("- **v0.8.0:** kept", text)
        self.assertEqual(self.run_sync("readme", "--check")[0], 0)
        self.assertEqual(self.run_sync("readme"), (0, "README.md is up to date.\n"))

        self.notes.write_text("- Another first bullet.\n")
        self.assertEqual(self.run_sync("readme", "--check")[0], 1)

    def test_a_readme_or_notes_it_cannot_place_are_left_alone(self):
        for broken in (README.replace(release_sync.END, ""), README.replace("## At a Glance (`v0.9.0`)", "")):
            self.readme.write_text(broken)
            self.assertEqual(self.run_sync("readme")[0], 1)
            self.assertEqual(self.readme.read_text(), broken)
        self.readme.write_text(README)
        self.notes.unlink()
        code, said = self.run_sync("readme")
        self.assertEqual(code, 1)
        self.assertIn("v1.0.0.md is missing", said)

    def test_the_cask_gets_the_released_dmg(self):
        cask = self.root / "swarmhub.rb"
        cask.write_text(CASK)
        dmg = self.root / "SwarmHub-1.0.0-10-0123456789ab-x86_64-arm64.dmg"
        dmg.write_bytes(b"image")
        self.assertEqual(self.run_sync("cask", dmg, "--cask", cask), (0, "Updated swarmhub.rb.\n"))
        text = cask.read_text()
        self.assertIn('  version "1.0.0,10,0123456789ab"\n', text)
        self.assertIn(f'  sha256 "{hashlib.sha256(b"image").hexdigest()}"\n', text)
        self.assertIn('v#{version.csv.first}', text)

        # Another version, a build from a changed tree, or a cask it does not know changes nothing.
        for name in ("SwarmHub-1.0.1-11-0123456789ab-x86_64-arm64.dmg", "SwarmHub-1.0.0-10-0123456789ab-dirty-x86_64-arm64.dmg"):
            (self.root / name).write_bytes(b"image")
            self.assertEqual(self.run_sync("cask", self.root / name, "--cask", cask)[0], 1)
        self.assertEqual(cask.read_text(), text)
        cask.write_text("cask do\nend\n")
        self.assertEqual(self.run_sync("cask", dmg, "--cask", cask)[0], 1)
        self.assertEqual(cask.read_text(), "cask do\nend\n")


if __name__ == "__main__":
    unittest.main()
