from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta, timezone
import importlib.util
from io import StringIO
import json
from pathlib import Path
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("ui-usage-summary.py")
spec = importlib.util.spec_from_file_location("ui_usage_summary", SCRIPT)
usage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(usage)
NOW = datetime(2026, 12, 28, 12, tzinfo=timezone.utc)


class Log:
    """A synthetic log: each call adds one line, some seconds after the one before."""

    def __init__(self, start):
        self.at, self.lines = start, []

    def add(self, event, after=5.0, **fields):
        self.at += timedelta(seconds=after)
        stamp = self.at.strftime("%Y-%m-%dT%H:%M:%S.") + f"{self.at.microsecond // 1000:03d}Z"
        self.lines.append(json.dumps({"ts": stamp, "event": event, **fields}))

    def view(self, origin, target, seconds, **fields):
        self.add("view_switch", after=seconds, **{"from": origin, "to": target, "duration_ms": int(seconds * 1000), **fields})

    def click(self, control="content", pane="details", region="top_right", after=5.0, reason=None):
        self.add("click", after=after, control=control, pane=pane, region=region, **({"dead_click": True, "reason": reason} if reason else {}))


def friction(days=(1, 2, 3, 4)):
    lines = []
    for day in days:
        log = Log(NOW - timedelta(days=day))
        log.view("chat", "todos", 1500)
        for _ in range(2):
            log.view("todos", "chat", 6)
            log.view("chat", "todos", 60)
        log.view("todos", "chat", 400)
        for _ in range(3):
            log.click(reason="no_target")
        log.click("chat.bot.edit", reason="no_effect")
        for gap in (5, 0.3, 0.3, 0.3):
            log.click("chat.bot.edit", after=gap)
        log.add("scroll", pane="chat", direction="up", events_count=300, pages=9.0, reversals=2, duration_ms=4000)
        log.add("typing_session", field="composer", duration_ms=9000, sent=False, end="left")
        log.add("typing_session", after=3600, field="composer", duration_ms=4000, sent=True, end="sent")
        log.add("typing_session", field="composer", duration_ms=5000, sent=False, end="idle")
        log.add("typing_session", after=300, field="composer", duration_ms=1000, sent=True, end="sent")
        log.add("shortcut", keys="cmd_k", command="quickSwitcher")
        lines += log.lines
    return lines


class SummaryTests(unittest.TestCase):
    def run_script(self, lines, *arguments):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "ui-usage.jsonl"
            if lines is not None:
                path.write_text("\n".join(lines) + "\n", encoding="utf-8")
            out, err = StringIO(), StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                code = usage.main(["--file", str(path), *arguments], now=NOW)
            return code, out.getvalue(), err.getvalue()

    def signals(self, lines, *arguments):
        code, out, _ = self.run_script(lines, "--json", "--top", "50", *arguments)
        self.assertEqual(code, 0)
        return json.loads(out)["signals"]

    def test_every_kind_of_friction_is_found_and_ranked(self):
        found = self.signals(friction())
        self.assertEqual({item["kind"] for item in found}, {"dead_click", "rage_click", "ping_pong", "long_scroll", "abandoned_draft", "never_used"})
        self.assertEqual([item["impact"] for item in found], sorted((item["impact"] for item in found), reverse=True))
        counts = {(item["kind"], item["key"]): item["count"] for item in found}
        self.assertEqual(counts["dead_click", "details/content/top_right/no_target"], 12)
        self.assertEqual(counts["rage_click", "details/chat.bot.edit/top_right"], 4, "four quick clicks are one burst")
        self.assertEqual(counts["ping_pong", "chat<>todos"], 8)
        self.assertEqual(counts["abandoned_draft", "composer"], 4, "a draft sent five minutes later is not abandoned")
        for item in found:
            self.assertTrue(item["change"] and item["check"] and item["evidence"], item)

    def test_the_report_proposes_and_plans(self):
        code, out, _ = self.run_script(friction())
        self.assertEqual(code, 0)
        for part in ("## Changes, most useful first", "- **Signal:**", "- **Change:**", "- **Start in:** `Sources/AgentApp/", "## Plan", "- [ ] ", "Done when next week shows"):
            self.assertIn(part, out)
        self.assertNotIn("| ---", out, "pointers, not a table of numbers")

    def test_a_named_control_points_at_its_line(self):
        rage = next(item for item in self.signals(friction()) if item["kind"] == "rage_click")
        path, _, line = rage["where"].partition(":")
        self.assertIn('"chat.bot.edit"', (usage.REPO / path).read_text(encoding="utf-8").splitlines()[int(line) - 1])

    def test_the_week_before_is_compared(self):
        older = friction(days=(9,))
        dead = next(item for item in self.signals(friction() + older) if item["key"] == "details/content/top_right/no_target")
        self.assertEqual((dead["count"], dead["before"]), (12, 3))
        bounce = next(item for item in self.signals(friction() + older) if item["kind"] == "ping_pong")
        self.assertEqual(bounce["before"], "below the threshold", "two returns are too few to report, but they are not none")
        self.assertIsNone(self.signals(friction())[0]["before"])

    def test_days_limits_what_is_read(self):
        self.assertEqual(self.run_script(friction(days=(9,)))[0], 1)
        self.assertEqual(self.run_script(friction(days=(9,)), "--days", "10")[0], 0)

    def test_calm_use_proposes_nothing(self):
        log = Log(NOW - timedelta(days=1))
        log.view("chat", "todos", 100)
        log.click("new_bot", "sidebar")
        code, out, _ = self.run_script(log.lines)
        self.assertEqual(code, 0)
        self.assertIn("Nothing to change on this evidence", out)
        self.assertNotIn("never", out, "one short day does not show what is unused")

    def test_double_clicks_and_details_tabs_are_not_misread(self):
        log = Log(NOW - timedelta(days=1))
        for _ in range(5):
            log.click("search", "sidebar")
            log.click("search", "sidebar", after=0.2)
            # A tab change of Details between two views does not hide the return.
            log.view("chat", "todos", 100)
            log.view("details_tab", "details_tab", 3, tab="model", from_tab="overview")
            log.view("todos", "chat", 5)
        self.assertEqual([item["kind"] for item in self.signals(log.lines)], ["ping_pong"])

    def test_damaged_lines_and_a_missing_log(self):
        code, out, _ = self.run_script(friction() + ['{"ts":"2026-12-2', "[]", '{"event":"click"}'])
        self.assertEqual(code, 0)
        self.assertIn("3 damaged lines skipped", out)
        code, _, err = self.run_script(None)
        self.assertEqual(code, 1)
        self.assertIn("Settings > About > Diagnostics", err)

    def test_the_files_it_points_at_exist(self):
        for name in usage.FILES.values():
            self.assertTrue((usage.REPO / usage.VIEWS / name).is_file(), name)


if __name__ == "__main__":
    unittest.main()
