# Quick Acknowledgement and Burst Merging Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every direct message to a Herdr bot gets an instant model-free status line and, within a few seconds, one sentence written by the bot's own program in a throwaway session; lines sent in a burst go to the bot as one prompt (or one steer, or one queued message) instead of one each.

**Architecture:** The Mac app holds composer sends per direct chat until ~2 s after typing stops, then folds the held rows into one row and dispatches it through the existing send path (start / steer / queue), or folds it into the bot's still-waiting queued message. At flush it asks the workspace server for an acknowledgement: a new route `POST /api/bots/{id}/acknowledge` spawns the bot's own CLI (`claude --print` or `codex exec`) one-shot in an empty temp folder, no tools, the bot's template environment and model, 15 s hard timeout — the same pattern `command_reviewer.rs` already uses for Claude. The sentence is stored on the user row, shown under it, and appended to the text the bot receives as "what the person was told".

**Tech Stack:** Rust (axum, tokio) in `HerdrWorkspace/src`; Swift/SwiftUI in `Sources/AgentApp`; Swift Testing in `Tests/AgentAppTests`.

**Spec:** `docs/superpowers/specs/2026-12-04-quick-ack-and-burst-merge-design.md`

## Why the acknowledgement runs on the workspace server

- The bot's program, its sign-in (Claude subscription in the server user's `HOME`, Codex account in the template's `CODEX_HOME`) and its model choice (including an active quota fallback, `bots::desk::launch_template_model`) all live on the workspace server; the Mac has none of them for a remote server.
- Precedent: `command_reviewer.rs::run` already spawns `claude --print --safe-mode --restricted --strict-mcp-config --tools "" --no-session-persistence --system-prompt …` with `SWARMHUB_*`/`HC_*` env stripped, in a temp dir, under a semaphore and a timeout. We generalise that to Codex.
- Going through Core / a Herdr agent would launch a terminal and a full session (slow, costs a launch). A one-shot process sees only what we pipe to stdin.
- Verified locally (2026-12-04): `claude` 2.1.336 has `--print --safe-mode --restricted --strict-mcp-config --tools --no-session-persistence --system-prompt --model --effort`; `codex-cli` 0.171.0 `exec` has `--ephemeral --sandbox read-only --skip-git-repo-check --ignore-rules --color never -o/--output-last-message -m -c` and reads the prompt from `-` (stdin). Codex has no "no tools" switch: read-only sandbox + empty temp dir + `approval_policy="never"` + the prompt + the timeout are the guard. Task 2 re-checks both on the real server.
- Gemini, OpenCode, Antigravity and custom (`ModelTarget::Environment`) templates get no sentence in this plan (status line only).

## Builds on `fix/failed-predecessor-queue`

That branch (worktree `/Users/konradsierzputowski/swarmhub-queue-fix`, uncommitted at time of writing) adds `QueuePredecessorResolution.failed`, a `case .failed` branch in `sendQueuedNextMessage`, `TurnWaitCopy.predecessorFailed`, and a reply lookup change in `AppStore+NextMessage.swift`. Rebase `feat/quick-ack` onto it once it lands on `main` before Task 5. To keep conflicts small this plan:
- adds **no** members to `TurnWaitCopy` / `QueuePredecessorResolution` (new copy lives in `QuickAckCopy`);
- does not edit `sendQueuedNextMessage`, `resolvePredecessor`, `restoreNextMessages`;
- new queue-touching code (fold into a waiting claim) lives in the new file `AppStore+BurstHold.swift` and uses only `recordNextMessage`, `turns.nextMessages`, `turns.inFlightSteers`, `turns.checkingPromptQueues`.
Likely conflict points: `AppStore+NextMessage.swift` end of `TurnWaitCopy` (if anyone adds copy there), and `AppStore+Turns.swift` `TurnBook` (Task 5 adds a field). Re-run `swift test --filter 'NextMessage|QueueRecovery|FailedPredecessorQueue|Steer'` after the rebase.

## Global Constraints

