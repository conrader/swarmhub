BEGIN IMMEDIATE;
ALTER TABLE email_drafts ADD COLUMN requested_from TEXT;
PRAGMA user_version = 176;
COMMIT;
