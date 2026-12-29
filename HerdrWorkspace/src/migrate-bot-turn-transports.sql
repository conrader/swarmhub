-- SQLite cannot change a CHECK, so the table is copied once, with the transport of every bot.
-- Runs inside history::migrate's metadata transaction (`structured::allow_claude_stream`).
CREATE TABLE bot_turn_transports_next (
    bot TEXT PRIMARY KEY,
    turn_transport TEXT NOT NULL DEFAULT 'core'
        CHECK(turn_transport IN ('core','codex_rpc','agy_acp','claude_stream'))
);
INSERT INTO bot_turn_transports_next(rowid,bot,turn_transport)
    SELECT rowid,bot,turn_transport FROM bot_turn_transports;
DROP TABLE bot_turn_transports;
ALTER TABLE bot_turn_transports_next RENAME TO bot_turn_transports;
