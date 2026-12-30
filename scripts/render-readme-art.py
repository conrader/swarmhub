#!/usr/bin/env python3
"""Writes the drawn pictures of the two READMEs: python3 scripts/render-readme-art.py [--check] [--png]

  docs/readme/social-preview.svg             1280x640; --png also writes the .png GitHub shows for the repository
  docs/readme/workspace-preview-{dark,light}.svg
  Apps/iOS/assets/readme-hero{,-mobile}.svg  the app icon and mark in them stay as scripts/render-app-icon.py wrote them

The colours are the app's own (Views/DesignSystem.swift, Avatars/Shared/AvatarMark.swift). Every name, host and time is
sample content. --check writes nothing and fails when a file differs. --png needs Google Chrome or Chromium.
"""
import os, re, subprocess, sys, tempfile
from html import escape
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SANS = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"
MONO = "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
DARK = dict(sidebar="#151514", chat="#1C1C1B", panel="#191918", raised="#262624", line="#343432", sel="#2C2C2A", text="#F0F0EC",
            soft="#B0B0A9", quiet="#9A9A93", accent="#4C9BFF", good="#3FCB86", bubble="#1F4E86", said="#F4F8FF", term="#101010", desk="#0E0E0D")
LIGHT = dict(sidebar="#F3F3F1", chat="#FFFFFF", panel="#F9F9F7", raised="#FFFFFF", line="#E4E4E0", sel="#E6E6E2", text="#1B1B1A",
             soft="#5D5D58", quiet="#6B6B65", accent="#0A6CDB", good="#0B7F47", bubble="#DCEBFF", said="#12304F", term="#F1F1EE", desk="#E9E9E5")
BOTS = {"Jarvis": ("squircle", "#1084FE"), "Patch": ("hex", "#00C972"), "Scout": ("cloud", "#FF6700"), "Legal": ("drop", "#9159FE")}
SHAPES = {
    "squircle": '<path d="M0-48C36-48 48-36 48 0S36 48 0 48-48 36-48 0-36-48 0-48Z"/>',
    "hex": '<path d="M0-40 35-20V20L0 40-35 20V-20Z" stroke-width="16" stroke-linejoin="round" stroke="{c}"/>',
    "cloud": '<path d="M-24 38a25 25 0 0 1-8-49A34 34 0 0 1 32-15a27 27 0 0 1-4 53Z"/>',
    "drop": '<path d="M0-50C14-28 40-10 40 12a40 38 0 0 1-80 0C-40-10-14-28 0-50Z"/>',
}
STYLE = ("<style>.ring{transform-box:fill-box;transform-origin:center}"
         "@media (prefers-reduced-motion:no-preference){.ring{animation:turn 7s linear infinite}}"
         "@keyframes turn{to{transform:rotate(360deg)}}</style>")


def text(x, y, value, size, fill, weight=400, anchor="start", font=SANS):
    return (f'<text x="{x}" y="{y}" font-family="{font}" font-size="{size}" font-weight="{weight}" fill="{fill}"'
            f'{"" if anchor == "start" else f" text-anchor=%s" % chr(34) + anchor + chr(34)}>{escape(value)}</text>')


def box(x, y, w, h, r, fill, stroke=None):
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{fill}"' + (f' stroke="{stroke}"/>' if stroke else "/>")


def face(name, x, y, size):
    shape, colour = BOTS[name]
    eyes = '<g fill="#fff"><rect x="-17" y="-13" width="11" height="26" rx="5.5"/><rect x="8" y="-13" width="11" height="26" rx="5.5"/></g>'
    return f'<g transform="translate({x} {y}) scale({size / 100})" fill="{colour}">{SHAPES[shape].format(c=colour)}{eyes}</g>'


def ring(x, y, r, colour, width=1.7):
    return (f'<circle class="ring" cx="{x}" cy="{y}" r="{r}" fill="none" stroke="{colour}" stroke-width="{width}" stroke-linecap="round" '
            f'pathLength="120" stroke-dasharray="0.1 9.9"/>')


