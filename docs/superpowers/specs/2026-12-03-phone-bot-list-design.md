# iPhone bot list that matches the Mac sidebar

Status: approach A approved by Konrad, 2026-12-03 ("we go with A") · branch `feat/phone-bot-list`

## Intent
The iPhone app's bot list (`Apps/iOS/SwarmHub/BotListView.swift`) is a flat list of coloured circles. Konrad can't tell
which bot is working, sees no helpers, no times, no pinned Jarvis, no sections, different icons than the Mac, and a
"server could not be reached" banner that flashes on and off. The phone list should look and behave like the Mac
sidebar, closely enough that someone moving between them finds the same bots in the same places.

## Decided
- **A: the phone mirrors the Mac.** Pins, sections (name, order, members, folded) and each bot's avatar look are
  arranged on the Mac and stored on the workspace server; the phone reads them. The phone does not edit them (yet).
- The Mac must never overwrite a newer server copy: writes carry the revision they were based on, and a stale write is
  refused; the Mac then takes the server copy, re-applies its local change and retries (or adopts the server copy when
  it has no unsaved change).

## Goals
1. **Server: one stored layout per workspace.** `GET /api/app/layout` → `{revision, layout}`; `PUT /api/app/layout`
   with `{base_revision, layout}` → new revision, or 409 with the current copy. Layout = pinned bot ids (≤ 9, Mac's
   `SidebarOrganisation.maxPinned`), sections `[{id,name,collapsed,bots:[bot id]}]`, `unsectioned_collapsed`, and per bot
   `{avatar_name, avatar_mark?, colour}` as the Mac's `Bot` model holds them. Bounded size (64 KiB); unknown fields kept.
   Keyed by the server's bot ids, not Mac-local UUIDs (the builder maps them; groups that live only on the Mac are left out).
2. **Mac: sync.** On load and on every refresh, pull; adopt a newer server revision. On any pin/section/avatar change,
   push with the base revision. A Mac with an existing local layout and an empty server pushes it once. Older servers
   without the route: Mac keeps today's local-only behaviour, no error shown.
3. **Phone list, top to bottom like the Mac:** Pinned, then the Mac's sections in order (folded ones folded, tappable),
   then the rest. Each row: the Mac's avatar (reuse `Vendor/BotAvatarsKit`, which is SwiftUI-only, plus the Mac's
   avatar mapping where it is UIKit-free; fall back to today's mark if a bot has no stored look), name, main-bot star,
   a working indicator (working / waiting for you / idle, from the same server signal the Mac's `isWorking` uses),
   last message preview and its time (today: `14:05`; earlier: weekday or date), unread badge.
4. **Helpers under their bot:** running and recently finished helpers (same rules and same 5-minute auto-hide as the Mac
   sidebar default) as indented rows under the parent bot, with state and model; tapping opens the helper's transcript
   if the phone can show it, otherwise nothing.
5. **Message times in the chat:** each message shows its time; a day separator when the date changes.
6. **Connection banner that doesn't flicker:** show "Can't reach <server>" only after two failed refreshes in a row or
   10 s without a successful one; hide on success; show "Updated HH:MM" when the data is stale. Keep the Tailscale hint.

## Non-goals
Editing pins/sections on the phone; group chats on the phone; the Mac app's 5-minute re-send of bot instructions
(tracked separately in the fleet plan); the relay service.

## Anti-goals
- The Mac silently loses a layout change, or overwrites one made by another Mac.
- An older server, or a server with no stored layout, breaks either app.
- The phone looks like the Mac but shows a bot as idle while it is working (or the reverse).

## Left to the builder
How the working state is read on the phone (reuse the Mac's source of truth); exact visual spacing (follow the Mac
sidebar and the iOS design notes in `Apps/iOS/design/`); journal migration name and number.
