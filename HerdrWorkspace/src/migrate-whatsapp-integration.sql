BEGIN IMMEDIATE;
-- Native WhatsApp Integration (QR linked-device bridge):
-- Linked accounts, synced chats/messages with FTS5 full-text search, per-bot access grants,
-- and operator-approved immutable outbound drafts.
CREATE TABLE IF NOT EXISTS whatsapp_accounts (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL DEFAULT 'Personal',
    phone_number TEXT,
    jid TEXT,
    status TEXT NOT NULL DEFAULT 'disconnected',
    enabled INTEGER NOT NULL DEFAULT 1,
    ingest_groups INTEGER NOT NULL DEFAULT 1,
    self_chat_drafts INTEGER NOT NULL DEFAULT 1,
    last_connected_ms INTEGER,
    last_error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS whatsapp_chats (
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    jid TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    is_group INTEGER NOT NULL DEFAULT 0,
    muted INTEGER NOT NULL DEFAULT 0,
    last_message_ms INTEGER,
    unread_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, jid)
);

CREATE INDEX IF NOT EXISTS whatsapp_chats_recent
    ON whatsapp_chats(account_id, last_message_ms DESC);

CREATE TABLE IF NOT EXISTS whatsapp_messages (
    id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    chat_jid TEXT NOT NULL,
    sender_jid TEXT NOT NULL DEFAULT '',
    sender_name TEXT NOT NULL DEFAULT '',
    from_me INTEGER NOT NULL DEFAULT 0,
    body TEXT NOT NULL DEFAULT '',
    media_type TEXT,
    timestamp_ms INTEGER NOT NULL,
    raw_json TEXT,
    PRIMARY KEY (account_id, id)
);

CREATE INDEX IF NOT EXISTS whatsapp_messages_chat_time
    ON whatsapp_messages(account_id, chat_jid, timestamp_ms DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS whatsapp_messages_fts USING fts5(
    account_id UNINDEXED,
    chat_jid UNINDEXED,
    sender_name,
    body,
    content='whatsapp_messages',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS whatsapp_messages_fts_ai
AFTER INSERT ON whatsapp_messages BEGIN
    INSERT INTO whatsapp_messages_fts(rowid, account_id, chat_jid, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_jid, NEW.sender_name, NEW.body);
END;

CREATE TRIGGER IF NOT EXISTS whatsapp_messages_fts_ad
AFTER DELETE ON whatsapp_messages BEGIN
    INSERT INTO whatsapp_messages_fts(whatsapp_messages_fts, rowid, account_id, chat_jid, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_jid, OLD.sender_name, OLD.body);
END;

CREATE TRIGGER IF NOT EXISTS whatsapp_messages_fts_au
AFTER UPDATE ON whatsapp_messages BEGIN
    INSERT INTO whatsapp_messages_fts(whatsapp_messages_fts, rowid, account_id, chat_jid, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_jid, OLD.sender_name, OLD.body);
    INSERT INTO whatsapp_messages_fts(rowid, account_id, chat_jid, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_jid, NEW.sender_name, NEW.body);
END;

CREATE TABLE IF NOT EXISTS whatsapp_bot_grants (
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_draft')),
    allow_groups INTEGER NOT NULL DEFAULT 0,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE TABLE IF NOT EXISTS whatsapp_outbound_drafts (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    chat_jid TEXT NOT NULL,
    recipient_name TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','sent','rejected','failed')),
    card_id TEXT,
    provider_msg_id TEXT,
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS whatsapp_outbound_drafts_account_status
    ON whatsapp_outbound_drafts(account_id, status, created_ms DESC);

PRAGMA user_version = 131;
COMMIT;
