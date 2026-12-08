BEGIN IMMEDIATE;
-- Phase 1 Second Brain upgrade: soft-archive (`archived_ms`), updated immutability guard,
-- active-note view filtering, and query-planner statistics for `note_revisions`.
ALTER TABLE note_revisions ADD COLUMN archived_ms INTEGER;
DROP TRIGGER IF EXISTS note_revision_immutable;
CREATE TRIGGER note_revision_immutable
BEFORE UPDATE OF proposal,project,note,revision,title,body,source,provenance,author,author_name,proposed_ms,approved_by,approved_ms
ON note_revisions BEGIN
  SELECT RAISE(ABORT,'Note revisions are immutable');
END;
DROP VIEW IF EXISTS current_project_notes;
CREATE VIEW current_project_notes AS
  SELECT r.* FROM note_revisions r
  WHERE r.archived_ms IS NULL
    AND NOT EXISTS (
      SELECT 1 FROM note_revisions newer
      WHERE newer.project = r.project
        AND newer.note = r.note
        AND newer.revision > r.revision
    );
CREATE INDEX IF NOT EXISTS note_revisions_active
  ON note_revisions(project, note, revision)
  WHERE archived_ms IS NULL;
ANALYZE note_revisions;
PRAGMA user_version = 122;
COMMIT;
