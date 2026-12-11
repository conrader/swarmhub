BEGIN IMMEDIATE;

DROP TRIGGER IF EXISTS note_phase2_archive;
CREATE TRIGGER note_phase2_archive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NULL AND NEW.archived_ms IS NOT NULL
BEGIN
  DELETE FROM note_links WHERE from_proposal = OLD.proposal;
  DELETE FROM note_vectors WHERE proposal = OLD.proposal;

  -- A superseded revision's chunks can supply cached vectors until the new
  -- head is embedded. When the head itself is archived, clear the whole cache.
  DELETE FROM note_chunk_vectors
    WHERE proposal IN (SELECT proposal FROM note_revisions WHERE project = OLD.project AND note = OLD.note)
      AND OLD.revision = (SELECT max(revision) FROM note_revisions WHERE project = OLD.project AND note = OLD.note);
  UPDATE note_links SET to_note = NULL
    WHERE project = OLD.project AND to_note = OLD.note
      AND OLD.revision = (SELECT max(revision) FROM note_revisions WHERE project = OLD.project AND note = OLD.note);
END;

-- Use the immediate successor's approval time so history remains deterministic.
UPDATE note_revisions AS old
SET archived_ms = (
  SELECT newer.approved_ms FROM note_revisions AS newer
  WHERE newer.project = old.project AND newer.note = old.note AND newer.revision > old.revision
  ORDER BY newer.revision LIMIT 1
)
WHERE old.archived_ms IS NULL AND EXISTS (
  SELECT 1 FROM note_revisions AS newer
  WHERE newer.project = old.project AND newer.note = old.note AND newer.revision > old.revision
);

PRAGMA user_version = 143;
COMMIT;
