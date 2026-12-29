-- SQLite cannot change a CHECK, so the table is copied once, with every live launch.
-- Runs inside history::migrate's metadata transaction (`structured::allow_claude_stream`).
CREATE TABLE structured_launches_next (
    launch_key TEXT PRIMARY KEY,
    turn_transport TEXT NOT NULL CHECK(turn_transport IN ('codex_rpc','agy_acp','claude_stream')),
    provider_session TEXT,
    endpoint TEXT,
    active_logical TEXT,
    address TEXT,
    created_ms INTEGER
);
INSERT INTO structured_launches_next(rowid,launch_key,turn_transport,provider_session,endpoint,active_logical,address,created_ms)
    SELECT rowid,launch_key,turn_transport,provider_session,endpoint,active_logical,address,created_ms
    FROM structured_launches;
DROP TABLE structured_launches;
ALTER TABLE structured_launches_next RENAME TO structured_launches;
