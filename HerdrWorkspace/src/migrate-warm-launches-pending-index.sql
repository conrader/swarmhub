BEGIN IMMEDIATE;
CREATE INDEX IF NOT EXISTS warm_launches_pending ON warm_launches(launch) WHERE first_task_ms IS NULL;
PRAGMA user_version = 167;
COMMIT;
