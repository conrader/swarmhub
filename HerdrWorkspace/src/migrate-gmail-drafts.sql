BEGIN IMMEDIATE;

CREATE TABLE IF NOT EXISTS gmail_draft_audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL REFERENCES gmail_accounts(id) ON DELETE CASCADE,
    sender_email TEXT NOT NULL,
    bot_name TEXT NOT NULL,
    bot_id TEXT NOT NULL DEFAULT '',
    recipients TEXT NOT NULL,
    subject TEXT NOT NULL,
    thread_id TEXT,
    provider_draft_id TEXT,
    provider_message_id TEXT,
    status TEXT NOT NULL CHECK(status IN ('pending','created','failed')),
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS gmail_draft_audit_rate_idx
    ON gmail_draft_audit(account_id, lower(bot_name), created_ms);

PRAGMA user_version = 177;
COMMIT;
