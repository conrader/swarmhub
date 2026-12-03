# Fewer wasted bot turns: fleet notes, quiet tells, merged notices

Status: plan approved by Konrad · 2026-12-02 ("Lets go with the plan") · branch `feat/fleet-turn-economy`

## Intent

Jarvis spent 15 bot turns telling seven bots one fact ("use gpt-6.2-sol, not 6.1-sol"), and still missed four Codex
bots. An audit of the live fleet (DMT, 5.6 days, 2,165 turns) found 77% of all turns come from bots messaging each other
and from check-ins, not from Konrad: FYI tells wake the receiver (85/day, 172 turns were only "Noted"), check-ins fire
with nothing to do (357 of 454), and every pending notice is its own turn. Fleet-wide facts have nowhere to live, so they
travel as tells and go stale in long sessions.

Goal: a fact that concerns every bot is written once and seen by every bot on its next turn, without waking anyone; FYI
traffic rides along with real work; notices waiting for one bot cost one turn, not several.

## Goals

1. **Fleet notes.** A small shared list of short facts (key → text) that every bot sees on its next turn. Written by
   the person (app) and by the main bot (tool/CLI). Only notes changed since a session last saw them are sent, so an
   unchanged board costs nothing.
2. **Fleet default model per program.** e.g. codex → gpt-6.2-sol. Bots without their own model and helpers without a
   policy entry use it before the catalogue's first entry. Shown in the fleet notes so bots launching sb-codejob pass it.
3. **Quiet tells.** A tell (FYI) no longer wakes the receiver: it is added to the receiver's next turn. `alert` keeps
   today's wake. Tells say "no reply needed" and bots are told never to answer an FYI.
4. **Tell everyone.** One tell to all bots that take messages, counted once against the sender's message limit, quiet by
   default.
5. **Check-in hygiene.** A check-in is skipped when the bot already has something waiting to be delivered, or worked
   within the last few minutes on a turn started after the check-in was planned (one-shot check-ins are then retried
   later rather than dropped). The bot guidance stops recommending check-ins for jobs and helpers that notify on finish.
6. **Merged notices.** Several waiting job/helper/SwarmHub notices for one bot are typed as one turn with sections.
   Main-bot problem notes merge into a note still waiting instead of adding another.
7. **Quota fallback** (added by Konrad 2026-12-03, after four Gemini bots stuck on an exhausted quota). When a bot's
   provider says its quota or usage limit is used up, the bot keeps working on the next fallback model, with the
   chat so far, until the quota resets; then it goes back. Nobody has to switch models by hand.

8. **The Mac app stops overwriting server-side bot changes** (added by Konrad 2026-12-03). Today
   `ensureTeam` (`AppStore+HerdrTeam.swift:112-160`) re-sends every bot's full record (`POST /api/bots`) at least every
   5 minutes, so an edit made on the server (by Jarvis, the API, another Mac, or by hand) is reverted; this reverted the
   gpt-6.1→6.2 instruction edits and left bots on the wrong model. After the change a server edit sticks and appears in
   the app.

## Non-goals

- Changing sb-codejob itself (outside this repo); its wake routing is fixed separately by configuration.
- Cheaper launch preambles (separate investigation).
- Removing check-ins or asks; asks and hand-offs still wake (someone is waiting for the answer).

## Anti-goals

- A bot misses something it needed now: urgent tells (`alert`), asks, hand-offs, a person's messages and replies still
  wake at once.
- Fleet notes grow into a second instruction file: they are capped (proposal: 20 notes, 300 characters each, 2 KB total
  rendered) and shown as facts, not as rules that override the bot's instructions.
- Any bot can rewrite what every bot reads: only the person and the main bot write fleet notes.
- A quiet tell is silently lost: it is stored and delivered with the next turn, and visible in the receiver's history.

## Approaches considered

- **A. Fleet notes in the per-turn context + quiet delivery in the outbox (chosen).** Reuses the one place SwarmHub
  already appends to every prompt (the person-profile block) and the outbox the desk already drains.
- **B. A shared file bots read when they want.** Cheaper to build, but bots don't know when it changed and many never
  read it; the stale-model problem stays.
- **C. Keep tells, make bots cheaper to wake.** Doesn't remove the turns, only their cost; "Noted" turns remain.

## Design

### Fleet notes
- Stored in the journal: `fleet_notes(key TEXT PRIMARY KEY, text TEXT, author TEXT, updated_ms INTEGER)`.
- Rendered into the per-turn suffix after the person-profile block, as a bounded block
  `[SwarmHub fleet notes] … [/SwarmHub fleet notes]`, accepted by the prompt validation and stripped from screens like
  the profile block.
- Per launch, the bridge remembers the newest `updated_ms` it delivered; a turn includes only notes changed since, plus a
  one-line "(N fleet notes unchanged; `bot fleet-note list` shows them)" when some are unchanged. A new launch gets all
  notes once (in its first turn).
- Write: MCP `fleet_note_set {key,text}`, `fleet_note_clear {key}`, `fleet_note_list`; CLI
  `bot fleet-note set|clear|list`; route `GET/POST /api/bots/fleet-notes`. Writes allowed for the main bot and the person;
  other bots can list.
- App: a "Fleet notes" section in settings (list, add, edit, remove), next to the helper policy section.
- The main bot's standing note gains: "For a fact every bot should know, set a fleet note instead of telling each bot."

### Fleet default model
- Bot settings gain `default_models: {template_kind → model}` (e.g. `{"codex":"gpt-6.2-sol"}`), validated against the
  catalogue when it lists models.
