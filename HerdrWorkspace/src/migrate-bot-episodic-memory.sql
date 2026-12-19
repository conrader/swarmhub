BEGIN IMMEDIATE;

-- Layer 2: Single shared per-bot episodic memory engine (strictly partitioned by bot_id).
CREATE TABLE IF NOT EXISTS bot_episodes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('turn_pair', 'rotation_summary')),
  source_journal_id INTEGER UNIQUE REFERENCES journal(id) ON DELETE CASCADE,
  source_task_id INTEGER REFERENCES journal(id) ON DELETE SET NULL,
  task_origin TEXT,
  created_ms INTEGER NOT NULL,
  last_accessed_ms INTEGER,
  session_launch_key TEXT,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  embed_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (embed_state IN ('pending', 'embedded', 'skipped_secret', 'failed')),
  archived_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_bot_episodes_bot_time
  ON bot_episodes(bot_id, created_ms DESC) WHERE archived_ms IS NULL;
CREATE INDEX IF NOT EXISTS idx_bot_episodes_pending
  ON bot_episodes(embed_state, created_ms ASC) WHERE embed_state = 'pending';
CREATE INDEX IF NOT EXISTS idx_bot_episodes_bot_hash
  ON bot_episodes(bot_id, body_hash) WHERE archived_ms IS NULL;
CREATE INDEX IF NOT EXISTS idx_bot_episodes_bot_lru
  ON bot_episodes(bot_id, COALESCE(last_accessed_ms, created_ms) ASC, id ASC);

CREATE VIRTUAL TABLE IF NOT EXISTS bot_episodes_fts USING fts5(
  bot_id UNINDEXED,
  title,
  body,
  content='',
  contentless_delete=1,
  tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS bot_episodes_fts_insert AFTER INSERT ON bot_episodes
WHEN NEW.archived_ms IS NULL AND NEW.embed_state != 'skipped_secret'
BEGIN
  INSERT INTO bot_episodes_fts(rowid, bot_id, title, body)
  VALUES (
    NEW.id,
    NEW.bot_id,
    replace(replace(NEW.title, 'ł', 'l'), 'Ł', 'l'),
    replace(replace(NEW.body, 'ł', 'l'), 'Ł', 'l')
  );
END;

CREATE TRIGGER IF NOT EXISTS bot_episodes_fts_delete AFTER DELETE ON bot_episodes
BEGIN
  DELETE FROM bot_episodes_fts WHERE rowid = OLD.id;
END;

CREATE TRIGGER IF NOT EXISTS bot_episodes_fts_archive AFTER UPDATE OF archived_ms, embed_state ON bot_episodes
WHEN (OLD.archived_ms IS NULL AND OLD.embed_state != 'skipped_secret')
  AND (NEW.archived_ms IS NOT NULL OR NEW.embed_state = 'skipped_secret')
BEGIN
  DELETE FROM bot_episodes_fts WHERE rowid = OLD.id;
  DELETE FROM bot_episode_chunks WHERE episode_id = OLD.id;
END;

CREATE TRIGGER IF NOT EXISTS bot_episodes_fts_bot_delete BEFORE DELETE ON bots
BEGIN
  DELETE FROM bot_episodes_fts WHERE rowid IN (
    SELECT id FROM bot_episodes WHERE bot_id = OLD.id
  );
END;

CREATE TRIGGER IF NOT EXISTS bot_episodes_fts_journal_delete BEFORE DELETE ON journal
BEGIN
  DELETE FROM bot_episodes_fts WHERE rowid IN (
    SELECT id FROM bot_episodes WHERE source_journal_id = OLD.id
  );
END;

CREATE TABLE IF NOT EXISTS bot_episode_chunks (
  episode_id INTEGER NOT NULL REFERENCES bot_episodes(id) ON DELETE CASCADE,
  bot_id TEXT NOT NULL,
  chunk_index INTEGER NOT NULL,
  byte_start INTEGER NOT NULL,
  byte_end INTEGER NOT NULL,
  input_hash TEXT NOT NULL,
  model TEXT NOT NULL,
  dim INTEGER NOT NULL,
  vector BLOB NOT NULL,
  PRIMARY KEY (episode_id, chunk_index)
);

CREATE INDEX IF NOT EXISTS idx_bot_episode_chunks_bot
  ON bot_episode_chunks(bot_id, episode_id);

PRAGMA user_version = 172;
COMMIT;
