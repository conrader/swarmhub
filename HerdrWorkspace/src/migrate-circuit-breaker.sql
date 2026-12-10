BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS bot_work_breaker (
    work_id INTEGER PRIMARY KEY,
    hop_count INTEGER NOT NULL DEFAULT 0,
    distinct_bots_json TEXT NOT NULL DEFAULT '[]',
    pair_trips_json TEXT NOT NULL DEFAULT '{}',
    block_replies INTEGER NOT NULL DEFAULT 0,
    artifact_count INTEGER NOT NULL DEFAULT 0,
    breaker_state TEXT NOT NULL DEFAULT 'closed',
    shadow_tripped_reason TEXT,
    shadow_tripped_at_ms INTEGER,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bot_circuit_breaker_shadow_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    work_id INTEGER NOT NULL,
    reason TEXT NOT NULL,
    hop_count INTEGER NOT NULL,
    distinct_bots_json TEXT NOT NULL,
    block_replies INTEGER NOT NULL,
    artifact_count INTEGER NOT NULL,
    detail TEXT,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_shadow_log_by_time ON bot_circuit_breaker_shadow_log(created_ms, id);
CREATE UNIQUE INDEX IF NOT EXISTS bot_shadow_rejection_source
    ON bot_circuit_breaker_shadow_log(detail) WHERE reason = 'codex_auto_review_reject';
CREATE INDEX IF NOT EXISTS bot_outbox_by_work_task ON bot_outbox(work, task) WHERE task IS NOT NULL;
PRAGMA user_version = 141;
COMMIT;
