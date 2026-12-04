"""Read the previously published feeds when preparing or verifying an update."""
import argparse
import re
import xml.etree.ElementTree as ET
from pathlib import Path
import sys
from urllib.error import HTTPError
from urllib.request import urlopen

# The fixed release that holds what installed apps and servers download to update themselves (appcast.xml, the
# Sparkle .zip, the workspace manifest, its signature and the server programs). New apps and servers read it.
UPDATES = "https://github.com/conrader/swarmhub/releases/download/updates"
# Where apps and servers older than the switch look: the assets of the newest release. Read as a fallback until
# `updates` holds the files (the first release after the switch).
LEGACY = "https://github.com/conrader/swarmhub/releases/latest/download"


def read(url, *, allow_missing=False):
    try:
        with urlopen(url, timeout=30) as response:
            return response.read()
    except HTTPError as error:
        if error.code == 404 and allow_missing:
            return None
        raise


def workspace(feed, *, allow_missing=False):
    url = feed.rstrip("/") + "/workspace-manifest.json"
    manifest = read(url, allow_missing=allow_missing)
    if manifest is None:
        return None
    signature = read(url + ".sig")
    if not manifest.strip() or not signature.strip():
        raise ValueError("The published workspace manifest or signature is empty.")
    return manifest, signature


def workspace_from(feeds):
    """The published manifest and signature from the first feed that has them; None when none does (HTTP 404).

    Only a feed with neither file is passed over. Any other failure stops: an outage must not look like "nothing
    published", or a release would drop the server update, and half a pair (an upload cut short) must not make an
    older feed's manifest look current.
    """
    for feed in feeds:
        pair = workspace(feed, allow_missing=True)
        if pair is not None:
            return pair
        if read(feed.rstrip("/") + "/workspace-manifest.json.sig", allow_missing=True) is not None:
            raise ValueError(f"{feed} has a workspace manifest signature without the manifest.")
    return None


def previous_build(*feeds):
    """The build number of the newest published appcast, from the first feed that has one."""
    for feed in feeds:
        appcast = read(feed.rstrip("/") + "/appcast.xml", allow_missing=True)
        if appcast is not None:
            break
    else:
        return None
    item = ET.fromstring(appcast).find("./channel/item")
    build = item.findtext("{http://www.andymatuschak.org/xml-namespaces/sparkle}version") if item is not None else None
    if not build or not re.fullmatch(r"[0-9]+(?:\.[0-9]+)*", build):
        raise ValueError("The previous appcast has no readable build number.")
    return build


def version_numbers(version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError(f"{version!r} is not a version X.Y.Z")
    return tuple(int(part) for part in version.split("."))


def carries_legacy_feed(version, last):
    """Whether the release of `version` must still carry appcast.xml and the workspace manifest itself.

    Apps and servers from before the switch read them from the newest release (`LEGACY`). Up to and including the
    version `last` (release.sh's LEGACY_FEED_LAST), each release keeps doing so, so those installs can still update
    to a version that reads `UPDATES`.
    """
    return version_numbers(version) <= version_numbers(last)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("previous-build", help="The newest published build; the feeds are read in order").add_argument("feeds", nargs="+")
    carry = actions.add_parser("carry-workspace", help="Copy the published manifest and signature from the first feed that has them")
    carry.add_argument("output", type=Path)
    carry.add_argument("feeds", nargs="+")
    legacy = actions.add_parser("legacy-feed", help="Prints yes when VERSION still carries the old feed files, no otherwise")
    legacy.add_argument("version")
    legacy.add_argument("last")
    args = parser.parse_args()
    if args.action == "previous-build":
        print(previous_build(*args.feeds) or "")
        return
    if args.action == "legacy-feed":
        print("yes" if carries_legacy_feed(args.version, args.last) else "no")
        return
    pair = workspace_from(args.feeds)
    if pair is None:
        print("No workspace manifest is published yet (HTTP 404).")
        pair = b"", b""
    else:
        print("Carrying over the published workspace manifest and signature.")
    args.output.write_bytes(pair[0])
    args.output.with_name(args.output.name + ".sig").write_bytes(pair[1])


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, ET.ParseError) as error:
        sys.exit(f"Could not read the published release feed: {error}")
