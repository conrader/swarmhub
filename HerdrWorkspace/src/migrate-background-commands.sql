-- Installed in history::migrate's metadata transaction. Additive, without a user_version bump, so the
-- previous server still opens this journal after a rollback.

-- The shell commands that a session has running in the background now (`background_commands`). A row goes when its
-- command ends. `started_ms` is empty when nobody saw the command start. `summary` says what it does; history::migrate
-- adds it to a table from before it, and it is empty in a row that an older server wrote.
CREATE TABLE IF NOT EXISTS background_commands (
    launch INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    command TEXT NOT NULL,
    started_ms INTEGER,
    summary TEXT,
    PRIMARY KEY(launch, id)
);
