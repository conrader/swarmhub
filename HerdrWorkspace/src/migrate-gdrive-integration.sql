BEGIN IMMEDIATE;

CREATE TABLE IF NOT EXISTS gdrive_accounts (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    label TEXT NOT NULL DEFAULT '',
    scopes TEXT NOT NULL DEFAULT 'readonly',
    root_folder_id TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    vault_token_key TEXT NOT NULL,
    last_sync_ms INTEGER,
    last_error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS gdrive_bot_grants (
    account_id TEXT NOT NULL REFERENCES gdrive_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL COLLATE NOCASE,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_write')),
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE INDEX IF NOT EXISTS gdrive_bot_grants_by_bot
    ON gdrive_bot_grants(bot_name, account_id);

PRAGMA user_version = 134;
COMMIT;
