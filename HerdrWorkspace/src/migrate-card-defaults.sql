BEGIN IMMEDIATE;
-- A `choices` card's default (bots/card_defaults.rs): one row per card of a bot's reply, sent once at its deadline
-- unless the person wrote to the bot after the card or the bot spoke after the deadline.
CREATE TABLE IF NOT EXISTS bot_card_defaults (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  launch_key TEXT NOT NULL,
  reply INTEGER NOT NULL,
  card INTEGER NOT NULL,
  question TEXT NOT NULL,
  option TEXT NOT NULL,
  minutes INTEGER NOT NULL CHECK (minutes BETWEEN 1 AND 10080),
  posted_ms INTEGER NOT NULL,
  due_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('waiting', 'queued', 'sent', 'expired', 'answered', 'superseded', 'gone', 'refused')),
  outbox INTEGER,
  created_ms INTEGER NOT NULL,
  settled_ms INTEGER,
  UNIQUE (reply, card)
);
CREATE INDEX IF NOT EXISTS bot_card_defaults_due ON bot_card_defaults (state, due_ms);
PRAGMA user_version = 111;
COMMIT;