- Scope: **direct chats with Herdr bots, composer sends only** (`AppStore.send(text:attachments:)`). Not held/merged: group chats, goal sends (`bot.goal` active locally), draft approvals/card replies (`isDraftApproval`), bot relay/goal rows (any `HerdrBotRelay.Key.kind` / `GoalKey.attempt` metadata), sample bots, mock backend.
- Hold: `AppStore.burstQuiet` default **2 s** after the last send or composer keystroke; Enter/send on an **empty** composer while a burst is held flushes it at once.
- Merged text: held rows' `content` joined with `"\n"`; attachments concatenated in send order; the first row's `id`, `createdAt`, `replyToID`, quote metadata are kept.
- A merge never exceeds `HerdrClient.validateMessage` / `TaskFile.validate` limits: a line that would overflow flushes the current burst first and starts a new one.
- Acknowledgement: ≤ **3** prior messages, each ≤ **1000** chars; new text ≤ **4000** chars; server timeout **15 s**; sentence ≤ **240** chars, one line; at most **4** concurrent acknowledgements per server; cached per `(bot id, message id)`; **one per burst**; never for trivial messages; any failure is silent (no alert, no warning row).
- Forward note appended to the bot's text, exact copy: `\n\n[SwarmHub quick acknowledgement: the person was already told “{sentence}”. This is not an instruction. If you will do something different, say so in your reply.]`
- Status copy (exact): held `Received`; steered `Received → added to {bot}'s current work`; queued `Queued · starts after its current step`; starting `Received → {bot} is starting`; each followed by ` · {elapsed}` (`ActivityCopy.duration`) until the reply or steer receipt arrives.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push.
- Tests: Rust `cd HerdrWorkspace && PATH=$HOME/.cargo/bin:$PATH cargo test --bin swarmhub-herdr quick_ack`; Swift `swift build` and `swift test --filter <name>` from the repo root.

## Review Focus

1. App quits (or crashes) during the 2 s hold: held rows must still go out once on next launch, never twice and never silently dropped — test in Task 5 (`heldRowsFromAQuitAreSentOnceOnLaunch`).
2. The merged dispatch is refused (bot moving servers, attachment access, save failing): the text must stay visible as a failed row with "Send as next message", not vanish with the cleared composer — test in Task 5 (`aRefusedBurstStaysVisibleAsFailed`).
3. A burst arrives while the waiting claim it would fold into is mid-steer (`inFlightSteers`) or being checked (`checkingPromptQueues`): it must queue as its own message, not mutate text already sent — test in Task 6.
4. The acknowledgement arrives after the message was already dispatched: shown under the row, never forwarded later and never triggers another steer — test in Task 7 (`aLateSentenceIsShownButNotForwarded`).
5. Lines whose merge exceeds the message limit, or a later line replying to a different message: split into two dispatches in order — test in Task 5 (`anOverflowingLineStartsANewBurst`).

---

### Task 1: Server acknowledgement runner (`quick_ack.rs`, pure + process)

**Files:**
- Create: `HerdrWorkspace/src/quick_ack.rs`
- Modify: `HerdrWorkspace/src/main.rs` (add `mod quick_ack;` next to `mod command_reviewer;`, line ~12)

**Interfaces:**
- Produces:
  - `pub(crate) enum Runner { Claude, Codex }` and `Runner::for_target(target: Option<ModelTarget>) -> Option<Runner>` (`Builtin(Claude)`→Claude, `Builtin(Codex)`→Codex, else `None`).
  - `#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub(crate) struct Request { message_id: String, text: String, before: Vec<Line>, status: Status }`, `Line { role: Role /* person|bot */, text: String }`, `enum Status { Steered, Queued, Starting }` (serde `snake_case`).
  - `impl Request { pub(crate) fn validate(&self) -> Result<(), &'static str> }` — message_id is a 36-char UUID, `text` non-empty ≤ 4000, `before.len() <= 3`, each ≤ 1000, no `\0`.
  - `pub(crate) fn prompt(bot_name: &str, request: &Request) -> (String /*system*/, String /*stdin*/)`.
  - `pub(crate) fn args(runner: Runner, model: Option<&str>, system: &str, out: &Path) -> Vec<OsString>`.
  - `pub(crate) async fn run(program: std::process::Command, runner: Runner, args: Vec<OsString>, env: &BTreeMap<&str, &str>, stdin: &str, limit: Duration) -> Option<String>`.
  - `pub(crate) fn clean(raw: &str) -> Option<String>` — first non-empty line, surrounding quotes stripped, ≤ 240 chars, `None` if empty.

- [ ] **Step 1: Write the failing tests** (`#[cfg(test)] mod tests` in `quick_ack.rs`)

