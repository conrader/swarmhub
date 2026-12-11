BEGIN IMMEDIATE;
ALTER TABLE bot_todos ADD COLUMN parent_id INTEGER REFERENCES bot_todos(id) ON DELETE SET NULL;
ALTER TABLE bot_todos ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS bot_todos_by_parent ON bot_todos (bot, parent_id, sort_order, id);
CREATE TABLE IF NOT EXISTS bot_todo_deps (
    todo_id INTEGER NOT NULL REFERENCES bot_todos(id) ON DELETE CASCADE,
    depends_on_id INTEGER NOT NULL REFERENCES bot_todos(id) ON DELETE CASCADE,
    PRIMARY KEY (todo_id, depends_on_id),
    CHECK (todo_id != depends_on_id)
);
CREATE INDEX IF NOT EXISTS bot_todo_deps_by_dep ON bot_todo_deps (depends_on_id);
PRAGMA user_version = 145;
COMMIT;
