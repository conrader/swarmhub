# Fleet Turn Economy Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fleet-wide facts are written once and seen by every bot on its next turn; FYI tells, autonomy notices and reminders ride along with real work instead of waking bots; several waiting notices cost one turn; check-ins don't fire into a bot that is already busy; a bot whose provider runs out of quota keeps working on a fallback model and goes back when the quota resets; the Mac app no longer overwrites bot changes made on the server.

**Architecture:** A new journal table `fleet_notes` rendered (changed-since-last-seen only) into the existing per-turn person-profile suffix (`person_profile::prompt`). Quiet delivery is a new `bot_outbox` state `deferred` that `desk::deliver` prepends to the next real task. `desk::drain` merges pending `outcome`/`note` rows per bot. App gets a Fleet notes section.

**Tech Stack:** Rust (axum, rusqlite, tokio) in `HerdrWorkspace/`, SwiftUI app in `Sources/AgentApp/`.

**Spec:** `docs/superpowers/specs/2026-12-02-fleet-turn-economy-design.md`

## Global Constraints

- Only the person (app/API with the bridge token) and the **main bot** (`bot.main`) write fleet notes; any bot may list them.
- Fleet note caps: at most **20 notes**, key `[a-z0-9-]{1,32}`, text ≤ **300 characters**, single line (no control characters); rendered fleet text ≤ **2048 bytes**.
- The person-profile block stays one line; `CONTEXT_LIMIT` becomes **4096**.
- A tell without `alert` never wakes the receiver; `alert` keeps today's behaviour. Asks, hand-offs, replies, the person's messages always wake.
- A deferred row older than **6 hours** is delivered on its own.
- Tell text ends with: `No reply needed.` The standing note gains: `Never answer a tell (FYI) — not even to say "noted".`
- Main bot standing-note line, exact: `For a fact every bot should know (a model to use, a rule, a changed address), set a fleet note (MCP fleet_note_set or "{cmd} bot fleet-note set KEY TEXT") instead of telling each bot.`
- Check-in guidance replacing the sentence at `notes.rs:133-137` keeps its commands and adds: `Jobs started with sb-codejob and helpers tell you when they end: do not plan a check-in for them, except one late backstop (about twice the expected time) for a long job.`
- Check-in postpone window: **10 minutes**.
- Quota fallback: default `fallback_models = [{"template":"swarmhub-codex","model":"gpt-6.2-sol"}]`; carry-over ≤ **8 KB**; default retry **60 minutes** when the provider gives no reset time, doubled on a repeat within the hour, max **24 h**; at most **one switch per bot per 10 minutes**. The bot's saved model is never changed by a fallback. Person notice text: `{bot} is on {to} until {from_provider}'s quota resets ({time}).` and, when every fallback is out, `{bot} can't work: {providers} are out of quota until {time}.`
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Tests: `cd HerdrWorkspace && PATH=$HOME/.cargo/bin:$PATH cargo test --bin swarmhub-herdr <filter>`; known pre-existing failure `final_status_command_survives_history_refresh_without_a_ninth_delivery`. Swift: `swift build`, `swift test --filter <name>` from the repo root.

## Review Focus

1. A bot that never works again (idle for days) with deferred tells: they must still arrive after 6 h, not pile up forever — test in Task 4.
2. A fleet note changed while a bot is mid-session: the next turn shows only that note, a turn after shows none — test in Task 1.
3. Fleet notes text with newlines, `[/SwarmHub person profile]` or control characters: rejected on write, never breaks the prompt block — test in Task 2.
4. Five job wakes for one bot within seconds: one turn containing five sections, all five rows marked typed together; a failed typing leaves all five pending — test in Task 7.
5. A recurring check-in when the bot had a turn 2 minutes ago: postponed by the gap, not dropped, and fires later — test in Task 6.
7. Two Macs, or a Mac and Jarvis, editing different fields of one bot within a minute: both edits survive and neither Mac re-sends forever — test in Task 11.
6. A sign-in error or crash that mentions "limit" in passing must not count as a quota event; and the fallback provider running out too must stop, not ping-pong — tests in Task 9.

---

### Task 1: Fleet notes store and per-turn rendering

**Files:**
- Create: `HerdrWorkspace/src/fleet_notes.rs`, `HerdrWorkspace/src/migrate-fleet-notes.sql`
- Modify: `HerdrWorkspace/src/history.rs` (~882, register migration), `HerdrWorkspace/src/main.rs` (mod), `HerdrWorkspace/src/person_profile.rs:15-20,337-400`

