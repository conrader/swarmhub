-- Message board, phase 2: every inbound message. Installed in history::migrate's metadata transaction after
-- migrate-bot-board.sql. Side tables only, no user_version bump: the previous server still opens the journal.
-- The contents of a private entry live only here; bot_board_entries keeps a placeholder, so any reader that does
-- not know about private entries (an older server, too) shows nothing of them.

CREATE TABLE IF NOT EXISTS bot_board_meta (
    entry INTEGER PRIMARY KEY REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    origin TEXT NOT NULL DEFAULT 'bot' CHECK(origin IN ('bot', 'server')),
    -- Posted while the board delivers ("only"). Nobody is told about an entry that is not live.
    live INTEGER NOT NULL DEFAULT 0 CHECK(live IN (0, 1)),
    private INTEGER NOT NULL DEFAULT 0 CHECK(private IN (0, 1)),
    account TEXT NOT NULL DEFAULT '',
    message_ref TEXT NOT NULL DEFAULT '',
    thread_id TEXT NOT NULL DEFAULT '',
    sender TEXT NOT NULL DEFAULT '',
    subject TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL DEFAULT '',
    link TEXT NOT NULL DEFAULT '',
    result TEXT,
    recipient TEXT NOT NULL DEFAULT '',
    matched_rule TEXT,
    match_ref INTEGER,
    match_state TEXT NOT NULL DEFAULT 'none' CHECK(match_state IN ('none', 'reserved', 'ambiguous', 'no_action')),
    matched_bot TEXT,
    reserved_by TEXT,
    reserved_ms INTEGER,
    outcome TEXT CHECK(outcome IN ('done', 'no_action')),
    reminded_ms INTEGER
);

-- What an entry can be matched by: its conversation, its order numbers and its sender.
CREATE TABLE IF NOT EXISTS bot_board_refs (
    entry INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('thread', 'order', 'sender')),
    value TEXT NOT NULL,
    PRIMARY KEY (entry, kind, value)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS bot_board_refs_value ON bot_board_refs(kind, value, entry);
-- Entries of phase 1 take part in "same thread" from the start.
INSERT OR IGNORE INTO bot_board_refs(entry, kind, value)
    SELECT id, 'thread',
           CASE WHEN lower(channel) IN ('gmail', 'email', 'mail', 'imap') THEN 'mail' ELSE lower(channel) END
           || '|' || lower(thread_id)
    FROM bot_board_entries WHERE thread_id <> '';

-- One row per message of an inbound trigger event: where it went, and who really received it the present way.
CREATE TABLE IF NOT EXISTS bot_board_inbound (
    event INTEGER NOT NULL REFERENCES trigger_events(id) ON DELETE CASCADE,
    item INTEGER NOT NULL DEFAULT 0,
    entry INTEGER REFERENCES bot_board_entries(id) ON DELETE SET NULL,
    disposition TEXT NOT NULL CHECK(disposition IN ('posted', 'duplicate', 'code', 'failed')),
    -- JSON array of bot ids; NULL when it cannot be told apart from the other messages of the same turn.
    receivers_json TEXT,
    received_ms INTEGER,
    resolved_ms INTEGER,
    PRIMARY KEY (event, item)
);
CREATE INDEX IF NOT EXISTS bot_board_inbound_entry ON bot_board_inbound(entry);
CREATE INDEX IF NOT EXISTS bot_board_inbound_open ON bot_board_inbound(event) WHERE resolved_ms IS NULL;

-- Every id a message is known by, per trigger that brought it. The same message can come through two triggers under
-- different ids: `twin` is a digest of a mail's account, sender and subject and finds its other copy.
CREATE TABLE IF NOT EXISTS bot_board_sources (
    source_key TEXT NOT NULL,
    trigger_id INTEGER NOT NULL,
    entry INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    message_ref TEXT NOT NULL DEFAULT '',
    twin TEXT,
    sent_ms INTEGER,
    PRIMARY KEY (source_key, trigger_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS bot_board_sources_entry ON bot_board_sources(entry);
CREATE INDEX IF NOT EXISTS bot_board_sources_ref ON bot_board_sources(message_ref) WHERE message_ref <> '';
CREATE INDEX IF NOT EXISTS bot_board_sources_twin ON bot_board_sources(twin, sent_ms) WHERE twin IS NOT NULL;

CREATE TABLE IF NOT EXISTS bot_board_routes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL DEFAULT '',
    recipient TEXT NOT NULL DEFAULT '',
    sender TEXT NOT NULL DEFAULT '',
    thread_id TEXT NOT NULL DEFAULT '',
    contains TEXT NOT NULL DEFAULT '',
    -- NULL: a message on this route needs no action.
    bot TEXT,
    private INTEGER CHECK(private IN (0, 1)),
    created_by TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    removed_ms INTEGER
);

-- The confirmed routes an entry fitted when it came in, judged by its whole text: the entry keeps only the start.
CREATE TABLE IF NOT EXISTS bot_board_fits (
    entry INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    route INTEGER NOT NULL,
    PRIMARY KEY (entry, route)
) WITHOUT ROWID;

-- The bots that gave an entry back: that entry is not reserved for them again.
CREATE TABLE IF NOT EXISTS bot_board_returns (
    entry INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    bot TEXT NOT NULL,
    PRIMARY KEY (entry, bot)
) WITHOUT ROWID;

-- "Not mine": this bot is no longer matched for this conversation or sender until it claims there again. A confirmed
-- route is only held back when the entry given back fitted that route and the route names no words.
CREATE TABLE IF NOT EXISTS bot_board_corrections (
    kind TEXT NOT NULL CHECK(kind IN ('thread', 'sender')),
    value TEXT NOT NULL,
    bot TEXT NOT NULL,
    entry INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY (kind, value, bot)
) WITHOUT ROWID;

-- History actions the phase 1 table does not know.
CREATE TABLE IF NOT EXISTS bot_board_marks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    entry_id INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    action TEXT NOT NULL,
    actor TEXT NOT NULL,
    actor_name TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '',
    at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_board_marks_entry ON bot_board_marks(entry_id, id);

-- The outbox row that told a bot about an entry. Each bot is told once per entry and reason.
CREATE TABLE IF NOT EXISTS bot_board_notices (
    entry INTEGER NOT NULL REFERENCES bot_board_entries(id) ON DELETE CASCADE,
    bot TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('reserved', 'suggested', 'reminder')),
    outbox INTEGER NOT NULL,
    PRIMARY KEY (entry, bot, kind)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS bot_board_notices_outbox ON bot_board_notices(outbox);
