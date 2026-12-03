BEGIN IMMEDIATE;
-- NULL until this trigger has successfully read a log. The cursor includes the
-- file identity, byte offset and bounded matcher state for an unfinished line.
ALTER TABLE triggers ADD COLUMN log_cursor TEXT;
ALTER TABLE bot_goals ADD COLUMN format_retried INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_missions ADD COLUMN format_retried INTEGER NOT NULL DEFAULT 0;
PRAGMA user_version=99;
COMMIT;
