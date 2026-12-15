BEGIN IMMEDIATE;
-- Keep the existing outbox cause constraint. Only notices with this receipt
-- belong to the Todo lane. Retain the history for rolling workspace pacing.
CREATE TABLE IF NOT EXISTS bot_todo_nudges (
    outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
    bot TEXT NOT NULL,
    todo_id INTEGER NOT NULL,
    seen_updated_ms INTEGER NOT NULL,
    last_nudged_ms INTEGER NOT NULL,
    nudge_count INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS todo_nudges_bot ON bot_todo_nudges(bot,outbox);
CREATE INDEX IF NOT EXISTS todo_nudges_time ON bot_todo_nudges(last_nudged_ms);
CREATE TABLE IF NOT EXISTS bot_todo_wakes (
    bot TEXT PRIMARY KEY,
    user_wake_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS todo_progress ON bot_todos(bot,updated_ms);
CREATE INDEX IF NOT EXISTS todo_launches ON journal(agent,id) WHERE launch_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS todo_person_activity ON journal(agent,at_ms) WHERE task_origin='user' AND state='sent';
PRAGMA user_version = 153;
COMMIT;
