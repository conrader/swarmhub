BEGIN IMMEDIATE;
-- Every `choices` card of a bot's reply and whether it still waits for the person (bots/card_life.rs): open, or
-- closed as answered, answered_in_chat, replaced, out_of_date, session_ended or withdrawn (with the bot's `note`).
-- Version 114, after 112 (trigger batches) and 113 (session metrics).
CREATE TABLE IF NOT EXISTS bot_cards (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  launch_key TEXT NOT NULL,
  reply INTEGER NOT NULL,
  card INTEGER NOT NULL,
  question TEXT NOT NULL,
  -- The card's options, one per line: a card replaces an older one only with the same question and options.
  options TEXT,
  posted_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('open', 'answered', 'answered_in_chat', 'replaced', 'out_of_date', 'session_ended', 'withdrawn')),
  note TEXT,
  kept INTEGER NOT NULL DEFAULT 0,
  created_ms INTEGER NOT NULL,
  closed_ms INTEGER,
  UNIQUE (reply, card)
);
CREATE INDEX IF NOT EXISTS bot_cards_open ON bot_cards (state, bot);
CREATE INDEX IF NOT EXISTS bot_cards_posted ON bot_cards (posted_ms);
-- The cards already waiting with a default; the first evaluation closes those older than a day as out of date.
INSERT OR IGNORE INTO bot_cards (bot, launch_key, reply, card, question, posted_ms, state, created_ms)
  SELECT bot, launch_key, reply, card, question, posted_ms, 'open', created_ms FROM bot_card_defaults WHERE state = 'waiting';
PRAGMA user_version = 114;
COMMIT;