def tick(x, y, r, colour, on):
    return f'<circle cx="{x}" cy="{y}" r="{r}" fill="{colour}"/><path d="M{x - r * .45} {y}l{r * .35} {r * .38} {r * .6}-{r * .75}" stroke="{on}" stroke-width="{r * .28}" stroke-linecap="round" stroke-linejoin="round" fill="none"/>'


def terminal_button(x, y, colour):
    return f'<g stroke="{colour}" stroke-width="1.1" fill="none" stroke-linecap="round" stroke-linejoin="round"><rect x="{x}" y="{y}" width="13" height="10" rx="2"/><path d="m{x + 3} {y + 3} 2 2-2 2m3.5 0h3"/></g>'


def sidebar(t, height, places=True):
    """The list at its own size, 272 points wide: the main bot, its helpers, the script it left running, the others."""
    out = [box(0, 0, 272, height, 0, t["sidebar"])]
    out += [f'<circle cx="{20 + i * 18}" cy="20" r="5.5" fill="{c}"/>' for i, c in enumerate(("#FF5F57", "#FEBC2E", "#28C840"))]
    out += [box(10, 38, 252, 112, 9, t["sel"]), face("Jarvis", 136, 76, 56), text(131, 124, "Jarvis", 13, t["text"], 600, "middle"),
            text(158, 124, "★", 10, t["quiet"]), text(136, 141, "Its helpers are working", 12, t["soft"], anchor="middle")]
    out.append(f'<path d="M24 158V324" stroke="{t["line"]}"/>')
    rows = [("tests", "Working · Opus", "4m 12s", True), ("design", "Working · Gemini", "1m 38s", True), ("rename", "Answered · Sonnet", "3m 0s", False)]
    for index, (name, state, time, works) in enumerate(rows):
        y = 170 + index * 42
        out += [face("Jarvis", 46, y, 17), text(64, y + 4, name, 12, t["text"], 600), text(64, y + 20, state, 11, t["soft"]),
                text(234, y + 4, time, 10, t["quiet"], anchor="end", font=MONO), terminal_button(243, y - 5, t["quiet"])]
        out.append(ring(46, y, 12, t["accent"]) if works else tick(53, y + 7, 5, t["good"], t["sidebar"]))
    out += [ring(46, 298, 5.5, t["accent"], 1.6), text(64, 302, "Running a python3", 11, t["soft"]), text(64, 316, "script on web-1", 11, t["soft"]),
            text(256, 302, "12m 34s", 10, t["quiet"], anchor="end", font=MONO)]
    if places:
        y = 350
        for place, name, line, time in [("Working", "Patch", "Shipping the importer fix", "2 min"), ("Finished", "Scout", "RFC 4180, with quoted breaks", "1h"), ("Resting", "Legal", "Two clauses need a change", "2h")]:
            out += [text(19, y, place, 11, t["quiet"], 600), face(name, 33, y + 30, 28), text(57, y + 27, name, 13, t["text"], 500),
                    text(57, y + 43, line, 12, t["soft"]), text(253, y + 27, time, 11, t["quiet"], anchor="end")]
            y += 78
    return "".join(out)


def plan(t, x, y, w):
    """The card with the steps of the work that goes on."""
    out = [box(x, y, w, 116, 12, t["raised"], t["line"])]
    for index, (title, state) in enumerate([("Give each helper its own worktree", "done"), ("Review the rename", "done"), ("Wait for tests and design", "now"), ("Merge to main", "next")]):
        cy = y + 22 + index * 24
        out.append(tick(x + 22, cy, 7, t["good"], t["raised"]) if state == "done" else ring(x + 22, cy, 6.5, t["accent"], 1.8) if state == "now"
                   else f'<circle cx="{x + 22}" cy="{cy}" r="6.5" fill="none" stroke="{t["quiet"]}" stroke-width="1.4"/>')
        out.append(text(x + 40, cy + 4.5, title, 13, t["text"] if state == "now" else t["soft"], 600 if state == "now" else 400))
    return "".join(out)


