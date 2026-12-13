-- Optional metadata like person_turn_members. The previous workspace can
-- still read and append journal rows without knowing about deferred replies.
CREATE TABLE IF NOT EXISTS journal_reply_boundaries (
    reply_id INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    after_id INTEGER NOT NULL CHECK (after_id < reply_id)
);

-- A helper reply may have no task link. Order it by the last journal ID
-- visible at capture, breaking ties by reply ID. Live and pre-existing
-- replies retain journal order. Keep the lookup keyed by the reply row.
CREATE VIEW IF NOT EXISTS helper_replies AS
SELECT j.id, j.reply_for, j.text, j.detail, j.at_ms,
       coalesce((SELECT after_id FROM journal_reply_boundaries WHERE reply_id=j.id), j.id) AS boundary
FROM journal j WHERE j.kind='reply';
