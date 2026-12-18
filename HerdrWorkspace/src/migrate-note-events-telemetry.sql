BEGIN IMMEDIATE;
-- Persist search/context_pack degradation flags (JSON array) and vector latency (ms) on note_events.
ALTER TABLE note_events ADD COLUMN degraded TEXT;
ALTER TABLE note_events ADD COLUMN vector_ms INTEGER;
PRAGMA user_version = 169;
COMMIT;
