BEGIN IMMEDIATE;
-- Server-side spending limits and attached file references so all goals survive Mac sleep/close.
ALTER TABLE bot_goals ADD COLUMN budget_usd REAL;
ALTER TABLE bot_goals ADD COLUMN per_goal_budget INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_goals ADD COLUMN spent_usd REAL NOT NULL DEFAULT 0.0;
ALTER TABLE bot_goals ADD COLUMN baseline_spend_usd REAL;
ALTER TABLE bot_goals ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]';
PRAGMA user_version=91;
COMMIT;
