BEGIN IMMEDIATE;
DROP INDEX journal_client_message_id;
UPDATE journal SET client_message_id = NULL WHERE state = 'not_sent' AND client_message_id IS NOT NULL;
CREATE UNIQUE INDEX journal_client_message_id
    ON journal (core_id, address, created_ms, client_message_id)
    WHERE client_message_id IS NOT NULL AND kind = 'task' AND state != 'not_sent';
PRAGMA user_version = 147;
COMMIT;
