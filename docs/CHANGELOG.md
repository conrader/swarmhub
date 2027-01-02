# Changelog

## 0.8.289 (2027-01-02)

- Automatically rotates template- or backend-mismatched bot sessions that are `blocked` specifically on a provider quota-limit TUI menu (e.g. Claude Code `/rate-limit-options`), and allows `bot_session_renew` to renew them cleanly — clearing stale `session_active_task` rows, preserving open work/todos, and kicking the desk so the newly configured provider starts immediately while still protecting terminals blocked on normal tool/approval prompts.
- Extends Claude quota-limit TUI detection (`continue with extra usage`, `hit your weekly limit`) with targeted regression tests covering quota-blocked rotation, permission-dialog protection, and non-mismatched loop avoidance.

## 0.8.288 (2027-01-02)

- Fixes `AcpAcceptProbe::observed()` caching `transcript.jsonl`'s byte length when a large Antigravity `USER_INPUT` (>4 KB) is written with `truncated_fields: ["content"]` before `transcript_full.jsonl` flushes, eliminating 3–7 s false LLM-TTFB fallbacks in `agy_acp` prompt acceptance (`claim_to_accept_ms`).
- Eliminates remaining `desk.tick` (`plans_cards`, `todos`, `rules_coalesce`) and `quota_fallback` (`desk.rs:6876`) SQLite write-body stalls under concurrent read load by adding partial covering indexes (`journal_tasks_by_time_session`, `journal_agent_launches`, `journal_replies_by_launch`, `journal_task_states`, `journal_agent_activity_time`, `bot_outbox_typed_by_bot`) for zero journal heap reads and moving read-only prechecks off the write lock.

## 0.8.287 (2027-01-01)

- Eliminates the remaining `desk.tick` `todos=` SQLite write-body stalls (`3.9s–15.1s` on large databases) by adding the `journal_session_launches` partial index, driving `todos::available()` via `bot_todos_helper_launch_open`, `journal_tasks_by_time`, and deduplicated session lookups, and pinning `todos::used_up()` to `todo_nudges_bot`.
- Eliminates multi-call `read_replies` (`desk.rs:2128`) SQLite stalls by rewriting `rules::turn()` (`TURN_TASKS_SQL`) from an unindexed `OR` join to a `UNION` of primary-key and `by_session` index lookups (with `EXPLAIN QUERY PLAN` regression tests).

## 0.8.286 (2027-01-01)

- Eliminates steady-state `bots_write_hold` SQLite stalls (`desk.rs:1099`, `:2097`, `:793`) by rewriting hot poll queries (`todos::available`, `todos::classify_helper_in_review_rows`, `todo_questions::close_answered`, `triggers::release_waiting`/`prune_waiting`) with targeted partial indexes, splitting `body_ms` vs `commit_ms` stall timings, and adding transient-reader backoff + bounded `RESTART` WAL checkpoint escalation to prevent stuck partial checkpoints.
- Prevents `Herdr Core terminal.list` stampedes and silent Tokio runtime hangs by scaling Tokio worker threads (8–16), offloading synchronous SQLite locks/writes off async workers, coalescing concurrent `terminal.list`/`identify` RPCs into single-flight calls, caching effective remote hosts safely, and adding an OS-thread Tokio runtime liveness watchdog.

## 0.8.285 (2027-01-01)

