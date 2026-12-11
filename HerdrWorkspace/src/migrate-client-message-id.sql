BEGIN IMMEDIATE;
ALTER TABLE journal ADD COLUMN client_message_id TEXT;
-- A warm send returns 202 without a person_pending row.
ALTER TABLE journal ADD COLUMN client_message_warm_queued INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX IF NOT EXISTS journal_client_message_id
    ON journal (core_id, address, created_ms, client_message_id)
    WHERE client_message_id IS NOT NULL AND kind = 'task' AND state != 'not_sent';
PRAGMA user_version = 146;
COMMIT;
