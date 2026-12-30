-- Installed in history::migrate's metadata transaction, like migrate-bot-todo-waits.sql: no user_version bump and no
-- changes to existing tables, so the previous server opens the database and sees ordinary Todos.

-- Every Todo the server closed by a rule, with its evidence and what an undo puts back. One row for each Todo:
-- a rule never closes the same one twice.
CREATE TABLE IF NOT EXISTS bot_todo_auto_closures (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    rule TEXT NOT NULL,
    evidence TEXT NOT NULL,
    prev_detail TEXT,
    closed_ms INTEGER NOT NULL,
    undone_ms INTEGER
);
CREATE INDEX IF NOT EXISTS bot_todo_auto_closures_by_time ON bot_todo_auto_closures(closed_ms);

-- What kind of thing a wait is for, where its bot said so. It belongs to the wait with the same `since_ms`.
CREATE TABLE IF NOT EXISTS bot_todo_wait_targets (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    since_ms INTEGER NOT NULL
);
