BEGIN IMMEDIATE;
-- How the Mac app arranges its sidebar (pins, sections, each bot's look), for the iPhone app to show the same.
-- One row; `revision` grows with every accepted write, so a write based on an older copy is refused.
CREATE TABLE IF NOT EXISTS app_layout (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  revision INTEGER NOT NULL,
  layout TEXT NOT NULL,
  updated_ms INTEGER NOT NULL
);
-- The newest line of a bot's conversation, for the phone's bot list.
CREATE INDEX IF NOT EXISTS journal_conversation_by_agent ON journal(agent, id) WHERE kind IN ('task', 'reply');
PRAGMA user_version = 102;
COMMIT;
