-- Installed in history::migrate's metadata transaction. Additive, without a user_version bump, so the
-- previous server still opens this journal after a rollback.

-- The list of steps a bot showed for one turn (`turn_steps`). `body` is JSON: the sentence and the steps.
CREATE TABLE IF NOT EXISTS turn_steps (
    task INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    launch_key TEXT NOT NULL,
    -- The answer the finished list stays with; NULL while the list is open or when no answer came.
    reply INTEGER REFERENCES journal(id) ON DELETE SET NULL,
    body TEXT NOT NULL,
    open INTEGER NOT NULL CHECK(open IN (0, 1)),
    started_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS turn_steps_by_reply ON turn_steps(reply) WHERE reply IS NOT NULL;
CREATE INDEX IF NOT EXISTS turn_steps_by_time ON turn_steps(updated_ms);
