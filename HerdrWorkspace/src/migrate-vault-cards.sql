BEGIN IMMEDIATE;
-- What an entry holds. The value is also bound into its encryption, so that changing it here only makes the entry
-- unreadable. Every entry saved before this is a secret.
ALTER TABLE vault_secrets ADD COLUMN kind TEXT NOT NULL DEFAULT 'secret' CHECK (kind IN ('secret','card'));
PRAGMA user_version = 178;
COMMIT;
