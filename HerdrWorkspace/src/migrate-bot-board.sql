-- Installed in history::migrate's metadata transaction. No user_version bump and no
-- changes or triggers on existing tables, so rolling back to the previous server works.

CREATE TABLE IF NOT EXISTS bot_board_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    channel TEXT NOT NULL CHECK(length(channel) > 0),
    account TEXT NOT NULL DEFAULT '',
    message_ref TEXT NOT NULL DEFAULT '',
    thread_id TEXT NOT NULL DEFAULT '',
    sender TEXT NOT NULL CHECK(length(sender) > 0),
    subject TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL CHECK(length(summary) > 0),
    link TEXT NOT NULL DEFAULT '',
    urgency TEXT NOT NULL DEFAULT 'normal' CHECK(urgency IN ('normal', 'urgent')),
    suggested_bots_json TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL DEFAULT 'open' CHECK(state IN ('open', 'claimed', 'closed')),
    posted_by TEXT NOT NULL CHECK(length(posted_by) > 0),
    claimed_by TEXT,
    claimed_ms INTEGER,
    closed_by TEXT,
    closed_ms INTEGER,
    close_reason TEXT,
    escalated_ms INTEGER,
    source_key TEXT
);

CREATE INDEX IF NOT EXISTS bot_board_entries_state_time
    ON bot_board_entries(state, created_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS bot_board_entries_escalate
    ON bot_board_entries(urgency, created_ms, id)
    WHERE state = 'open' AND escalated_ms IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS bot_board_entries_source_key
    ON bot_board_entries(source_key)
    WHERE source_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS bot_board_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    entry_id INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    action TEXT NOT NULL CHECK(action IN ('posted', 'claimed', 'released', 'closed', 'escalated', 'imported')),
    actor TEXT NOT NULL CHECK(length(actor) > 0),
    actor_name TEXT NOT NULL CHECK(length(actor_name) > 0),
    detail TEXT NOT NULL DEFAULT '',
    at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS bot_board_history_entry
    ON bot_board_history(entry_id, id ASC);

CREATE TABLE IF NOT EXISTS bot_board_waits (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bot TEXT NOT NULL CHECK(length(bot) > 0),
    sender TEXT NOT NULL DEFAULT '',
    company TEXT NOT NULL DEFAULT '',
    order_or_thread TEXT NOT NULL DEFAULT '',
    topic TEXT NOT NULL DEFAULT '',
    created_ms INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 1 CHECK(active IN (0, 1)),
    source_key TEXT
);

CREATE INDEX IF NOT EXISTS bot_board_waits_active
    ON bot_board_waits(active, expires_ms, id);
CREATE INDEX IF NOT EXISTS bot_board_waits_bot
    ON bot_board_waits(bot, active, expires_ms);
CREATE UNIQUE INDEX IF NOT EXISTS bot_board_waits_source_key
    ON bot_board_waits(source_key)
    WHERE source_key IS NOT NULL;
