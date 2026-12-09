BEGIN IMMEDIATE;
-- Harness-level reply_to correlation and unanswered-question tracking.
-- Separate from journal.answers_task (which is reserved for explicit thread-reply threads).
ALTER TABLE journal ADD COLUMN reply_to_id INTEGER REFERENCES journal(id);
ALTER TABLE journal ADD COLUMN task_origin TEXT;

CREATE INDEX journal_reply_to ON journal(reply_to_id, id) WHERE reply_to_id IS NOT NULL;

CREATE TABLE journal_reply_links (
  reply_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
  task_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
  PRIMARY KEY (reply_id, task_id)
);
CREATE INDEX journal_reply_links_by_task ON journal_reply_links(task_id, reply_id);

CREATE TABLE session_active_task (
  launch_key TEXT PRIMARY KEY,
  task_id INTEGER NOT NULL REFERENCES journal(id) ON DELETE CASCADE,
  is_user INTEGER NOT NULL CHECK (is_user IN (0, 1)),
  dispatched_ms INTEGER NOT NULL
);

PRAGMA user_version = 120;
COMMIT;
