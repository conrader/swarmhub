import hashlib
from importlib.util import module_from_spec, spec_from_file_location
from io import BytesIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError

import release_feed

spec = spec_from_file_location("published", Path(__file__).with_name("verify-published-update.py"))
published = module_from_spec(spec)
spec.loader.exec_module(published)
FEED = "https://example.test/latest/download"


def http_error(status):
    return HTTPError(FEED, status, "unavailable", {}, None)


class WorkspaceFeedTests(unittest.TestCase):
    def test_previous_build_is_unknown_only_for_a_missing_appcast(self):
        xml = b'<rss xmlns:s="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel><item><s:version>50</s:version></item></channel></rss>'
        with patch.object(release_feed, "urlopen", side_effect=[BytesIO(xml), http_error(404), http_error(503), BytesIO(b"<rss/>")]):
            self.assertEqual(release_feed.previous_build(FEED), "50")
            self.assertIsNone(release_feed.previous_build(FEED))
            with self.assertRaises(HTTPError):
                release_feed.previous_build(FEED)
            with self.assertRaisesRegex(ValueError, "build number"):
                release_feed.previous_build(FEED)

    def test_first_release_without_workspace(self):
        with patch.object(release_feed, "urlopen", side_effect=http_error(404)):
            self.assertIsNone(release_feed.workspace(FEED, allow_missing=True))
            with self.assertRaises(HTTPError):
                release_feed.workspace(FEED)

    def test_errors_never_omit_an_existing_feed(self):
        for error in [http_error(503), URLError("disconnected")]:
            with self.subTest(error=error), patch.object(release_feed, "urlopen", side_effect=error):
                with self.assertRaises(URLError):
                    release_feed.workspace(FEED, allow_missing=True)
        for signature in [http_error(404), BytesIO(b"")]:
            with self.subTest(signature=signature), patch.object(release_feed, "urlopen",
                                                                 side_effect=[BytesIO(b"{}"), signature]):
                with self.assertRaises((HTTPError, ValueError)):
                    release_feed.workspace(FEED, allow_missing=True)

    def test_the_updates_release_is_read_first_and_the_latest_release_after_it(self):
        feeds = [release_feed.UPDATES, release_feed.LEGACY]
        self.assertEqual(release_feed.UPDATES, "https://github.com/conrader/swarmhub/releases/download/updates")
        self.assertEqual(release_feed.LEGACY, "https://github.com/conrader/swarmhub/releases/latest/download")
        # The first release after the switch: `updates` has nothing yet, the newest release has the manifest.
        with patch.object(release_feed, "urlopen", side_effect=[http_error(404), http_error(404), BytesIO(b"{}"), BytesIO(b"sig")]) as fetch:
            self.assertEqual(release_feed.workspace_from(feeds), (b"{}", b"sig"))
            self.assertEqual([call.args[0] for call in fetch.call_args_list],
                             [release_feed.UPDATES + "/workspace-manifest.json", release_feed.UPDATES + "/workspace-manifest.json.sig",
                              release_feed.LEGACY + "/workspace-manifest.json",
                              release_feed.LEGACY + "/workspace-manifest.json.sig"])
        # Half a pair in `updates` (an upload cut short) stops the release instead of carrying an older manifest over.
        with patch.object(release_feed, "urlopen", side_effect=[http_error(404), BytesIO(b"sig")]):
            with self.assertRaisesRegex(ValueError, "signature without"):
                release_feed.workspace_from(feeds)
        with patch.object(release_feed, "urlopen", side_effect=[BytesIO(b"{}"), http_error(404)]):
            with self.assertRaises(HTTPError):
                release_feed.workspace_from(feeds)
        # Once `updates` has it, the older place is not asked.
        with patch.object(release_feed, "urlopen", side_effect=[BytesIO(b"{}"), BytesIO(b"sig")]) as fetch:
            self.assertEqual(release_feed.workspace_from(feeds), (b"{}", b"sig"))
            self.assertEqual(fetch.call_count, 2)
        with patch.object(release_feed, "urlopen", side_effect=http_error(404)):
            self.assertIsNone(release_feed.workspace_from(feeds))
        # An outage is never read as "nothing published here".
        with patch.object(release_feed, "urlopen", side_effect=[http_error(503)]), self.assertRaises(HTTPError):
            release_feed.workspace_from(feeds)
        xml = b'<rss xmlns:s="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel><item><s:version>51</s:version></item></channel></rss>'
        with patch.object(release_feed, "urlopen", side_effect=[http_error(404), BytesIO(xml)]) as fetch:
            self.assertEqual(release_feed.previous_build(*feeds), "51")
            self.assertEqual(fetch.call_args_list[1].args[0], release_feed.LEGACY + "/appcast.xml")
        with patch.object(release_feed, "urlopen", side_effect=[http_error(404), http_error(404)]):
            self.assertIsNone(release_feed.previous_build(*feeds))

    def test_the_newest_release_carries_the_old_feed_files_up_to_the_last_legacy_version(self):
        for version, carries in [("0.8.150", True), ("0.8.151", True), ("0.8.152", False), ("0.9.0", False), ("0.8.99", True), ("1.0.0", False)]:
            with self.subTest(version=version):
                self.assertEqual(release_feed.carries_legacy_feed(version, "0.8.151"), carries)
        with self.assertRaises(ValueError):
            release_feed.carries_legacy_feed("0.8", "0.8.151")

    def test_programs_may_come_from_the_updates_release_or_a_tagged_one(self):
        for base in ["https://github.com/conrader/swarmhub/releases/download/updates/",
                     "https://github.com/conrader/swarmhub/releases/download/v0.8.149/"]:
            self.assertTrue(published.trusted_base(base), base)
        for base in ["https://github.com/conrader/swarmhub/releases/download/updates", "https://github.com/conrader/swarmhub/releases/download/other/",
                     "https://github.com/conrader/swarmhub/releases/download/../x/", "https://example.com/updates/",
                     "https://github.com/conrader/swarmhub/releases/latest/download/"]:
            self.assertFalse(published.trusted_base(base), base)

    def test_the_installer_is_looked_for_on_the_versioned_release(self):
        self.assertEqual(published.dmg_url("https://github.com/conrader/swarmhub/releases/download/updates/SwarmHub-0.8.150.zip", "0.8.150"),
                         "https://github.com/conrader/swarmhub/releases/download/v0.8.150/SwarmHub-0.8.150.dmg")
        with self.assertRaises(ValueError):
            published.dmg_url("https://github.com/conrader/swarmhub/releases/download/updates/SwarmHub.tar", "0.8.150")

    def test_verify_carried_programs_and_reject_changed_download(self):
        base = "https://github.com/conrader/swarmhub/releases/download/v0.8.15/"
        data = b"workspace"
        asset = dict(name="server", target="aarch64-macos", size=len(data), sha256=hashlib.sha256(data).hexdigest())
        manifest = json.dumps(dict(version="0.2.13", base=base, assets=[asset])).encode()
        with tempfile.TemporaryDirectory() as scratch:
            staged = Path(scratch) / "workspace-manifest.json"
            staged.write_bytes(manifest)
            with patch.object(published, "workspace", return_value=(manifest, b"signature")), \
                    patch.object(published.subprocess, "run") as signature, \
                    patch.object(published, "urlopen", side_effect=[BytesIO(data), BytesIO(b"x" * len(data))]) as fetch:
                published.verify_workspace(FEED, "installed-key", staged)
                self.assertEqual(signature.call_args.args[0][-2:], ["signature", "installed-key"])
                fetch.assert_called_once_with(base + "server", timeout=60)
                with self.assertRaisesRegex(ValueError, "differs"):
                    published.verify_workspace(FEED, "installed-key", staged)
                staged.write_bytes(b"newer release")
                with self.assertRaisesRegex(ValueError, "staged"):
                    published.verify_workspace(FEED, "installed-key", staged)
                self.assertEqual(fetch.call_count, 2)


if __name__ == "__main__":
    unittest.main()
