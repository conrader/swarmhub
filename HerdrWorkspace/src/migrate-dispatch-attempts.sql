-- Installed in history::migrate's metadata transaction. No layout bump or
-- triggers on legacy tables. A rollback can keep writing the old journal.
CREATE TABLE IF NOT EXISTS session_launches (
    workspace_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    backend TEXT NOT NULL,
    launch_key TEXT NOT NULL CHECK (launch_key <> ''),
    address TEXT NOT NULL,
    provider_session TEXT,
    PRIMARY KEY (workspace_id, session_id, created_ms),
    UNIQUE (workspace_id, launch_key)
);

-- Stable logical membership across attempts. No cascading deletion of evidence
-- on journal/outbox cleanup. Position zero is the carrier (or a direct task).
CREATE TABLE IF NOT EXISTS dispatch_sections (
    logical_delivery TEXT NOT NULL,
    position INTEGER NOT NULL CHECK(position >= 0),
    task INTEGER NOT NULL,
    outbox INTEGER UNIQUE,
    PRIMARY KEY(logical_delivery, position)
) WITHOUT ROWID;
CREATE UNIQUE INDEX IF NOT EXISTS dispatch_direct_task ON dispatch_sections(task) WHERE outbox IS NULL;

CREATE TABLE IF NOT EXISTS dispatch_attempts (
    logical_delivery TEXT NOT NULL CHECK(length(logical_delivery)>0),
    attempt INTEGER NOT NULL CHECK(attempt>0),
    task INTEGER NOT NULL,
    outbox INTEGER,
    client_request_id TEXT CHECK(length(client_request_id)>0),
    launch_key TEXT NOT NULL CHECK(length(launch_key)>0),
    backend TEXT NOT NULL CHECK(length(backend)>0),
    address TEXT NOT NULL CHECK(length(address)>0),
    created_ms INTEGER NOT NULL,
    writer_epoch INTEGER NOT NULL CHECK(writer_epoch>0),
    payload_digest BLOB NOT NULL CHECK(length(payload_digest)=32),
    provider_session TEXT NOT NULL CHECK(length(provider_session)>0),
    provider_turn TEXT CHECK(length(provider_turn)>0),
    evidence_cursor INTEGER NOT NULL DEFAULT 0,
    phase TEXT NOT NULL CHECK(phase IN ('queued','reserved','submitting','accepted',
        'acknowledged','not_sent','uncertain','unconfirmed','stopped')),
    reason TEXT,
    queued_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    deadline_ms INTEGER NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(logical_delivery, attempt)
) WITHOUT ROWID;
CREATE UNIQUE INDEX IF NOT EXISTS dispatch_active ON dispatch_attempts(logical_delivery)
    WHERE phase <> 'not_sent';
CREATE UNIQUE INDEX IF NOT EXISTS dispatch_request ON dispatch_attempts(client_request_id)
    WHERE attempt=1 AND client_request_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS dispatch_turn ON dispatch_attempts(launch_key,provider_session,provider_turn)
    WHERE provider_turn IS NOT NULL;

CREATE TABLE IF NOT EXISTS dispatch_evidence (
    launch_key TEXT NOT NULL,
    provider_session TEXT NOT NULL,
    provider_turn TEXT NOT NULL,
    event_id TEXT NOT NULL CHECK(length(event_id)>0),
    logical_delivery TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    cursor INTEGER NOT NULL,
    kind TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY(launch_key,provider_session,provider_turn,event_id),
    UNIQUE(logical_delivery,attempt,cursor),
    FOREIGN KEY(logical_delivery,attempt) REFERENCES dispatch_attempts(logical_delivery,attempt)
) WITHOUT ROWID;

-- No row for legacy launches. Provider identity is write-once.
CREATE TABLE IF NOT EXISTS bot_turn_transports (
    bot TEXT PRIMARY KEY,
    turn_transport TEXT NOT NULL DEFAULT 'core'
        CHECK(turn_transport IN ('core','codex_rpc','agy_acp','claude_stream'))
);
CREATE TABLE IF NOT EXISTS bot_session_backends (
    bot TEXT PRIMARY KEY,
    session_backend TEXT NOT NULL DEFAULT 'core'
        CHECK(session_backend IN ('core','holder')),
    strict INTEGER NOT NULL DEFAULT 0 CHECK(strict IN (0, 1))
);
CREATE TABLE IF NOT EXISTS structured_launches (
    launch_key TEXT PRIMARY KEY,
    turn_transport TEXT NOT NULL CHECK(turn_transport IN ('codex_rpc','agy_acp','claude_stream')),
    provider_session TEXT,
    endpoint TEXT,
    active_logical TEXT,
    address TEXT,
    created_ms INTEGER,
    -- Why the last turn or the start of a Claude session failed (`structured::save_claude_error`).
    error_kind TEXT,
    error_text TEXT,
    error_ms INTEGER
);

-- Per-database writer epoch fencing state (avoids cross-DB/process-global coupling).
CREATE TABLE IF NOT EXISTS dispatch_meta (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    writer_epoch INTEGER NOT NULL CHECK(writer_epoch > 0),
    updated_ms INTEGER NOT NULL
) WITHOUT ROWID;
