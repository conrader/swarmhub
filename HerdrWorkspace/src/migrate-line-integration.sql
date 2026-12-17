BEGIN IMMEDIATE;
-- Native LINE Integration (Official LINE Messaging API + Personal LINE Browser Box bridge):
-- Accounts, synced chats & messages with FTS5 full-text search, per-bot capability grants
-- (with optional chat allowlist), and outbound drafts (signed review cards or direct send audit).
-- Version 162, after 161 (`migrate-telegram-integration`).
CREATE TABLE IF NOT EXISTS line_accounts (
    id TEXT PRIMARY KEY,
    mode TEXT NOT NULL DEFAULT 'messaging_api' CHECK(mode IN ('messaging_api', 'browser_bridge')),
    label TEXT NOT NULL DEFAULT 'LINE',
    bot_user_id TEXT,
    basic_id TEXT,
    display_name TEXT,
    channel_id TEXT,
    webhook_url TEXT,
    vault_token_key TEXT,
    bridge_config_json TEXT,
    status TEXT NOT NULL DEFAULT 'disconnected',
    enabled INTEGER NOT NULL DEFAULT 1,
    ingest_groups INTEGER NOT NULL DEFAULT 1,
    last_connected_ms INTEGER,
    last_sync_ms INTEGER,
    last_webhook_ms INTEGER,
    last_error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS line_chats (
    account_id TEXT NOT NULL REFERENCES line_accounts(id) ON DELETE CASCADE,
    chat_id TEXT NOT NULL,
    chat_type TEXT NOT NULL DEFAULT 'user',
    title TEXT NOT NULL DEFAULT '',
    is_group INTEGER NOT NULL DEFAULT 0,
    last_reply_token TEXT,
    last_reply_token_ms INTEGER,
    last_message_ms INTEGER,
    unread_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, chat_id)
);

CREATE INDEX IF NOT EXISTS line_chats_recent
    ON line_chats(account_id, last_message_ms DESC);

CREATE TABLE IF NOT EXISTS line_messages (
    id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES line_accounts(id) ON DELETE CASCADE,
    chat_id TEXT NOT NULL,
    sender_id TEXT NOT NULL DEFAULT '',
    sender_name TEXT NOT NULL DEFAULT '',
    from_me INTEGER NOT NULL DEFAULT 0,
    body TEXT NOT NULL DEFAULT '',
    media_type TEXT,
    reply_to_message_id TEXT,
    timestamp_ms INTEGER NOT NULL,
    raw_json TEXT,
    PRIMARY KEY (account_id, chat_id, id)
);

CREATE INDEX IF NOT EXISTS line_messages_chat_time
    ON line_messages(account_id, chat_id, timestamp_ms DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS line_messages_fts USING fts5(
    account_id UNINDEXED,
    chat_id UNINDEXED,
    sender_name,
    body,
    content='line_messages',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS line_messages_fts_ai
AFTER INSERT ON line_messages BEGIN
    INSERT INTO line_messages_fts(rowid, account_id, chat_id, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_id, NEW.sender_name, NEW.body);
END;

CREATE TRIGGER IF NOT EXISTS line_messages_fts_ad
AFTER DELETE ON line_messages BEGIN
    INSERT INTO line_messages_fts(line_messages_fts, rowid, account_id, chat_id, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_id, OLD.sender_name, OLD.body);
END;

CREATE TRIGGER IF NOT EXISTS line_messages_fts_au
AFTER UPDATE ON line_messages BEGIN
    INSERT INTO line_messages_fts(line_messages_fts, rowid, account_id, chat_id, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_id, OLD.sender_name, OLD.body);
    INSERT INTO line_messages_fts(rowid, account_id, chat_id, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_id, NEW.sender_name, NEW.body);
END;

CREATE TABLE IF NOT EXISTS line_bot_grants (
    account_id TEXT NOT NULL REFERENCES line_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_only','read_draft','read_send','send_only')),
    allow_groups INTEGER NOT NULL DEFAULT 0,
    chat_allowlist TEXT,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE TABLE IF NOT EXISTS line_drafts (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES line_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    recipient_name TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    reply_to TEXT,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','sent','rejected','cancelled','failed')),
    card_id TEXT,
    provider_msg_id TEXT,
    decided_by TEXT,
    sent_ms INTEGER,
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS line_drafts_account_status
    ON line_drafts(account_id, status, created_ms DESC);
CREATE INDEX IF NOT EXISTS line_drafts_card_id
    ON line_drafts(card_id);
CREATE INDEX IF NOT EXISTS line_drafts_rate_limit
    ON line_drafts(account_id, status, sent_ms DESC);

PRAGMA user_version = 162;
COMMIT;
