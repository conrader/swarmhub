BEGIN IMMEDIATE;
-- Distinguish `--review` helpers from regular `easy` helpers in the `helpers` table and telemetry
-- while preserving the existing `difficulty IN ('easy', 'medium', 'hard')` check constraint.
ALTER TABLE helpers ADD COLUMN is_review INTEGER NOT NULL DEFAULT 0 CHECK (is_review IN (0, 1));
UPDATE helpers
SET is_review = 1
WHERE launch IN (
    SELECT j.id
    FROM journal j
    JOIN bot_state s ON s.key = 'review_helper:' || j.launch_key
);
PRAGMA user_version = 123;
COMMIT;
