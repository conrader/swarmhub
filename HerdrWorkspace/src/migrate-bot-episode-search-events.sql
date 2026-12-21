BEGIN IMMEDIATE;
-- Only structured search facts. launch_id references the journal row, never the launch credential.
CREATE TABLE IF NOT EXISTS bot_episode_search_events (
  id INTEGER PRIMARY KEY,
  ts_ms INTEGER NOT NULL,
  bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  role TEXT NOT NULL CHECK (role IN ('main','helper')),
  transport TEXT NOT NULL CHECK (transport IN ('mcp','cli')),
  launch_id INTEGER REFERENCES journal(id) ON DELETE SET NULL,
  turn INTEGER,
  ms_since_rotation INTEGER,
  total_latency_ms INTEGER NOT NULL,
  embed_latency_ms INTEGER NOT NULL,
  warm INTEGER NOT NULL,
  hit_count INTEGER NOT NULL,
  hit_episode_ids TEXT NOT NULL,
  response_chars INTEGER NOT NULL CHECK (response_chars BETWEEN 0 AND 4000),
  degraded INTEGER NOT NULL,
  fallback_reason TEXT
);
CREATE INDEX IF NOT EXISTS idx_episode_search_events_time
  ON bot_episode_search_events(ts_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_episode_search_events_launch
  ON bot_episode_search_events(launch_id);
PRAGMA user_version = 175;
COMMIT;
