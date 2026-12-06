DROP TRIGGER IF EXISTS note_fts_insert;
DROP TRIGGER IF EXISTS note_fts_delete;
CREATE VIRTUAL TABLE IF NOT EXISTS note_fts USING fts5(scope,title,body);
DELETE FROM note_fts;
INSERT INTO note_fts(rowid,scope,title,body)
  SELECT proposal,'p'||project,title,body FROM current_project_notes;
CREATE TRIGGER note_fts_insert AFTER INSERT ON note_revisions BEGIN
  DELETE FROM note_fts WHERE rowid IN (SELECT proposal FROM note_revisions
    WHERE project=NEW.project AND note=NEW.note AND revision=NEW.revision-1);
  INSERT INTO note_fts(rowid,scope,title,body) VALUES(NEW.proposal,'p'||NEW.project,NEW.title,NEW.body);
END;
CREATE TRIGGER note_fts_delete AFTER DELETE ON note_revisions BEGIN
  DELETE FROM note_fts WHERE rowid=OLD.proposal;
END;
