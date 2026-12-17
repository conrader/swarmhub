BEGIN IMMEDIATE;
PRAGMA defer_foreign_keys = ON;
-- First-class passive/external mirrored todos: allow source = 'external' alongside
-- existing 'helper'/'bot'/'user' sources, and add external_ref (unique per bot) + source_url.
-- SQLite cannot alter a CHECK constraint in place, so bot_todos and its child table
-- bot_todo_deps are rebuilt while preserving all existing rows, foreign keys, and indexes.

CREATE TABLE bot_todos_new (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  title TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'in_review', 'done', 'failed', 'dismissed')),
  source TEXT NOT NULL CHECK (source IN ('helper', 'bot', 'user', 'external')),
  helper_launch INTEGER,
  helper_name TEXT,
  eta TEXT,
  detail TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  completed_ms INTEGER,
  parent_id INTEGER REFERENCES bot_todos_new(id) ON DELETE SET NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  external_ref TEXT,
  source_url TEXT
);

INSERT INTO bot_todos_new (
  id, bot, title, status, source, helper_launch, helper_name, eta, detail,
  created_ms, updated_ms, completed_ms, parent_id, sort_order
)
SELECT
  id, bot, title, status, source, helper_launch, helper_name, eta, detail,
  created_ms, updated_ms, completed_ms, parent_id, sort_order
FROM bot_todos;

CREATE TABLE bot_todo_deps_new (
  todo_id INTEGER NOT NULL REFERENCES bot_todos_new(id) ON DELETE CASCADE,
  depends_on_id INTEGER NOT NULL REFERENCES bot_todos_new(id) ON DELETE CASCADE,
  PRIMARY KEY (todo_id, depends_on_id),
  CHECK (todo_id != depends_on_id)
);

INSERT INTO bot_todo_deps_new (todo_id, depends_on_id)
SELECT todo_id, depends_on_id FROM bot_todo_deps;

DROP TABLE bot_todo_deps;
DROP TABLE bot_todos;
ALTER TABLE bot_todos_new RENAME TO bot_todos;
ALTER TABLE bot_todo_deps_new RENAME TO bot_todo_deps;

CREATE INDEX IF NOT EXISTS bot_todos_by_bot_status
  ON bot_todos(bot, status, updated_ms DESC);

CREATE UNIQUE INDEX IF NOT EXISTS bot_todos_by_helper_launch
  ON bot_todos(helper_launch)
  WHERE helper_launch IS NOT NULL;

CREATE INDEX IF NOT EXISTS bot_todos_by_parent
  ON bot_todos (bot, parent_id, sort_order, id);

CREATE INDEX IF NOT EXISTS todo_progress
  ON bot_todos(bot, updated_ms);

CREATE UNIQUE INDEX IF NOT EXISTS bot_todos_by_external_ref
  ON bot_todos(bot, external_ref)
  WHERE external_ref IS NOT NULL;

CREATE INDEX IF NOT EXISTS bot_todo_deps_by_dep
  ON bot_todo_deps (depends_on_id);

PRAGMA user_version = 160;
COMMIT;
