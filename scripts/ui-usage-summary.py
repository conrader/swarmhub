#!/usr/bin/env python3
"""Turn the Mac app's local interaction log into UI changes worth making, most useful first.

Reads ~/Library/Application Support/SwarmHub/ui-usage.jsonl (switch it on in Settings > About > Diagnostics) and prints
what gets in the way, what to change, where in the source, and how next week's log will show that it worked.
Everything stays on this Mac: the script reads one file and opens no connection.
"""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import re
from statistics import median
import sys

LOG = Path.home() / "Library/Application Support/SwarmHub/ui-usage.jsonl"
REPO = Path(__file__).resolve().parent.parent

# Everything there is to use. UIInteractionLogTests compares these with the app's source.
PLACES = ("chat", "inbox", "todos", "board", "integrations", "activity", "settings")
DETAILS_TABS = ("overview", "todos", "approvals", "model", "team", "skills", "media", "routines", "desktop")
SETTINGS_PANES = ("general", "appearance", "notifications", "servers", "fleetNotes", "vault", "updates", "whatsNew", "about")
COMMANDS = ("settings", "integrations", "newAgent", "newGroup", "importTemplate", "quickSwitcher", "activity", "usage",
            "recordings", "toggleSidebar", "toggleInfo", "hiddenChats", "liveTerminals", "overview", "todos", "media",
            "members", "model", "team", "routines", "skills", "previousChat", "nextChat", "agentSettings", "voiceMessage",
            "stopResponse", "keyboardShortcuts")
ALWAYS_VISIBLE = ("new_bot", "search", "sidebar_settings", "hide_sidebar", "meeting_recorder", "composer_voice", "composer_model")

# The command that opens a view, so a view always opened with the mouse can be told from one opened by key.
COMMAND_FOR = {"integrations": "integrations", "activity": "activity", "settings": "settings",
               **{"details_tab:" + tab: tab for tab in ("overview", "todos", "media", "model", "team", "routines", "skills")}}

VIEWS = "Sources/AgentApp/Views/"
FILES = {"sidebar": "SidebarView.swift", "chat": "ChatView.swift", "composer": "ComposerView.swift", "details": "InfoPanel.swift",
         "details_tab": "InfoPanelTabs.swift", "inbox": "WorkspaceActivityView.swift", "todos": "FleetTodosView.swift",
         "board": "FleetMessageBoardView.swift", "integrations": "IntegrationsHubView.swift", "activity": "WorkspaceActivityView.swift",
         "settings": "SettingsView.swift"}
NAMES = {"inbox": "Needs attention", "board": "Message Board", "details": "Details", "details_tab": "Details", "todos": "Todos",
         "composer": "the composer", "sidebar": "the sidebar", "chat": "the chat", "integrations": "Integrations",
         "activity": "Activity", "settings": "Settings", "other_window": "another window or sheet"}
UNNAMED = {"content", "button", "popup", "checkbox", "radio", "menu", "tab", "link", "disclosure", "segments", "switch",
           "text", "text_field"}

# Rough seconds one occurrence costs. They only order the list; change them here when the order feels wrong.
COST = {"dead_click": 3, "rage_click": 8, "ping_pong": 5, "long_scroll": 6, "abandoned_draft": 10, "mouse_only": 1, "never_used": 1}
CONFIDENCE = {"high": 1.0, "medium": 0.7, "low": 0.4}

DEAD_MIN = 3                              # dead clicks at one spot
RAGE_CLICKS, RAGE_GAP = 3, 0.7            # clicks on one spot, seconds between two of them
BOUNCE_MIN, BOUNCE_SECONDS = 3, 15        # returns, and how short the visit was
LONG_PAGES, LONG_MIN = 5, 3               # window heights in one burst, and such bursts
DRAFT_MS, DRAFT_MIN, RESUME = 3000, 3, timedelta(minutes=30)
MOUSE_MIN = 10                            # visits without the shortcut
UNUSED_DAYS, UNUSED_HOURS = 3, 1.0        # use needed before "never" means something


def read(path):
    """The log's events in time order. A damaged line is skipped and counted."""
    events, bad = [], 0
    with open(path, encoding="utf-8", errors="replace") as lines:
        for line in lines:
            if not line.strip():
                continue
            try:
                event = json.loads(line)
                event["at"] = datetime.fromisoformat(event["ts"].replace("Z", "+00:00"))
                event["event"]
                events.append(event)
            except (ValueError, KeyError, TypeError, AttributeError):
                bad += 1
    events.sort(key=lambda event: event["at"])
    return events, bad


