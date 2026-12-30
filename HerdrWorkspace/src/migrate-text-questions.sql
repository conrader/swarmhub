-- What the server did with a question a bot asked in plain words instead of a card (bots/text_question.rs). One row per
-- reply, written once when the reply is read, so no reply is ever passed on twice. A table of its own, run at every start
-- and not a numbered migration, so the previous release still opens this database after a rollback.
CREATE TABLE IF NOT EXISTS bot_text_questions (
  -- The reply that ends with the question (`journal.id`).
  reply INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  -- The questions, one per line, in the bot's words.
  question TEXT NOT NULL,
  -- waiting: goes to the main bot. asked: it has it. answered: by the main bot. person: the person decides.
  -- repeat: the same question is already with one of them. skipped: nothing was done. closed: it no longer matters.
  state TEXT NOT NULL CHECK (state IN ('waiting', 'asked', 'answered', 'person', 'repeat', 'skipped', 'closed')),
  -- Why it is in this state: a hard brake's name, or one of the reasons in text_question.rs.
  why TEXT,
  hard_brake INTEGER NOT NULL DEFAULT 0,
  -- Whether the question says itself what work it is about.
  named INTEGER NOT NULL DEFAULT 0,
  -- The ask to the main bot (`bot_messages.id`).
  ask INTEGER,
  asked_ms INTEGER,
  answer TEXT,
  -- When the person was told that they must decide.
  told_ms INTEGER,
  ended_ms INTEGER,
  created_ms INTEGER NOT NULL,
  CHECK (ask IS NULL OR hard_brake = 0),
  CHECK ((ask IS NULL) = (asked_ms IS NULL))
);
CREATE INDEX IF NOT EXISTS bot_text_questions_by_state ON bot_text_questions (state, told_ms);
CREATE INDEX IF NOT EXISTS bot_text_questions_by_bot ON bot_text_questions (bot, created_ms);
CREATE UNIQUE INDEX IF NOT EXISTS bot_text_questions_by_ask ON bot_text_questions (ask) WHERE ask IS NOT NULL;
