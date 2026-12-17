BEGIN IMMEDIATE;
-- Native WeChat Integration (WeCom / Enterprise WeChat API, Official Account API, and Personal WeChat Browser Box bridge):
-- Accounts, synced chats & messages with FTS5 full-text search, per-bot capability grants
-- (with optional chat allowlist), and outbound drafts (signed review cards or direct send audit).
-- Version 163, after 162 (`migrate-line-integration`).
CREATE TABLE IF NOT EXISTS wechat_accounts (
    id TEXT PRIMARY KEY,
    mode TEXT NOT NULL DEFAULT 'wecom' CHECK(mode IN ('wecom', 'official_account', 'browser_bridge')),
    label TEXT NOT NULL DEFAULT 'WeChat',
    corp_id TEXT,
    agent_id INTEGER,
    app_id TEXT,
    account_handle TEXT,
    display_name TEXT,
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

CREATE TABLE IF NOT EXISTS wechat_chats (
    account_id TEXT NOT NULL REFERENCES wechat_accounts(id) ON DELETE CASCADE,
    chat_id TEXT NOT NULL,
    chat_type TEXT NOT NULL DEFAULT 'user',
    title TEXT NOT NULL DEFAULT '',
    is_group INTEGER NOT NULL DEFAULT 0,
    last_message_ms INTEGER,
    unread_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, chat_id)
);

CREATE INDEX IF NOT EXISTS wechat_chats_recent
    ON wechat_chats(account_id, last_message_ms DESC);

CREATE TABLE IF NOT EXISTS wechat_messages (
    id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES wechat_accounts(id) ON DELETE CASCADE,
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

CREATE INDEX IF NOT EXISTS wechat_messages_chat_time
    ON wechat_messages(account_id, chat_id, timestamp_ms DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS wechat_messages_fts USING fts5(
    account_id UNINDEXED,
    chat_id UNINDEXED,
    sender_name,
    body,
    content='wechat_messages',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS wechat_messages_fts_ai
AFTER INSERT ON wechat_messages BEGIN
    INSERT INTO wechat_messages_fts(rowid, account_id, chat_id, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_id, NEW.sender_name, NEW.body);
END;

CREATE TRIGGER IF NOT EXISTS wechat_messages_fts_ad
AFTER DELETE ON wechat_messages BEGIN
    INSERT INTO wechat_messages_fts(wechat_messages_fts, rowid, account_id, chat_id, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_id, OLD.sender_name, OLD.body);
END;

CREATE TRIGGER IF NOT EXISTS wechat_messages_fts_au
AFTER UPDATE ON wechat_messages BEGIN
    INSERT INTO wechat_messages_fts(wechat_messages_fts, rowid, account_id, chat_id, sender_name, body)
    VALUES ('delete', OLD.rowid, OLD.account_id, OLD.chat_id, OLD.sender_name, OLD.body);
    INSERT INTO wechat_messages_fts(rowid, account_id, chat_id, sender_name, body)
    VALUES (NEW.rowid, NEW.account_id, NEW.chat_id, NEW.sender_name, NEW.body);
END;

CREATE TABLE IF NOT EXISTS wechat_bot_grants (
    account_id TEXT NOT NULL REFERENCES wechat_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_only','read_draft','read_send','send_only')),
    allow_groups INTEGER NOT NULL DEFAULT 0,
    chat_allowlist TEXT,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE TABLE IF NOT EXISTS wechat_drafts (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES wechat_accounts(id) ON DELETE CASCADE,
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

CREATE INDEX IF NOT EXISTS wechat_drafts_account_status
    ON wechat_drafts(account_id, status, created_ms DESC);
CREATE INDEX IF NOT EXISTS wechat_drafts_card_id
    ON wechat_drafts(card_id);
CREATE INDEX IF NOT EXISTS wechat_drafts_rate_limit
    ON wechat_drafts(account_id, status, sent_ms DESC);

PRAGMA user_version = 163;
COMMIT;