- Used by `bot_model()` and the helper fallback before the first catalogue entry. A bot's own model and the helper policy
  still win.
- Rendered as an automatic fleet note `models` ("Default models: Codex gpt-6.2-sol, …").
- App: edited in the Fleet notes section.

### Quiet tells and tell-everyone
- A tell without `alert` is stored as an outbox row in a new state `deferred`. The next delivery of any other row to that
  bot prepends all deferred rows ("Messages from other bots, no reply needed: …") and marks them typed. A deferred row
  older than a limit (proposal: 6 hours) is delivered on its own, so nothing waits forever for a bot that never works.
- The dead `silent_tell_recipients` path is removed.
- `bot tell --all` / MCP `to:"*"`: one message row per receiver that takes messages and is not asleep, counted once
  against the sender's rate limit; quiet unless `alert`.
- Tell text ends "No reply needed." The standing note says never to answer a tell.

### Check-in hygiene
- `fire_due` skips a check-in when the bot has a pending or typing outbox row (as missions already do), and postpones it
  by the check-in gap when the bot started a turn after the check-in was planned and within the last 10 minutes.
- Guidance in the standing note: jobs started with sb-codejob or as helpers notify the bot when they end; plan a
  check-in only for time-based follow-ups or as one late backstop (about twice the expected time) for long jobs.

### Merged notices
- In `drain`, pending `outcome` and `note` rows for the same bot (job wakes, helper follow-ups, SwarmHub notes) are typed
  as one task with one section each, and all marked typed together. `message`, `checkin` and completion rows stay
  separate.
- `note_main` appends new flags to a main-bot `note` row that is still pending instead of adding another.
- Autonomy changes and "not sent"/open-ask reminders become deferred rows (they ride with the next turn), dropping
  "Answer with one short sentence".

### Server edits stick
- Server: each bot row gains `revision` (integer, bumped by any change to name, template, model, instructions,
  projects, main, takes-messages/initiative, notifications — whoever made it) and `GET /api/bots` returns it.
  `register` already keeps a field the request leaves out (`keep(new, old)`).
- Mac: per bot and server, keep the **synced copy** (the server's values as last read). On each sync round, first read
  the server's bots: a field whose server value differs from the synced copy and that the person has not edited locally
  since is **adopted** into the app (and the synced copy updated). Then send only the fields the person actually changed
  locally since the synced copy, with `base_revision`. A bot nobody edited locally sends nothing (the 5-minute full
  re-send goes away; a bot the server has never seen is still registered whole).
- Both sides changed the same field: the server answers 409 for that bot with its current copy; the app keeps the
  person's edit (they just made it), shows "Changed on the server too — kept yours" in the bot's settings, and resends
  on the new base. Different fields changed on each side merge without a prompt.
- Older servers without `revision`: today's behaviour.

### Quota fallback
- **Fleet fallback list** in bot settings: `fallback_models: [{template, model}]`, ordered, default
  `[{swarmhub-codex, gpt-6.2-sol}]`; editable in the app next to the default models. A bot may opt out
  (`fallback: false`), e.g. a bot that must stay on one provider.
- **Detection.** A bot's agent is *out of quota* when its provider reports it: the agent's status turns `error` or a
  turn ends with an error whose text matches that provider's quota/limit wording (Gemini/Antigravity
  `RESOURCE_EXHAUSTED`, 429, "quota"; Claude "usage limit"; Codex "usage limit"/"rate limit" or a Codex quota reading
  at 100%; OpenCode by its provider's message). Patterns live in one table per template, with a test per pattern.
  The reset time is taken from the message or the quota reading when it gives one; otherwise "retry in 60 minutes".
  An unrelated error (sign-in, crash) is **not** a quota event and never triggers a switch.
- **Switch, not edit.** The bot's saved model is not changed (so the Mac app's settings sync can't fight it). The
  server records `bot_state` `quota_fallback:<bot>` = `{from: template+model, to: template+model, since, until,
  reason}` and launches the bot's agent on the first fallback whose provider is not itself out of quota. The new agent's
  first task carries a bounded **carry-over** of the chat so far (last messages from the bot's history, ≤ 8 KB, oldest
  dropped first) and then the task that failed, which is put back to pending — so nothing the person sent is lost.
- **Going back.** After `until`, at the bot's next idle moment (no pending/typing row, no turn in the last 10 min),
  the server checks the provider (a quota reading where one exists, otherwise one trial turn is not spent: it simply
  relaunches on the saved model with the same carry-over) and clears the record. A second quota error within the
  hour sends it straight back to the fallback with `until` doubled (max 24 h).
- **Helpers** launched while a provider is out of quota skip it and use the next entry of the helper policy or the
  fleet fallback.
- **Limits.** At most one switch per bot per 10 minutes; if every fallback is out of quota too, the bot stops trying,
  and one notice goes to the person: "<bot> can't work: <providers> are out of quota until <time>."
- **Visible.** The app shows on the bot's row and header "On Codex gpt-6.2-sol until Gemini's quota resets (14:00)";
  the person gets one Needs Attention notice per switch (not per bot turn); the main bot gets a `quota` fleet note
  listing providers out of quota and until when, so it doesn't assign work to them.

## Left to the builder

- Exact caps for fleet notes and the deferred-row age limit (proposals above).
- How the "changed since" marker is stored per launch (alongside `noted_launch` is the natural place).
- Whether merged notices need a total size cap (each job wake carries up to 2,000 characters of log tail).

## Decided

- Only the person and the main bot write fleet notes.
- Tells are quiet by default; `alert` wakes.
- Asks, hand-offs and the person's messages always wake.
