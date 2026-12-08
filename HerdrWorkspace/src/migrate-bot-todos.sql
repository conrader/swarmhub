BEGIN IMMEDIATE;
-- Zero-token automatic bot todo queue: helper auto-tracking, sticky failed state, and queued tasks.

CREATE TABLE IF NOT EXISTS bot_todos (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  title TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'in_review', 'done', 'failed', 'dismissed')),
  source TEXT NOT NULL CHECK (source IN ('helper', 'bot', 'user')),
  helper_launch INTEGER,
  helper_name TEXT,
  eta TEXT,
  detail TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  completed_ms INTEGER
);

CREATE INDEX IF NOT EXISTS bot_todos_by_bot_status
  ON bot_todos(bot, status, updated_ms DESC);

CREATE UNIQUE INDEX IF NOT EXISTS bot_todos_by_helper_launch
  ON bot_todos(helper_launch)
  WHERE helper_launch IS NOT NULL;

PRAGMA user_version = 124;
COMMIT;
