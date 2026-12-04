# Trigger quiet period — design

Approved by Konrad, 2026-12-04 (SwarmHub 0.8.156). Short design.

## Why
Communicator users send 2–5 short lines in a row (Enter as newline). Each line reaches the receiving bot (Comms on
DMT) as a webhook event, and a burst can wake it several times. Konrad wants one global setting: hold chat-type events
until the sender has been quiet for a while, then wake the bot once with all of them, so it routes several messages
to several bots in one turn.

## Behaviour
- Two settings, read and changed with the fleet settings (`GET/POST /api/bots/settings`, merged by name) but saved
  under their own `bot_state` key `trigger_quiet`: the fleet `Settings` are `deny_unknown_fields`, so new fields
  there would make 0.8.155 fail to read them after a rollback and fall back to every default.
  - `trigger_quiet_seconds`, default 120, allowed 0–600. 0 turns the quiet period off.
  - `trigger_quiet_max_seconds`, default 600, allowed 60–3600 and never below `trigger_quiet_seconds`: the longest
    an event is held, so constant chatter cannot delay delivery forever.
- **Nothing waits unless the event asks for it.** A delivery whose body has a top-level `"quiet": true` (a JSON
  boolean) is held; every other event goes at once, as in 0.8.155. An urgent event never waits, even with
  `"quiet": true`. There is no per-trigger flag: a new key in a trigger's config would make an older server's
  `deny_unknown_fields` source parser refuse the config after a rollback, while older servers simply ignore an
  extra body field.
- Per trigger, every new quiet event restarts the timer. The trigger's held events are released (put in a wake, as
  before) once `trigger_quiet_seconds` passed since its newest held event, or `trigger_quiet_max_seconds` since its
  oldest, whichever comes first.
- Held events do not join a wake that carries other events, so an email wake is not mixed with half a chat burst.
  Once a trigger's quiet events are released into a wake that is not typed yet (the bot is busy), a new quiet line
  of that trigger joins that wake instead of starting a new window; after the wake is typed, the next line starts a
  new window.
- A held event's outcome text reads "Held for the quiet period: …" only while it is held: it is cleared on release,
  and an event whose window ended but that waits for the daily cap says so instead. The webhook ingress answers
  `{"event_id": N, "dispatched": true, "held": true}` for a held event, so a sender never retries it.

## Composition with 0.8.154 batching
Nothing about batching changes: an event is still deduplicated (cooldown), recorded and given a
`trigger_event_batches` row with `batch NULL` in `fire_event`. The quiet period only decides when `wake_owner` may put
a waiting event into a wake: a trigger whose quiet events are still in their quiet window offers only its other
events. The daily turn cap, the keep limits (7 days / 500) and the drop counts apply unchanged; a capped trigger's
released events still wait for the cap. `release_waiting` (the desk clock step, every 2 s) already calls `wake_owner`
for every owner with events whose `batch` is NULL, so it releases a quiet window the first tick after it ends.

## Restarts
No new state: the held events are the `trigger_events` rows with a `trigger_event_batches` row whose `batch` is NULL
(migration 112), and the quiet window is computed from their `created_ms`, their stored payload and the saved
settings. A restart keeps them; the first tick after it releases any window that ended meanwhile. No migration.

## Editing and who changed it
- The person: the app's Settings → Servers and keys → Helpers, or `POST /api/bots/settings
  {"trigger_quiet_seconds": 60}`.
- The main bot (Jarvis), when Konrad briefs it: MCP `trigger_quiet {seconds?, max_seconds?}` or
  `swarmhub-herdr bot trigger-quiet [SECONDS [MAX]]`. As with fleet notes, any other bot is refused ("Only the main
  bot or the person can change the chat quiet period. Ask the main bot."); every bot may call it with no numbers to
  see the setting and who last changed it.
- Every change is recorded in `bot_state` (`trigger_quiet_changed`: who, bot id or null for the person, when, the
  values) and returned by `GET /api/bots/settings` as `trigger_quiet_changed`. A bot's change is also told to the
  person the way a bot-made mission change is: an unread, notifying notice in that bot's history, e.g. "Jarvis set
  the chat quiet period to 300 s (at most 600 s)." At most one such notice per 10 minutes: later changes are merged
  into the next one (the desk clock step posts it). Setting the values already set records and tells nothing. Bad
  MCP numbers (negative, text, fractional, out of range) are refused, not read as "show".

## DMT: one webhook, two feeds
On DMT the mail feed and the WhatsApp feed share trigger 27, and the sender `/root/.local/bin/comms-intake-post.real`
posts chunks of up to three items as `{"v":2,"kind":"batch","dedupe_key":…,"count":…,"items":[…]}`, mail and
WhatsApp mixed. It must:
1. never put a mail item and a WhatsApp item in the same chunk;
2. add `"quiet":true` to the top level of every WhatsApp chunk (e.g. right after `"kind":"batch",`), counting those
   bytes in its `MAX_BATCH_BYTES` budget;
3. send nothing new on mail chunks: they go at once (one mail item per chunk if each email is to be handled on its
   own).
Older servers ignore `quiet`, so the sender can change before or after this release.

## Not doing
- No per-trigger quiet length or flag: one global number, as Konrad asked.
