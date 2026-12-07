BEGIN IMMEDIATE;
-- Server-side person-priority queue: when the person writes to a busy bot/agent with queue_if_busy,
-- the message is durably stored here alongside its journal task row and delivered immediately when
-- the active turn finishes, preempting every queued bot_outbox item for that bot.
CREATE TABLE IF NOT EXISTS person_pending (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    bot TEXT,
    core_id TEXT NOT NULL,
    address TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    task INTEGER NOT NULL UNIQUE REFERENCES journal(id) ON DELETE CASCADE,
    prompt TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'delivering', 'delivered', 'failed', 'cancelled')),
    created_at_ms INTEGER NOT NULL,
    finished_ms INTEGER
);
CREATE INDEX IF NOT EXISTS person_pending_by_bot ON person_pending(bot, id)
    WHERE state IN ('pending', 'delivering') AND bot IS NOT NULL;
CREATE INDEX IF NOT EXISTS person_pending_waiting ON person_pending(state, id)
    WHERE state = 'pending';
PRAGMA user_version = 119;
COMMIT;
