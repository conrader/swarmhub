BEGIN IMMEDIATE;
ALTER TABLE person_pending ADD COLUMN claimed_at_ms INTEGER;
PRAGMA user_version = 144;
COMMIT;
