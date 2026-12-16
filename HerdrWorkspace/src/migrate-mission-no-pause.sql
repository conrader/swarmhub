BEGIN IMMEDIATE;
-- Remove mission pausing (#46185): a mission stays active as long as its direction is set,
-- unless cleared/stopped. Convert paused missions with a non-empty objective back to active
-- and stop any paused missions with an empty/whitespace objective.
UPDATE bot_missions
SET state = 'active',
    pause = NULL,
    missed = 0
WHERE state = 'paused'
  AND length(trim(objective, char(9, 10, 13, 32))) > 0;

UPDATE bot_missions
SET state = 'stopped',
    pause = NULL,
    attempt = NULL,
    late_attempt = NULL,
    outbox = NULL,
    wake_pending = 0,
    wake_focus = NULL
WHERE state = 'paused'
  AND length(trim(objective, char(9, 10, 13, 32))) = 0;

UPDATE bot_missions
SET pause = NULL
WHERE state != 'paused'
  AND pause IS NOT NULL;

PRAGMA user_version = 158;
COMMIT;
