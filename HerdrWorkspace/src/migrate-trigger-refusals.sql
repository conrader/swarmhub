-- Installed in history::migrate's metadata transaction. No user_version bump and no
-- changes or triggers on existing tables, so rolling back to the previous server works.

-- Remote requests to /hooks/triggers/… that were refused: a number and two times, nothing about the request.
-- `slot` is the trigger's number, or 0 for the one row every other request shares (unknown numbers, odd paths).
CREATE TABLE IF NOT EXISTS trigger_refusals (
    slot INTEGER PRIMARY KEY,
    trigger_id INTEGER REFERENCES triggers(id) ON DELETE CASCADE,
    count INTEGER NOT NULL,
    first_ms INTEGER NOT NULL,
    last_ms INTEGER NOT NULL
);
