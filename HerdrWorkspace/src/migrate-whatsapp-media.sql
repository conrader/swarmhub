BEGIN IMMEDIATE;
-- Files in WhatsApp messages, and files attached to outbound drafts.
-- Version 178, after 177 (`migrate-gmail-drafts`).
-- `descriptor` is JSON with what a later download needs, the file's key among it: it never leaves the server.
CREATE TABLE IF NOT EXISTS whatsapp_message_media (
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL,
    chat_jid TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('image','video','audio','voice','document','sticker')),
    mimetype TEXT,
    file_name TEXT,
    file_size INTEGER,
    is_voice INTEGER NOT NULL DEFAULT 0,
    descriptor TEXT,
    local_path TEXT,
    error TEXT,
    downloaded_ms INTEGER,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, message_id)
);

-- One ADD COLUMN per line: history::migrate leaves out the columns that exist, so a replay changes nothing.
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_path TEXT;
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_name TEXT;
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_mimetype TEXT;
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_kind TEXT;
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_size INTEGER;
ALTER TABLE whatsapp_outbound_drafts ADD COLUMN file_sha256 TEXT;

PRAGMA user_version = 178;
COMMIT;
