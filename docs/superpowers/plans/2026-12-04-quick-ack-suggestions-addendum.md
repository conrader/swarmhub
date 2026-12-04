# Addendum to 2026-12-04-quick-ack-and-burst-merge.md — Tasks 10–12: suggested next message

**Spec:** `docs/superpowers/specs/2026-12-04-suggested-next-message-design.md`. Runs after Task 9; builds on Task 1's runner (`quick_ack.rs`: `Runner`, `run`, `environment`, `clean`) and Task 2's route plumbing (bot/template/model resolution, `Cache`, `SLOTS`).

Global constraints (in addition to the plan's): suggestion ≤ **200** chars, one line; ≤ **6** prior messages, each ≤ **1000** chars; mission ≤ 2000 chars; direct chats only; Tab inserts, never sends; any failure silent.

### Task 10: Server route `POST /api/bots/{id}/suggest`
**Files:** Modify `HerdrWorkspace/src/quick_ack.rs` (or new `HerdrWorkspace/src/quick_ack/suggest.rs` if quick_ack.rs passes ~600 lines); `main.rs` route merge.
**Interfaces:** body `SuggestRequest { last_id: String /*uuid*/, mission: Option<String>, before: Vec<Line> /*≤6*/, choice: Option<Vec<String>> }` (deny_unknown_fields, validated like `Request`); answer `200 {"suggestion": string|null}`; reuses resolution, `SLOTS`, a second bounded cache keyed `(bot id, last_id)`. System prompt (fixed copy): "You suggest the next message the person could send to {bot}. Write it as the person, in their language, at most 30 words. It must move {bot}'s mission forward: {mission}. If {bot} just offered choices, pick the one that best serves the mission and say why in a few words. Do not explain yourself. Output only the message." No mission → use the bot's instructions (first 2000 chars) in that slot.
- [ ] Tests (fake programs as in Task 1): prompt carries mission and ≤6 lines; choice options appear; no-mission fallback uses instructions; cached per last_id; invalid input 400; unknown bot 404; null on failure/busy slots.
- [ ] Commit "Suggested next message: server route".

### Task 11: App — fetch and cache the suggestion
**Files:** Create `Sources/AgentApp/Stores/AppStore+Suggestion.swift`, `Sources/AgentApp/Backends/HerdrSuggest.swift`; Test `Tests/AgentAppTests/SuggestedMessageTests.swift`.
**Interfaces:** `HerdrClient.suggest(bot:lastID:mission:before:choice:) async throws -> String?` (404/405 → nil); `AppStore.suggestion(for bot: Bot) -> String?` (cached, keyed by last message id); `AppStore.refreshSuggestion(for bot: Bot)` — called when the chat becomes visible and when a turn finishes in the visible chat; no call while streaming, for group chats, sample/mock bots, or when the composer has text. Mission from the existing missions cache (`HerdrMissions`), fetched once per open if absent.
- [ ] Tests (HandoffBridge gains `suggestSentence`, `suggests` log): opening a chat asks once; a finished reply asks again with the new last id; a second open with no new message uses the cache (no request); streaming → no request; failure → nil, no warning/alert; group chat → no request; body has mission and ≤6 lines, choice options when the last bot row has an open choice card (reuse `OpenCardIndex`/`choiceStatus`).
- [ ] Commit "Suggested next message: app fetch and cache".

### Task 12: Composer — ghost text and Tab
**Files:** Modify `Sources/AgentApp/Views/ComposerView.swift` (`placeholder` at :36 and the key handling), `Sources/AgentApp/Views/ChatView.swift` (pass `store.suggestion(for:)`); Test `SuggestedMessageTests.swift` (+ mounted-view test if the existing helpers allow).
**Behaviour:** empty composer + suggestion → suggestion shown as the placeholder in `.secondary` with a small "Tab" hint; Tab inserts it (cursor at end) — only when the composer is empty and no @mention menu is open; Enter on an empty composer still does what it does today (never sends the suggestion); typing hides it; accessibility label "Suggested message: …", identifier `chat.suggestion`.
- [ ] Tests: Tab on empty composer fills text; Tab with text or with the mention menu open does not; Enter on empty composer does not send; suggestion cleared when a new message arrives.
- [ ] Manual check with the `run` skill on an idle bot with a mission.
- [ ] Commit "Composer: suggested next message, Tab to use it".
