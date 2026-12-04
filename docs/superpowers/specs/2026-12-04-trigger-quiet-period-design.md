# Trigger quiet period — design

Approved by Konrad, 2026-12-04 (SwarmHub 0.8.156). Short design.

## Why
Communicator users send 2–5 short lines in a row (Enter as newline). Each line reaches the receiving bot (Comms on
DMT) as a webhook event, and a burst can wake it several times. Konrad wants one global setting: hold chat-type events
until the sender has been quiet for a while, then wake the bot once with all of them, so it routes several messages
to several bots in one turn.

## Behaviour
- Two fleet settings (the `Settings` saved in `bot_state`, `GET/POST /api/bots/settings`, merged by name):
  - `trigger_quiet_seconds`, default 120, allowed 0–600. 0 turns the quiet period off.
  - `trigger_quiet_max_seconds`, default 600, allowed 60–3600: the longest an event is held, so constant chatter
    cannot delay delivery forever.
- Per trigger, the quiet period applies to its *quiet* events: every new quiet event restarts the timer. The trigger's
  held events are released (put in a wake, as before) once `trigger_quiet_seconds` passed since its newest held event,
  or `trigger_quiet_max_seconds` since its oldest held event, whichever comes first.
- An event is **immediate** (never held) when any of these is true:
  1. its trigger is immediate: config key `immediate: true|false`; omitted means **false for `webhook`, true for every
     other kind** (email, page watches, GitHub, health probes and routine findings are not chat);
  2. its payload has a top-level `"immediate": true` (a JSON boolean);
  3. its severity is `urgent` (an alarm never waits for chatter to stop).
- Immediate events go to the owner exactly as today. Held events do not join any wake, not even one already waiting,
  so an email wake is not mixed with half a chat burst; after release they join whatever wake waits, as today.

## Composition with 0.8.154 batching
Nothing about batching changes: an event is still deduplicated (cooldown), recorded and given a
`trigger_event_batches` row with `batch NULL` in `fire_event`. The quiet period only decides when `wake_owner` may put
a waiting event into a wake: a trigger whose quiet events are still in their quiet window offers only its immediate
events. The daily turn cap, the keep limits (7 days / 500) and the drop counts apply unchanged; a capped trigger's
released events still wait for the cap. `release_waiting` (the desk clock step, every 2 s) already calls `wake_owner`
for every owner with events whose `batch` is NULL, so it releases a quiet window the first tick after it ends.

## Restarts
No new state: the held events are the `trigger_events` rows with a `trigger_event_batches` row whose `batch` is NULL
(migration 112), and the quiet window is computed from their `created_ms`, the trigger config, the payload and the
saved settings. A restart keeps them; the first tick after it releases any window that ended meanwhile. No migration.

## Editing
- Global: `POST /api/bots/settings {"trigger_quiet_seconds": 60}` (Jarvis or the main bot can do this when asked); the
  answer carries the bounds. The app shows the setting under Settings → Servers and keys → Helpers, next to the
  default and fallback models.
- Per trigger: `immediate` in the trigger's config at creation (`trigger_create`, `POST /api/triggers`), and
  `POST /api/triggers/{id}/limits {"immediate": true}` later (same route as the 0.8.154 limits). The trigger JSON
  carries the effective `immediate`.

## DMT: one webhook, two feeds
On DMT the mail feed and the WhatsApp feed share trigger 27, so the per-event mark is the payload field
`"immediate": true`. The sender `/root/.local/bin/comms-intake-post.real` today posts chunks of up to three items,
mail and WhatsApp mixed, as `{"v":2,"kind":"batch","dedupe_key":…,"count":…,"items":[…]}`. It must:
1. never put a mail item and a WhatsApp item in the same chunk, and send each mail item in a chunk of its own
   (Konrad wants each email handled separately);
2. add `"immediate":true` to the top level of every mail chunk (e.g. right after `"kind":"batch",`), counting those
   bytes in its `MAX_BATCH_BYTES` budget;
3. leave WhatsApp chunks as they are, so they are held by the quiet period.
Until the sender changes, mail on trigger 27 is held like chat (at most `trigger_quiet_max_seconds`).

## Not doing
- No per-trigger quiet length: one global number, as Konrad asked.
- No new MCP tool for settings; the API route is the way.