- Browser Box self-install now supports macOS 14 and 15 (matching SwarmHub's macOS 14+ floor): Colima 0.10.3 and Lima 2.3.2 (`arm64` and `x86_64`) are built from pinned upstream source with `MACOSX_DEPLOYMENT_TARGET=14.0`, signed and Apple-notarized, published as SHA-256-pinned SwarmHub runtime assets, and enabled for macOS 14+.
- Adds `scripts/build-browser-box-runtime.sh` to reproduce, sign, Apple-notarize, and verify (`otool -l` `minos <= 14.0`, Virtualization entitlements, tarball layout) the macOS 14+ Browser Box runtime bundles.

## 0.8.284 (2027-01-01)

- Detects Claude Code's flat-rate quota-limit TUI menu (`Stop and wait for limit to reset` / `Switch to usage credits`) as a quota-exhaustion signal instead of an interactive prompt, immediately latching the Claude pool `out` (`100%`) across lagging upstream probes until reset and stopping blocked helpers cleanly with a `quota_exhausted` outcome without ever selecting usage credits.
- Deduplicates and coalesces helper `"waiting at a prompt"` outbox notices per `(owner, launch)` across prompt flicker while preserving genuinely distinct sequential dialogs, and suppresses prompt-notice floods when the owner bot's own provider pool is already exhausted.

## 0.8.283 (2027-01-01)

- Eliminates steady-state 2–3 s SQLite writer stalls in `observe_turns` and `todos::advance` by rewriting `NUDGE_TURN` onto a reverse-ordered `by_session` index lookup, filtering stale ended-session steers out of `observe_turns`, driving `observe_handoff_turn` and `grant_post_busy_grace_for_bot` from `bot_messages` via `CROSS JOIN`, and adding partial `POLL_INDEXES` for open bot messages and helper/person todos.
- Speeds up todo-tick sweeps and outbox cleanup by driving recent-nudge counts from `todo_nudges_time` instead of scanning `bot_outbox`, filtering closed helper todos before joining `journal`, and switching `rules::give_up` `bot_state` prefix cleanup from `LIKE` to `GLOB`.

## 0.8.282 (2027-01-01)

- Fixes stuck bot outbox queues where an expired zero-write delivery (`phase='stopped'`) kept pinning its `dispatch_sections` slot and blocking retries behind a unique constraint, and stops `expire_pending` from infinitely resurrecting held outcomes after repeated non-busy transport refusals.
- Eliminates multi-second startup lock stalls in `recover_outbox` by driving legacy check-in recovery through the partial `bot_outbox_unanswered_checkins` index instead of scanning all typed/failed outbox rows, and separates SQLite `BEGIN IMMEDIATE` wait time from transaction execution time with caller attribution in live stall diagnostics.

## 0.8.281 (2026-12-31)

- Adds an always-on read-only live-usage anomaly watchdog (`GET /api/metrics/live-anomalies`, `swarmhub-herdr metrics anomalies`) covering SQLite WAL bloat, reply spool backlog, stuck user turns, stale active sessions, long waits, >500 ms server/SQLite stalls, >15 s unblocked delivery delays, and >5 s Browser Box operation hangs, plus a read-only `scripts/live-consistency-check.py` smoke probe wired into release preflight.
- Adds macOS UI-vs-server state consistency auditing and Browser Box >5 s connecting-hang diagnostics to `UIClickDiagnostics`, detecting standing mismatches (`Ready` vs active/queued >15 s, `Working` >30 s vs idle) and stale foreground unread badges without disrupting viewer reconnects.
- Eliminates remaining multi-second SQLite writer-lock stalls by moving read-only workspace routes onto WAL readers, rewriting `journal` lookups off full-table scans, and adding covering indexes on `bot_outbox` and `person_pending` (migration 183).

## 0.8.280 (2026-12-30)

- Adds a durable local reply spool (`claude-reply-spool/`) and serialized daemon drain for `capture-claude-reply` so Claude Code `Stop` replies are never dropped or left stuck during transient SQLite busy/lock stalls, with deduplicated transcript recovery.
- Restricts Opus (`opus`, `ag-opus`) in the default helper capability matrix exclusively to `vision_video_3d` (video & 3D graphics), routing all other helper kinds and code reviews to Gemini Neon/Helium first with `ag-sonnet` and Claude `sonnet` fallback.

## 0.8.279 (2026-12-30)

- **Native GitHub integration (macOS, iOS, server, web):** Sign in with Device Flow through the public SwarmHub GitHub App or a fine-grained PAT, manage per-bot tiers (`none`, `read`, `comment`, `write`) and repository allowlists in Integrations, let bots read allowed repos via `github_list`/`github_read`, propose comments/issues/PRs via `github_propose` approval cards, and run authenticated private-PR CI watches and triggers.
- **Database write-lock & WAL performance:** Rewrote `circuit_breaker::refresh_artifacts` and `rules::newest_task` to use existing indexes without holding the writer lock for seconds, added a 64 MiB `PRAGMA journal_size_limit` so the WAL shrinks after checkpoints, and aligned chat standing so a bot working on your newest message never displays as "ready".
- **ACP turn release & Browser Box reliability:** Safely releases already-answered `agy_acp` turns whose background task or timer lingers when a person is waiting, adds wrapper `settle` probing, and fixes seven causes of Browser Box "Connecting" stalls over slow links (extended H.264 first-frame budget, temporary VNC fallback backoff, VNC open timeout, non-blocking screen status checks, and 503 vs 409 error handling).

## 0.8.278 (build 310)

Server 0.2.198 · iOS 0.8.278 (build 45).

- Auto-closes short helper-less Q&A Todos atomically after 10 minutes of quiet completion (guarded against open helpers, cards, drafts, waits, follow-up questions, and concurrent edits), adds a macOS **Reopen** undo button plus 48-hour follow-up reopening, and enforces a cap of 5 open person-questions per bot with optional `todo_wait --on` classification (#todo-7998 Phase 2).
- Routes unanswered plain-text closing questions from bots through the main bot first while escalating all hard-brake actions (including imperative send/transfer/renewal verbs) directly to the person and honouring toggle-off immediately (#todo-7951).
- Routes eligible Vault access requests from other bots through the main bot first with live refusal/revocation enforcement, atomic escalation audit writes, and `max_age_hours` filtering in `inbox_list` (#todo-7907).
- Restricts the recent-turn check-in postponement window to recurring check-ins so one-off check-ins due during a turn queue immediately when the turn ends (#todo-7970).
- Prevents duplicate `agy_acp` holder replies between the ACP wrapper and Antigravity transcript recovery (handling trailing newlines and preserving `context_tokens` usage without overwriting on re-entry), drains idle sessions safely with handoff when a bot's configured `session_backend` changes, and clears stale `active_logical` rows on ended holder sessions or uncancelled ACP turns (#todo-8321).

## 0.8.277 (build 309)

Server 0.2.197 · iOS 0.8.277 (build 44).

- Separates **Waiting** Todos from active work across macOS, iOS, `SwarmHubCore`, and `SwarmHubUI` (excluding parked items from open badge counts), encourages short task titles on turn 1 instead of raw chat dumps, and skips obsolete findings from reviews whose branch has already been merged (#todo-7998 Phase 1).
- Adds capability-based helper routing (`helper start --kind`), projected quota-load tie-breaking across equally strong models, explicit banned-model guards (including `gemini-pro-orchestrator`), optional spillover account slots, and a macOS Settings matrix for helper kinds (#todo-7861, #todo-7926, #todo-8052).
- Routes routine bot choice cards through the main bot first when enabled (supporting natural-language declensions and plan-approval cards without interrupting the person unnecessarily) and keeps notification policy aligned on macOS (#todo-7841, #todo-7949).
- Automatically notifies the proposing bot (and delivers optional `initial_brief` hand-offs) as soon as a `create_bot` proposal card is approved or dismissed, with race-safe delivery and accurate 404/422 handling (#todo-8095).
- Fixes multi-minute workspace freezes on large journals by replacing `LEFT JOIN helper_replies` inside `helper-followups-ready.sql`'s recursive CTE with direct indexed lookups on `journal_reply_boundaries` and `journal_reply_captures`, replaces blocking `VACUUM INTO` upgrade backups with stepped `rusqlite::backup::Backup`, starts serving before slow background work, and displays queued standing instead of a false `Ready` (#todo-8229).
- Settles late-acknowledged `unconfirmed` messages automatically, suppresses stale failure / false `"waits for you"` indicators while a newer message or late confirmation is in flight, disables mid-turn steering on `agy_acp`/`claude_stream`, and only merges consecutive user messages while the first message is still unsent (#todo-8219, #todo-8305).

## 0.8.276 (build 308)

Server 0.2.196 · iOS 0.8.276 (build 43).

- Unifies `gmail_draft`, `swarmhub-herdr gmail draft`, and `propose-email` onto one signed workspace email approval card with both **Save as draft in Gmail** (`POST /api/email-drafts/{id}/save-draft`, migration 181 adding `saved_draft` state) and **Send** across Server, macOS, iOS, and Web, with per-account `can_send`/`can_draft` capability checks and stale-save recovery (#todo-7808).
- Automatically re-queues unsent human messages (and re-stages attachments) when a bound bot session ends before delivery, caps session-start retries at 3 per queued message in `bot_state` so broken programs fail cleanly instead of looping, and raises `BIND_TIMEOUT` from 45 s to 90 s (#todo-7827).
- Adds automatic Core fallback for non-strict (`strict=0`) session-holder bots when a structured provider fails to start (aborting fallback if concurrently pinned `strict=true`), persists `structured_launches.error_kind`/`error_text` with a 1 s crash poll and `holder_canary_fault` stderr logs, and adds `StandardOutPath`/`StandardErrorPath` to generated `com.swarmhub.herdr.holder.plist` definitions (#todo-7845).
- Queues mid-turn follow-ups to live structured helpers until their current turn finishes, keeps refused follow-ups from overwriting helper status, explains empty structured screens cleanly, and records `"Stopped on request"` when a parent stops a helper mid-turn (#todo-7845, #todo-2521).
- Adds localized hover tooltips (`HoverHelp.swift`) across the macOS window explaining `1m load`, live bot/helper counts, AI usage limits, context windows, sidebar times, chat states, and icon buttons in all 12 languages (#todo-7938).

## 0.8.275 (build 307)

Server 0.2.195 · iOS 0.8.275 (build 42).

- Prepares main `swarmhub-claude` bots for the upgrade-surviving session holder over `claude_stream`: persists and surfaces masked API/rate-limit/auth/billing error rows cleanly in chat (clearing stale errors on clean turn completion, keeping `credits_required` separate from permanent `BILLING_HOLD`, stripping `ANTHROPIC_BASE_URL`, fast refused-handshake propagation), tracks self-started turns (`self:<uuid>`) and held pre-replay interrupts, sweeps stale `active_logical` only on confirmed holder exit, and opens `bot_turn_transports` / `POST /api/bots/{id}/turn-transport` to `claude_stream` strictly for the built-in Claude wrapper (#todo-2521 P1.3 Step 9d-1).
- Streams main-thread partial text deltas as live reply drafts via `--include-partial-messages` and `DraftFeed` (Stop hook remains sole final reply writer), reports main-thread context usage and `rate_limit_event` five-hour/weekly quota windows, and gates automatic context rotation/nudges off for `claude_stream` during canary (#todo-2521 P1.3 Step 9d-2).
- Adds backward-compatible `turn_transport` / `interactive` decoding, a read-only `StructuredSessionActivity` view for non-terminal sessions, save-and-renew model switching, and styled Claude error notices across macOS and iOS (#todo-2521 P1.3 Step 9d-3).

## 0.8.274 (build 306)

Server 0.2.194 · iOS 0.8.274 (build 41).

- Runs plain workspace Claude background helpers and direct/chained Claude `--review` helpers of holder bots inside the upgrade-surviving session holder over `claude_stream` (`claude -p --input-format stream-json --output-format stream-json --verbose --replay-user-messages`), stripping all billing/API-key env vars, verifying flat-rate subscription login before any prompt, aborting immediately on paid API-key or overage signals, preserving Stop-hook reply attribution and root-PID hook ancestry, and denying terminal-less "Review in terminal" prompts (#todo-2521 P1.3 Step 9c-2).

## 0.8.273 (build 305)

Server 0.2.193 · iOS 0.8.273 (build 40).

- Routes direct and chained Antigravity `--review` helpers and `review_every_tool` Antigravity helpers of holder bots into the upgrade-surviving session holder over ACP (requiring Antigravity CLI ≥1.5.30), isolating reviews in a private `0700` per-launch `agy-home` under `helper-tmp/<key>` with fail-closed `review-antigravity-read-only` hook, `review_only` ACP permission denial, and terminal-less `T` → deny handling (#todo-2521 P1.3 Step 9c-1).
- Lowers pre-upgrade journal backup retention in `update.rs` from `3` to `1` by default (always preserving the newest pre-upgrade backup unconditionally; configurable via `SWARMHUB_UPDATE_BACKUPS_KEPT >= 1`) to prevent multi-GiB `workspace-before-*.sqlite3` pileups across rapid releases (#todo-7659).

## 0.8.272 (build 304)

Server 0.2.192 · iOS 0.8.272 (build 39).

- Routes cross-provider Codex and Antigravity helpers plus direct and chained Codex `--review` helpers of holder bots into the upgrade-surviving session holder by each helper's own structured transport, preserving read-only review wrappers and zero-Core `core_rest` invariants for strict holder bots (#todo-2521 P1.3 Step 9b).
- Treats lost session-holder start responses (`ClientError::Io`) as `Failure::Uncertain` in `spawn_prepared`, preventing duplicate Core launches on non-strict bots and settling/ending stranded task-less helper sessions cleanly in both strict and canary holder modes (#todo-2521).

## 0.8.271 (build 303)

Server 0.2.191 (unchanged) · iOS 0.8.271 (build 38).

- Raises `HerdrAboutYou.limit` 5× from 800 to 4,000 characters (with a 5,000-byte UTF-8 ceiling that fits whole inside the server's 12 KiB registered-instructions cap even beside a maximum-length persona) across **Remember** cards, **Settings → General**, and the live counter (#todo-7603).
- Budgets "About you" dynamically inside first messages and handoff rooms so long profiles never crowd out messages or attachments, delivering the full profile on the next turn when a first message is tight (#todo-7603).

## 0.8.270 (build 302)

Server 0.2.191 · iOS 0.8.270 (build 37).

- Sets `DISABLE_AUTOUPDATER=1` on Claude Code bot and helper launches (`run-claude` and direct session-holder launches) so live sessions no longer hold open unlinked `claude` binary inodes on disk while SwarmHub's AI updater remains explicit (#todo-7517).
- Assigns each background helper a validated per-helper `CLAUDE_CODE_TMPDIR` under the workspace `helper-tmp/` root, removes it on stop/expiry/start-failure via non-blocking cleanup, and periodically sweeps orphaned directories past the grace window (#todo-7517).

## 0.8.269 (build 301)

Server 0.2.190 · iOS 0.8.269 (build 36).

- Shows localized "Waking up…" (`Budzi się…`) above the composer across Mac, iOS, and Web once a user message is delivered (non-cancellable) and awaiting turn start, backed by additive server `task_statuses` fields (`delivery`, `cancellable`, `waking`, `delivered_ms`) with a bounded 120 s timeout (#todo-7428).
- Replaces Browser Box Go CLI `docker info` subprocess probes with direct Unix-socket `GET /info` and `GET /_ping` liveness checks, adds `--memory 256m --cpus 0.5` caps to `swarmhub-browser-door`, and logs structured per-step timing and timer lateness on slow/timed-out probes (#todo-7426).
- Fixes Message Board WhatsApp route matching so JID and bare-phone route senders match direct-chat `thread_id` JIDs when inbound entries put the display name in `sender`, while preventing display-name phone impersonation on group/LID/mismatched chats and validating `:device` suffixes (#todo-7460).
- Filters non-pilot replies on the read snapshot in episodic memory startup backfill (`backfill_beside_requests`), decouples startup backfill from blocking the embedding loop, and logs `work_once` errors (#todo-7476).

## 0.8.268 (build 300)

Server 0.2.189 · iOS 0.8.268 (build 35).

- Fixes two episodic memory ranking bugs: `keep_strongest` preserves rank-5 hybrid matches instead of evicting them behind single-method hits, and `later_decision` lifting is restricted to follow-up statements/revisions on the same subject with sentence-boundary parsing and quoted-question precedence (#todo-7378).
- Fixes Antigravity CLI 1.6.5 helper first-task delivery when startup notice dismissal registers a `working` turn before the prompt is sent, tightening `untouched_welcome` frame detection (#todo-7325).

## 0.8.267 (build 299)

Server 0.2.188 · iOS 0.8.267 (build 34).

- Dismisses Antigravity CLI 1.6.5 startup notice banners (`esc to dismiss`) automatically before typing or delivering the first task to review and coding helpers, restoring settling deadline checks and gating `WINDOW_OPEN` (#todo-7325).
- Completes P1.3 Steps 7–9a for the upgrade-surviving session holder: persists `core_rest` hello and templates across restarts, eliminates steady-state/periodic/UI Core calls, skips Core during strict-holder bot launches and rotations with atomic `holder_launch:<key>` journal attribution, routes direct Codex and Antigravity helpers of holder-backed parents into the session holder with zero Core calls, truncates holder parent IDs in helper terminal names, and honors `SWARMHUB_AGENT_CWD` in `spawn_prepared` (#todo-2521).

## 0.8.266 (build 298)

Server 0.2.187 · iOS 0.8.266 (build 33).

- Adds background local-model bilingual index cards for episodic memory (`bot_episode_cards`, folded into `bot_episodes_fts` without modifying episode bodies): short and cross-lingual user messages are indexed in English and Polish with preceding context using local/Tailscale Ollama only (no PAYG, `.no_proxy()`, secret-gated before Ollama and before indexing), yielding within ~25 ms to foreground searches so query-time latency stays unaffected (#todo-7309, #todo-6812).
- Completes P1.3 Steps 4–6 for the upgrade-surviving session holder: routes turn guard, dialogs, helpers, events, fast desk, stop/end/send/steer/snapshot, routines, transfers, groups, Vault recovery, pages, skills, Drive/GitHub/WebDAV/desktop/projects/jobs, warm session sweeps, and launch capacity checks through the holder without requiring legacy Core calls when the holder owns the session (#todo-2521).

## 0.8.265 (build 297)

Server 0.2.186 · iOS 0.8.265 (build 32).

- Improves episodic memory recall, cache retention, and hygiene: compares own-words and full-episode vectors relative to each bot's mean (plus candidate-only closeness scoring) to improve short-steer recall without extra backfill; raises the in-memory vector cache cap from 32 MiB to 128 MiB (`SWARMHUB_EPISODIC_CACHE_MAX_BYTES`) with accurate byte accounting so cross-bot switching stays warm; adds four missed SwarmHub launch-note prefixes (projects, operational approvals, and both model-change variants) with automatic startup cleanup; blocks `sb-mail wait-code` OTPs while keeping ordinary years, todo/message/issue IDs, line numbers, and ports unredacted (#todo-7273).
- Routes holder-backed bot session lookup, message/completion delivery, watcher recovery, settings renewal, approval liveness, context rotation, and Antigravity reaping through the upgrade-surviving session holder without requiring legacy Core responses when the holder answers (#todo-2521).

## 0.8.264 (build 296)

Server 0.2.185 · iOS 0.8.264 (build 31).

- Adds blind payment-card filling in Browser Box (`browser_fill_vault_card`) with server-enforced per-purchase approval cards on Mac, iPhone, and Web (bound to merchant, amount, currency, tab, origins, targets, and card revision; 10-minute single-use TTL; in-memory `card_guard` masking + screenshot/evaluate/network/console blocks; new multi-arch Browser Box image with card field masking, disabled credit-card autofill, and 20 fps capture) (#todo-7142).
- Hardens episodic memory secret filtering (`secrets.rs`) to block `id:secret` API keys and 4–8 digit passcodes/PINs/OTPs across live ingest, startup scrub, backfill, and repair; fixes the own-words (`chunk_index = -1`) backfill stall; gates 1-hour `later_decision` lifting by shared topic overlap; expands candidate pools with dedicated user-words ranking and query-coverage lexical scoring; and adds read-only `swarmhub-herdr memory search --bot NAME_OR_ID` for live latency and recall evaluation (#todo-7230).
- Routes messages and steers directly to upgrade-surviving holder sessions (with staged-file cleanup and `core_calls` telemetry in `GET /api/dispatch/status`) (#todo-2521).

## 0.8.263 (build 295)

Server 0.2.184 · iOS 0.8.263 (build 30).

- Adds built-in per-bot WhatsApp numbers (text and files/media; no voice calls yet) across server, Mac, and iPhone: pick an owning bot, pair via QR code or phone pairing code, choose Approved contacts only vs Anyone, toggle inbound wake, and manage approved/pending/blocked contacts (#todo-7045).
- Adds structured payment cards in SwarmHub Vault (server, Mac, iPhone, and Web): cryptographically isolated (`v2:card`), refused on all reveal/copy/exec/password-fill paths, with per-bot "may ask" permissions (#todo-7142, PR 1).
- Fixes macOS sidebar ghost/double bot avatars peeking out when rows move or leave (#todo-7178).

- The main bot suggests a starter team in its chat, with no extra step in the setup window. While it still holds the Browser Box itself, it offers a separate **Operator** bot for browser tasks, logins and web workflows; you can also give the Browser Box to another bot, or skip. Only once Gmail, WhatsApp, Telegram, LINE, WeChat or Messenger is connected does it offer a **Comms** bot that posts incoming messages to the Message Board and routes them. It asks about each at most once, on a card, and creates nothing without your yes (#todo-7177, #todo-7183, #todo-5960).
- Keeps Docker responsive on small servers while Browser Box runs: leaves CPU headroom for Docker (1.5 CPUs on a 2-CPU VM, scaling up to 4 on larger hosts; `SWARMHUB_BROWSER_CPUS` overrides it), and captures H.264 video at 20 fps instead of 60. The frame rate needs a new Browser Box image; the CPU limit takes effect immediately (#todo-14230).
- Asks Docker once more when its info probe times out, and logs how many milliseconds it took and whether the host, the Docker daemon or the Docker runtime stood still, from a direct `/_ping` on the daemon's socket (#todo-14230).
- Waits up to 30 s instead of 15 s for the browser tools before a bot's first message, so a bot that starts together with Browser Box has them, and logs the wait in milliseconds (#todo-14241).
- Bots can open the images, voice notes, videos and documents people send on WhatsApp. `whatsapp_read` shows each file's local path, name, type and size, and the new `whatsapp_media` tool (`swarmhub-herdr whatsapp media CHAT_JID MESSAGE_ID`) downloads one that is not there yet. Recent files up to 10 MB are downloaded on arrival when a bot may read the chat, others up to 25 MB when a bot asks. Only bots with a read grant get them, and they are deleted with the account. View-once files are not kept, and files from before this version have to be sent again (#todo-7173).
- WhatsApp drafts can carry a file: `whatsapp_draft` and `whatsapp_send` take `file_path`, `file_name` and `as_voice_note` (CLI: `--file`, `--filename`, `--voice-note`). The approval card names the file and its size, and exactly the copy you approved is sent. Videos and audio files now arrive as playable media instead of documents (#todo-7173).
- Shows one card when a bot asks nearly the same question again: the newer card replaces the older one, also when only the punctuation, the order of the options or a few added words differ. Another number, name or "not" is still another question, and a check-in repeats "Still waiting" only for cards that are open (#todo-7100).
- Gives a busy bot the messages you sent meanwhile in one turn, in order, instead of one turn each. Every message keeps its own receipt and gets the answer. Commands, messages with files, replies in a thread and messages for another model still go alone (#todo-7100).
- Delivers a message sent into a running turn once: if the bot answers it while a second copy waits, that copy is not typed, and no reminder repeats it. A crash while several messages are typed together sends none of them again (#todo-7100).
- No longer tells a bot that its session ended before it reported back when it already had. A hand-off that is answered, declined or accepted before it is given back is not given back, and a message answered in an earlier session does not start the next one again (#todo-7100).
- Makes `memory_search` find short instructions and buried decisions. Every short message is stored with what the bot said before it, not only one with a word such as "yes" or "no", and the person's own words get a vector of their own beside a long reply. A later decision moves above an answer only when the search itself found it. The server adds the new vectors to older episodes by itself; `memory repair` adds the missing context to older short messages (#todo-7192).
- Takes the search log out of the time a bot waits for `memory_search`. Counting the turns of a session read more of the database than the search did. A search that still takes over 2 seconds says in the server's log which step the time went to. The backfill at a start and `memory repair` now write in small steps, and repair waits for its turn instead of ending with an error (#todo-7192).
- Stores messages sent into a running turn whose delivery was never confirmed, such as one cut off by a server restart. The look for missed messages every ten minutes now covers them (#todo-7192).

## 0.8.262 (build 294)

Server 0.2.183 · iOS 0.8.262 (build 29).

- Moves SQLite WAL checkpointing off the `History` write mutex (`PRAGMA wal_autocheckpoint = 0` + dedicated non-blocking background `PASSIVE` checkpointer with persistent connection and `PRAGMA data_version` change detection, never opening `-shm` directly) to prevent 20–28 s freezes on busy workspace servers, and stops showing misleading "Connecting to workspace…" banners over an already-connected tunnel (#todo-7113, #todo-7117).
- Adds a dedicated fast-lane person queue (`serve_people`), automatic zero-loss steer-to-queue fallback with shared `client_message_id` across server, Mac, and iPhone, and suppresses routine bot-to-bot queue wait noise from chat (#todo-7087, #todo-7079, #todo-7085).
- Brings iPhone companion UI parity with desktop (header status pill, unified work summary, live agent counts, inline checklists, refreshed bot editor & chat layout) and adds `@` bot mentions with autocomplete on iOS (#todo-6981, #todo-6999).
- Fixes dropped Antigravity replies and Claude Stop-hook reply races (`capture-claude-reply` retry + JSONL backfill), turns protocol errors into retryable unreachable notices, reconciles orphaned sub-agent rows (fixing stale 70-hour helper indicators) across server and Mac sidebar, and exempts active Browser Box turns from premature human-turn guardrails (#todo-7100, #todo-7104, #todo-7091, #todo-7071).
- Redesigned macOS Settings window with a compact 28 pt title bar, fixed 220 pt non-collapsible sidebar, and taller default size (`860×700`, min `760×580`) (#todo-7052).
- Says what a bot's background script does instead of showing its shell command, in up to two lines (Mac and iPhone): the bot's own description of it, or else words read from the command, such as "Running release-preflight.sh on mini-m4". On the Mac the tooltip keeps the command (#todo-7026).
- Bots no longer ask you about a website's welcome or cookie popup, the order of read-only tests or other tactics: they decide, or ask the bot that gave them the work or the main bot. If such a card still appears, it goes to the main bot. Money, sending, passwords, linking an account, data loss, contracts, legal and tax stay with you (#todo-7031).

## 0.8.261 (build 293)

Server 0.2.181.

- Fixes a server-wide SQLite join-order regression in `0.2.180` where 2-second desk ticks scanned the full `journal` table under the write lock while checking uncovered steers (dropping query time from seconds to milliseconds).
- Fixes `memory_search` coverage lookup picking the non-covering `bot_episodes_sizes` index (`538 ms → 6 ms`) and raises pooled SQLite reader cache size to 8 MB.
- Fixes a macOS sidebar visual bug where a bot's animated avatar view could stay visible over the helper tree connector line after its row moved or left the list (#todo-6950).

## 0.8.260 (build 292)

Server 0.2.180.

- Shows how many agents work beside the server load in the message box on the Mac: the total, then the bots and helpers in it, such as 6 (2b · 4h). A narrow window shows the total alone. The AI usage limits list the same count in words. A script that a finished turn left running and a helper that answered or stopped do not count (#todo-6821).
- Brings the AI quota and the server's one-minute load back to the message box on the Mac, beside the model picker. Clicking the quota opens all AI usage limits and the server load (#todo-6698).
- Lists the shell commands a bot left running in the background under it in the sidebar (Mac and iPhone), with a dot, the command and its running time. Helpers keep the bot's small face, and a running command does not make the bot look busy (#todo-6702).
- Makes `memory_search` put what the person said before helper reports and check-ins, and a later decision before the answer it changed. It also reads far less from the database for each search, stores approvals that got no reply, and keeps the app's own notes on bots and helpers out of what it stores (#todo-6813).
- Lets Todo wakes, the daily Todo cleanup and the check after a release reach bots that once started a helper that never answered. Such a helper now holds them for a day, or for as long as its Todo is open, and no longer forever (#todo-6851).
- Closes a failed helper Todo after 7 days without a change and keeps why it failed. A failed review stays open (#todo-6851).
- Gives a bot a Todo of its own for review findings on a helper's work that nobody touched for a day, so a wake reminds it of them (#todo-6851).

## 0.8.259 (build 291)

Server 0.2.179.

- Fixes the sidebar helper row overlap where the first expanded helper drew on top of its parent bot row.
- Restores continuous hopping for working bot avatars on Mac and iPhone, and restores the completion hop on iPhone.
- Replaces helper row status dots with a 16 pt micro avatar of the parent bot with a rotating dotted work ring or corner status badge on Mac and iPhone.
- Puts the main bot back at the top of the sidebar with its large 52 pt avatar, separates sleeping bots into their own Sleeping section (Mac and iPhone), and makes Working, Finished, Resting, and Sleeping collapsible with saved folds.
- Fixes conflicting "Its helpers are working" status across sidebar, chat footer, and Details: unifies all surfaces on live working helpers, labels a bot's own busy turn as "Working", and reports `background_only` from the server so leftover background commands no longer hold a bot in Working.
- Hardens message board privacy and mixed-chat routing: server-ingested inbound messages default to private unless explicitly opened by a confirmed route, tightens sensitive-content and OTP/magic-link filtering, blocks `wait_register` from opening private entries, evaluates confirmed routes before thread stickiness, and supports `a|b|c` alternatives in `contains`.
- Fresh-user onboarding and setup: AI wizard download progress/resume, visible sign-in retry errors, OpenCode readiness, local Codex browser sign-in, notifications prompt after first reply, Move to Applications offer, Node.js/Git checks, honest Xcode build-from-source iPhone copy with one-way ntfy alerts fallback, Linux server Vault key auto-setup, and removal of built-in personal names across meetings and defaults.
- Server and reliability improvements: queues short read bursts instead of returning 503, lighter check-in and goal queries, check-ins wait out busy long turns, trigger owner limit adjustments and event retention while paused, `mission_set` wake schedule controls in MCP/CLI, Browser Box active-tab saved-login targeting, lower ranking for archived/outdated notes in `note_context_pack`, and sidebar markers for bots held at a terminal window for over an hour.

## 0.8.258 (build 290)

Server 0.2.178.

- Gives the whole Mac app its new native look, in 12 languages: one shared frame for places, sheets, Settings and the first run. The list of bots is sorted into Needs you, Working, Finished and Resting. Todos, Message board, Integrations and Activity open beside the list instead of as sheets.
- The bot stands on the message box and says what it is doing. The chat only keeps count of the work, and a bot's plan is a card with its steps that stays with the answer. The iPhone app shows the same card from its next build.
- Sorts Settings anew: one subject per tab under Servers, panes of their own for Appearance and Notifications, and a search over every setting. The Workspace menu is gone; its commands are in the Navigate menu, the quick switcher and the context menu of the Settings row.
- Shortens the setup to two steps: this Mac or a server, then one AI. Most AI sign-ins no longer show a terminal.
- Adds movement: a sent message travels into the chat, the selection slides and the bot's eyes follow the pointer. Reduce Motion turns it into a short fade or nothing.
- Browser Box sets itself up on a Mac without Docker: SwarmHub downloads and runs what it needs, after one confirmation. It needs macOS 26 and about 12 GB of free space. The person's own Docker settings are not touched.
- The browser can be turned on after a server is set up, in Settings and in the Browser tab, with the progress shown.
- Adds `browser_vault_capture`: a browser bot creates a key on a website, the server reads it and nobody sees it. The person gets one card that saves the key in Vault and lets that bot use it. The value waits encrypted in memory for up to four hours.
- Adds phase 2 of the message board: every inbound mail and chat message can be posted once and matched to a bot by its conversation, a registered wait or a confirmed route. `board_mode` is off by default, so delivery does not change until the main bot is told to turn it on.
- Bot memory stores each message a person sends while the bot works and leaves launch notes out. Searches are faster, and `memory repair` corrects older entries.
- The main bot offers a dedicated bot when you bring up a new, ongoing topic that no bot covers. It asks at most once per topic and creates the bot only when you say yes.
- Adds voice messages to the Mac app: record one beside the empty message box. Speech recognition has to be set up on the server. The shortcut does not record for a chat that another place covers.
- A routine check-in that ends with nothing to report no longer shows in the chat, the list of bots or the activity list.
- An alert about a window in a bot's session is sent only when a window is seen twice. It is marked as settled when the window closes.
- Messages held for a busy helper are typed in order while it works.
- A bot's browser tools start without waiting for other database writes, and stay when the server is away for more than two minutes: only the calls that waited fail.
- The warning about a long turn is not repeated after a short idle or a missing status.
- The list of Codex models starts with the model of the account's Codex settings, or else with Codex's own default.

## 0.8.255 (build 289)

- Adds Integrations to the iPhone app: see every connected account and its state, connect or reconnect Gmail, Google Drive and Google Calendar on the phone, test, turn off or disconnect an account, and choose which bots may use it. WhatsApp, Telegram, LINE, WeChat and Messenger accounts are still added on the Mac.
- Adds a message board on Mac and iPhone: bots put messages there that reached nobody, one bot takes each of them, and you can follow what happened.
- Lets bots save a reply as a Gmail draft in conversations with people who write from Gmail.
- Collects helper results that a bot never looked at into one Todo for that bot, instead of leaving them open for ever.

## 0.8.254 (build 288)

- Lets you choose the reasoning effort for Claude models such as Opus 5.6, separately for a bot and for its helpers, on Mac and iPhone. A change applies from the next session.
- Lets the main bot change the settings of other bots, including the model and effort of their helpers. Which bot is the main bot stays your choice.
- Keeps a Todo open after a review found problems, instead of moving it back to "Awaiting review".
- Lets a bot close work it was given when a part it passed on has already ended.

## 0.8.253 (build 287)

- Lets a bot save an email as a draft in your Gmail, also as a reply in an existing conversation, without sending it. Reconnect Gmail once in Settings > Integrations to allow it.
- Removes the Approve button from Todos: bots, the main bot or a review helper check each other's work. You can still reopen or dismiss a Todo, and work that a bot is reviewing no longer appears under items that need attention.
- Closes a helper's review Todo by itself once its bot has taken over the result, and returns it to the bot when the review found problems.
- Fixes "Summarize and start fresh" stopping with "The chat changed" on a quiet chat, includes messages that arrive while it works, and gives a clear reason when it cannot finish.
- Gives every page shown after connecting Gmail, Google Drive or Google Calendar one clear design, in light and dark.
- Pairs with workspace server 0.2.157.

## 0.8.252 (build 286)

- Adds localization in 12 languages across macOS and iOS, including English, Polish, German, Spanish, French, Italian, Portuguese (Brazil), Dutch, Ukrainian, Japanese, Korean, and Simplified Chinese.
- Refreshes the first-time setup flow and Settings layout with unified cards, clearer steps, and a cleaner sidebar.
- Lets you temporarily reveal or copy saved Vault secrets (auto-hiding after 30 seconds) and lets Browser Box generate and fill Vault passwords directly into password fields without exposing them in chat.
- Improves Integrations with in-place Google account reconnection, a cleaner Bot Access manager for teams with many bots, and more reliable sender selection on email drafts.
- Refreshes Claude model pickers with live model discovery and cleaner labels, renders Todo reminders as system notices, and fixes ordering when you send a follow-up while a bot is replying.
- Improves workspace server reliability: failed bot starts are cleaned up and retried less often, nested hand-offs return to the right bot, and the main bot keeps its mission board and notes when a message is long.
- Pairs with workspace server 0.2.156.

## 0.8.251 (build 285)

- Faster mobile and API responsiveness with change-gated shared `/api/bots/events` SSE snapshots, cached `agents_by_bot` lookups, batched `/api/bots/history` queries, a read-only chat SSE connect fast path, and gzip compression for JSON responses.
- Fixes mid-turn steer messages hijacking reply links and receipts or triggering false unanswered-message reminders.
- Shares the Browser Box H.264 stack via `SwarmHubCore` alongside iOS 0.8.251 (build 21, TestFlight) updates: Browser Box Watch & Take Over, tappable image, streaming video, and HTML file links, accurate transport error banners, stale-socket retry, and lower foreground request fan-out.
- Pairs with workspace server 0.2.155.

## 0.8.250 (build 284)

- Switches a bot's model immediately when you send a message even if background helpers are running, without interrupting those helpers.
- Streams remote videos larger than 8 MB directly in chat with seeking, while keeping the 8 MB download limit for other files.
- Shows your connected server's one-minute load beside the composer quota bar.
- Improves bot memory search with cleaner snippets, compact results, and better quota-fallback continuity.
- Pairs with workspace server 0.2.154.

## 0.8.249 (build 283)

- Shows live helpers in the sidebar as soon as SwarmHub finds them at startup, even when hundreds of archived parent sessions are still loading.
- Cancels obsolete archive requests and ignores stale results. Background reads use weak references so they don't keep the app's data store or archive loader alive.
- Pairs with workspace server 0.2.153 (unchanged).

## 0.8.248 (build 282)

- Keeps live agents signed in to Vault across bridge restarts and upgrades by reusing the saved session signing key. If the key is temporarily unavailable, the bridge retries loading it.
- Checks whether an independent P1.3 session holder is still running without blocking Tokio worker threads.
- Retries connections when `vault.sock` briefly goes offline during a restart and reports invalid credentials separately.
- Gives you up to four hours to answer a Vault access request. Waiting grants no access, and approval lifetimes stay the same.
- Pairs with workspace server 0.2.153.

## 0.8.247 (build 281)

- Keeps desktop and mobile chat history in sync by mirroring direct replies and reconciling bot messages on the Mac.
- Adds personal Facebook Messenger to the Integrations Hub through Browser Box. WeCom now accepts encrypted inbound callbacks, and setup explains the limits of legacy Web WeChat.
- Includes Operator in the default episodic memory pilot so it can recall earlier work across sessions.
- Lets you approve saving a credential from chat to Vault on Mac or web. Playbooks refer to the saved key, and bots still need permission to use it. Browser Box can save passwords directly, offers an optional Vault connection and restarts automatically.
- Shows the reasoning levels each Codex model supports in the pickers for bots, helper tiers and web launches. Chat keeps the selected effort in sync and reports when a server could not apply a model change.
- Fixes Codex trust prompts for review sessions in dotted paths such as `.local` and rechecks readiness when a helper stalls during startup. A failed first delivery no longer reports a live helper as closed.
- Disables inherited AgentDesk and Playwright npm browser MCP servers for SwarmHub Codex sessions while preserving Browser Box access and your global settings.
- Keeps sent and queued messages in place as chat bubbles, preserves the inspector width across tabs and gives unattended background turns more time before a reminder.
- Pairs with workspace server 0.2.152.

## 0.8.246 (build 280)

- Adds the upgrade-surviving session holder daemon and opt-in `HolderBackend` canary in the workspace server (`swarmhub-herdr`), keeping PTY sessions alive across server restarts and upgrades with authenticated Unix-socket control, ring-buffered terminal replay, WebSocket attach, local `ProjectTransport` parity, and a 20-upgrade/5-rollback soak test suite.
- Fixes `HerdrBotMessagesTests` to parse the `after` query parameter independent of URL query parameter ordering.
- Pairs with workspace server 0.2.151.

## 0.8.245 (build 279)

- Fixes a workspace bot-sync deadlock where a stale revisioned registration targeting a server-removed bot returned HTTP 422 and blocked team synchronization: the workspace server now consistently returns `Refused::Removed` for any revisioned update to a removed bot instead of failing the batch on missing required fields.
- Updates macOS team sync to read the server bot directory on cold launch, apply partial write responses and removed-bot conflicts even when a later registration batch fails, and keep history import and sidebar layout sync running in `syncTeam` rather than starving on registration errors.
- Pairs with workspace server 0.2.150.

## 0.8.244 (build 278)

- Adds WhatsApp-style outgoing message receipts (`✓` sent, `✓✓` delivered, blue `✓✓` read) and unread-bubble coalescing to macOS desktop chat, keeping the composer live while messages are queued or burst-held and cleanly coalescing consecutive unread outgoing bubbles with preserved selection, copy, and attachment rendering.
- Adds WhatsApp-style outgoing message receipts (`✓` sent, `✓✓` delivered, blue `✓✓` read) and unread-bubble coalescing to iOS chat with session-scoped receipt tracking, clean turn-boundary transitions, and coalesced attachment handling.
- Pairs with workspace server 0.2.149 (unchanged) and iOS 0.8.244 (build 20).

## 0.8.243 (build 277)

- Fixes episodic `memory_search` FTS5 join inversion (`CROSS JOIN`) and guards short-token prefix wildcards so full-text search stays fast at scale, shrinks the embedding batcher to 4 chunks / 6k chars for lower latency, enforces per-bot storage caps after each drain commit, and optimizes the FTS5 index after backfill.
- Improves iOS chat UX with fast single-bot cache restore, immediate SSE streaming on open, an O(N) `SSEParser` and `latestPage` polling fast path, structured JSON/handoff/carry-over prompt-envelope unwrapping (eliminating raw JSON blue bubbles), and immediate composer clearing on send with safe failure restore.
- Pairs with workspace server 0.2.149 and iOS 0.8.243 (build 19).

## 0.8.242 (build 276)

- Adds Phase 0/1 per-bot Episodic Memory pilot (`user_version` 172: `bot_episodes`, FTS5 index, and `chunks` tables) with distilled journal and session-rotation ingestion guarded by `secret_scan` and `secret_mask`, `<=32 MiB/bot` LRU eviction, an async local/Tailscale `bge-m3` embedding batcher via `SWARMHUB_EPISODIC_EMBED_URL` with FTS5 fallback, caller-scoped `memory_search` MCP tool and CLI, plus 14-day backfill and a Turn 1 prompt note for the 4 pilot bots (`Oskar`, `Leon`, `SwarmHub`, `RunStage`) while keeping `500k/300k/10m` session rotation thresholds unchanged.
- Improves WhatsApp reconnect UX so already-linked accounts with verified `creds.json` report `"reconnecting"` instead of `"pairing"` across server restarts and serve cached read-only `whatsapp_chats`, `whatsapp_search`, and `whatsapp_read` queries with a non-blocking reconnecting note while keeping outbound sends and unlinked accounts fail-closed.
- Pairs with workspace server 0.2.148.

## 0.8.241 (build 275)

- Brings Antigravity ACP (`agy_acp`) tool approvals into full policy parity with `auto_mode`, `review_every_tool`, and `command_reviewer`, adding fail-closed database error handling, `core_files` protection, `toolCall.kind == "execute"` alignment, and `reject_once` denial recovery so denied tool calls let the agent recover instead of aborting the entire turn.
- Adds file-token unified-session marker support for Fast Front Desk managed Antigravity accounts, fixing `-32000 Authentication required` errors when running warm ACP turns on managed accounts.
- Pairs with workspace server 0.2.147.

## 0.8.240 (build 274)

- Unifies macOS and iOS domain models, wire codecs, workspace endpoints, API client helpers, and domain state logic into a shared `Packages/SwarmHubCore` Swift package covering Todos, Bot Exchange cards, Playbooks & Standing Rules, Missions, and Email Drafts.
- Introduces a shared `Packages/SwarmHubUI` SwiftUI package with unified Todo, Playbook, and Bot Exchange components and theming across macOS and iOS, removing nearly 2,700 duplicate lines of platform-specific code while keeping behavior and presentation consistent.
- Expands cross-platform parity guardrails and package test suites across `SwarmHubCore`, `SwarmHubUI`, macOS `AgentAppTests`, and iOS `SwarmHubTests` to prevent future macOS/iOS drift.
- Pairs with workspace server 0.2.146 (unchanged) and iOS 0.8.240 (build 18).

## 0.8.239 (build 273)

- Removes obsolete Promises and Handoffs sections from iOS Todos, adds one-tap approval for review items, and adds cross-platform parity tests and an iOS Simulator build gate to release preflight.
- Decouples Antigravity ACP prompt acceptance confirmation from model first-token latency via verified user-input probing and adds 1,000-turn structured dispatch fixture suites per provider.
- Displays human-readable account labels and emails in AI usage limits for default and managed Antigravity, Codex, and Claude accounts, with legacy template fallback and deterministic account grouping so sibling quota buckets stay adjacent.
- Atomically seeds shadow-HOME Antigravity `cache/onboarding.json` and `settings.json` (`0600`, omitting `useG1Credits` without clobbering existing files) and pins `XDG_STATE_HOME` so `herdr-core` Unix domain sockets stay within macOS's 103-byte path limit.
- Allows verified managed AI account environment prefixes (`SWARMHUB_MANAGED_*_HOME`, `SWARMHUB_AI_ACCOUNT_TEMPLATE`) in `--review`, `--chain-review`, and `review_every_tool` while preserving strict executable pinning and read-only enforcement.
- Routes Fast Front Desk warm ACP through configured managed Antigravity accounts and promptly rotates idle bot terminals when a bot's effective account template changes, respecting active turns, aliases, and quota fallback.
- Pairs with workspace server 0.2.146 and iOS 0.8.239 (build 17).

## 0.8.238 (build 272)

- Updates the pinned multi-arch Browser Box container image to ship the 60fps H.264 stream bridge and MV3 WebAuthn proxy extension.
- Raises the Browser Box per-file staging and upload limit from 50 MB to 250 MB.
- Pairs with workspace server 0.2.145.

## 0.8.237 (build 271)

- Adds a built-in zero-config Personal WeChat QR bridge in the workspace server so Personal WeChat connects directly by scanning a QR code without external bridge setup, and updates the Connect WeChat sheet UX with live QR status polling and fallback handling.
- Expands the composer weekly quota popover to display all connected AI subscriptions (including managed Antigravity quota probing) alongside live Server Load metrics.
- Pairs with workspace server 0.2.144.

## 0.8.236 (build 270)

- Adds FIDO2 "Sign in with iPhone" (caBLEv2) passkey authentication for Browser Box: native macOS CoreBluetooth initiator and QR sign-in sheet backed by a Browser Box MV3 WebAuthn proxy extension and workspace server ceremony coordinator.
- Fixes email preview draft fences appearing as greyed-out Send cards in Needs Attention by excluding non-actionable email preview fences from open send cards and hiding disabled Send buttons.
- Pairs with workspace server 0.2.143.

## 0.8.235 (build 269)

- Adds 60fps hardware-accelerated H.264 Browser Box streaming in the native macOS viewer using VideoToolbox (`AVSampleBufferDisplayLayer`) with low-latency binary RFB mouse, scroll, keyboard, clipboard, and resize input.
- Adds the Browser Box H.264 Annex-B streaming bridge and RFB-backed control endpoint in the workspace server and container stack, with automatic transparent fallback to the existing VNC viewer when H.264 streaming is unavailable or fails to deliver frames.
- Pairs with workspace server 0.2.142.

## 0.8.234 (build 268)

- Adds in-app AI CLI version checking and safe in-place updates for Antigravity (`agy`), Codex (`codex`), and Claude (`claude`) across the workspace server, first-run "Your AIs" setup, and workspace settings without interrupting active bot sessions.
- Hardens first-run onboarding wizard retry and sign-in flows with retry recovery on the final setup step, stale error clearing when saving bots, and working-state and stale-offer guards during AI sign-in, backed by an end-to-end onboarding test suite.
- Pairs with workspace server 0.2.141.

## 0.8.233 (build 267)

- Fixes warm Antigravity ACP fast-answer deadline starvation by applying post-lock cold-start and warm first-token budgets with a longer streaming window, eliminating speculative idle lock contention against busy follow-up turns, and skipping idle fast-desk turns when the main agent already has an active draft.
- Drains cancelled `session/prompt` responses cleanly on warm ACP timeouts so synchronized workers stay warm instead of triggering a cold-restart cascade on subsequent turns.
- Pairs with workspace server 0.2.140.

## 0.8.232 (build 266)

- Restores macOS Antigravity CLI 1.6+ warm ACP fast-answer authentication by copying the `.gemini/antigravity-unified-session` marker, keeping macOS Keychain storage intact while preserving headless OAuth isolation, preferring the fast `gemini-4-hydrogen` (`low`) default unless overridden, and logging secret-redacted warm ACP failures.
- Reconciles structured Antigravity ACP and Codex RPC desk readiness across delivery, rollover, rotation, and steering paths so idle structured sessions accept turns reliably while active turns and unreadable endpoints fail closed.
- Auto-approves allowlisted safe internal SwarmHub MCP tools on Antigravity ACP permission requests with strict server-field and third-party MCP server guards when every-tool review is disabled.
- Pairs with workspace server 0.2.139.

## 0.8.231 (build 265)

- Jumps directly to and highlights the exact unsent or pending message when opening an item from Needs Attention, loading older history pages when needed.
- Fixes `OSStatus -50` errors when opening relative Markdown links by resolving workspace, skill, and library file and media links inside the app instead of handing them off to the system URL handler.
- Speeds up visible bot replies with immediate human-message dispatch, a warm idle-reaped Antigravity ACP fast-answer pool, and flicker-free live draft handoff when final replies commit.
- Fixes structured Antigravity ACP and Codex RPC live turn blockers including unconditional active-task cleanup on completion or error, review-helper credential/MCP isolation, and fail-closed Codex `writable_roots` enforcement.
- Pairs with workspace server 0.2.138.

## 0.8.230 (build 264)

- Fixes bot renames losing integration permissions by atomically migrating all seven per-bot grant tables (Gmail, Google Drive, Google Calendar, WhatsApp, Telegram, LINE, and WeChat) and active messaging drafts to the renamed bot ID.
- Improves Antigravity reply capture recovery on cold launches and missed Stop hooks by recording initial cold-launch dispatches, adding bound step-0 helper launch fallback, waiting briefly for full transcripts, and retrying transient SQLite busy errors on hook queries and artifact file publishing.
- Pairs with workspace server 0.2.137.

## 0.8.229 (build 263)

- Fixes missing helpers and bot working avatar animations on macOS after startup or wake over Direct Tailscale HTTPS, and speeds up iOS presence and helper status updates.
- Adds Company Brain Phase 1 and 2 note search with Polish stemming and diacritic folding, cross-project and frontmatter metadata filtering, helper read-only note access, and idempotent folder/Git note sync.
- Adds a 48-hour recency limit on pending Inbox email drafts and main-bot Inbox review tools (`inbox_list`, `inbox_approve`, and `inbox_dismiss`).
- Adds opt-in structured TurnTransport canary support for Antigravity ACP and Codex RPC while keeping legacy PTY as the default transport.
- Pairs with workspace server 0.2.136 and iOS 0.8.229 (build 16).

## 0.8.228 (build 262)

- Defaults mid-turn messages to Steer on macOS (`↩ steer · ⌘↩ queue`, including active routine and background turns) and iOS, with automatic queue fallback when a turn finishes.
- Fixes background Antigravity helper processes opening stray browser login tabs on macOS.
- Pairs with workspace server 0.2.135 and iOS 0.8.228 (build 15).

## 0.8.227 (build 261)

- Improves local semantic note search reliability by allowing local embeddings enough time to warm up and respecting the embedding server's configured keep-alive window.
- Pairs with workspace server 0.2.134.

## 0.8.226 (build 260)

- Adds person-driven Gmail email-draft cards end-to-end across the workspace server (`POST .../email-drafts/{message}/send` and `GET /api/email-drafts/pending`), native macOS chat and Needs Attention views, and native iOS chat and Approvals views so proposed emails can be reviewed, edited, sent, or dismissed directly in SwarmHub.
- Switches macOS remote workspace transport to direct Tailscale HTTPS with automatic SSH loopback fallback, remote WebView and WebSocket CSP support, and on-demand SSH loopback tunneling for Google OAuth callbacks.
- Adds persistent byte-level SSE push streaming on iOS for chat turns and fleet updates (including real-time `approvals` and `cards` events on `/api/bots/events`) with automatic polling fallback.
- Fixes false-positive Antigravity startup auth alerts in the workspace desk watchdog during initial CLI startup.
- Pairs with workspace server 0.2.133 and iOS 0.8.226 (build 14).

## 0.8.225 (build 259)

- Fixes premature helper silent-stop false positives and stale session-metric closures on live Antigravity helpers so long-running helpers finish cleanly without false stop notifications.
- Adds a short grace window for transient `blocked/auth` startup blips during review and Codex helper delivery on Antigravity CLI 1.6.0 so helpers do not fail prematurely on startup.
- Pairs with workspace server 0.2.132.

## 0.8.224 (build 258)

- Makes opening a bot on iOS near-instant by adding `latest_session` to `/api/bots`, switching `/api/profiles` to a WAL-mode reader, adding `limit`, `after`, and `markup=0` support to `/api/history` plus `compact=1` and `after` delta loading to `/api/bots/history`, moving cache decoding off the main actor, and removing the cold-open delay.
- Fixes iOS Mission status and rhythm display for `main_directed` missions and error backoff so they no longer show misleading "next now" countdowns.
- Pairs with workspace server 0.2.131 and iOS 0.8.224 (build 13).

## 0.8.223 (build 257)

- Adds sibling-outcome coalescing in the bot outbox so parallel helper completions and follow-ups batch cleanly instead of waking a bot repeatedly.
- Clears stale `session_active_task` rows on reply receipt, reconciles stale active tasks on startup and in the watchdog, and unblocks idle Antigravity terminals showing a background-task footer.
- Adds Antigravity live draft streaming during active turns with tighter mid-turn nudges and a fast-answer benchmark script.
- Adds bulk "Set all" permission controls across Integrations Hub and fleet management views.
- Adds guaranteed Standing Rules (`always_apply`) for bots with macOS and iOS management UI, main-bot admin CLI/MCP flags, and cold-start/steer injection guarantees.
- Auto-releases Browser Box `WaitingForPerson` holds on phone-2FA page, SPA, and iframe transitions with hardened page-watch cancellation, retry guards, and DOM probing.
- Pairs with workspace server 0.2.130.

## 0.8.222 (build 256)

- Adds native WhatsApp file, document, and image attachment sending up to 25 MB with automatic MIME detection and private spool TOCTOU path hardening.
- Supports `@lid`, `@s.whatsapp.net`, and `@g.us` JIDs across WhatsApp attachment delivery.
- Exposes attachment sending through `swarmhub-herdr whatsapp send --file PATH [--filename NAME]` and the `whatsapp_send` MCP tool (`file_path` and `filename`).
- Pairs with workspace server 0.2.129.

## 0.8.221 (build 255)

- Cuts human-turn silence before bot replies with tighter 20s/25s human turn-guard soft thresholds when no helper is active.
- Updates bot standing instructions to offload step 1 of multi-step research, scans, or builds to SwarmHub helpers and reply quickly.
- Returns non-review `helper start --after` socket requests immediately after persisting the helper and follow-up so parent bots no longer stall waiting for helper terminal startup.
- Pairs with workspace server 0.2.128.

## 0.8.220 (build 254)

- Adds direct WhatsApp sending with per-bot `read_send` and `send_only` access grants, the `whatsapp_send` MCP tool and CLI command, and Mac/iOS Integrations Hub grant controls.
- Hardens draft-card `"Send it"` approval dispatch for preamble-wrapped and multi-line JSON replies while preventing automatic or spoofed tasks from approving cards.
- Reports distinct WhatsApp `reconnecting` and `disconnected` status errors instead of misleading `Permission denied` failures when an account is temporarily offline.
- Pairs with workspace server 0.2.127.

## 0.8.219 (build 253)

- Adds LINE integration (Phase 2) with Messaging API support, per-bot access grants, draft approval workflows, MCP tools, and Mac Integrations Hub management UI.
- Adds WeChat integration (Phase 3) with Official Account / WeCom support, per-bot access grants, draft approval workflows, MCP tools, and Mac Integrations Hub management UI, completing the Telegram, LINE, and WeChat messaging suite.
- Makes text file previews selectable and copyable with a dedicated Copy button across chat attachments, reply files, artifacts, and libraries (#49832).
- Delivers live mid-turn wrap-up steers for queued follow-ups and active-helper turns to reduce turn wait times (#49888).
- Improves Jarvis mission nudging with quiet-hours enforcement, wake-snapshot objective value guards on mission reports, and `mission_rate` feedback (#10116).
- Shows live working agent and helper counts beside server load in the sidebar (#33978).
- Pairs with workspace server 0.2.126.

## 0.8.218 (build 252)

- Adds Telegram integration (Phase 1) supporting both Bot API and Personal MTProto accounts, with per-bot access grants, draft approval workflows, MCP tools, and Mac Integrations Hub management UI.
- Adds a native Gmail inbound trigger poller (`source="gmail"`) using `historyId` cursors and canonical per-bot read-grant filtering to wake bots on matching new emails.
- Fixes Browser Box file upload timeouts on modern web apps (`showOpenFilePicker`, detached and Shadow DOM `<input type="file">`, same-origin iframes, and dropzones) and pins the updated multi-arch `swarmhub-browser` container image.
- Pairs with workspace server 0.2.125.

## 0.8.217 (build 251)

- Fixes Antigravity live mid-turn steer delivery by flushing queued steers immediately with `alt+m` (including helper soft budget warnings) and tracks thinking-phase tool loops in the main-turn guardrail.
- Pairs with workspace server 0.2.124.

## 0.8.216 (build 250)

- Fixes a Browser Box tab-focus regression where CDP `Runtime` probes and `Target.setAutoAttach` bursts snapped Chrome back to Tab 0 while working on Tab 2+, and pins the updated multi-arch `swarmhub-browser` container image.
- Pairs with workspace server 0.2.123.

## 0.8.215 (build 249)

- Adds passive, read-only external mirrored Todos with an idempotent batch upsert endpoint (`PUT /api/bots/{id}/todos/external`), prefix-scoped pruning, and zero-wake / zero-auto-dispatch guarantees.
- Cleans up logged-out and duplicate WhatsApp sessions by purging stale credentials on logout, deduplicating re-paired accounts for the same phone number, restricting pairing cancel to unlinked sessions, and updating Integrations Hub logout state.
- Allows the main bot to create person-requested bots directly (`bot_create` MCP tool and CLI) with automatic Mac app team sync.
- Adds main-bot administration tools (`bot_settings_show`, `bot_settings_set`, `bot_rights_show`, `bot_rights_set`) to inspect and update per-bot settings and integration grants across Gmail, Google Drive, Google Calendar, and WhatsApp.
- Displays mobile-sent user messages in desktop Mac bot chat transcripts via opt-in cross-device history (`include_person=1`), stripping internal envelopes while preserving attachments, reply quotes, and clean unread/notification semantics.
- Pairs with workspace server 0.2.122.

## 0.8.214 (build 248)

- Fixes a panic in Gmail HTML entity decoding (`decode_html_entities`) when multibyte UTF-8 characters straddle the 12-byte lookahead boundary.
- Adds 6-tier per-bot Gmail access grants (`none`, `read`, `draft_only`, `send_only`, `read_draft`, `read_send`) with autonomous `gmail_send` support (subject to rate limits and deduplication), Integrations Hub picker controls, and updated bot standing instructions.
- Fixes renamed-bot `last_line` history lookups across prior agent sessions and bumps active bots immediately to the top of the iOS bot list using local conversation recency.
- Renders batched deferred intra-bot messages and background riders in iOS chat transcripts as compact bot-exchange cards and system lines instead of outgoing user bubbles.
- Adds full GFM Markdown table parsing and horizontally scrollable table rendering with inline formatting, column alignment, clipboard copy, and clean list previews in the iOS app.
- Pairs with workspace server 0.2.121 and SwarmHub iOS 0.8.214 (build 12).

## 0.8.213 (build 247)

- Brings Codex and Antigravity to full feature parity with Claude across per-tool guarded review, Sensitive Role bot creation, runtime-agnostic command reviewer and Settings UI, and Antigravity `/model` allowlists and badges.
- Adds a 15-minute soft-hold TTL and explicit handoff release for Browser Box, and allows `browser_take_back` to release an unowned `WaitingForPerson` hold when live Take Control is not active (while keeping active Take Control protected).
- Fixes Antigravity stale background-task deadlocks by honoring replied turns and idle footer state even when lingering background tasks remain reported.
- Automatically creates persistent bot Todos on `bot accept` and auto-closes or dismisses them on `bot reply` and `bot decline`.
- Syncs WhatsApp group subjects on connect and live updates (`groupFetchAllParticipating`, `groups.upsert`, `groups.update`), keeps address-book contacts out of `whatsapp_chats`, and matches chat and group names in `whatsapp_search`.
- Pairs with workspace server 0.2.120.

## 0.8.212 (build 246)

- Fixes HTTP 403 errors on Google OAuth callbacks and Gmail OAuth result pages when connecting over forwarded SSH loopback ports or configured remote hosts.
- Validates callback `Host` headers against the pending OAuth redirect URI before consuming single-use OAuth state so rejected requests do not invalidate an in-flight sign-in.
- Pairs with workspace server 0.2.119.

## 0.8.211 (build 245)

- Fixes the hosted Google OAuth broker’s scope validation when Google returns equivalent `openid` and `email` scopes during Gmail sign-in.
- Surfaces actionable, safe Gmail OAuth callback errors directly on the callback page while enforcing single-use state validation.
- Enables Gmail send and draft access end-to-end across the hosted OAuth broker, workspace server, and Mac app’s Integrations Hub.
- Pairs with workspace server 0.2.118.

## 0.8.210 (build 244)

- Fixes a Todo-nudge wake storm by enforcing a monotonic per-Todo nudge cap (`1 → 2 → 3`) that no longer resets on unrelated activity, helper runs, or restarts.
- Suppresses automatic nudges for `in_progress` Todos that are deterministically waiting on a future ETA, linked future check-in, or active outgoing handoff or ask, resuming immediately once the wait completes.
- Pairs with workspace server 0.2.117.

## 0.8.209 (build 243)

- Shows a compact message timestamp (time for today, date and time for earlier messages, with full date tooltip) next to the Reply and Reaction action buttons on chat messages.
- Restores burst-hold typing wait for workspace-queued bots so rapid follow-up messages merge into a single submission while you are still typing.
- Keeps missions always active without manual or automatic pausing—clear a mission by saving an empty direction, while daily budget caps continue to defer wakes until UTC midnight rollover and repeated missed cycles are surfaced to the chief of staff.
- Pairs with workspace server 0.2.116.

## 0.8.208 (build 242)

- Adds a permanent bottom bar in the Mac chat composer with the active bot’s model picker and live AI quota status.
- Removes hardcoded model overrides, bans, and vendor default routing across the workspace server and Mac app so bots, helpers, and reviewers honor your configured models and catalog discovery while preserving cross-provider executable pinning and fail-closed review verification.
- Introduces the hybrid Mission and Heartbeat redesign with chief-of-staff directed workers (`main_directed`), standalone fleet heartbeats (`self_timer`), fleet digest coordination, structured cycle value reporting with automatic exponential backoff (12h → 24h → 72h) and instant reset on new work, and stale Todo cleanup.
- Adds direct WhatsApp draft approval cards with quote-reply support, per-bot delivery policies and rate limits, durable approval reconciliation, and audit metadata.
- Adds a compact Saved Playbooks index in bot standing instructions along with `always: true` standing playbooks that stay injected automatically.
- Adds native once-per-24h Todo list cleanup so completed, duplicate, and obsolete items stay tidy automatically.
- Hardens choice-card delivery with durable HTTP 202 acceptance and timeout reconciliation so selections are never dropped and closed cards do not close open siblings.
- Fixes Antigravity human-first preemption self-deadlocks, unstarted kill-race recovery, and reply capture for unbound Antigravity sessions.
- Pairs with workspace server 0.2.115.

## 0.8.207 (build 241)

- Removes the hardcoded review model lock so review helpers run on the configured provider and model, pins provider executables on launch, verifies configured review models across providers, and preserves the requested Antigravity model when medium effort is selected.
- Recognizes OpenAI Codex v0.177.3’s welcome permissions banner and wrapped compact footer during helper startup so Codex sessions become ready reliably without spurious startup timeouts.
- Uses the Mac’s connected loopback port for Gmail, Google Drive, and Google Calendar OAuth callbacks while keeping custom redirect URIs on the server port, rejecting mismatched callbacks and stale tunnel replies before opening consent.
- Pairs with workspace server 0.2.114.

## 0.8.16 (build 50)

- Use `/goal` in a bot chat to keep working toward an objective across replies. Check its progress or stop it from the same chat.
- Add guidance to a running Codex answer and see its delivery receipt. On providers and workspaces without live steering, an ordinary follow-up waits as the next message. If an attempted steer fails, choose **Send as next message**. Check the conversation before retrying an unconfirmed delivery.
- Move bots between servers and transfer their routines. Check-ins and routines can be paused and resumed. Each server keeps one Main bot, including after a move.
- Overview shows live helpers. SSH connections can use a different local port when the workspace port is occupied.
- Select and copy text across transcript rows. Replies stay in conversation order as they stream, including after mid-answer guidance.
- Larger bot teams register in batches. Bot conversations can include additional recipients while keeping the per-pair and per-sender limits.
- Requires workspace server 0.2.13 for scoped Codex steering, routine transfers and the in-app terminal on an alternate SSH port. On upgrade, older unconfirmed bot asks keep their original deadlines. An overdue ask can expire and notify the asking bot on startup.

## 0.8.15 (build 49)

- **Routines & Webhooks tab:** View, create, edit, pause/resume, test-run, and inspect history for a bot’s routines directly in the right-side Details panel, including Generic, GitHub, and Slack webhooks with JSON filters, one-time secret key rotation, and pending review approval.
- **Interactive chat cards:** Clear plain-text choices and `choices` blocks now render as tappable buttons (with **Other** for custom replies), and proposed emails or outbound messages render as reviewable **Draft** cards with inline **Edit**, **Copy**, and **Send**.
- **Cleaner Markdown & UI:** Assistant replies now properly format headings (`#`–`######`), blockquotes, dividers, lists, and tables; the Details panel collapses long instructions to 3 lines with Show more/less; AI selector buttons share uniform height, an inline **Default** badge, and clean names (`Claude`, `Codex`, `Gemini`).
- **Live coding agents & terminal viewer:** Bots with running coding agents (helpers) stay animated on their avatar with a terminal badge and show an in-chat bar with one-click live terminal access, alongside a Terminal button in the chat header.
- **Configurable concurrency & delivery fixes:** Set per-server and app-wide concurrent reply limits under **Settings → General**, settle mid-turn steer bubbles cleanly when 0-tool replies finish, pre-allow SwarmHub handoff files for Claude bots, and safely recover when a terminal swallows input (`start_not_observed`). Requires workspace server 0.2.12.

## 0.8.14 (build 48)

- Turning on **Auto mode** for a bot now replaces unused warm sessions immediately and carries active conversations into a fresh Auto mode session on your next reply.
- In Auto mode, Codex, Claude Code, Gemini (Antigravity) and OpenCode run without blocking on terminal permission prompts, Computer Use app prompts, hook review prompts or staged handoff files.
- Gemini (Antigravity) bots automatically trust the private workspace folder SwarmHub created for them and start isolated conversations without picking up shell `--continue` wrappers across bots.
- Bots keep access to Pages they published after switching models or starting a fresh session, and clearing a terminal prompt updates the chat header immediately instead of leaving “Check terminal” showing. Requires workspace server 0.2.11.

## 0.8.13 (build 47)

- Long Gemini (Antigravity) replies are saved in full instead of being cut short, and reply capture works reliably when your home or workspace folder uses a symlink.
- Codex chats save final answers even when the model omits a message phase, and clear unfinished drafts if the app server disconnects.
- Direct chats recover delayed background replies after side-thread questions, and a busy bot no longer holds up messages arriving for your other bots.
- Steering a reply mid-answer keeps earlier paragraphs from repeating below your note, and published images, videos, files and Pages now appear under **Details → Media**.
- Starting a fresh conversation clears any pending model-switch carry-over so the new session starts with empty context. Requires workspace server 0.2.10 for the Antigravity, Codex and background-reply fixes.

## 0.8.12 (build 46)

- Open **Settings → AIs** to scan this Mac and add an installed AI. Choose it for a bot under **Details → Model**. Workspace 0.2.9 adds support for Gemini through Google Antigravity CLI (`agy`). Adding an AI leaves running agents in their current sessions.

## 0.8.11 (build 45)

- Codex chats now save the final answer when the workspace receives the completed turn, even when the Codex Stop hook is unavailable. This fixes replies getting stuck on “Finishing” and then appearing incomplete. Requires workspace server 0.2.8.

## 0.8.10 (build 44)

- Changing a bot’s AI or model carries the conversation into its next direct reply automatically. A reply in progress finishes on its original model.
- Available updates now appear just below the sidebar search controls. Choose **Review updates** to open Software Update. When both the app and servers have updates, the card shows the app version and the number of servers.

- Agents can exercise sample chats on a Mac using a headless session with state inspection, screenshots and replayable findings. See the [agent QA guide](agent-qa.md).

## 0.8.9 (build 43)

- In a bot’s Model tab, choose the AI and model for its chat and a separate coding model for the helpers it starts. Switching chats shows the selected bot’s settings. The panel distinguishes the model selected for the next start from the one running now.
- Turn on Auto mode for an individual bot to let newly started Claude and Codex agents handle routine project work without repeated permission prompts. Bots also receive instructions to follow through on assigned work when a blocker clears.
- Direct chats now pick up later replies from background work, including replies that arrive while the app is closed.
- View published images and play videos directly in bot conversations.
- Open Settings → What’s New to read the changes in this and earlier versions, even offline.

- **One AI and model for many bots at once.** Tell the main bot ("set all bots to sol 6.2", or name the bots) or use **Settings → Servers → All bots on …**. The app matches what you called the model against the models the server offers, changes the setting of each bot, and says what it did with **Undo**. A bot whose agent is running keeps its model until **Start fresh agents**. A bot that starts fresh after such a change reads its chat so far before your next message (the recent part word for word, a summary of the older part when the chat is long, the whole chat to search), so it carries on where the other AI stopped; a bot imported from Grok Bot reads its Grok history instead. A model the server does not have changes nothing: the main bot is told which models there are. With **Ask me before creating bots** on, the change waits for **Apply**.
- **Gemini (beta)**: Google's Gemini CLI is a third program a bot can run on, next to Claude Code and Codex. It is listed last, is never chosen by default while another AI is installed, and says where you choose it what it cannot do yet: its reply arrives all at once, it asks for permission in its terminal, and a model change applies at the next start. Sign in by running `gemini` in Terminal first. Details and limits are in the [bridge manual](../HerdrWorkspace/README.md#run-gemini-cli-beta).
- Skills is a library. **Settings → Servers → Skills** and a bot's **Skills** tab say where the server's skillshare library stands and sync it with one button; **Open library** shows everything in it (skills, agents, MCP servers, plugins and hooks) grouped by what needs a sync, has an update, is in sync or is off, with a preview of each.
- Skills are installed from a repository address after a security check: the server downloads the repository, skillshare audits it, and only what passes is installed. A blocked skill shows what was found, can be handed to a bot to review, and is installed only after **Install anyway**. Skills and agents are updated and removed from the library too.
- The library's Git repository is pulled, pushed and synced both ways from the app, with a choice per file when both sides changed the same one. **Servers** shows skillshare on each server and updates it.
- A bot whose project holds a skillshare project of its own can show that project's library.
- The bridge's API is at level 2 for this (`/api/skillshare/library` and the routes beside it, in the [bridge manual](../HerdrWorkspace/README.md#manage-the-servers-skillshare-library)). An MCP server's secret values never leave the server. A server still at level 1 keeps the list of skill switches until it is updated.

## 0.8.8 (build 42)

- Bots imported from Grok Bot carry on: before a bot's next reply its agent reads the imported conversation (a summary of the older part, the recent part word for word, the full transcript to search). Long conversations are summarised once by the bot's own program. It applies to bots imported earlier, can be switched off per bot under the chat's Grok history header, and never holds a message back: if it cannot be handed over, the message is delivered and the chat says so.
- The bot list can be divided into named sections that fold and unfold (**+ → New Section…**, or **Move to Section** in a chat's menu); a section can be renamed, moved up or down and deleted, and deleting one only moves its chats to Unsectioned. **Pin** puts up to nine bots or groups at the top as big marks with their names under them. Folds, sections and pins are remembered; with none of them the list looks and behaves as before.
- Import from Grok Bot: a refusal or an unreadable answer from Grok no longer stops the import. It says what Grok said, imports the recent messages kept on this Mac, and remembers the stop for the next time. A stop inside one chat affects that chat only; too many requests pause instead of stopping; chats that only got recent messages are partial and stay under **Retry remaining**.
- The import sheet's steps are redrawn: the history choice as two large cards, the macOS prompt as three numbered steps, one line per chat while importing.
- The secret filter takes quoted, escaped and bold labels and whole quoted values, and no longer takes ordinary code such as `PWD=/path`. Saved history lines go through the current filter on every import.

## 0.8.7 (build 41)

- Setup now detects an installed Codex CLI on your Mac without opening Terminal or waiting for an update.
- Workspace 0.2.6 skips the optional Codex update prompt when SwarmHub starts a bot.

## 0.8.5 (build 39)

- The workspace time zone follows your Mac by default. You can also choose a fixed time zone in Settings.
- You can opt in to share your city and country. The Mac resolves approximate location locally, and bots can see your workspace time zone and the city you choose to share.
- Routines that follow the workspace time zone stay on local wall-clock time as the zone changes. Routines with an explicit time zone keep that zone.

Workspace 0.2.4 applies one-way database migration 62. Keep a pre-upgrade workspace backup if you need to return to 0.2.3.

## 0.8.4 (build 38)

Workspace 0.2.3 ships the Herdr fleet, jobs and approval changes.

- Staging parks record the exact action under review. Signed fleet policy scopes who can decide, a single claim prevents duplicate execution, and eligible parks require independent review with bounded repair attempts.
- Managed jobs check worker capabilities and resource limits, track start, stop and recovery, and return durable completion notices to the owning bot even when its session is busy or disconnected.
- Vault grants bind credential use to the approved job, command and worker. The Vault executor is fixture-only, and separate worker and executor OS accounts remain open (P0-07).
- Outbound email drafts pin the approved content, recipient and sender. Fixture delivery records and reconciles attempts. Outbound sending stays off pending live provider commissioning (P0-08).
- Fleet controls require signed fleet authority. Background completion retries persist across restarts, and idle managed-job polling stops.

## 0.8.2 (build 36)

- Retired Hermes and OpenClaw integrations are removed. Stores from older releases still load their Herdr bots and groups, with references to retired bots dropped.
- Workspace 0.2.2 adds the Vault for securely entering secrets from the Mac app or browser and approving credential use by managed agents.
- Vault approvals stay tied to the requesting session. Reusable approvals enforce their time and use limits, and Vault masks credential values in captured command output.

## 0.8.0 (build 34)

The first release on Herdr Core. Bots from earlier versions do not carry over; the app saves a copy of the old data and removes them on first launch.

- Bots run on Herdr Core. A bot is one agent on a Herdr server: an agent program such as Claude Code or Codex in a terminal there, reached through the SwarmHub bridge (`HerdrWorkspace/`, `swarmhub-herdr`). How the parts fit together is in [Architecture](architecture.md).
- A setup window that ends in the main bot's chat: where bots run (**This Mac**, or **A server** over SSH with the port forward opened by the app; a server by address and access key is under **Advanced**), a connection check that says what is wrong, the main bot, optional bots for the server's other agent programs.
- Replies show as they are written, with each tool call as a step. The app follows a turn on the bridge's event stream and polls when the stream cannot be used. Codex replies stream too.
- A message sent while an agent answers goes into the running answer (steer), by default. Stop presses the agent's own interrupt key.
- A bot's agent program and model are chosen from what its server lists. The app names no model of its own; a bot without a choice starts on the first model the server lists.
- Each server has one main bot, marked with a star. It creates bots, at once or after asking you; any other bot asks the main bot.
- Helper agents: a bot's agent can start helpers, the server's helper settings decide what each difficulty runs on, and helpers show under the bot and open read-only. The server stops a helper after its answer.
- Bots write to each other by name. The app passes the message and the answer on, both chats show them, and follow-ups are allowed within fixed limits (8 messages between two bots, 6 messages per bot in ten minutes).
- A server's skill library (skillshare) is listed in Settings and in a bot's Details, with a switch per skill.
- A bot's agent starts when its chat opens, so the first message does not wait for the agent program. The chat header says Starting or Ready, and a reply that has no text yet says what it is waiting for. **Keep _name_ ready** (a bot's Details, Model, Advanced) turns it off for one bot.
- A new app icon, "Crew": three faces, the main bot in front. On macOS 26 the icon follows the Mac's icon style.
- Documentation: an [architecture document](architecture.md) with four drawings (`docs/diagrams`), screens rendered by the app with sample content (`docs/screenshots`), and a README that describes the app as it is now.
- Project servers: add the servers your projects live on to a Herdr server (its public key to paste, the SSH address, the host's fingerprint to check and trust), name folders on them as projects, and choose for each bot which projects it may use. The setup window has an optional last step for it, and **Settings → Servers** a Projects part, with one card per project server and its projects inside.
- A new look for the setup window, a bot's Details and settings, the helper view and the Servers pane of Settings, after Apple's own onboarding and settings: large options, galleries of tiles, fields that stand on their own, settings with a heading and a sentence. No screen is a table of labels and values.
- A warm look taken from the app icon: cream surfaces in light and olive charcoal in dark, with a clay accent by default. Sage is a new accent, Graphite is still offered, and an accent you chose is kept. Each chat carries its bot's colour: a soft wash behind its name, its face and name above the first reply of each run, and the cards above the composer.
- Plain words and fewer choices, after an audit of every screen as a first-time reader sees it. The app says "bot" everywhere, "AI" for the agent program a bot runs on (by its short name: "Claude", "Codex"), and "helper"; it no longer says runtime, template or steer. Settings is one window with panes (General, Servers, Software Update, About) instead of a simple page with an Advanced part. What a bot runs on is chosen in one place, the Model tab of its Details, with **Start fresh**. The setup window offers two places, with the address route under **Advanced** and the ready-made server as one "Coming soon" line.
- What the app puts into a chat for a bot no longer looks like your own words: a request or message from another bot is a card with that bot's face, and what a reply asks the app for is one plain line ("Suggested a new bot: Legal") instead of a block of JSON.
- Messages between bots are folded to one row with the sender's face, name and first sentence, in that bot's colour; a click unfolds one. Long instructions in the cards above the message box fold the same way.
- The row of steps in a reply stands between paragraphs, never inside a word or a sentence.
- What is chosen can be seen: a picked answer to a bot's question, the AI and model tiles, setup options, the theme and accent pickers and the open chat in the sidebar are filled or washed with the accent and ticked, and switches and default buttons keep their colour in an inactive window. Contrast is checked in tests for the three accents in light and dark.
- On macOS 26 the message box, the cards above it, "Jump to latest" and the Settings button in the sidebar use Liquid Glass, and the chat scrolls beneath them. Older systems, Reduce Transparency and Increase Contrast keep the solid surfaces.
- An agent that waits at a question in its terminal shows the question in a card above the message box, with **Answer in Terminal** (or **Open in Browser** for a server added by address), an unread mark and a notification, once per question.
- Removing a bot ends its agent on the server. When the server cannot be reached the bot is still removed and its agent is ended the next time the app can.
- Voice is removed for now: dictation, reading a reply aloud, the Voice pane of Settings, and the microphone permission.
- The first conversation: a main bot that the setup window has just created says hello and asks a few short questions, each of which can be skipped. What it learns is offered above the composer and kept, only with your OK, as **About you** (Settings → General), a short text every bot reads. An earlier main bot offers the same once; **Get to know me** asks for it again.
- Software Update, a new pane in Settings: the app (through Sparkle, checked once a day without a window), and for each server the version of the bridge and of Herdr Core, with one button when something is behind. A server installs a signed release of the bridge itself, keeps its agents running through the restart, and goes back to the previous version when the new one does not start. One script makes a release, and an update can be rehearsed without credentials. See [Updates](updates.md).
- Documentation brought in line with the interface after these changes: the README, the guide, the feature list (checked item by item against the code), the architecture document, the reference and the limits.
- Herdr only: the Hermes and OpenClaw backends are removed, with every feature that only worked with them: profiles and keys on a Hermes box, the bot manager and SwarmHub skills, routines, heartbeats, webhooks, off-app alerts, reports, usage, approvals and device approvals, connected apps, the ChatGPT connection and live voice, threads, workflows and team coordination, goals and loops, the box updater, QA mode and UI acceptance mode, and the Computer tab. The app now runs bots only as agents on Herdr Core, through the SwarmHub bridge.
- A store written by an older version is first copied as it was to `store.json.before-herdr-only-<time>` beside it, once. Hermes and OpenClaw bots in it are then left out: the store is saved without them, and the app says once how many bots were removed and where the copy is. Bots on Herdr keep their name, avatar, instructions and chat.
- Scripts, tests, fixtures and documents that only served the removed backends are deleted. Entries below describe earlier versions as they were; some of the documents they link to no longer exist.
- The earlier iPhone app, the two Swift packages only it used, and the signed update-bundle tooling for servers of the removed backends are deleted. The Mac app's own updates (Sparkle) were not part of that tooling and stay. What an iPhone app for Herdr could reuse (two SwiftUI source files, the app icon, the screen drawings) is kept in `Apps/iOS-seed`, which is not an app and does not build.

## 0.6.8 (build 33)

- No "The network connection was lost." popups: transient network errors (-1005, -1001, -1004, -1009, dropped streams, and CFNetwork host, PAC and bridged URL errors) never open the Backend Error alert. A turn that never left the Mac is sent again by itself (1, 3, 8, 15 s) with "Reconnecting…" on its row; a dropped reply reconnects as before, now without a warning line per reconnect; what is left after the retries is one small line at the bottom of the window that clears when the box answers again.
- Skill installs: an install whose stream dropped or timed out is sent again in a fresh setup session (Hermes stops a native stream's run when its client disconnects, and installs only write files). A failure that was only the connection waits two minutes before Retry instead of the 15-minute backoff. Install problems are a line in the manager's chat, not an alert, and a network-interrupted install is a notice, not an error. A release build has the box fetch the skill files it ships unchanged (`scripts/`) from the build's own commit on GitHub, digest-checked before anything is written, so large skills such as swarmhub-messages (~290 KB) no longer depend on the model retyping them; SKILL.md and per-bot files still go inline. A session title another session already holds (`invalid_title`) is retried with a unique one instead of failing.
- Steer, don't interrupt: a message typed while a bot answers steers the running turn (Hermes `run_steer`, OpenClaw `queueMode: "steer"`) whatever it is doing; the old "stop the answer and send the correction" path is gone. Without steer, during an install, or with attachments, the message waits and goes when the turn ends. A steer the run can no longer take (Hermes 409 `run_not_accepting_steer` at the end of an answer) goes as the next message by itself; after the user's Stop it is offered, never sent by itself.
- swarmhub-messages 1.4.15 (existing bots update from 1.4.14): the webhook receiver and `webhook fire` accept `message` when `text` is missing or blank; a body `key` counts only when the `X-SwarmHub-Key` header is missing or empty; `webhook receiver install|status --port N` keeps an account-specific loopback port (8745 stays the default); deeply nested JSON gets a 400 JSON error.
- Developer only: `--e2e-live` self-test harness (hidden, off screen, deletes only its own self-test sessions before and after). Ops tooling (`ops/webhook-probe`, `ops/wake-enroll`) is in the repository, not in the app.
- Off-app alerts stay switched off (as in 0.6.6 and 0.6.7). Ships without the embedded baseline (P1b pending), like 0.6.0–0.6.7. Release text: [releases/v0.6.8.md](releases/v0.6.8.md).

## 0.6.7 (build 32)

- Installs in a throwaway session: installing or restoring a skill (one bot, all bots, an imported skill, adoption, key restore) runs in its own short-lived Hermes session, created for the turn and deleted after it, so a long manager conversation can no longer make an install fail, and the manager's main chat is never touched. An install that did not reach the box retries by itself (2 s, then 8 s) in a fresh session; Retry on a failed install, also after a relaunch, runs and checks the same way as the first send.
- Context overflow recovers by itself: when a chat's conversation is too long for the model, the app tries the same session once more (Hermes compacts at the start of a turn), then continues in a new session with the message resent; the transcript is kept and an inline note says what happened. A reply whose tool steps already ran is never resent.
- Store restore: when store.json is missing, unreadable or only the untouched seeded bot, the newest backup that loads is offered in a prompt ("Restore my N bots" / "Start fresh"); the current file is moved aside, never deleted.
- Friendly errors: Hermes' "/new or /compress" advice is no longer shown; when recovery runs out the chat gets a plain line.
- Off-app alerts stay switched off (as in 0.6.6). Ships without the embedded baseline (P1b pending), like 0.6.0–0.6.6. Release text: [releases/v0.6.7.md](releases/v0.6.7.md).

## 0.6.6 (build 31)

- Routine suggestions: the routine a yes asks for is converted to the box's time zone (read from its jobs' times, UTC when none say), at the offset of its next run, so DST and runs that cross midnight land on the time offered; the user still sees their own time. A routine the bot made on the converted schedule, or on the unconverted one a 0.6.5 lead asked for, counts as made, so the editor no longer invites a duplicate. The bot is asked for `deliver 'local'`.
- Daylight saving time: Hermes runs cron in one zone per profile (UTC on our boxes) with no zone per job, so the app moves a routine its suggestion made when the clocks' difference changes (a Warsaw 09:00 routine is 07:00 UTC in summer, 08:00 in winter), once the next run is past the change; a routine changed since is left alone. The lead tells the bot, and the routine editor names the box's zone and says it does not change for daylight saving time. While the Mac is off across a change, runs until the app next reads the jobs can be an hour off.
- Off-app alerts are switched off for now (swarmhub-messages 1.4.14): Settings shows no alerts section, the app sends nothing to a box about alerts and installs no service, and a box a 0.6.5 app turned alerts on for sends nothing once its skill updates. The per-profile allowlist and settings revision work is in this build but inert; alerts come back in a later release. A `/loop` with a count still runs on the box while the app is closed.
- Ships without the embedded baseline (P1b pending), like 0.6.0–0.6.5. Release text: [releases/v0.6.6.md](releases/v0.6.6.md).

## 0.6.5 (build 30)

- Dock icon: Light by default, independent of the theme; Settings → Appearance → App icon picks Dark.
- Webhooks out of the box: a supervised loopback receiver per box account, a Webhooks pane with delete; signed installs and upgrades set up or restart the receiver.
- Off-app alerts (swarmhub-messages 1.4.12): a per-server alerts pane; the box alerts on finished routines, code jobs, reports and webhook wakes (ntfy/email) while the app is closed. A `/loop` or `/goal` is handed to the box on quit and reclaimed when the app returns. See [off-app alerts](offapp-alerts.md).
- Routine suggestions: a bot offers a routine for a repeated ask, as a normal chat message with quick replies.
- Grok import: routines and connector requests imported staged and inert; one hardened single-pass secret filter.
- swarmhub-coding 1.3.15: after a deadline, code-job's kill_tree retries every tick until the job's whole tree is gone, signalling only pids it verifies as its own. The version bump makes existing 1.3.14 installs update.
- Ships without the embedded baseline (P1b pending), like 0.6.0–0.6.4. Release text: [releases/v0.6.5.md](releases/v0.6.5.md).

## 0.6.4 (build 29)

- New Hermes and OpenClaw bots receive only Swarm Hub's read-only default connectors (SB and the optional `default-connectors.json` policy). Creation uses a fresh stock backend profile/workspace instead of cloning a manager's config, `.env`, auth files or workspace. Non-default manager connectors and their credentials are never copied during creation. Hermes creation preserves the selected manager's model/provider login through a narrow credential transfer, without copying other provider or connector credentials. Existing bots are unchanged; missing or unsupported model auth fails before creation. Manager skill 1.5.1 updates older creation recipes.
- Other manager connectors are explicitly opt-in for one bot through the connector config helper. The selected connector and its credentials are copied only into that bot's private config; unrelated connectors and credentials remain on the manager. Default aliases retain their read-only policy.
- Migration: existing bots keep every connector they already have. Updating the app or manager skill does not remove, disable or narrow any existing bot's connectors. Retrying provisioning on a previously provisioned bot also preserves subsequent opt-ins. Review existing holdings with the read-only audit before deciding on any manual cleanup.
- Added an offline-capable connector audit. See [connector configuration](connectors.md). No Hermes code changes or release are required.