def composer(t, x, y, w):
    return (face("Jarvis", x + 24, y - 15, 28) + text(x + 46, y - 11, "Its helpers are working", 12, t["soft"]) + box(x, y, w, 48, 14, t["raised"], t["line"])
            + text(x + 18, y + 29, "Message Jarvis", 13, t["quiet"]) + f'<circle cx="{x + w - 25}" cy="{y + 24}" r="13" fill="{t["accent"]}"/>'
            + f'<path d="M{x + w - 25} {y + 30}v-11m-4.5 4.5 4.5-4.5 4.5 4.5" stroke="#fff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" fill="none"/>')


def svg(width, height, title, description, body):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" fill="none" role="img" aria-labelledby="title description">'
            f'<title id="title">{escape(title)}</title><desc id="description">{escape(description)}</desc>{STYLE}{body}</svg>\n').replace("><", ">\n<")


def workspace(t):
    chat = [box(272, 0, 588, 660, 0, t["chat"]), f'<path d="M272 0V660M860 0V660M272 54H1180" stroke="{t["line"]}"/>',
            face("Jarvis", 300, 27, 26), text(322, 32, "Jarvis", 14, t["text"], 600),
            box(500, 78, 336, 58, 16, t["bubble"]), text(518, 103, "Get the importer ready for Friday: tests,", 13.5, t["said"]), text(518, 122, "the rename, and a plan for failures.", 13.5, t["said"])]
    said = ["Split three ways, each in its own Git worktree:", None, "tests   covers the quoted fields", "rename   moves fetchAll to loadAll", "design   proposes how to report failures", None,
            "rename is done: 14 call sites in 6 files, and the", "build passes. I review the other two before main."]
    y = 172
    for line in said:
        if line is None: y += 10; continue
        name, _, rest = line.partition("   ")
        if rest: chat += [f'<circle cx="304" cy="{y - 5}" r="2" fill="{t["soft"]}"/>', text(316, y, name, 14, t["text"], 600), text(372, y, rest, 14, t["text"])]
        else: chat.append(text(296, y, line, 14, t["text"]))
        y += 24
    chat += [plan(t, 296, 440, 540), composer(t, 296, 596, 540)]
    peek = [box(860, 0, 320, 660, 0, t["panel"]), f'<path d="M860 0V660M860 54H1180" stroke="{t["line"]}"/>', terminal_button(880, 22, t["soft"]), text(902, 32, "tests", 13, t["text"], 600),
            text(1160, 32, "Terminal", 12, t["quiet"], anchor="end"), box(876, 70, 288, 270, 10, t["term"], t["line"])]
    for index, (line, tone) in enumerate([("● Edit CSVReaderTests.swift", "text"), ("  + quotedLineBreak()", "good"), ("  + escapedQuote()", "good"), ("", "text"), ("● Bash swift test", "text"),
                                          ("  --filter CSVReaderTests", "soft"), ("  ✓ quotedLineBreak", "good"), ("  ✓ escapedQuote", "good"), ("  … emptyLastField", "soft"), ("", "text"), ("✻ Working… 4m 12s", "accent")]):
        if line: chat_y = 98 + index * 22; peek.append(text(892, chat_y, line, 12, t[tone], font=MONO).replace("<text ", '<text xml:space="preserve" '))
    peek += [text(876, 376, "Task", 11, t["quiet"], 600), text(876, 398, "Cover the CSV importer's quoted", 13, t["text"]), text(876, 417, "fields and make the tests pass.", 13, t["text"]),
             text(876, 454, "Runs on", 11, t["quiet"], 600), text(876, 476, "Opus · its own Git worktree", 13, t["text"])]
    window = f'<g clip-path="url(#w)">{sidebar(t, 660)}{"".join(chat)}{"".join(peek)}</g><rect x=".5" y=".5" width="1179" height="659" rx="13.5" stroke="{t["line"]}"/>'
    return svg(1200, 680, "The SwarmHub window", "Jarvis stands over the list of bots. Under it are the helpers tests on Opus and design on Gemini, both working, rename, which has answered, and a python3 script that runs on web-1. "
               "The chat shows the plan with two of four steps done, and the terminal of tests is open beside it.",
               f'<defs><clipPath id="w"><rect width="1180" height="660" rx="14"/></clipPath></defs><g transform="translate(10 10)">{window}</g>')