def view(place, tab=None):
    return f"{place}:{tab}" if tab else place


def spoken(name):
    place, _, tab = name.partition(":")
    return f"{NAMES.get(place, place)} → {tab}" if tab else NAMES.get(place, place)


def times(count, word="time"):
    return f"{count} {word}{'' if count == 1 else 's'}"


def days(events):
    return len({event["at"].astimezone().date() for event in events})


def signal(kind, key, count, seen_on, confidence, title, evidence, change, check, pane=None, control=None, size="S"):
    return {"kind": kind, "key": key, "count": count, "days": seen_on, "confidence": confidence, "title": title,
            "evidence": evidence, "change": change, "check": check, "pane": pane, "control": control, "size": size,
            "impact": round(count * COST[kind] * CONFIDENCE[confidence] * (1 + 0.25 * (max(seen_on, 1) - 1)), 1)}


def dead_clicks(events):
    spots = defaultdict(list)
    for event in events:
        if event["event"] == "click" and event.get("dead_click"):
            spots[(event.get("pane"), event.get("control"), event.get("region"), event.get("reason"))].append(event)
    for (pane, control, region, reason), hits in spots.items():
        if len(hits) < DEAD_MIN:
            continue
        where = f"{NAMES.get(pane, pane)}, {str(region).replace('_', ' ')} of the window"
        if reason == "no_effect":
            title = f"`{control}` in {NAMES.get(pane, pane)} seems to do nothing"
            evidence = f"{times(len(hits), 'click')} on {times(days(hits), 'day')} hit the control and nothing visible followed ({where})."
            change = ("Click it once to confirm. If it works slowly, show the pressed or busy state at once; if it cannot act now, "
                      "disable it and say why in its tooltip; if it is broken, fix the action.")
            confidence = "low" if control in UNNAMED else "medium"
        else:
            title = f"Clicks where nothing is clickable: {where}"
            evidence = f"{times(len(hits), 'click')} on {times(days(hits), 'day')} landed on `{control}` and hit no control."
            change = ("Look at what sits there. Make the whole row or card the click target (`contentShape` and a button), or, if it "
                      "should not be clickable, take away what makes it look so: colour, underline, hover, chevron.")
            confidence = "high" if days(hits) > 1 else "medium"
        yield signal("dead_click", f"{pane}/{control}/{region}/{reason}", len(hits), days(hits), confidence, title, evidence, change,
                     f"fewer than {max(1, len(hits) // 4)} dead clicks at this spot", pane, control)


def rage_clicks(events):
    found, run = defaultdict(list), []

    def close():
        if len(run) >= RAGE_CLICKS:
            found[spot(run[0])].append(run[0])

    def spot(event):
        return event.get("pane"), event.get("control"), event.get("region")

    for event in (event for event in events if event["event"] == "click"):
        if run and (spot(event) != spot(run[0]) or (event["at"] - run[-1]["at"]).total_seconds() > RAGE_GAP):
            close()
            run = []
        run.append(event)
    close()
    for (pane, control, region), hits in found.items():
        yield signal("rage_click", f"{pane}/{control}/{region}", len(hits), days(hits), "high" if len(hits) > 2 else "medium",
                     f"Repeated rapid clicks on `{control}` in {NAMES.get(pane, pane)}",
                     f"{times(len(hits), 'burst')} of {RAGE_CLICKS} or more clicks within {RAGE_GAP:g} s of each other ({str(region).replace('_', ' ')} of the window).",
                     "Answer the first click within 100 ms: pressed state, then progress. Block the second click while the first one works. "
                     "If the control steps through a list, offer a menu or a direct choice instead.",
                     "no such burst on this control", pane, control)


