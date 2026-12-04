BEGIN IMMEDIATE;
-- Migration 113, after 111 (card defaults) and 112 (comms trigger batches). Everything here is idempotent.
-- How long each helper and each job ran, and how many tools a helper called (`session_metrics.rs`).
-- `ref` is the helper's launch row id, or a job's id and attempt as ID#ATTEMPT.
CREATE TABLE IF NOT EXISTS session_metrics (
  kind TEXT NOT NULL CHECK (kind IN ('helper','job')),
  ref TEXT NOT NULL,
  bot TEXT,
  name TEXT NOT NULL,
  started_ms INTEGER NOT NULL,
  ended_ms INTEGER,
  tool_calls INTEGER,
  PRIMARY KEY (kind, ref)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS session_metrics_by_start ON session_metrics(started_ms);
CREATE INDEX IF NOT EXISTS session_metrics_open ON session_metrics(kind) WHERE ended_ms IS NULL;
-- A helper starts with its launch; the bot is its parent agent's bot.
CREATE TRIGGER IF NOT EXISTS session_metrics_helper AFTER INSERT ON helpers
BEGIN
  INSERT OR IGNORE INTO session_metrics(kind,ref,bot,name,started_ms)
  SELECT 'helper', CAST(NEW.launch AS TEXT),
         (SELECT b.id FROM journal p JOIN bots b ON b.agent_name=p.agent WHERE p.launch_key=NEW.parent_key
          ORDER BY b.removed_ms IS NOT NULL LIMIT 1),
         NEW.name, j.at_ms
  FROM journal j WHERE j.id=NEW.launch;
END;
-- A job runs from its submission to its recorded completion.
CREATE TRIGGER IF NOT EXISTS session_metrics_job AFTER INSERT ON job_completions
BEGIN
  INSERT OR IGNORE INTO session_metrics(kind,ref,bot,name,started_ms,ended_ms)
  SELECT 'job', NEW.job_id||'#'||NEW.attempt, NEW.owner_bot_id, NEW.job_id, j.created_ms, NEW.created_ms
  FROM jobs j WHERE j.id=NEW.job_id;
END;
PRAGMA user_version = 113;
COMMIT;
