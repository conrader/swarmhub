# Suggested next message — design

Approved by Konrad, 2026-12-04 (in conversation). Small addition to the quick-acknowledgement work; same server runner.

## Why
Like Claude Code: a suggested next message waits in the empty composer so Konrad can press Tab instead of typing. It must always push the bot toward its **mission**, not just answer the last message.

## Behaviour
- Input: the bot's mission (`HerdrClient.mission(for:)`, Backends/HerdrMissions.swift), the last ~6 user/bot messages (each ≤ 1000 chars), and the open choice card if any.
- Output: one message in Konrad's voice, ≤ 200 chars, one line, that moves the work toward the mission. If the bot just asked a choice, it picks the option that best fits the mission and says why in a few words.
- When: only for the chat on screen — on open, and when a reply finishes while it's open. Never in the background for all bots. Cached per (bot, last message id); a new message invalidates it. Not while the bot is streaming.
- Look: grey ghost text in the empty composer (replaces the placeholder while present). **Tab** inserts it into the composer for editing; Enter on an empty composer never sends it; typing hides it. Group chats keep Tab for @mentions; suggestions are direct chats only.
- Failure, unsupported program, no mission (fall back to the bot's instructions), trivial chats: nothing shown, silently.
- Cost: one one-shot run per finished reply in the open chat, low effort, same 15 s limit and 4-slot server limit as acknowledgements.

## Non-goals
Auto-sending; suggestions for group chats or helpers; iPhone (later).

## Approaches
- Same server runner as the quick acknowledgement (bot's own program, no tools, empty dir) — **chosen**: reuses Tasks 1–2, same voice and model, small cost.
- Separate small model via API — no keys/providers in SwarmHub (rejected earlier for the same reason).
- Local heuristics (repeat last choice, "continue") — cheap but can't weigh the mission.

## Left to the builder
Prompt wording; exact cache key; how ghost text is drawn in the existing ComposerView text view.