def ping_pong(events):
    """A → B → A with a short look at B: B holds something that is needed while working in A."""
    last, pairs = {}, defaultdict(list)
    for event in (event for event in events if event["event"] == "view_switch"):
        track = "details" if "details_tab" in (event.get("to"), event.get("from")) else "main"
        origin, target = view(event.get("from"), event.get("from_tab")), view(event.get("to"), event.get("tab"))
        short = event.get("duration_ms", 0) < BOUNCE_SECONDS * 1000
        if event.get("returned"):
            if short:
                pairs[("chat", "another chat")].append(event)
        elif short and last.get(track) == (target, origin) and origin != target:
            pairs[(target, origin)].append(event)
        last[track] = (origin, target)
    for (home, away), hits in pairs.items():
        if len(hits) < BOUNCE_MIN:
            continue
        seconds = median(event.get("duration_ms", 0) for event in hits) / 1000
        if away == "another chat":
            title, pane = "Quick looks into another chat and back", "sidebar"
            change = "Show what is being checked in the chat list itself: last line, state, unread. If two chats are really used together, offer them side by side."
        else:
            title, pane = f"Back and forth: {spoken(home)} ⇄ {spoken(away)}", away.partition(":")[0]
            change = (f"Bring the one thing looked up in {spoken(away)} into {spoken(home)}: a count, a status line or a peek panel. "
                      "Keep scroll position and selection on return. If both are needed at once, let them be open side by side.")
        yield signal("ping_pong", f"{home}<>{away}", len(hits), days(hits), "high" if len(hits) >= 2 * BOUNCE_MIN else "medium", title,
                     f"{times(len(hits), 'return')} after a look of about {seconds:.0f} s, on {times(days(hits), 'day')}.", change,
                     f"fewer than {max(1, len(hits) // 2)} quick returns", pane, size="M")


def long_scrolls(events):
    panes = defaultdict(list)
    for event in events:
        if event["event"] == "scroll":
            panes[event.get("pane")].append(event)
    for pane, bursts in panes.items():
        hauls = [event for event in bursts if event.get("pages", 0) >= LONG_PAGES]
        if len(hauls) < LONG_MIN:
            continue
        turns = sum(event.get("reversals", 0) for event in hauls)
        searching = turns >= len(hauls)
        pages = sum(event.get("pages", 0) for event in hauls)
        change = ("They scroll up and down looking for something: add a filter or search at the top, sticky section headings and a jump control."
                  if searching else
                  "What is wanted is far away: put the newest or unfinished first, fold finished groups, and add a jump to the top, bottom or next unread.")
        yield signal("long_scroll", str(pane), len(hauls), days(hauls), "medium" if searching or len(hauls) >= 3 * LONG_MIN else "low",
                     f"Too much scrolling in {NAMES.get(pane, pane)}",
                     f"{times(len(hauls), 'scroll')} of {LONG_PAGES}+ window heights ({pages:.0f} in all, {times(turns, 'change')} of direction), out of {len(bursts)}.",
                     change, f"fewer than {max(1, len(hauls) // 2)} scrolls this long", pane, size="M")


def abandoned_drafts(events):
    composer = [event for event in events if event["event"] == "typing_session" and event.get("field") == "composer"]
    lost = []
    for index, event in enumerate(composer):
        if event.get("sent") or event.get("duration_ms", 0) < DRAFT_MS:
            continue
        # A message sent soon after is this draft, finished.
        if not any(later.get("sent") and later["at"] - event["at"] <= RESUME for later in composer[index + 1:]):
            lost.append(event)
    if len(lost) < DRAFT_MIN:
        return
    sent = sum(1 for event in composer if event.get("sent"))
    left = sum(1 for event in lost if event.get("end") == "left")
    seconds = median(event["duration_ms"] for event in lost) / 1000
    change = ("Most were left for another view: keep the draft, mark the chat in the list as having one, and let the lookup happen without leaving the chat."
              if left * 2 >= len(lost) else
              "Most just stopped: check what blocks sending at that moment (bot busy, no model, wrong chat) and say it beside the send button; offer to queue the message.")
    yield signal("abandoned_draft", "composer", len(lost), days(lost), "medium" if len(lost) >= 5 else "low", "Messages are started and not sent",
                 f"{times(len(lost), 'draft')} not sent within {RESUME.seconds // 60} min, typed for about {seconds:.0f} s; {left} left for another view. {sent} sent.",
                 change, f"fewer than {max(1, len(lost) // 2)} unsent drafts", "composer", size="M")


def exposure(events):
    """Hours of use and the days used, from the time each main view was on screen."""
    spent = Counter()
    for event in events:
        if event["event"] == "view_switch" and event.get("from") and event["from"] != "details_tab":
            spent[event["from"]] += event.get("duration_ms", 0)
    return sum(spent.values()) / 3_600_000, days(events), spent


