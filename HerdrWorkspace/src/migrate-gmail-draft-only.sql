BEGIN IMMEDIATE;

CREATE TABLE gmail_bot_grants_new (
    account_id TEXT NOT NULL REFERENCES gmail_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    access TEXT NOT NULL CHECK(access IN ('none','read','draft_only','send_only','read_draft','read_send')),
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

INSERT INTO gmail_bot_grants_new (account_id, bot_name, access, updated_ms)
SELECT account_id, bot_name, access, updated_ms FROM gmail_bot_grants;

DROP TABLE gmail_bot_grants;
ALTER TABLE gmail_bot_grants_new RENAME TO gmail_bot_grants;

CREATE INDEX IF NOT EXISTS gmail_bot_grants_by_bot
    ON gmail_bot_grants(bot_name, account_id);

CREATE TABLE IF NOT EXISTS gmail_direct_sends (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL REFERENCES gmail_accounts(id) ON DELETE CASCADE,
    sender_email TEXT NOT NULL,
    bot_name TEXT NOT NULL,
    bot_id TEXT NOT NULL DEFAULT '',
    recipients TEXT NOT NULL,
    subject TEXT NOT NULL,
    dedup_key TEXT NOT NULL,
    provider_message_id TEXT,
    status TEXT NOT NULL CHECK(status IN ('pending','sent','failed')),
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS gmail_direct_sends_rate_idx
    ON gmail_direct_sends(account_id, lower(bot_name), created_ms);

CREATE UNIQUE INDEX IF NOT EXISTS gmail_direct_sends_dedup_idx
    ON gmail_direct_sends(account_id, lower(bot_name), dedup_key)
    WHERE dedup_key IS NOT NULL AND dedup_key != '';

PRAGMA user_version = 159;
COMMIT;
