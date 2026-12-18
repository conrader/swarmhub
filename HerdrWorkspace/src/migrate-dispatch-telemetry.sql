BEGIN IMMEDIATE;
-- Additive per-attempt structured latency samples for Swarm Efficiency p50/p95/p99 reporting.
CREATE TABLE IF NOT EXISTS dispatch_telemetry (
    logical_delivery TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    backend TEXT NOT NULL,
    launch_key TEXT NOT NULL,
    queue_delay_ms INTEGER,
    claim_to_accept_ms INTEGER,
    time_to_first_delta_ms INTEGER,
    recorded_ms INTEGER NOT NULL,
    PRIMARY KEY(logical_delivery, attempt)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS dispatch_telemetry_by_recorded ON dispatch_telemetry(recorded_ms DESC);
PRAGMA user_version = 168;
COMMIT;