def unused(events):
    hours, active, _ = exposure(events)
    visits = Counter(view(event.get("to"), event.get("tab")) for event in events if event["event"] == "view_switch")
    seen = set(visits) | {view(event.get("from"), event.get("from_tab")) for event in events if event["event"] == "view_switch"}
    places = {name.partition(":")[0] for name in seen}
    keys = Counter(event.get("command") for event in events if event["event"] == "shortcut")

    for name, command in COMMAND_FOR.items():
        count = visits[name] if ":" in name else sum(n for target, n in visits.items() if target.partition(":")[0] == name)
        if count >= MOUSE_MIN and not keys[command]:
            yield signal("mouse_only", name, count, active, "low", f"{spoken(name)} is always opened with the mouse",
                         f"Opened {times(count)}, never by its shortcut.",
                         "Show the shortcut in the button's tooltip and beside its name in the quick switcher, or bring the view closer to where it is opened from.",
                         "the shortcut is used at least once", name.partition(":")[0])

    if active < UNUSED_DAYS or hours < UNUSED_HOURS:
        return
    clicked = {event.get("control") for event in events if event["event"] == "click"}
    groups = (
        ("views", [name for name in PLACES if name not in places], "Views never opened", "sidebar",
         "Decide for each: remove it from the first level of the sidebar, merge it into a view that is used, or show there why it is worth opening (a count, a state)."),
        ("details_tabs", [tab for tab in DETAILS_TABS if "details_tab:" + tab not in seen], "Details tabs never opened", "details_tab",
         "Move them behind More, or fold their one useful fact into Overview. Check first that the bots used this week have these tabs."),
        ("settings", [pane for pane in SETTINGS_PANES if "settings:" + pane not in seen] if "settings" in places else [],
         "Settings panes never opened", "settings", "Normal for settings that are set once. Merge the ones that are also short."),
        ("controls", [name for name in ALWAYS_VISIBLE if name not in clicked], "Always visible, never clicked", "sidebar",
         "Each takes room on every screen. Move it into a menu or show it on hover, unless its shortcut is what is used."),
        ("commands", [name for name in COMMANDS if not keys[name]] if keys else [], "Shortcuts never used", None,
         "Do nothing for the rare ones. Give the shortest free keys to what is opened most, and drop bindings nobody finds."),
    )
    for key, names, title, pane, change in groups:
        if names:
            yield signal("never_used", key, len(names), 1, "medium" if active >= 5 and key != "commands" else "low", title,
                         f"{', '.join(f'`{name}`' for name in names)}, in {hours:.1f} h on {times(active, 'day')}.", change,
                         "the ones kept are used, the others are gone", pane, size="M")


def analyse(events):
    found = [item for find in (dead_clicks, rage_clicks, ping_pong, long_scrolls, abandoned_drafts, unused) for item in find(events)]
    return sorted(found, key=lambda item: (-item["impact"], item["kind"], item["key"]))