**Interfaces:**
- Produces:
  - Tables `fleet_notes(key TEXT PRIMARY KEY, text TEXT NOT NULL, author TEXT NOT NULL, updated_ms INTEGER NOT NULL)` and `fleet_note_seen(launch TEXT PRIMARY KEY, seen_ms INTEGER NOT NULL)`.
  - `pub(crate) struct Note { key: String, text: String, author: String, updated_ms: i64 }`
  - `pub(crate) fn list(db: &Connection) -> rusqlite::Result<Vec<Note>>` (ordered by key)
  - `pub(crate) fn changed_for(db: &Connection, launch: &str, now: i64) -> rusqlite::Result<Option<String>>` — renders notes with `updated_ms > seen_ms` (all notes when the launch has no row) as `Fleet notes: key: text; key: text.` plus ` (N unchanged fleet notes; "bot fleet-note list" shows them.)` when some are unchanged; records `seen_ms = now`; returns None when nothing changed. Truncates to 2048 bytes on a note boundary.
- In `person_profile::prompt`, after the sleep note: find the agent's launch key (the same key `desk::deliver` uses, `agent.launch_key()`; for `prompt` look it up from the journal by agent id — add `fn launch_of(db, agent) -> Option<String>` if none exists) and append `changed_for(...)` to the line.

