"""Keep what people read about the newest version in step with Resources/Info.plist.

    python3 scripts/release_sync.py readme            write the version and its highlights into README.md
    python3 scripts/release_sync.py readme --check    fail when README.md is behind (the release preflight runs this)
    python3 scripts/release_sync.py cask <dmg> --cask <swarmhub.rb>
                                                      put a released DMG's version and checksum into the Homebrew cask

The README's text comes from docs/releases/v<version>.md, so it never claims a feature for the wrong version. The cask
lives in its own repository (conrader/homebrew-swarmhub); scripts/release.sh prints the commands that update it.
"""
import argparse
import hashlib
from pathlib import Path
import plistlib
import re
import sys

ROOT = Path(__file__).resolve().parent.parent
HEADLINE = re.compile(r"^## At a Glance \(`v[^`]*`\)$", re.MULTILINE)
START = "<!-- latest-release: written by scripts/release_sync.py -->"
END = "<!-- /latest-release -->"
HIGHLIGHTS = 5
# scripts/package-release.sh names the archive: version, build number, commit, architectures.
DMG = re.compile(r"SwarmHub-(\d+\.\d+\.\d+)-(\d+)-([0-9a-f]{12})-x86_64-arm64\.dmg")


class Problem(Exception):
    pass


def version(root):
    with open(root / "Resources/Info.plist", "rb") as file:
        info = plistlib.load(file)
    return info["CFBundleShortVersionString"], info["CFBundleVersion"]


def highlights(notes):
    """The first bullets of the release notes, each with its continuation lines."""
    found = []
    for line in notes.splitlines():
        if line.startswith("- "):
            found.append([line])
        elif found and line.startswith("  ") and line.strip():
            found[-1].append(line)
        elif line.strip() and found:
            break
    return "\n".join("\n".join(bullet) for bullet in found[:HIGHLIGHTS])


def readme(root, text):
    """README.md's text for the version in Info.plist."""
    number, build = version(root)
    page = f"docs/releases/v{number}.md"
    try:
        notes = (root / page).read_text(encoding="utf-8")
    except FileNotFoundError:
        raise Problem(f"{page} is missing; write the release notes first.") from None
    if len(HEADLINE.findall(text)) != 1:
        raise Problem("README.md needs exactly one line like: ## At a Glance (`v1.2.3`)")
    if text.count(START) != 1 or text.count(END) != 1 or text.index(START) > text.index(END):
        raise Problem(f"README.md needs one block between {START} and {END}")
    bullets = highlights(notes)
    if not bullets:
        raise Problem(f"{page} has no bullets (lines that start with '- ') for README.md.")
    block = f"{START}\n### [SwarmHub {number}]({page}) *(build {build})*\n{bullets}\n\n[Everything in {number}]({page})\n"
    text = HEADLINE.sub(f"## At a Glance (`v{number}`)", text)
    return text[:text.index(START)] + block + text[text.index(END):]


def cask(root, text, dmg):
    """The cask's text for a released DMG. Its version line is `version,build,commit`, as its download address needs."""
    name = DMG.fullmatch(dmg.name)
    if not name:
        raise Problem(f"{dmg.name} is not named like a release: SwarmHub-<version>-<build>-<commit>-x86_64-arm64.dmg")
    if name.group(1, 2) != version(root):
        raise Problem(f"{dmg.name} is not the version in Resources/Info.plist ({' build '.join(version(root))}).")
    digest = hashlib.sha256()
    with open(dmg, "rb") as file:
        while part := file.read(1024 * 1024):
            digest.update(part)
    for key, value in (("version", ",".join(name.groups())), ("sha256", digest.hexdigest())):
        text, count = re.subn(rf'^(\s*{key} )"[^"]*"$', rf'\g<1>"{value}"', text, flags=re.MULTILINE)
        if count != 1:
            raise Problem(f"The cask needs exactly one line like: {key} \"…\"")
    return text


def main(arguments=None, root=ROOT):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    page = commands.add_parser("readme")
    page.add_argument("--check", action="store_true", help="change nothing; exit 1 when README.md is behind")
    brew = commands.add_parser("cask")
    brew.add_argument("dmg", type=Path)
    brew.add_argument("--cask", type=Path, required=True, help="swarmhub.rb in a checkout of conrader/homebrew-swarmhub")
    options = parser.parse_args(arguments)
    path = root / "README.md" if options.command == "readme" else options.cask
    try:
        old = path.read_text(encoding="utf-8")
        new = readme(root, old) if options.command == "readme" else cask(root, old, options.dmg)
        if new == old:
            print(f"{path.name} is up to date.")
        elif options.command == "readme" and options.check:
            raise Problem(f"README.md is not at v{version(root)[0]} and its release notes; run python3 scripts/release_sync.py readme and commit it.")
        else:
            path.write_text(new, encoding="utf-8")
            print(f"Updated {path.name}.")
    except (Problem, OSError) as problem:
        print(problem, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
