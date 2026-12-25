-- Dialogs open in the terminals of bots and their helpers, and who chose what in them.
-- A side table without a new user_version: the previous release still opens this database on rollback.
CREATE TABLE IF NOT EXISTS dialogs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    launch TEXT NOT NULL,
    address TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    bot TEXT,
    helper TEXT,
    kind TEXT NOT NULL,
    signature TEXT NOT NULL,
    body TEXT NOT NULL,
    opened_ms INTEGER NOT NULL,
    deadline_ms INTEGER,
    state TEXT NOT NULL DEFAULT 'open'
        CHECK (state IN ('open','answering','answered','changed','closed','expired')),
    choice TEXT,
    label TEXT,
    chosen_by TEXT,
    reason TEXT,
    result TEXT,
    decided_ms INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS dialogs_live_idx ON dialogs(launch) WHERE state IN ('open','answering');
CREATE INDEX IF NOT EXISTS dialogs_launch_idx ON dialogs(launch, id);
