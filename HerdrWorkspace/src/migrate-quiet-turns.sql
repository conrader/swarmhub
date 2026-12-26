-- Installed in history::migrate's metadata transaction. Additive, without a user_version bump, so the
-- previous server still opens this journal after a rollback.

-- Journal rows of turns that told the person nothing: a recurring check-in or a trigger wake and its answer
-- "NOTHING TO REPORT" (`bots::quiet_turns`). The rows stay in the journal; a person's chat and lists leave them out.
CREATE TABLE IF NOT EXISTS quiet_turns (
    id INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS bot_outbox_rides_by_task ON bot_outbox_rides(task);
