DROP TRIGGER IF EXISTS note_fts_insert;
DROP TRIGGER IF EXISTS note_fts_delete;
DROP TRIGGER IF EXISTS note_fts_archive;
DROP TRIGGER IF EXISTS note_fts_unarchive;
DROP TRIGGER IF EXISTS note_fts_project_delete;
DROP TABLE IF EXISTS note_fts;
CREATE VIRTUAL TABLE note_fts USING fts5(
  project UNINDEXED,
  title,
  body,
  content='note_revisions',
  content_rowid='proposal',
  tokenize='unicode61 remove_diacritics 2'
);
INSERT INTO note_fts(rowid, project, title, body)
  SELECT proposal, project, title, body FROM current_project_notes;
CREATE TRIGGER note_fts_insert AFTER INSERT ON note_revisions BEGIN
  INSERT INTO note_fts(note_fts, rowid, project, title, body)
    SELECT 'delete', proposal, project, title, body
    FROM note_revisions
    WHERE project = NEW.project AND note = NEW.note AND revision = NEW.revision - 1
      AND archived_ms IS NULL;
  INSERT INTO note_fts(rowid, project, title, body)
    SELECT NEW.proposal, NEW.project, NEW.title, NEW.body
    WHERE NEW.archived_ms IS NULL;
END;
CREATE TRIGGER note_fts_archive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NULL AND NEW.archived_ms IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM note_revisions newer
    WHERE newer.project = OLD.project AND newer.note = OLD.note AND newer.revision > OLD.revision
  )
BEGIN
  INSERT INTO note_fts(note_fts, rowid, project, title, body)
    VALUES ('delete', OLD.proposal, OLD.project, OLD.title, OLD.body);
  DELETE FROM note_vectors WHERE proposal = OLD.proposal;
END;
CREATE TRIGGER note_fts_unarchive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NOT NULL AND NEW.archived_ms IS NULL
  AND NOT EXISTS (
    SELECT 1 FROM note_revisions newer
    WHERE newer.project = NEW.project AND newer.note = NEW.note AND newer.revision > NEW.revision
  )
BEGIN
  INSERT INTO note_fts(rowid, project, title, body)
    VALUES (NEW.proposal, NEW.project, NEW.title, NEW.body);
END;
CREATE TRIGGER note_fts_project_delete BEFORE DELETE ON projects BEGIN
  INSERT INTO note_fts(note_fts, rowid, project, title, body)
    SELECT 'delete', proposal, project, title, body
    FROM current_project_notes
    WHERE project = OLD.id;
END;
ANALYZE note_revisions;
