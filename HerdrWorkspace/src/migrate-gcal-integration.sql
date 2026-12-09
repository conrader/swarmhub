BEGIN IMMEDIATE;
-- Native Google Calendar integration: connected accounts and per-bot access grants (`gcal_oauth`, `gcal_integration`).
CREATE TABLE IF NOT EXISTS gcal_accounts (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    label TEXT NOT NULL DEFAULT '',
    scopes TEXT NOT NULL DEFAULT 'readonly',
    default_calendar_id TEXT NOT NULL DEFAULT 'primary',
    timezone TEXT NOT NULL DEFAULT 'UTC',
    enabled INTEGER NOT NULL DEFAULT 1,
    vault_token_key TEXT NOT NULL,
    last_sync_ms INTEGER,
    last_error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS gcal_bot_grants (
    account_id TEXT NOT NULL REFERENCES gcal_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL COLLATE NOCASE,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_write')),
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE INDEX IF NOT EXISTS gcal_bot_grants_by_bot
    ON gcal_bot_grants(bot_name, account_id);

PRAGMA user_version = 135;
COMMIT;
