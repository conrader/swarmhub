BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS vault_bot_grants (
    id TEXT PRIMARY KEY CHECK(length(id)=32),
    bot TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    name TEXT NOT NULL COLLATE NOCASE,
    entry_id TEXT NOT NULL REFERENCES vault_secrets(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    nonce BLOB NOT NULL CHECK(length(nonce)=12),
    proof BLOB NOT NULL,
    UNIQUE(bot,name)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS vault_grants_entry ON vault_bot_grants(entry_id);
PRAGMA user_version = 152;
COMMIT;
