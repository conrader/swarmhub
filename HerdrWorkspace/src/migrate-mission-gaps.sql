BEGIN IMMEDIATE;
-- Jarvis Mission-Nudging Gaps Closure (2026-12-17):
-- 1. Wake snapshot columns on bot_missions for server-side objective value guard on mission_report.
-- 2. Extend bot_mission_log kind CHECK constraint with 'skipped_quiet_hours' and 'rate'.
ALTER TABLE bot_missions ADD COLUMN wake_at_ms INTEGER;
ALTER TABLE bot_missions ADD COLUMN wake_open_todos INTEGER;
ALTER TABLE bot_missions ADD COLUMN wake_stale_todos INTEGER;

CREATE TABLE bot_mission_log_new (
  id INTEGER PRIMARY KEY,
  mission INTEGER NOT NULL REFERENCES bot_missions(id) ON DELETE CASCADE,
  cycle INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN (
    'did',
    'learned',
    'note',
    'question',
    'missed',
    'signal',
    'changed',
    'skipped_all_quiet',
    'skipped_quiet_hours',
    'rate'
  )),
  text TEXT NOT NULL,
  at_ms INTEGER NOT NULL
);
INSERT INTO bot_mission_log_new (id, mission, cycle, kind, text, at_ms)
  SELECT id, mission, cycle, kind, text, at_ms FROM bot_mission_log;
DROP TABLE bot_mission_log;
ALTER TABLE bot_mission_log_new RENAME TO bot_mission_log;
CREATE INDEX bot_mission_log_by_mission ON bot_mission_log(mission, id);

PRAGMA user_version = 163;
COMMIT;
