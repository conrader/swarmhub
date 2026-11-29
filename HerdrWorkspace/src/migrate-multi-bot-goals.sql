BEGIN IMMEDIATE;
-- Phase 2: Multi-bot parallel sub-task DAG, autonomy plan approval, verification gate, and shared goal scratchpad.
ALTER TABLE bot_goals ADD COLUMN plan_approval TEXT NOT NULL DEFAULT 'not_required'
  CHECK(plan_approval IN ('required','approved','not_required'));
ALTER TABLE bot_goals ADD COLUMN max_subtasks INTEGER NOT NULL DEFAULT 12 CHECK(max_subtasks > 0);

CREATE TABLE bot_goal_subtasks (
  id INTEGER PRIMARY KEY,
  goal_id INTEGER NOT NULL REFERENCES bot_goals(id) ON DELETE CASCADE,
  parent_bot TEXT NOT NULL,
  assignee_bot TEXT NOT NULL,
  objective TEXT NOT NULL,
  expected_output TEXT NOT NULL DEFAULT '',
  depends_on TEXT NOT NULL DEFAULT '[]',
  verification_mode TEXT NOT NULL DEFAULT 'prose'
    CHECK(verification_mode IN ('prose','command_check','artifact','peer_review')),
  mutating INTEGER NOT NULL DEFAULT 0,
  reviewer_bot TEXT,
  state TEXT NOT NULL DEFAULT 'pending'
    CHECK(state IN ('pending','awaiting_approval','dispatched','reported','checked','in_review','changes_requested','verified','blocked','failed','cancelled')),
  revision_round INTEGER NOT NULL DEFAULT 0,
  report_summary TEXT NOT NULL DEFAULT '',
  evidence_json TEXT,
  review_verdict TEXT CHECK(review_verdict IN ('approve','request_changes','escalate_to_human')),
  review_notes TEXT NOT NULL DEFAULT '',
  review_provider TEXT NOT NULL DEFAULT '',
  assignee_provider TEXT NOT NULL DEFAULT '',
  outbox_id INTEGER,
  review_outbox_id INTEGER,
  review_deadline_ms INTEGER,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE INDEX bot_goal_subtasks_by_goal ON bot_goal_subtasks(goal_id, id);
CREATE INDEX bot_goal_subtasks_by_assignee ON bot_goal_subtasks(assignee_bot, state);

CREATE TABLE bot_goal_facts (
  id INTEGER PRIMARY KEY,
  goal_id INTEGER NOT NULL REFERENCES bot_goals(id) ON DELETE CASCADE,
  author_bot TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'finding' CHECK(kind IN ('finding','decision','constraint','artifact')),
  key TEXT NOT NULL DEFAULT '',
  content TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
CREATE INDEX bot_goal_facts_by_goal ON bot_goal_facts(goal_id, id);

PRAGMA user_version=92;
COMMIT;
