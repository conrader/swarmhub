BEGIN IMMEDIATE;
-- The rows of one tell-everyone share a group: the id of its first row. Such a tell counts once
-- against the sender's message limit. A side table, not a column, so that a replay changes nothing
-- (SQLite has no ADD COLUMN IF NOT EXISTS, and migrations are replayed).
CREATE TABLE IF NOT EXISTS bot_message_groups (
  message INTEGER PRIMARY KEY REFERENCES bot_messages(id) ON DELETE CASCADE,
  group_id INTEGER NOT NULL
);
PRAGMA user_version=105;
COMMIT;
