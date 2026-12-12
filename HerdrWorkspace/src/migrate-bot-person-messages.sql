BEGIN IMMEDIATE;
ALTER TABLE person_pending ADD COLUMN bot_message INTEGER NOT NULL DEFAULT 0;
ALTER TABLE person_pending ADD COLUMN client_id TEXT;
ALTER TABLE person_pending ADD COLUMN requested_template TEXT;
ALTER TABLE person_pending ADD COLUMN requested_model TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS person_bot_client ON person_pending(bot,client_id) WHERE client_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS journal_legacy_client ON journal(client_message_id) WHERE client_message_id IS NOT NULL;
ALTER TABLE person_pending ADD COLUMN dispatch_ms INTEGER;
CREATE TABLE IF NOT EXISTS legacy_message_keys (
    bot TEXT NOT NULL, client_id TEXT NOT NULL, task INTEGER NOT NULL UNIQUE REFERENCES journal(id) ON DELETE CASCADE,
    PRIMARY KEY(bot,client_id)
);
PRAGMA user_version = 149;
COMMIT;
