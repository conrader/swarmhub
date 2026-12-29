-- Optional metadata like person_turn_members. The previous workspace can
-- still read and append journal rows without knowing about deferred replies.
CREATE TABLE IF NOT EXISTS journal_reply_boundaries (
    reply_id INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    after_id INTEGER NOT NULL CHECK (after_id < reply_id)
);

-- Keep the original two-column boundary table writable by older builds.
CREATE TABLE IF NOT EXISTS journal_reply_captures (
    reply_id INTEGER PRIMARY KEY REFERENCES journal_reply_boundaries(reply_id) ON DELETE CASCADE,
    captured_ns INTEGER NOT NULL
);

-- Only the final reply publisher can attest to delivery before finish_state.
CREATE TABLE IF NOT EXISTS review_reply_receipts (
    launch INTEGER PRIMARY KEY REFERENCES helpers(launch) ON DELETE CASCADE,
    reply_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE
);

-- A capture follows the row it observed. Legacy rows at the same boundary
-- retain insertion order, before captures with known timestamps.
CREATE VIEW IF NOT EXISTS helper_replies AS
SELECT j.id, j.reply_for, j.text, j.detail, j.at_ms,
       coalesce(b.after_id, j.id) AS boundary, coalesce(c.captured_ns, 0) AS captured_ns
FROM journal j
LEFT JOIN journal_reply_boundaries b ON b.reply_id=j.id
LEFT JOIN journal_reply_captures c ON c.reply_id=j.id
WHERE j.kind='reply' AND coalesce(j.detail,'')!='Claude Code error';
