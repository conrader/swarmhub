-- Rebuild note_fts for Polish ł->l index folding and frontmatter/source_id metadata column.
-- `project_notes::prepare_search` immediately recreates and populates `note_fts` after migration.
BEGIN IMMEDIATE;
DROP TRIGGER IF EXISTS note_fts_insert;
DROP TRIGGER IF EXISTS note_fts_delete;
DROP TRIGGER IF EXISTS note_fts_archive;
DROP TRIGGER IF EXISTS note_fts_unarchive;
DROP TRIGGER IF EXISTS note_fts_project_delete;
DROP TABLE IF EXISTS note_fts;
PRAGMA user_version = 170;
COMMIT;
