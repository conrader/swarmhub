-- Installed in history::migrate's metadata transaction. No user_version bump and no changes or
-- triggers on existing tables, so rolling back to the previous server works: a waiting Todo is
-- stored as 'queued', and that server shows it as queued.

-- What a queued Todo waits for, and when its bot looks at it again.
CREATE TABLE IF NOT EXISTS bot_todo_waits (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    what TEXT NOT NULL,
    next_text TEXT NOT NULL,
    next_ms INTEGER NOT NULL,
    on_todo INTEGER,
    since_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_todo_waits_by_next ON bot_todo_waits(next_ms);
-- The previous server may have started or closed one meanwhile.
DELETE FROM bot_todo_waits WHERE todo_id IN (SELECT id FROM bot_todos WHERE status != 'queued');

-- The last wait of a Todo that ended by itself, and the notice that tells its bot.
-- It counts only while the Todo is unchanged since then (`updated_ms = returned_ms`).
CREATE TABLE IF NOT EXISTS bot_todo_returns (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    what TEXT NOT NULL,
    next_text TEXT NOT NULL,
    finished_todo INTEGER,
    returned_ms INTEGER NOT NULL,
    outbox INTEGER
);
CREATE INDEX IF NOT EXISTS bot_todo_returns_by_outbox ON bot_todo_returns(outbox);

CREATE TABLE IF NOT EXISTS bot_todo_dismissals (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    reason TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);

-- The texts an edit replaced, the last few of each Todo.
CREATE TABLE IF NOT EXISTS bot_todo_edits (
    id INTEGER PRIMARY KEY,
    todo_id INTEGER NOT NULL REFERENCES bot_todos(id) ON DELETE CASCADE,
    field TEXT NOT NULL,
    old_text TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_todo_edits_by_todo ON bot_todo_edits(todo_id, id);
