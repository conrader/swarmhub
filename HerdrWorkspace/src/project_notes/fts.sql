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
  meta,
  content='',
  contentless_delete=1,
  tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER note_fts_insert AFTER INSERT ON note_revisions BEGIN
  DELETE FROM note_fts WHERE rowid IN (
    SELECT proposal FROM note_revisions
    WHERE project = NEW.project AND note = NEW.note AND revision = NEW.revision - 1
      AND archived_ms IS NULL
  );
  INSERT INTO note_fts(rowid, project, title, body, meta)
    SELECT NEW.proposal,
           NEW.project,
           replace(replace(NEW.title, 'ł', 'l'), 'Ł', 'l'),
           replace(replace(NEW.body, 'ł', 'l'), 'Ł', 'l'),
           replace(replace(
             coalesce(json_extract(NEW.provenance, '$.record_id'), '') || ' ' ||
             CASE
               WHEN NEW.body LIKE '---%' AND instr(substr(NEW.body, 4), char(10) || '---') > 0
               THEN substr(NEW.body, 4, instr(substr(NEW.body, 4), char(10) || '---') - 1)
               ELSE ''
             END,
             'ł', 'l'), 'Ł', 'l')
    WHERE NEW.archived_ms IS NULL;
END;
CREATE TRIGGER note_fts_archive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NULL AND NEW.archived_ms IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM note_revisions newer
    WHERE newer.project = OLD.project AND newer.note = OLD.note AND newer.revision > OLD.revision
  )
BEGIN
  DELETE FROM note_fts WHERE rowid = OLD.proposal;
  DELETE FROM note_vectors WHERE proposal = OLD.proposal;
END;
CREATE TRIGGER note_fts_unarchive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NOT NULL AND NEW.archived_ms IS NULL
  AND NOT EXISTS (
    SELECT 1 FROM note_revisions newer
    WHERE newer.project = OLD.project AND newer.note = OLD.note AND newer.revision > OLD.revision
  )
BEGIN
  DELETE FROM note_fts WHERE rowid = NEW.proposal;
  INSERT INTO note_fts(rowid, project, title, body, meta)
    VALUES (
      NEW.proposal,
      NEW.project,
      replace(replace(NEW.title, 'ł', 'l'), 'Ł', 'l'),
      replace(replace(NEW.body, 'ł', 'l'), 'Ł', 'l'),
      replace(replace(
        coalesce(json_extract(NEW.provenance, '$.record_id'), '') || ' ' ||
        CASE
          WHEN NEW.body LIKE '---%' AND instr(substr(NEW.body, 4), char(10) || '---') > 0
          THEN substr(NEW.body, 4, instr(substr(NEW.body, 4), char(10) || '---') - 1)
          ELSE ''
        END,
        'ł', 'l'), 'Ł', 'l')
    );
END;
CREATE TRIGGER note_fts_project_delete BEFORE DELETE ON projects BEGIN
  DELETE FROM note_fts WHERE rowid IN (
    SELECT proposal FROM current_project_notes WHERE project = OLD.id
  );
END;
ANALYZE note_revisions;
