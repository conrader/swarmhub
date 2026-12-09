BEGIN IMMEDIATE;
-- Trim duplicated chunk text from `note_chunk_vectors` (chunks are sliced from `note_revisions.body` via `byte_start..byte_end`).
PRAGMA user_version = 126;
COMMIT;
