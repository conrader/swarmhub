BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS bot_effective_policy (
    bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,
    policy_json TEXT NOT NULL
);
ALTER TABLE journal ADD COLUMN work_outcome TEXT;
ALTER TABLE journal ADD COLUMN work_outcome_bot TEXT;
ALTER TABLE bot_messages ADD COLUMN work_outcome TEXT;
ALTER TABLE bot_work ADD COLUMN work_outcome TEXT;
ALTER TABLE bot_work ADD COLUMN work_outcome_at_ms INTEGER;
CREATE INDEX IF NOT EXISTS bot_work_outcome_at ON bot_work(work_outcome_at_ms) WHERE work_outcome IS NOT NULL;
CREATE INDEX IF NOT EXISTS journal_work_outcome ON journal(at_ms) WHERE work_outcome IS NOT NULL;
PRAGMA user_version = 139;
COMMIT;