def locate(items, repo):
    """Where to start in the source: the line that names the control, else the view of the pane."""
    wanted = {item["control"] for item in items if item["control"] and item["control"] not in UNNAMED}
    places, folder = {}, Path(repo) / "Sources/AgentApp"
    for path in sorted(folder.rglob("*.swift")) if wanted and folder.is_dir() else []:
        if path.name == "UIInteractionControls.swift":
            continue
        for number, line in enumerate(path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
            for name in wanted - places.keys():
                stem = re.escape(name.partition("*")[0])
                if re.search(rf'(accessibilityIdentifier|[cC]hromeProbe)\("{stem}["\\]', line):
                    places[name] = f"{path.relative_to(repo)}:{number}"
    for item in items:
        file = FILES.get(item["pane"])
        item["where"] = places.get(item["control"]) or (VIEWS + file if file else None)


def report(events, previous, args, bad):
    items = analyse(events)
    before = {(item["kind"], item["key"]): item["count"] for item in analyse(previous)} if previous else None
    for item in items:
        # Not 0: there may have been some, only too few to be a signal.
        item["before"] = None if before is None else before.get((item["kind"], item["key"]), "below the threshold")
    top = items[:args.top]
    locate(top, args.repo)
    hours, active, spent = exposure(events)
    unnamed = sum(1 for event in events if event["event"] == "click" and event.get("control") in UNNAMED - {"content", "text", "text_field"})
    clicks = sum(1 for event in events if event["event"] == "click")
    return {"days": args.days, "events": len(events), "active_days": active, "hours": round(hours, 1), "bad_lines": bad,
            "most_time_in": spent.most_common(1)[0][0] if spent else None, "clicks": clicks, "unnamed_clicks": unnamed,
            "signals_found": len(items), "signals": top}


def markdown(result):
    out = [f"# What to change in the UI: last {times(result['days'], 'day')}", ""]
    line = f"From {result['events']} events on {times(result['active_days'], 'day')} of use, {result['hours']} h in view"
    out.append(line + (f", most of it in {spoken(result['most_time_in'])}." if result["most_time_in"] else "."))
    if result["active_days"] < 3:
        out.append("This is little use to judge by: treat the list as questions, not findings.")
    if result["bad_lines"]:
        out.append(f"{times(result['bad_lines'], 'damaged line')} skipped.")
    if not result["signals"]:
        return "\n".join(out + ["", "No friction above the thresholds. Nothing to change on this evidence.", ""])
    out += ["", "## Changes, most useful first", ""]
    for number, item in enumerate(result["signals"], 1):
        out.append(f"### {number}. {item['title']}")
        trend = "" if item["before"] is None else f" The period before: {item['before']}."
        out.append(f"- **Signal:** {item['evidence']}{trend}")
        out.append(f"- **Change:** {item['change']}")
        if item["where"]:
            out.append(f"- **Start in:** `{item['where']}`")
        out.append(f"- **Impact {item['impact']:g}**, confidence {item['confidence']}, size {item['size']}")
        out.append("")
    out += ["## Plan", ""]
    steps = [item for item in result["signals"] if item["confidence"] != "low"]
    questions = [item for item in result["signals"] if item["confidence"] == "low"]
    # Small changes first within the same step of the plan: they show a result in the next report.
    for size, heading in (("S", "Now: small fixes"), ("M", "Next: changes that need a design")):
        chosen = [item for item in steps if item["size"] == size]
        if chosen:
            out.append(f"**{heading}**")
            out += [f"- [ ] {item['title']}" + (f" (`{item['where']}`)" if item["where"] else "") + f". Done when next week shows {item['check']}." for item in chosen]
            out.append("")
    if questions:
        out.append("**Check before building: weak evidence**")
        out += [f"- [ ] {item['title']}" for item in questions]
        out.append("")
    if result["clicks"] and result["unnamed_clicks"] / result["clicks"] > 0.3:
        out += [f"**So that the next report can say more:** {result['unnamed_clicks']} of {result['clicks']} clicks hit controls without a known name. "
                "Give the common ones an `accessibilityIdentifier` and list it in `Sources/AgentApp/Support/UIInteractionControls.swift`.", ""]
    out.append("Impact is occurrences × a rough cost in seconds × confidence, more when it happened on several days. It orders the list; it is not measured time.")
    if result["signals_found"] > len(result["signals"]):
        out.append(f"{result['signals_found'] - len(result['signals'])} weaker signals left out (`--top`).")
    return "\n".join(out) + "\n"


def positive(text):
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError("must be 1 or more")
    return value


def main(argv=None, now=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--days", type=positive, default=7, help="how far back to look (default: 7)")
    parser.add_argument("--top", type=positive, default=10, help="how many changes to propose (default: 10)")
    parser.add_argument("--json", action="store_true", help="print the signals as JSON for a bot or a script")
    parser.add_argument("--file", type=Path, default=LOG, help="the log to read (default: the app's own)")
    parser.add_argument("--repo", type=Path, default=REPO, help="the source to point into (default: this checkout)")
    args = parser.parse_args(argv)
    now = now or datetime.now(timezone.utc)
    try:
        everything, bad = read(args.file)
    except OSError as error:
        print(f"Cannot read {args.file}: {error.strerror}. The log is off by default: Settings > About > Diagnostics in SwarmHub.", file=sys.stderr)
        return 1
    start = now - timedelta(days=args.days)
    events = [event for event in everything if start <= event["at"] <= now]
    previous = [event for event in everything if start - timedelta(days=args.days) <= event["at"] < start]
    if not events:
        print(f"No events in the last {times(args.days, 'day')} in {args.file}.", file=sys.stderr)
        return 1
    result = report(events, previous, args, bad)
    print(json.dumps(result, indent=2, ensure_ascii=False) if args.json else markdown(result), end="\n" if args.json else "")
    return 0


if __name__ == "__main__":
    sys.exit(main())
