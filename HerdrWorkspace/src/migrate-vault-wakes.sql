BEGIN IMMEDIATE;
-- Delivery priority only. A receipt never authorizes Vault access.
CREATE TABLE IF NOT EXISTS vault_wakes (
    outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE
);
PRAGMA user_version = 154;
COMMIT;
