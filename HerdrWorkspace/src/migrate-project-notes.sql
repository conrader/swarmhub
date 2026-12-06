BEGIN IMMEDIATE;
-- Proposals are private until the operator copies their immutable payload into a project revision.
CREATE TABLE IF NOT EXISTS note_proposals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  note INTEGER, base INTEGER,
  author TEXT NOT NULL, author_name TEXT NOT NULL, launch INTEGER NOT NULL,
  request_key TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, source TEXT NOT NULL, provenance TEXT CHECK(provenance IS NULL OR json_valid(provenance)),
  proposed_ms INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'pending'
    CHECK(state IN ('pending','approved','declined')),
  CHECK((note IS NULL AND base IS NULL) OR (note IS NOT NULL AND base IS NOT NULL AND base > 0)),
  UNIQUE(project,author,request_key)
);
CREATE TRIGGER IF NOT EXISTS note_proposal_payload_immutable BEFORE UPDATE OF project,note,base,author,author_name,launch,request_key,title,body,source,provenance,proposed_ms ON note_proposals BEGIN
  SELECT RAISE(ABORT,'Proposal content is immutable');
END;
CREATE INDEX IF NOT EXISTS note_review_queue ON note_proposals(project,state,id);
CREATE TABLE IF NOT EXISTS note_revisions (
  proposal INTEGER PRIMARY KEY REFERENCES note_proposals(id) ON DELETE CASCADE,
  project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  note INTEGER NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
  title TEXT NOT NULL, body TEXT NOT NULL, source TEXT NOT NULL, provenance TEXT CHECK(provenance IS NULL OR json_valid(provenance)),
  author TEXT NOT NULL, author_name TEXT NOT NULL, proposed_ms INTEGER NOT NULL,
  approved_by TEXT NOT NULL, approved_ms INTEGER NOT NULL,
  UNIQUE(project,note,revision)
);
CREATE TRIGGER IF NOT EXISTS note_revision_immutable BEFORE UPDATE ON note_revisions BEGIN
  SELECT RAISE(ABORT,'Note revisions are immutable');
END;
-- Deleting a project still cascades through its private and published records.
CREATE TRIGGER IF NOT EXISTS note_revision_no_delete BEFORE DELETE ON note_revisions
WHEN EXISTS(SELECT 1 FROM projects WHERE id=OLD.project) BEGIN
  SELECT RAISE(ABORT,'Remove the project to delete its note revisions');
END;
CREATE INDEX IF NOT EXISTS note_project_recent ON note_revisions(project,approved_ms DESC,proposal DESC);
CREATE VIEW IF NOT EXISTS current_project_notes AS
  SELECT r.* FROM note_revisions r WHERE NOT EXISTS (
    SELECT 1 FROM note_revisions newer WHERE newer.project=r.project
    AND newer.note=r.note AND newer.revision>r.revision
  );
CREATE TABLE IF NOT EXISTS note_vectors (
  proposal INTEGER PRIMARY KEY REFERENCES note_revisions(proposal) ON DELETE CASCADE,
  model TEXT NOT NULL, vector BLOB NOT NULL
);
CREATE TRIGGER IF NOT EXISTS note_vector_superseded AFTER INSERT ON note_revisions WHEN NEW.revision>1 BEGIN
  DELETE FROM note_vectors WHERE proposal=(SELECT proposal FROM note_revisions
    WHERE project=NEW.project AND note=NEW.note AND revision=NEW.revision-1);
END;
PRAGMA user_version = 117;
COMMIT;
