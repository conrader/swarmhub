BEGIN IMMEDIATE;
-- Phase 2 Second Brain upgrade (2A + 2B + 2D + #3621):
-- 1) Content-addressed chunk vectors with exact byte offsets (`note_chunk_vectors`)
-- 2) Bidirectional [[wikilink]] graph (`note_links`)
-- 3) Per-project auto-approve policy for trusted bots (`projects.auto_approve_trusted_bots`)
-- 4) Indexed slug lookup on `provenance.record_id`

ALTER TABLE projects ADD COLUMN auto_approve_trusted_bots INTEGER NOT NULL DEFAULT 0 CHECK (auto_approve_trusted_bots IN (0, 1));

CREATE TABLE IF NOT EXISTS note_chunk_vectors (
  proposal INTEGER NOT NULL REFERENCES note_revisions(proposal) ON DELETE CASCADE,
  chunk_index INTEGER NOT NULL,
  heading TEXT NOT NULL DEFAULT '',
  text TEXT NOT NULL,
  byte_start INTEGER NOT NULL,
  byte_end INTEGER NOT NULL,
  input_hash TEXT NOT NULL,
  model TEXT NOT NULL,
  dim INTEGER NOT NULL,
  vector BLOB NOT NULL,
  PRIMARY KEY (proposal, chunk_index)
);
CREATE INDEX IF NOT EXISTS note_chunk_vectors_model ON note_chunk_vectors(model, proposal);
CREATE INDEX IF NOT EXISTS note_chunk_vectors_hash ON note_chunk_vectors(input_hash);

CREATE TABLE IF NOT EXISTS note_links (
  project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  from_proposal INTEGER NOT NULL REFERENCES note_revisions(proposal) ON DELETE CASCADE,
  from_note INTEGER NOT NULL,
  to_slug TEXT NOT NULL,
  to_note INTEGER,
  PRIMARY KEY (from_proposal, to_slug)
);
CREATE INDEX IF NOT EXISTS note_links_by_from ON note_links(project, from_note);
CREATE INDEX IF NOT EXISTS note_links_by_to ON note_links(project, to_note) WHERE to_note IS NOT NULL;
CREATE INDEX IF NOT EXISTS note_links_by_slug ON note_links(project, to_slug);

CREATE TRIGGER IF NOT EXISTS note_phase2_archive AFTER UPDATE OF archived_ms ON note_revisions
WHEN OLD.archived_ms IS NULL AND NEW.archived_ms IS NOT NULL
BEGIN
  DELETE FROM note_chunk_vectors WHERE proposal = OLD.proposal;
  DELETE FROM note_links WHERE from_proposal = OLD.proposal;
  UPDATE note_links SET to_note = NULL WHERE project = OLD.project AND to_note = OLD.note;
END;

CREATE INDEX IF NOT EXISTS note_revisions_source_id
  ON note_revisions(project, lower(json_extract(provenance, '$.record_id')))
  WHERE archived_ms IS NULL AND provenance IS NOT NULL;

ANALYZE note_revisions;
PRAGMA user_version = 123;
COMMIT;