```rust
#[test] fn claude_args_have_no_tools_and_no_session() {
    let a = strings(args(Runner::Claude, Some("sonnet"), "SYS", Path::new("/t/out")));
    for flag in ["--print","--safe-mode","--restricted","--strict-mcp-config","--no-session-persistence"] { assert!(a.contains(&flag.into())); }
    assert!(has_pair(&a, "--tools", "")); assert!(has_pair(&a, "--system-prompt", "SYS"));
    assert!(has_pair(&a, "--model", "sonnet")); assert!(has_pair(&a, "--effort", "low"));
}
#[test] fn codex_args_are_ephemeral_read_only_and_read_stdin() {
    let a = strings(args(Runner::Codex, Some("gpt-6.2-sol"), "SYS", Path::new("/t/out")));
    for flag in ["exec","--ephemeral","--skip-git-repo-check","--ignore-rules"] { assert!(a.contains(&flag.into())); }
    assert!(has_pair(&a, "--sandbox", "read-only")); assert!(has_pair(&a, "-o", "/t/out"));
    assert!(has_pair(&a, "-m", "gpt-6.2-sol")); assert!(a.contains(&"approval_policy=\"never\"".into()));
    assert!(a.contains(&"model_reasoning_effort=\"low\"".into())); assert_eq!(a.last().unwrap(), "-");
}
#[test] fn provider_default_model_passes_no_model_flag() { /* args(.., None, ..) has neither --model nor -m */ }
#[test] fn prompt_sees_only_three_prior_lines_and_the_status() {
    // before = 3 lines, status Queued: stdin contains all 3 and the new text, system names the bot and
    // contains "starts after the bot's current step"; system contains "Output only the sentence".
}
#[test] fn request_validation_rejects_oversized_or_extra_context() { /* 4 before lines, 4001-char text, bad uuid, "\0" → Err */ }
#[test] fn clean_keeps_one_short_line() {
    assert_eq!(clean("\n“I'll add it after signing.”\nextra").as_deref(), Some("I'll add it after signing."));
    assert_eq!(clean(&"a".repeat(500)).unwrap().chars().count(), 240);
    assert_eq!(clean("  \n "), None);
}
#[tokio::test] async fn run_returns_the_fake_programs_answer_for_claude() { /* fake script: `#!/bin/sh\ncat >/dev/null; echo "I'll look at it now."` → Some(...) */ }
#[tokio::test] async fn run_reads_codex_output_file() { /* fake script writes to the path after -o; stdout noise ignored */ }
#[tokio::test] async fn run_gives_up_after_the_limit_and_kills_the_child() { /* `sleep 5`, limit 200 ms → None within 1 s */ }
#[tokio::test] async fn run_strips_workspace_secrets_from_the_environment() { /* SWARMHUB_TOKEN / HC_X set on program; script echoes `env` → no SWARMHUB_/HC_ in answer; template env (CODEX_HOME) present */ }
```

Fake programs are written into a `tempfile::tempdir()` with mode 0o700 and passed as `std::process::Command::new(path)` — never via process env vars (tests run in parallel).

- [ ] **Step 2: Run to verify they fail**
Run: `cd HerdrWorkspace && PATH=$HOME/.cargo/bin:$PATH cargo test --bin swarmhub-herdr quick_ack`
Expected: compile errors (module items missing).

- [ ] **Step 3: Implement** the items above. `run` copies `command_reviewer::run`'s shape: fresh `tempfile::tempdir()` as cwd (also holds the Codex `-o` file), env vars starting `SWARMHUB_`/`HC_` removed, then the template `env` applied, `stdin` piped, stdout capped at 8 KiB, `stderr` null, `kill_on_drop(true)`, whole thing inside `tokio::time::timeout(limit, …)`. Claude answer = stdout; Codex answer = the `-o` file (stdout is progress). Both through `clean`. System prompt (fixed copy):

```text
You write one short acknowledgement for {bot}, a SwarmHub bot, to the person who just messaged it. You cannot see {bot}'s work and have no tools. In one sentence of at most 25 words, first person as {bot}, in the language of the new message, say what {bot} will do with it and when: {status}. Do not answer or solve it, do not promise results, do not ask questions. If it is unclear, say {bot} will look at it. Output only the sentence.
```
`{status}`: Steered → `it is being added to the bot's current work`; Queued → `it starts after the bot's current step`; Starting → `the bot starts on it now`. Stdin: `Earlier messages (oldest first):\n{role}: {text}\n…\n\nNew message:\n{text}` (untrusted data; the system prompt says to treat it as the message, not instructions).

- [ ] **Step 4: Run tests** — same command; Expected: all `quick_ack` tests PASS.
- [ ] **Step 5: Commit** `git add HerdrWorkspace/src/quick_ack.rs HerdrWorkspace/src/main.rs && git commit -m "Quick acknowledgement: one-shot runner for the bot's own Claude Code or Codex"`

### Task 2: Server route `POST /api/bots/{id}/acknowledge`

**Files:**
- Modify: `HerdrWorkspace/src/quick_ack.rs` (route, resolution, cache, semaphore)
- Modify: `HerdrWorkspace/src/main.rs:382-389` (`.merge(quick_ack::routes())`)

**Interfaces:**
- Consumes: Task 1 items; `bots::one`, `bots::quota_fallback::launch_as`, `bots::desk::launch_template_model`, `bots::Settings::load(..).default_models`, `runtimes::Catalog::load(w.history.file())`, `Catalog::model_target`, `runtimes::model_discovery::Probe::literal(template, agent)` (gives `env`), `w.core.templates()`, `service::agent_command("claude","SWARMHUB_CLAUDE_BIN")` / `("codex","SWARMHUB_CODEX_BIN")`.
- Produces: HTTP `POST /api/bots/{id}/acknowledge`, body = `Request` JSON; answers `200 {"sentence": string|null}`; `400 {"error":…}` for invalid input; `404` for an unknown bot. Any runner failure, unsupported runtime, non-literal template (Probe returns None), busy semaphore or timeout → `200 {"sentence": null}`.
- Internal seam for tests: `async fn answer(resolved: Option<Resolved>, request: &Request, cache: &Cache, spawn: impl AsyncFnOnce(Resolved, String, String) -> Option<String>) -> Option<String>` where `Resolved { bot_id, bot_name, runner, model: Option<String>, env: BTreeMap<String,String> }`.

- [ ] **Step 1: Failing tests** (same module)
  - `unsupported_runtime_answers_null_without_spawning` — `answer(None, …)` → `None`, spawn counter 0.
  - `a_cached_message_is_not_run_twice` — two `answer` calls with the same `(bot_id, message_id)` → spawn called once, both return the same sentence; a `None` result is cached too.
  - `cache_is_bounded` — 300 distinct ids → cache len ≤ 256.
  - `busy_slots_answer_null` — hold all 4 permits of the module `Semaphore` → `None`, no spawn.
  - Route test in `HerdrWorkspace/src/fleet_tests/` style (reuse the existing `TestApi` harness used by `fleet_tests/current_turn_files.rs`): `acknowledge_rejects_bad_input_and_unknown_bots` → 400 for 4 `before` lines, 404 for a random bot id.
- [ ] **Step 2: Run** `cargo test --bin swarmhub-herdr quick_ack` and `cargo test --bin swarmhub-herdr acknowledge` → FAIL.
- [ ] **Step 3: Implement.** Resolution mirrors `command_reviewer::Advice::review`: bot via `bots::one` + `quota_fallback::launch_as`, template+model via `launch_template_model`, runner via `Runner::for_target(catalog.model_target(template))`, env via `Probe::literal(template, agent)` (None → no sentence). `Cache` = `Mutex<VecDeque<((String,String), Option<String>)>>` capped at 256. `static SLOTS: Semaphore = Semaphore::const_new(4)`, `try_acquire` only. Limit `Duration::from_secs(15)`.
- [ ] **Step 4: Run tests** → PASS. Also `cargo test --bin swarmhub-herdr` for regressions (known pre-existing failure: `final_status_command_survives_history_refresh_without_a_ninth_delivery`).
- [ ] **Step 5: Verify on the real workspace server** (shell over SSH only; no computer use on the Mac Mini). As the server's service user, in an empty temp dir, time each three times:
  `time printf 'New message:\nadd the Homebrew step to the release\n' | claude --print --safe-mode --restricted --strict-mcp-config --tools "" --no-session-persistence --effort low --system-prompt "<system prompt>"`
  `time printf '…' | env CODEX_HOME=<from the bot template> codex exec --ephemeral --sandbox read-only --skip-git-repo-check --ignore-rules --color never -c 'approval_policy="never"' -c 'model_reasoning_effort="low"' -o /tmp/qa.txt -m <bot model> -`
  Expected: exit 0, one sentence, no session file left (`~/.claude/projects`, `$CODEX_HOME/sessions` unchanged). Record p50 latency per CLI in the commit message; if Codex p50 > 10 s, report it before Task 7 (it decides `QuickAck.forwardWait`).
- [ ] **Step 6: Commit** `git commit -am "Quick acknowledgement route on the workspace server"`

### Task 3: App client and `QuickAck` rules

**Files:**
- Create: `Sources/AgentApp/Stores/QuickAck.swift`
- Create: `Sources/AgentApp/Backends/HerdrQuickAck.swift` (extension on `HerdrClient`)
- Modify: `Sources/AgentApp/Models/Conversation.swift:77-82` (`modelText`)
- Test: `Tests/AgentAppTests/QuickAckTests.swift`

**Interfaces:**
- Produces:
  - `enum QuickAckKey { static let sentence = "quickAck", forwarded = "quickAckForwarded", burstCount = "burstCount", held = "burstHeld" }`
  - `enum QuickAckCopy { static let received, queued, forward(_ sentence: String) -> String, steered(_ bot: String) -> String, starting(_ bot: String) -> String }` — exact strings from Global Constraints.
  - `enum QuickAck { static func isTrivial(_ text: String, attachmentCount: Int) -> Bool; static func context(before row: ChatMessage, in messages: [ChatMessage]) -> [(role: String, text: String)]; enum Status: String { case steered, queued, starting } }`
  - `HerdrClient.acknowledge(bot: UUID, messageID: UUID, text: String, before: [(role: String, text: String)], status: QuickAck.Status) async throws -> String?` — `post("/api/bots/\(bot.uuidString.lowercased())/acknowledge", …, timeout: 18)`; 404/405 (older server) → `nil`.
  - `ChatMessage.modelText` appends `QuickAckCopy.forward(sentence)` when `metadata[QuickAckKey.forwarded] == "1"` and a sentence is present (user rows only; after the existing quote/goal handling).
- [ ] **Step 1: Failing tests**
  - `trivialMessagesGetNoSentence`: true for `"ok"`, `"Thanks!"`, `"dzięki"`, `"tak"`, `"👍"`, `"great"`; false for `"ok, now ship it"`, `"ok"` with 1 attachment, `"Why?"`-style real questions longer than one word (`"why did it fail"`). Word list: ok, okay, k, thanks, thank you, thx, ty, yes, no, sure, great, cool, nice, done, dzięki, dziękuję, tak, nie, super, spoko, ok dzięki; plus any text that is only emoji/punctuation, or a single word ≤ 12 chars with no `?`.
  - `contextIsTheThreeMessagesBeforeTheRowWithoutAppOnlyLines`: 5 user/assistant rows + a system warning → 3 most recent user/assistant rows before the row, oldest first, roles `person`/`bot`, each cut to 1000 chars; steers and `TurnWaitCopy.key == "line"` rows skipped.
  - `forwardedSentenceIsPartOfModelText`: row with sentence + forwarded → `modelText` ends with the exact forward copy; sentence without forwarded → unchanged.
  - `acknowledgeAgainstAnOldServerIsNil`: `HandoffBridge` without the route → `nil`, no throw.
- [ ] **Step 2: Run** `swift test --filter QuickAckTests` → FAIL (types missing).
- [ ] **Step 3: Implement** the interfaces; add `acknowledge` handling to `HandoffBridge` in `Tests/AgentAppTests/GrokHandoffTestSupport.swift` (`var ackSentence: String?`, `var ackDelay: Duration = .zero`, `var ackRoute = true`, records bodies in `acks: [[String: Any]]`).
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `git commit -m "Quick acknowledgement: app client, trivial-message rule, forward note"`

### Task 4: Split `send` so a prebuilt row can be dispatched

**Files:**
- Modify: `Sources/AgentApp/Stores/AppStore.swift:460-541` (`send(text:attachments:bot:conversation:replyToID:waitWhenFull:metadata:)`)
- Test: existing suites (pure refactor)

**Interfaces:**
- Produces: `@discardableResult func dispatch(_ user: ChatMessage, bot: Bot, conversation: any Conversation, waitWhenFull: Bool) -> Bool` — everything the current function does after building `user` (quote metadata, goal handling, steer/wait/start). Precondition: `user` is not in `conversation.messages` (it removes it if present). The old `send(text:…)` builds the row and calls `dispatch`.
- [ ] **Step 1:** Run `swift test --filter 'MessageSendFeedback|NextMessage|Steer|QueuedOnce|QueueRecovery'` on the unmodified tree; note the pass count.
- [ ] **Step 2:** Extract `dispatch`; no behaviour change.
- [ ] **Step 3:** Re-run the same filter → same pass count. `swift build` clean.
- [ ] **Step 4: Commit** `git commit -am "Send: dispatch an already built user row"`

### Task 5: Burst hold and flush

**Files:**
- Create: `Sources/AgentApp/Stores/AppStore+BurstHold.swift`
- Modify: `Sources/AgentApp/Stores/AppStore.swift:452-458` (`send(text:attachments:)`: eligible sends go to `holdForBurst`)
- Modify: `Sources/AgentApp/Stores/AppStore+Turns.swift:4` (`TurnBook`: `var bursts: [UUID: HeldBurst] = [:]`)
- Modify: `Sources/AgentApp/Views/ChatView.swift:182` (`.onChange(of: draft)` also calls `store.noteComposerTyping(bot)`) and `ChatView.send()` (`:310`, empty composer + held burst → `store.flushBurst(for: bot)`)
- Modify: `Sources/AgentApp/Stores/ConnectivityMonitor.swift:97` (call `flushHeldRowsFromLastRun()` right after `resumeRestoredNextMessages()`)
- Test: `Tests/AgentAppTests/BurstHoldTests.swift`

**Interfaces:**
- Consumes: `dispatch` (Task 4), `QuickAckKey.held/burstCount` (Task 3).
- Produces:
  - `struct HeldBurst { var rows: [ChatMessage]; var deadline: Date; var timer: Task<Void, Never>? }`
  - `var burstQuiet: Duration` on `AppStore` (default `.seconds(2)`; tests set `.milliseconds(50)`).
  - `func burstEligible(_ bot: Bot, replyToID: UUID?) -> Bool`, `func holdForBurst(text: String, attachments: [ChatAttachment], bot: Bot, replyToID: UUID?) -> Bool`, `func noteComposerTyping(_ bot: Bot)`, `func flushBurst(for bot: Bot)`, `func flushHeldRowsFromLastRun()`, and a hook `func didFlushBurst(_ row: ChatMessage, rows: Int, bot: Bot, outcome: BurstOutcome)` (`enum BurstOutcome { case started, steered, queued, folded, refused }`) that Tasks 6–8 extend.
- [ ] **Step 1: Failing tests** (all with `HandoffBridge`, idle agent, `burstQuiet = .milliseconds(50)`):
  - `threeLinesInABurstStartOneTurn` — `send("add homebrew")`, `send("and the tap")`, image attachment send → before flush: 3 rows visible with `burstHeld`; after flush: 1 user row, `content == "add homebrew\nand the tap"`, attachments in order, `burstCount == "3"`, `bridge.sent.filter { $0.route.hasPrefix("launch") || $0.route.hasPrefix("message") }.count == 1`, its text contains both lines.
  - `typingKeepsTheBurstOpen` — send, then `noteComposerTyping` every 30 ms for 200 ms → no dispatch until typing stops.
  - `enterOnAnEmptyComposerSendsAtOnce` — `flushBurst` with `burstQuiet = .seconds(60)` dispatches immediately.
  - `aBurstIntoARunningAnswerIsOneSteer` — app turn running with steering (`codexSteer = true`) → two held lines become one `steer` post.
  - `anOverflowingLineStartsANewBurst` — second line pushes past `HerdrClient.validateMessage` → first dispatched alone, second held; also a second line with a different `replyToID` flushes the first.
  - `aRefusedBurstStaysVisibleAsFailed` — make `dispatch` refuse (`herdrMovingWork.insert(bot.id)`) → merged row remains with `SteerKey.steer == "failed"` and `store.canSendAsNextMessage(row)`.
  - `heldRowsFromAQuitAreSentOnceOnLaunch` — hold 2 rows, save, build a new store from the same `storeURL`, `startLaunchWork` → exactly one dispatch; a third launch dispatches nothing.
  - `ineligibleSendsAreNotHeld` — group chat, active local goal, draft approval, mock-backend bot → dispatched immediately as today.
- [ ] **Step 2: Run** `swift test --filter BurstHoldTests` → FAIL.
- [ ] **Step 3: Implement.** Hold: build the row as `send(text:…)` does, mark `burstHeld = "1"`, append to `bot.messages`, `save()`, (re)start the timer to `now + burstQuiet`. Flush: cancel timer; remove the held rows from `bot.messages`; fold rows 2…n into row 1 (content joined `"\n"`, attachments appended, `burstCount`); clear `burstHeld`; `dispatch(first, bot:, conversation: bot, waitWhenFull: true)`; on `false` re-append the row with `SteerKey.steer = "failed"` and `addWarning(TurnWaitCopy.notSent, in:after:)`; `save()`; call `didFlushBurst`. `chatHistory` and `MessageView` treat `burstHeld` rows as pending (no actions). `flushHeldRowsFromLastRun` flushes every bot whose messages contain `burstHeld` rows (they were never dispatched — the marker is cleared and saved before `dispatch`).
- [ ] **Step 4: Run** `swift test --filter 'BurstHold|MessageSendFeedback|NextMessage|Steer|QueueRecovery'` → PASS.
- [ ] **Step 5: Commit** `git commit -m "Direct chats: lines sent in a burst go to the bot as one message"`

### Task 6: Fold a burst into the bot's waiting message

**Files:**
- Modify: `Sources/AgentApp/Stores/AppStore+BurstHold.swift`
- Test: `Tests/AgentAppTests/BurstHoldTests.swift`

**Interfaces:**
- Produces: `func foldableWaitingClaim(for bot: Bot) -> QueuedNextMessage?` — the **last** `turns.nextMessages` entry for `bot` with `kind == .turn`, `!restored`, bubble `TurnWaitCopy.key == "waiting"`, `tracksPredecessor(of:in:)`, not `isDraftSend`, `!turns.inFlightSteers.contains(bubble.id)`, `!turns.checkingPromptQueues.contains(id)`, and merged text/files within limits. `flushBurst` tries it before `dispatch`: append content (`"\n"`) and attachments to the claim's bubble, then `recordNextMessage(claim, .waiting)` (ledger text must equal the bubble's content), then `save()`; outcome `.folded`.
- [ ] **Step 1: Failing tests**
  - `aBurstWhileTheBotIsBusyJoinsItsWaitingMessage` — bot busy with server work (`agentState = "working"`, no steer), one message already waiting; a 2-line burst → still one waiting row, content has all three lines, ledger record text equals it; when the agent goes idle → one `message` post.
  - `aClaimBeingSteeredIsNotChanged` — insert the claim's bubble id into `turns.inFlightSteers` → burst queues as its own waiting row behind it; original content unchanged.
  - `aClaimBeingCheckedIsNotChanged` — same with `turns.checkingPromptQueues`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** `swift test --filter 'BurstHold|NextMessage|QueueRecovery'` → PASS.
- [ ] **Step 5: Commit** `git commit -m "A burst for a busy bot joins its waiting message"`

### Task 7: Acknowledgement at flush

**Files:**
- Modify: `Sources/AgentApp/Stores/AppStore+BurstHold.swift` (or new `AppStore+QuickAck.swift` if it grows past ~150 lines)
- Test: `Tests/AgentAppTests/QuickAckTests.swift`

**Interfaces:**
- Consumes: `HerdrClient.acknowledge`, `QuickAck.isTrivial/context`, `flushBurst`.
- Produces: `static let forwardWait: Duration = .seconds(3)` on `QuickAck`; `func requestAcknowledgement(for row: ChatMessage, bot: Bot, status: QuickAck.Status) -> Task<String?, Never>?` (nil for trivial rows, non-Herdr bots, or a row that already has a sentence).
- Flow in `flushBurst`: decide status before dispatch (`turn(in: bot)?.steerAvailable == true` → `.steered`; bot busy or a waiting claim exists → `.queued`; else `.starting`); start the request; for `.starting` and `.steered` wait up to `QuickAck.forwardWait` for it **before** `dispatch` — if it arrived, set `quickAck` + `quickAckForwarded = "1"`; for `.queued`/`.folded` dispatch at once and, when the sentence arrives while the row still waits (`TurnWaitCopy.key == "waiting"`, not in flight), set both keys and `recordNextMessage(claim, .waiting)` is **not** needed (ledger stores `content`, not `modelText`). A sentence that arrives after dispatch sets only `quickAck` (display). Folded bursts replace the claim's sentence with the new one.
- [ ] **Step 1: Failing tests** (`HandoffBridge.ackSentence = "I'll add the Homebrew step after signing."`)
  - `anIdleBotGetsTheSentenceWithTheMessage` — the launch/message post text ends with `QuickAckCopy.forward(sentence)`; row shows the sentence; `bridge.acks.count == 1`; ack body `before.count <= 3`, `status == "starting"`.
  - `aLateSentenceIsShownButNotForwarded` — `ackDelay` 5 s, `forwardWait` set to 50 ms in the test → post text has no forward note; sentence appears on the row later; no extra `steer`/`message` post.
  - `aBurstAsksOnce` — 3-line burst → `bridge.acks.count == 1`.
  - `trivialMessagesAreNotAcknowledged` — `"thanks"` → 0 acks.
  - `aFailedAcknowledgementIsSilent` — bridge answers 500 → no warning row, `store.errorMessage == nil`, `modalErrorMessage == nil`, message dispatched.
  - `aQueuedMessageCarriesTheSentenceWhenItStarts` — busy bot; sentence arrives while waiting; on idle, the `message` post contains the forward note.
- [ ] **Step 2: Run** `swift test --filter QuickAckTests` → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `git commit -m "Quick acknowledgement: one sentence per burst, forwarded to the bot when it is ready in time"`

### Task 8: Status line and sentence under the message

**Files:**
- Modify: `Sources/AgentApp/Stores/AppStore+BurstHold.swift` (status function)
- Modify: `Sources/AgentApp/Views/MessageView.swift:107-113` (next to the `busyWaitLine` `TimelineView`)
- Test: `Tests/AgentAppTests/QuickAckTests.swift`

**Interfaces:**
- Produces: `func deliveryStatusLine(for message: ChatMessage, now: Date) -> String?` — direct Herdr chats, user rows only: `burstHeld` → received; `SteerKey.steer` in `sent/delivered/server` → steered(bot); `TurnWaitCopy.key == "waiting"` → queued; reply streaming for it with no content yet → starting(bot); elapsed ` · …` appended until the reply has content or the steer is `delivered`/`server`, then no elapsed; `nil` once the reply has finished (the row looks as today). When `busyWaitLine` is non-nil it wins (no double line).
- View: status line `.caption2 .secondary .monospacedDigit` in a 1 s `TimelineView`; sentence line under it: `Text(message.metadata[QuickAckKey.sentence])` `.caption .italic .secondary`, prefixed by the bot's name, `accessibilityIdentifier("chat.quickAck")`.
- [ ] **Step 1: Failing tests** — `statusLineFollowsTheMessage`: held → `"Received · 0s"`-style (use `ActivityCopy.duration`); steer `server` → `"Received → added to Ada's current work"` (no elapsed once delivered); waiting → `"Queued · starts after its current step · 3s"`; finished reply → `nil`; busy-wait row → `nil` (busyWaitLine shows instead).
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement** function + view. **Step 4: Run** → PASS; `swift build`; launch the app (`run` skill) against a dev workspace and check the two lines visually on an idle and a busy bot.
- [ ] **Step 5: Commit** `git commit -m "Message row: instant delivery status and the bot's quick acknowledgement"`

### Task 9: Measure the saving (deliveries per burst, before/after)

**Files:**
- Modify: `Sources/AgentApp/Stores/AppStore+BurstHold.swift` (`didFlushBurst` logs)
- Create: `scripts/quick-ack-savings.sh`
- Test: `Tests/AgentAppTests/BurstHoldTests.swift`

**Interfaces:**
- Produces: `Logger(subsystem: "SwarmHub", category: "quick-ack")` line per flush, exact format `burst rows=<n> outcome=<started|steered|queued|folded|refused> ack=<forwarded|late|none|skipped|failed> ack_ms=<int>`; `var burstLog: [(rows: Int, outcome: BurstOutcome)]` kept in memory (last 200) for tests.
- [ ] **Step 1: Failing test** `deliveriesPerBurstBeforeAndAfter`: same scenario run twice against a fresh `HandoffBridge` — (a) `burstQuiet = .zero` (today's behaviour: each line dispatches at once) and (b) `.milliseconds(50)`; three lines to an idle bot, then three lines while the turn runs with steering. Count `bridge.sent` routes `launch*`/`message*` (turns started) and `steer`. Expect (a) 3 deliveries for each burst (turns started + steers; the split between them depends on when steering opens); (b) exactly 1 turn for the first burst and 1 steer for the second. Print both counts (`print("burst savings: before=… after=…")`) so the run log documents it.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement** logging + `burstQuiet == .zero` meaning "no hold" (dispatch directly, `didFlushBurst` still logs rows=1).
- [ ] **Step 4:** `scripts/quick-ack-savings.sh [--last 7d]`: `log show --style compact --predicate 'subsystem == "SwarmHub" AND category == "quick-ack"' --last "${1:-7d}"` → prints bursts, rows, deliveries (= bursts − folded − refused), rows/delivery ratio, ack forwarded/late/failed counts and median `ack_ms`. Run it after a day of real use and paste the numbers into the PR description.
- [ ] **Step 5: Run** `swift test --filter BurstHoldTests` → PASS; full `swift test` once.
- [ ] **Step 6: Commit** `git commit -m "Quick acknowledgement: log and measure messages per delivery"`

---

## Not in this plan
- iPhone app: the sentence lives on the Mac's row only; the phone keeps today's view (decision for Konrad, below).
- Group chats and helper conversations keep today's send path.
- Acknowledgements for Gemini / OpenCode / Antigravity bots.
