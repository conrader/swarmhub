BEGIN IMMEDIATE;
-- Hybrid Mission & Heartbeat Redesign:
-- 1. wake_mode separates chief-of-staff directed workers ('main_directed') from standalone heartbeats ('self_timer').
-- 2. Structured cycle value + deterministic auto-backoff (12h -> 24h -> 72h) with instant 0-token resets.
-- 3. wake_pending / wake_focus support explicit manual runs and chief-of-staff targeted wakes.
ALTER TABLE bot_missions ADD COLUMN wake_mode TEXT NOT NULL DEFAULT 'main_directed' CHECK (wake_mode IN ('main_directed', 'self_timer'));
ALTER TABLE bot_missions ADD COLUMN last_cycle_value TEXT CHECK (last_cycle_value IN ('productive', 'blocked', 'no_op'));
ALTER TABLE bot_missions ADD COLUMN consecutive_low_value INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_missions ADD COLUMN backoff_until_ms INTEGER;
ALTER TABLE bot_missions ADD COLUMN wake_pending INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_missions ADD COLUMN wake_focus TEXT;
ALTER TABLE bot_missions ADD COLUMN last_cleanup_nudge_ms INTEGER;

-- Migrate the main bot (chief of staff) to the single fleet heartbeat ('self_timer')
-- and activate its mission upon cutover unless paused for daily budget.
UPDATE bot_missions
SET wake_mode = 'self_timer',
    state = CASE WHEN state = 'paused' AND (pause IS NULL OR pause != 'budget') THEN 'active' ELSE state END,
    pause = CASE WHEN state = 'paused' AND (pause IS NULL OR pause != 'budget') THEN NULL ELSE pause END,
    missed = CASE WHEN state = 'paused' AND (pause IS NULL OR pause != 'budget') THEN 0 ELSE missed END
WHERE state IN ('active', 'paused')
  AND bot IN (SELECT id FROM bots WHERE main = 1 AND removed_ms IS NULL);

-- Allow lightweight 'skipped_all_quiet' heartbeat log entries while preserving all existing journal rows.
CREATE TABLE bot_mission_log_new (
  id INTEGER PRIMARY KEY,
  mission INTEGER NOT NULL REFERENCES bot_missions(id) ON DELETE CASCADE,
  cycle INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('did','learned','note','question','missed','signal','changed','skipped_all_quiet')),
  text TEXT NOT NULL,
  at_ms INTEGER NOT NULL
);
INSERT INTO bot_mission_log_new (id, mission, cycle, kind, text, at_ms)
  SELECT id, mission, cycle, kind, text, at_ms FROM bot_mission_log;
DROP TABLE bot_mission_log;
ALTER TABLE bot_mission_log_new RENAME TO bot_mission_log;
CREATE INDEX bot_mission_log_by_mission ON bot_mission_log(mission, id);

PRAGMA user_version = 156;
COMMIT;
