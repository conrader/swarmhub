CREATE TABLE IF NOT EXISTS agent_fifo_config (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    active_cap INTEGER NOT NULL CHECK (active_cap >= 0)
);

INSERT OR IGNORE INTO agent_fifo_config VALUES (1, 0);

CREATE TABLE IF NOT EXISTS agent_fifo (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    submission_key TEXT NOT NULL UNIQUE,
    agent_id TEXT NOT NULL,
    prompt_digest BLOB NOT NULL CHECK (typeof(prompt_digest) = 'blob' AND length(prompt_digest) = 32),
    state TEXT NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'dispatching', 'running', 'cancelled', 'completed', 'failed')),
    core_id TEXT,
    address TEXT,
    created_ms INTEGER,
    launch_key TEXT,
    idle_turn INTEGER,
    CHECK (
        (state IN ('queued', 'cancelled') AND core_id IS NULL AND address IS NULL
            AND created_ms IS NULL AND launch_key IS NULL AND idle_turn IS NULL)
        OR
        (state IN ('dispatching', 'running', 'completed', 'failed') AND core_id IS NOT NULL
            AND address IS NOT NULL AND created_ms IS NOT NULL AND launch_key IS NOT NULL
            AND idle_turn IS NOT NULL)
    )
);

CREATE INDEX IF NOT EXISTS agent_fifo_pending ON agent_fifo(agent_id, id) WHERE state = 'queued';
CREATE UNIQUE INDEX IF NOT EXISTS agent_fifo_agent_lease ON agent_fifo(agent_id)
    WHERE state IN ('dispatching', 'running');
CREATE UNIQUE INDEX IF NOT EXISTS agent_fifo_terminal_lease ON agent_fifo(core_id, address)
    WHERE state IN ('dispatching', 'running');
