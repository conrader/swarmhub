BEGIN IMMEDIATE;
-- Second Brain telemetry log for reads, searches, context packs, writes, imports, and archives.
-- Bounded by automatic 30-day retention and per-project row cap during compaction and periodic sweeps.
CREATE TABLE IF NOT EXISTS note_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  event_type TEXT NOT NULL,
  actor_name TEXT NOT NULL DEFAULT '',
  note_id INTEGER,
  query_text TEXT,
  confidence TEXT,
  hit_count INTEGER,
  latency_ms INTEGER,
  created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_note_events_project_created
  ON note_events(project, created_ms DESC);
PRAGMA user_version = 132;
COMMIT;
