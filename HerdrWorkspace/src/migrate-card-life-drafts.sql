BEGIN IMMEDIATE;
-- Track outbound non-email `draft` cards alongside `choices` cards in `bot_cards` (`bots/card_life.rs`).
-- Version 127, after 126 (`migrate-note-chunk-trim`).
CREATE TABLE bot_cards_new (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  launch_key TEXT NOT NULL,
  reply INTEGER NOT NULL,
  card INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'choice' CHECK (kind IN ('choice', 'draft')),
  question TEXT NOT NULL,
  options TEXT,
  posted_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('open', 'answered', 'answered_in_chat', 'replaced', 'out_of_date', 'session_ended', 'withdrawn')),
  note TEXT,
  kept INTEGER NOT NULL DEFAULT 0,
  created_ms INTEGER NOT NULL,
  closed_ms INTEGER,
  UNIQUE (reply, kind, card)
);
INSERT INTO bot_cards_new (id, bot, launch_key, reply, card, kind, question, options, posted_ms, state, note, kept, created_ms, closed_ms)
  SELECT id, bot, launch_key, reply, card, 'choice', question, options, posted_ms, state, note, kept, created_ms, closed_ms FROM bot_cards;
DROP TABLE bot_cards;
ALTER TABLE bot_cards_new RENAME TO bot_cards;
CREATE INDEX IF NOT EXISTS bot_cards_open ON bot_cards (state, bot);
CREATE INDEX IF NOT EXISTS bot_cards_posted ON bot_cards (posted_ms);
PRAGMA user_version = 127;
COMMIT;
