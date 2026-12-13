BEGIN IMMEDIATE;
-- Last journal ID visible when a deferred reply was queued. Live replies use their own ID.
ALTER TABLE journal ADD COLUMN reply_after_id INTEGER;
PRAGMA user_version = 152;
COMMIT;