def social():
    t = DARK
    left = [text(64, 214, "Your coding agents,", 50, t["text"], 700), text(64, 270, "as a team of bots.", 50, t["text"], 700),
            text(64, 320, "Claude Code, Codex, Antigravity CLI and OpenCode", 20, t["soft"]), text(64, 348, "on your Mac or your own server.", 20, t["soft"]),
            box(64, 388, 470, 54, 12, t["term"], t["line"]), text(84, 421, "$", 16, t["accent"], 600, font=MONO), text(104, 421, "brew install --cask conrader/swarmhub/swarmhub", 15, t["text"], font=MONO),
            text(64, 486, "Free and open source (MIT) · macOS 14 or later · iPhone companion", 16, t["quiet"]), text(64, 560, "swarmhub.org", 18, t["accent"], 600)]
    left += [face(name, 88 + index * 62, 112, 50) for index, name in enumerate(BOTS)] + [ring(88, 112, 32, t["accent"], 2.6)] + [text(336, 124, "SwarmHub", 34, t["text"], 700)]
    chat = [box(272, 0, 330, 640, 0, t["chat"]), f'<path d="M272 0V640M272 54H602" stroke="{t["line"]}"/>', face("Jarvis", 298, 27, 26), text(320, 32, "Jarvis", 14, t["text"], 600),
            box(322, 74, 252, 40, 14, t["bubble"]), text(338, 99, "Get the importer ready for Friday.", 13, t["said"]), text(292, 146, "Split three ways, each in its own", 13.5, t["text"]), text(292, 167, "Git worktree. rename is done.", 13.5, t["text"]),
            plan(t, 288, 190, 290), composer(t, 288, 352, 290)]
    window = f'<g transform="translate(604 94) scale(1.08)"><g clip-path="url(#w)">{sidebar(t, 640, places=False)}{"".join(chat)}</g><rect x=".5" y=".5" width="601" height="419" rx="13.5" stroke="{t["line"]}"/></g>'
    return svg(1280, 640, "SwarmHub: your coding agents, as a team of bots", "The SwarmHub window: Jarvis with the helpers tests, design and rename and a script on web-1 under it, and its plan in the chat. Beside it, the Homebrew install command.",
               f'<defs><clipPath id="w"><rect width="602" height="420" rx="14"/></clipPath></defs><rect width="1280" height="640" fill="{t["desk"]}"/>{"".join(left)}{window}')


def phone(t, x, y, scale):
    """The companion's list of bots, cut by the lower edge of the picture."""
    out = [box(0, 0, 300, 620, 44, "#000", t["line"]), box(9, 9, 282, 602, 36, t["chat"]), box(108, 20, 84, 22, 11, "#000"), text(28, 78, "Bots", 24, t["text"], 700)]
    rows = [("Jarvis", "Its helpers are working", True), ("Patch", "Shipping the importer fix", True), ("Scout", "RFC 4180, with quoted breaks", False), ("Legal", "Two clauses need a change", False)]
    top = 112
    for name, line, works in rows:
        out += [face(name, 48, top, 38), text(78, top - 4, name, 15, t["text"], 600), text(78, top + 15, line, 13, t["soft"])]
        if works: out.append(ring(48, top, 24, t["accent"], 2))
        top += 58
        if name == "Jarvis":
            out.append(f'<path d="M48 {top - 28}V{top + 48}" stroke="{t["line"]}"/>')
            for helper, state in (("tests", "Working · Opus"), ("design", "Working · Gemini")):
                out += [face("Jarvis", 70, top - 8, 18), ring(70, top - 8, 13, t["accent"], 1.7), text(92, top - 4, helper, 13, t["text"], 600), text(272, top - 4, state, 12, t["soft"], anchor="end")]
                top += 38
            top += 20
    return f'<g transform="translate({x} {y}) scale({scale})">{"".join(out)}</g>'