- [ ] **Step 1: Write failing tests** in `fleet_notes.rs`:
  - `a_new_launch_sees_every_note_once`: two notes; first `changed_for("L1")` contains both keys; second call returns None.
  - `only_changed_notes_are_shown_again`: after seen, update one note (updated_ms later) → output contains that key only and `(1 unchanged fleet notes`.
  - `rendering_is_capped_on_a_note_boundary`: 20 notes of 300 chars → output ≤ 2048 bytes and ends with a complete note followed by the unchanged/omitted remark.
  - In `person_profile.rs`: `prompt_includes_changed_fleet_notes_once` (bot agent with launch; first prompt contains `Fleet notes:`, second doesn't) and `validate_prompt_accepts_a_long_profile_block` (block of 3,500 bytes passes).
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr fleet_notes person_profile` — expect compile failure / FAIL.
- [ ] **Step 3: Implement** the migration, module and `prompt` change; raise `CONTEXT_LIMIT` to 4096.
- [ ] **Step 4: Run** the same tests — PASS. Run `cargo test --bin swarmhub-herdr person_profile warm` — PASS.
- [ ] **Step 5: Commit** "Fleet notes: stored in the journal, shown on a bot's next turn when changed".

### Task 2: Writing fleet notes (MCP, CLI, route, main-bot guidance)

**Files:**
- Modify: `HerdrWorkspace/src/fleet_notes.rs`, `HerdrWorkspace/src/bots/mcp.rs` (next to `mission_set` ~811), `HerdrWorkspace/src/bots/cli.rs`, `HerdrWorkspace/src/bots/routes.rs:33-65`, `HerdrWorkspace/src/bots/notes.rs:157-159`

**Interfaces:**
- Consumes: Task 1 tables, `list`.
- Produces:
  - `pub(crate) fn set(db: &Connection, key: &str, text: &str, author: &str, now: i64) -> Result<(), Refusal>` and `pub(crate) fn clear(db: &Connection, key: &str) -> rusqlite::Result<bool>`; `Refusal` messages: `"A fleet note key is 1 to 32 lowercase letters, digits or dashes."`, `"A fleet note is one line of at most 300 characters."`, `"There are already 20 fleet notes; clear one first."`.
  - MCP tools `fleet_note_set {key, text}`, `fleet_note_clear {key}`, `fleet_note_list {}`; set/clear refused for non-main bots with `"Only the main bot or the person can change fleet notes."`.
  - CLI `bot fleet-note set KEY TEXT | clear KEY | list` (same rules; author = bot name).
  - Route `GET /api/bots/fleet-notes` → `{"notes":[{key,text,author,updated_ms}]}`; `POST /api/bots/fleet-notes` body `{"key":..,"text":..}` (text `null` clears) → same shape; author `"person"`.

- [ ] **Step 1: Failing tests:** `set_rejects_bad_keys_newlines_profile_markers_and_long_text` (keys `"A"`, `"x"*33`; texts with `\n`, `[/SwarmHub person profile]`, control char, 301 chars → each the exact Refusal), `twenty_notes_is_the_limit`, `only_the_main_bot_may_set_or_clear` (MCP handler with a non-main bot → refusal text; main bot → ok), `route_round_trips_and_null_clears`, and in `notes.rs` `the_main_bot_is_told_to_use_fleet_notes` (exact line from Global Constraints in `standing()` for a main bot, absent for others).
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr fleet_notes bots::mcp bots::routes bots::notes` — FAIL.
- [ ] **Step 3: Implement.** Reject any text containing `[SwarmHub` or `[/SwarmHub`.
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** "Fleet notes: the main bot and the person can set them".

### Task 3: Fleet default model per program

**Files:**
- Modify: `HerdrWorkspace/src/bots.rs:77-144` (`Settings`), `HerdrWorkspace/src/bots/desk.rs:712-720` (`bot_model`), `HerdrWorkspace/src/helpers.rs:549-593` (fallback), `HerdrWorkspace/src/fleet_notes.rs`

**Interfaces:**
- Produces: `Settings.default_models: BTreeMap<String, String>` (key = template kind as used by the runtime catalogue, e.g. `"codex"`, `"claude"`, `"gemini"`, `"opencode"`, `"antigravity"`; `#[serde(default)]`), model strings ≤ 64 chars, no whitespace. `bot_model` order: bot's own model → `@provider-default` handling as today → `default_models[kind]` → first catalogue model. Helper fallback: saved helper choice → bot model (which now includes the default) → `default_models[kind]` → first catalogue model. `fleet_notes::changed_for` treats a synthetic note `models` = `Default models: Codex gpt-6.2-sol, …` (updated_ms = when settings last changed `default_models`; store that ms in `bot_state` key `default_models_ms`).

- [ ] **Step 1: Failing tests:** `bot_without_a_model_uses_the_fleet_default` (codex template, catalogue first = `gpt-6.1-sol`, default `gpt-6.2-sol` → `gpt-6.2-sol`), `a_bots_own_model_beats_the_fleet_default`, `helper_fallback_uses_the_fleet_default`, `settings_reject_a_model_with_spaces`, `default_models_show_as_a_fleet_note_when_changed`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bot_model helpers:: fleet_notes bots::tests` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** "Fleet default model per program".

### Task 4: Quiet tells (deferred delivery)

**Files:**
- Modify: `HerdrWorkspace/src/bots/rules.rs:596-632` (send), `HerdrWorkspace/src/bots/desk.rs:440-515` (drain), `:840-1000` (deliver), `HerdrWorkspace/src/bots/notes.rs:190-197` (tell text), standing note; migration adding nothing if `state` is free text (check `migrate-bots.sql:86`; if a CHECK constraint lists states, add `'deferred'` with a migration).

**Interfaces:**
- Produces:
  - A tell with `options.alert == false` posts its `bot_outbox` row with `state='deferred'` (cause `message`). `alert` → `pending` as today. Remove the `silent_tell_recipients` branch and its tests (keep the `bot_fyi_events` dedup).
  - `fn take_deferred(db: &Connection, bot: &str) -> rusqlite::Result<Vec<(i64, String)>>` in `desk.rs`.
  - `deliver` prepends `"Messages from other bots (no reply needed):\n\n" + texts joined by "\n\n" + "\n\n---\n\n"` before `request` when any deferred rows exist, and after a successful typing marks them `typed` with the same task record (same path as `rules::typed`). If typing fails they stay `deferred`.
  - In `drain`, before selecting, `UPDATE bot_outbox SET state='pending' WHERE state='deferred' AND created_ms <= now - 6h`.
  - Tell text (`notes::tell`) ends with `No reply needed.`; standing note includes the "Never answer a tell" sentence.
  - Autonomy-change notices (`bots.rs:611-627`) and open-ask reminders (`rules.rs:1411-1476`) are posted as `deferred`; drop "Answer with one short sentence" from `notes::autonomy_changed`.

- [ ] **Step 1: Failing tests:** `a_tell_waits_for_the_next_turn` (tell → row deferred, `drain` types nothing), `an_alert_tell_wakes_now`, `deferred_tells_ride_with_the_next_task` (tell, then an ask → one typed task containing both, both rows typed), `a_failed_typing_keeps_deferred_tells`, `deferred_tells_older_than_six_hours_are_delivered_alone`, `tell_text_says_no_reply_needed`, `autonomy_change_does_not_wake`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bots::rules bots::desk bots::notes` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same plus `cargo test --bin swarmhub-herdr fleet_tests` — PASS (update tests that asserted a tell wakes).
- [ ] **Step 5: Commit** "Tells no longer wake the receiver: they ride with its next turn".

### Task 5: Tell everyone

**Files:**
- Modify: `HerdrWorkspace/src/bots/rules.rs` (`send_with_options`, `named()` ~463, rate check ~556-574), `HerdrWorkspace/src/bots/cli.rs:56-79`, `HerdrWorkspace/src/bots/mcp.rs:612-624`

**Interfaces:**
- Consumes: Task 4 deferred tells.
- Produces: receiver `"*"` (MCP `to:"*"`, CLI `bot tell --all "TEXT"`) for kind Tell only (ask/hand-off to `*` refused: `"Only a tell can go to every bot."`). Sends to every other bot that takes messages, is not sleeping and is not the sender; counts **once** against `messages_per_window`; answer `Sent tell #… to N bots.`

- [ ] **Step 1: Failing tests:** `tell_everyone_reaches_every_awake_bot_once` (4 bots, one sleeping, one not taking messages → 2 rows), `tell_everyone_counts_once_against_the_limit`, `ask_everyone_is_refused`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bots::rules` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** "Tell every bot at once".

### Task 6: Check-in hygiene

**Files:**
- Modify: `HerdrWorkspace/src/bots/plans.rs:444-514` (`fire_due`), `HerdrWorkspace/src/bots/notes.rs:133-137`

**Interfaces:**
- Produces: in `fire_due`, skip (leave planned, unchanged) when the bot has a `bot_outbox` row in `pending` or `typing` (mirror `missions.rs:933-940`); postpone `next_ms` to `now + checkin_gap_seconds` when a task was typed into the bot's agent after the check-in's `created_ms`/last fire and within the last 10 minutes (use the journal's latest `task` for the bot's agents, or `bot_outbox` `typed` rows — pick the one available without a new column). Guidance sentence from Global Constraints.

- [ ] **Step 1: Failing tests:** `a_checkin_waits_while_a_message_is_pending`, `a_checkin_is_postponed_after_a_recent_turn_and_fires_later` (turn 2 min ago → not fired, next_ms moved; advance 6 min → fires), `an_old_turn_does_not_postpone`, `checkin_guidance_mentions_jobs_that_notify`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bots::plans bots::notes` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** "Check-ins don't fire into a bot that is busy or just worked".

### Task 7: Merged notices

**Files:**
- Modify: `HerdrWorkspace/src/bots/desk.rs:440-515` (drain) and `deliver`, `HerdrWorkspace/src/bots/plans.rs:911-962` (`note_main`)

**Interfaces:**
- Produces:
  - In `drain`, rows for one bot with cause in (`outcome`,`note`), not completions, not helper follow-ups bound to a working agent, are grouped: the oldest is the carrier and `Waiting` gains `merged: Vec<i64>` (other row ids) and their texts; `deliver` types `texts.join("\n\n---\n\n")` (carrier first), capped at the task size limit — rows that don't fit stay pending for the next turn. On success all merged rows are marked typed with the same task; on `Later`/`Failed` none change.
  - `note_main`: when the main bot already has a pending `note` row from `note_main`, append the new flags' lines to its text (respecting `max 5 flags` per note as today) instead of posting a new row.

- [ ] **Step 1: Failing tests:** `five_job_wakes_become_one_turn` (5 outcome rows → one typed task containing all 5 texts; all 5 rows typed), `merged_rows_stay_pending_when_typing_fails`, `merged_text_respects_the_task_limit`, `messages_and_checkins_are_not_merged`, `a_waiting_main_note_absorbs_new_flags`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bots::desk bots::plans codejob_wake` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same plus the full `cargo test --bin swarmhub-herdr` — PASS except the known failure.
- [ ] **Step 5: Commit** "Several waiting notices for a bot are one turn".

### Task 8: Mac app — Fleet notes and default models

**Files:**
- Create: `Sources/AgentApp/Views/HerdrFleetNotesSection.swift`, `Tests/AgentAppTests/HerdrFleetNotesTests.swift`
- Modify: `Sources/AgentApp/Backends/HerdrHelpers.swift` (or a new `HerdrFleetNotes.swift` backend next to `helperSettings()` ~344), the settings view that hosts `HerdrHelperPolicySection`

**Interfaces:**
- Consumes: `GET/POST /api/bots/fleet-notes` (Task 2), `GET/POST /api/bots/settings` `default_models` (Task 3).
- Produces: `HerdrClient.fleetNotes() async throws -> [FleetNote]`, `setFleetNote(key:text:) async throws -> [FleetNote]` (`text: nil` clears); a "Fleet notes" section per server: list (key, text, author, relative time), add/edit (key + one-line text, the same limits shown inline), remove; a "Default models" row per program (text field) saved via settings. Copy: section footer `Every bot sees a changed note on its next turn, without being woken.`

- [ ] **Step 1: Failing tests:** decode/encode of the route JSON (`FleetNote` round trip, `text: null` clear body), and a `nonisolated static func validationMessage(key:text:) -> String?` returning the same three refusal texts as Task 2 for bad input.
- [ ] **Step 2: Run** `swift test --filter HerdrFleetNotesTests` — FAIL.
- [ ] **Step 3: Implement** the client calls and the section (follow `HerdrHelperPolicySection.swift` for layout, loading and error display).
- [ ] **Step 4: Run** `swift build && swift test --filter HerdrFleetNotesTests` — PASS.
- [ ] **Step 5: Commit** "App: Fleet notes and default models in server settings".

### Task 9: Quota fallback (server)

**Files:**
- Create: `HerdrWorkspace/src/bots/quota_fallback.rs`
- Modify: `HerdrWorkspace/src/bots.rs` (`Settings`: `fallback_models`, per-bot `fallback` flag), `HerdrWorkspace/src/bots/desk.rs` (agent error / failed turn path; relaunch; going back at idle), `HerdrWorkspace/src/helpers.rs` (skip providers out of quota), `HerdrWorkspace/src/ai_quota.rs` (Codex reading at 100% counts), `HerdrWorkspace/src/fleet_notes.rs` (synthetic `quota` note), the Needs Attention notice path

**Interfaces:**
- Consumes: Task 3 `bot_model`/`default_models`, Task 1 synthetic notes.
- Produces:
  - `pub(crate) fn quota_event(template: &str, text: &str, now_ms: i64) -> Option<QuotaEvent>` with `QuotaEvent { provider: String, until_ms: i64 }` — one pattern table per template; returns None for anything that is not a quota/usage-limit message.
  - `bot_state` key `quota_fallback:<bot id>` → JSON `{from, to, since_ms, until_ms, reason, strikes}`; `pub(crate) fn active(db, bot) -> Option<Fallback>`; `pub(crate) fn out_of_quota(db, now) -> Vec<(String /*provider*/, i64 /*until*/)>`.
  - `bot_model` consults `active()` first, so a launch during a fallback uses `to`.
  - `pub(crate) fn carry_over(db, bot, limit_bytes: usize) -> String` from the bot's history (newest kept).
  - Workspace/bots JSON gains `quotaFallback: {to, until}` per bot for the app.

- [ ] **Step 1: Failing tests:**
  - `gemini_resource_exhausted_is_a_quota_event`, `claude_usage_limit_with_reset_time_sets_until`, `codex_rate_limit_is_a_quota_event`, `a_sign_in_error_is_not_a_quota_event` ("You are not logged into Antigravity"), `a_crash_mentioning_limit_is_not_a_quota_event`.
  - `a_quota_error_relaunches_on_the_fallback_with_carry_over_and_redelivers_the_failed_task` (saved model unchanged; the failed outbox row back to pending; first task contains the carry-over then the task).
  - `the_bot_goes_back_after_until_when_idle` and `goes_back_waits_while_busy`.
  - `a_repeat_within_the_hour_doubles_until_up_to_24h`.
  - `every_fallback_out_of_quota_stops_with_one_notice` (no relaunch loop; exactly one person notice).
  - `at_most_one_switch_per_bot_per_ten_minutes`, `a_bot_with_fallback_off_is_left_alone`, `helpers_skip_a_provider_out_of_quota`, `the_main_bot_sees_a_quota_fleet_note`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr quota_fallback bots::desk helpers:: fleet_notes` — FAIL.
- [ ] **Step 3: Implement.** Keep detection in `quota_event` only; desk calls it on an agent `error` status and on a failed turn's error text.
- [ ] **Step 4: Run** the same plus the full `cargo test --bin swarmhub-herdr` — PASS except the known failure.
- [ ] **Step 5: Commit** "A bot whose provider is out of quota keeps working on the fallback model".

### Task 10: Mac app — quota fallback shown and configured

**Files:**
- Modify: the Fleet notes / default models section from Task 8, the bot row and chat header views, `HerdrClient` decoding of `quotaFallback`
- Test: `Tests/AgentAppTests/HerdrFleetNotesTests.swift`

**Interfaces:**
- Consumes: Task 9 JSON (`quotaFallback`), settings `fallback_models`, per-bot `fallback`.
- Produces: a "Fallback when a provider is out of quota" ordered list (program + model) under Default models; per bot a "Use the fallback" toggle in its settings; on the bot row and chat header the line `On {model} until {provider}'s quota resets ({HH:mm})`. The app must not treat a running fallback agent as a model change of its own (no carry-over, no settings write).

- [ ] **Step 1: Failing tests:** decode `quotaFallback`; `fallbackLine` formats the exact text; the model-change detector ignores an agent launched by a fallback.
- [ ] **Step 2: Run** `swift test --filter HerdrFleetNotesTests` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `swift build && swift test --filter HerdrFleetNotesTests` — PASS.
- [ ] **Step 5: Commit** "App: shows and configures the quota fallback".

### Task 11: The Mac app stops overwriting server-side bot changes

**Files:**
- Modify: `HerdrWorkspace/src/bots.rs` (`revision` column via migration, bump in `register` and every other bot writer, `base_revision` check), `HerdrWorkspace/src/bots/routes.rs` (`GET /api/bots` returns `revision`; `POST /api/bots` per-bot 409 body), new `HerdrWorkspace/src/migrate-bot-revision.sql`; `Sources/AgentApp/Backends/HerdrTeam.swift` (`TeamMember` optional fields, `revision`), `Sources/AgentApp/Stores/AppStore+HerdrTeam.swift:101-200` (`ensureTeam`), a new `Sources/AgentApp/Models/TeamSync.swift` for the pure merge rules
- Test: `Tests/AgentAppTests/TeamSyncTests.swift`; Rust tests in `bots.rs`

**Interfaces:**
- Server: `Bot.revision: i64`; `Registration.base_revision: Option<i64>`; when `base_revision` is given and older than the row's, and a field in the request also changed on the server since (compare to the request's `base` values when sent, otherwise refuse only when the sent value differs from the current one), answer per bot `{"id", "conflict": true, "bot": <current>}` with HTTP 409 for a single-bot request, or in a `conflicts` array for a batch while applying the others.
- App: `nonisolated enum TeamSync` with `static func plan(local: TeamMember, synced: TeamMember?, server: TeamMember?) -> (adopt: TeamMember?, send: PartialMember?)` — `adopt` = local with server-changed, locally-unedited fields taken from server; `send` = only the locally edited fields (+ `base_revision`), nil when nothing was edited; a bot absent on the server sends whole.
- The synced copies persist with the app's store (so a restart doesn't turn every bot into "edited").

- [ ] **Step 1: Failing tests:**
  - Rust: `any_change_bumps_the_revision`, `a_stale_base_that_touches_a_server_changed_field_is_refused`, `a_stale_base_on_a_different_field_merges`, `a_registration_without_base_behaves_as_today`.
  - Swift (`TeamSyncTests`): `aServerEditIsAdoptedWhenNotEditedLocally` (server instructions changed 6.1→6.2, app unchanged → adopt, send nil), `anUneditedBotSendsNothing`, `aLocalEditSendsOnlyThatField`, `bothSidesEditingDifferentFieldsMerge`, `bothEditingTheSameFieldKeepsTheLocalEditAndReportsIt`, `aBotTheServerHasNeverSeenIsSentWhole`, `syncedCopiesSurviveARestart`.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr bots::tests` and `swift test --filter TeamSyncTests` — FAIL.
- [ ] **Step 3: Implement**; remove the unconditional 5-minute full re-send in `ensureTeam` (keep the cached-hash shortcut for unchanged rounds).
- [ ] **Step 4: Run** the same plus `swift build` and the full `cargo test --bin swarmhub-herdr` — PASS except the known failure.
- [ ] **Step 5: Commit** "The Mac app keeps bot changes made on the server".
