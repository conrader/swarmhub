BEGIN IMMEDIATE;
-- A mission: a standing direction the workspace keeps a bot working on in cycles, with no end and no step limit.
CREATE TABLE bot_missions (
  id INTEGER PRIMARY KEY,
  bot TEXT NOT NULL,
  objective TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','paused','stopped')),
  pause TEXT CHECK (pause IN ('person','budget','silent')),
  interval_seconds INTEGER NOT NULL CHECK (interval_seconds > 0),
  daily_budget_usd REAL,
  cycle INTEGER NOT NULL DEFAULT 0,
  next_ms INTEGER NOT NULL,
  attempt TEXT,
  late_attempt TEXT,
  outbox INTEGER,
  tries INTEGER NOT NULL DEFAULT 0,
  reporting INTEGER NOT NULL DEFAULT 0,
  stalls INTEGER NOT NULL DEFAULT 0,
  missed INTEGER NOT NULL DEFAULT 0,
  detail TEXT NOT NULL DEFAULT '',
  next_step TEXT NOT NULL DEFAULT '',
  spend_day TEXT,
  spent_today_usd REAL NOT NULL DEFAULT 0.0,
  last_spend_usd REAL,
  report_due_ms INTEGER NOT NULL,
  changed_ms INTEGER,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX bot_missions_live ON bot_missions(bot) WHERE state IN ('active','paused');
CREATE INDEX bot_missions_by_bot ON bot_missions(bot, id);
-- The mission's memory: what each cycle did, what was learned or decided, questions, missed cycles, signals.
CREATE TABLE bot_mission_log (
  id INTEGER PRIMARY KEY,
  mission INTEGER NOT NULL REFERENCES bot_missions(id) ON DELETE CASCADE,
  cycle INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('did','learned','note','question','missed','signal','changed')),
  text TEXT NOT NULL,
  at_ms INTEGER NOT NULL
);
CREATE INDEX bot_mission_log_by_mission ON bot_mission_log(mission, id);
CREATE TABLE bot_mission_metrics (
  id INTEGER PRIMARY KEY,
  mission INTEGER NOT NULL REFERENCES bot_missions(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  unit TEXT NOT NULL DEFAULT '',
  value REAL NOT NULL,
  cycle INTEGER NOT NULL,
  at_ms INTEGER NOT NULL
);
CREATE INDEX bot_mission_metrics_by_mission ON bot_mission_metrics(mission, id);
ALTER TABLE bot_outbox ADD COLUMN mission INTEGER;
PRAGMA user_version=94;
COMMIT;