def hero(path, mobile):
    """The iPhone README's banner. Its mark (viewBox 30) and icon (viewBox 1024) are taken over from the file."""
    t, old = DARK, (ROOT / path).read_text()
    mark = re.search(r'<svg\b[^>]*viewBox="0 0 30 30"[^>]*>(.*?)</svg>', old, re.S).group(1)
    icon = re.search(r'<svg\b[^>]*viewBox="0 0 1024 1024"[^>]*>(.*?)</svg>', old, re.S).group(1)
    width, height = (720, 555) if mobile else (1280, 430)
    size, top = (50, 170) if mobile else (58, 168)
    body = [f'<rect width="{width}" height="{height}" fill="{t["desk"]}"/>', f'<svg xmlns="http://www.w3.org/2000/svg" x="48" y="42" width="44" height="44" viewBox="0 0 30 30">{mark}</svg>',
            text(104, 72, "SwarmHub for iPhone", 22, t["text"], 600), text(48, top, "Your agents.", size, t["text"], 700), text(48, top + size * 1.1, "Wherever you are.", size, t["soft"], 700)]
    if mobile:
        body += [text(48, 282, "Chats, helpers and approvals.", 20, t["soft"]), text(48, 330, "Native SwiftUI · iOS 18+", 17, t["quiet"]), text(48, 356, "In development", 17, t["quiet"]),
                 f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" x="48" y="396" width="112" height="112">{icon}</svg>', phone(t, 446, 232, 0.84)]
    else:
        body += [text(48, 284, "Chats, helpers and approvals on iPhone.", 22, t["soft"]), text(48, 352, "Native SwiftUI · iOS 18+ · In development", 17, t["quiet"]),
                 f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" x="656" y="118" width="190" height="190">{icon}</svg>', phone(t, 910, 40, 1)]
    return svg(width, height, "SwarmHub for iPhone: your agents, wherever you are",
               "The SwarmHub app icon beside an iPhone that lists the bots Jarvis, Patch, Scout and Legal, with two helpers at work under Jarvis. SwiftUI, iOS 18 or later, in development.", "".join(body))


def raster(source, target, width, height):
    chrome = next((p for p in (os.environ.get("CHROME", ""), "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Chromium.app/Contents/MacOS/Chromium") if p and Path(p).exists()), None)
    if not chrome: sys.exit("--png needs Google Chrome or Chromium; set CHROME to its program.")
    with tempfile.TemporaryDirectory() as folder:
        subprocess.run([chrome, "--headless=new", "--disable-gpu", "--hide-scrollbars", "--no-first-run", "--use-mock-keychain", f"--user-data-dir={folder}", "--force-prefers-reduced-motion",
                        f"--window-size={width},{height}", f"--screenshot={target}", source.as_uri()], check=True, timeout=60, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def main():
    files = {"docs/readme/social-preview.svg": social(), "docs/readme/workspace-preview-dark.svg": workspace(DARK), "docs/readme/workspace-preview-light.svg": workspace(LIGHT),
             "Apps/iOS/assets/readme-hero.svg": hero("Apps/iOS/assets/readme-hero.svg", False), "Apps/iOS/assets/readme-hero-mobile.svg": hero("Apps/iOS/assets/readme-hero-mobile.svg", True)}
    if "--check" in sys.argv:
        stale = [name for name, content in files.items() if not (ROOT / name).exists() or (ROOT / name).read_text() != content]
        sys.exit("Out of date: " + ", ".join(stale) if stale else 0)
    for name, content in files.items(): (ROOT / name).write_text(content)
    if "--png" in sys.argv: raster(ROOT / "docs/readme/social-preview.svg", ROOT / "docs/readme/social-preview.png", 1280, 640)


if __name__ == "__main__": main()
