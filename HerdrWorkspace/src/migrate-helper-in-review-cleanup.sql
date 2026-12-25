-- Installed in history::migrate's metadata transaction. No PRAGMA user_version bump
-- and no DDL changes or triggers on legacy tables, so rollback to v176 stays compatible.
-- Schema-only: creates the audit/undo table for helper in_review sweep and manual cleanup.
-- One-time cleanup never runs automatically at server start or inside migrations; use
-- `swarmhub-herdr cleanup-helper-todos --dry-run` / `--apply` / `--undo`.
CREATE TABLE IF NOT EXISTS bot_todo_status_cleanups (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    batch TEXT NOT NULL,
    prev_status TEXT NOT NULL,
    new_status TEXT NOT NULL,
    prev_detail TEXT,
    prev_updated_ms INTEGER NOT NULL,
    prev_completed_ms INTEGER,
    reason TEXT NOT NULL,
    cleaned_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_todo_status_cleanups_by_batch
    ON bot_todo_status_cleanups(batch, cleaned_ms);
CREATE TABLE IF NOT EXISTS bot_todo_cleanup_added (
    todo_id INTEGER PRIMARY KEY REFERENCES bot_todos(id) ON DELETE CASCADE,
    batch TEXT NOT NULL,
    bot TEXT NOT NULL,
    title TEXT NOT NULL,
    detail TEXT,
    created_ms INTEGER NOT NULL,
    UNIQUE (batch, bot)
);
CREATE INDEX IF NOT EXISTS bot_todo_cleanup_added_by_batch
    ON bot_todo_cleanup_added(batch, created_ms);
-- Tasks that already existed when this was installed are left to the manual command, which makes
-- a backup and an id list first. The scheduled sweep only handles tasks created afterwards.
CREATE TABLE IF NOT EXISTS bot_todo_sweep_start (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    after_todo_id INTEGER NOT NULL
);
INSERT OR IGNORE INTO bot_todo_sweep_start (id, after_todo_id)
    SELECT 1, coalesce(max(id), 0) FROM bot_todos;
