BEGIN IMMEDIATE;
-- Allow operator compaction to purge archived note revisions while keeping active revisions
-- immutable/non-deletable unless the project itself is removed. Also index active note titles
-- so structural title probes avoid full-table scans over note_revisions bodies.
DROP TRIGGER IF EXISTS note_revision_no_delete;
CREATE TRIGGER note_revision_no_delete BEFORE DELETE ON note_revisions
WHEN OLD.archived_ms IS NULL AND EXISTS(SELECT 1 FROM projects WHERE id=OLD.project) BEGIN
  SELECT RAISE(ABORT,'Archive the note or remove the project to delete its note revisions');
END;
CREATE INDEX IF NOT EXISTS note_revisions_active_title
  ON note_revisions(project, lower(trim(title)))
  WHERE archived_ms IS NULL;
CREATE INDEX IF NOT EXISTS note_revisions_active_title_raw
  ON note_revisions(project, lower(title))
  WHERE archived_ms IS NULL;
ANALYZE note_revisions;
PRAGMA user_version = 129;
COMMIT;
