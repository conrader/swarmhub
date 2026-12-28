-- What the server decided about each open `choices` card nobody answered (bots/card_fallback.rs): may the main bot
-- answer it for the person, was it asked, and what came of it. One row per card, written once when the card is
-- first looked at. A table of its own, run at every start and not a numbered migration, so the previous release
-- still opens this database after a rollback.
CREATE TABLE IF NOT EXISTS bot_card_fallbacks (
  card INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  -- When the question was first asked: a card that asks it again keeps this time, so asking again resets no clock.
  asked_ms INTEGER NOT NULL,
  eligible INTEGER NOT NULL DEFAULT 0,
  hard_brake_blocked INTEGER NOT NULL DEFAULT 0,
  -- Why the card is not eligible: a hard brake's name, 'ambiguous', 'main_bot' or 'system'.
  blocked_by TEXT,
  fallback_reason TEXT CHECK (fallback_reason IN ('timeout', 'person_offline')),
  fallback_ms INTEGER,
  -- The ask to the main bot (`bot_messages.id`).
  fallback_msg_id INTEGER,
  resolved_by_jarvis_ms INTEGER,
  choice TEXT,
  jarvis_escalated INTEGER NOT NULL DEFAULT 0,
  -- The card closed another way (the person answered first, say) while the main bot was asked.
  obsolete_ms INTEGER,
  created_ms INTEGER NOT NULL,
  CHECK (eligible = 0 OR hard_brake_blocked = 0),
  CHECK (fallback_ms IS NULL OR eligible = 1)
);
CREATE INDEX IF NOT EXISTS bot_card_fallbacks_by_message ON bot_card_fallbacks (fallback_msg_id) WHERE fallback_msg_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS bot_card_fallbacks_by_time ON bot_card_fallbacks (bot, fallback_ms) WHERE fallback_ms IS NOT NULL;
