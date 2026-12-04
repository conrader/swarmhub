BEGIN IMMEDIATE;
-- A webhook event from a source its trigger does not accept (`accept_sources`) is kept as 'ignored'. A waiting
-- event dropped past the keep limits before its owner saw it is kept as 'dropped', so its dedupe key still works.
-- SQLite cannot change a CHECK constraint in place, and a rebuild would cascade; the stored definition only
-- gains a state, which every existing row still satisfies (as in migration 105). A replay finds nothing to
-- replace. RESET reloads the schema, and creating and dropping a table bumps the schema cookie for other
-- open connections.
PRAGMA writable_schema=ON;
UPDATE sqlite_schema SET sql=replace(sql, '''escalated'',''suppressed'')', '''escalated'',''suppressed'',''ignored'',''dropped'')')
 WHERE type='table' AND name='trigger_events';
PRAGMA writable_schema=RESET;
CREATE TABLE IF NOT EXISTS migrate_112_schema_bump(x);
DROP TABLE migrate_112_schema_bump;
-- Trigger events reach their owner in batches: one wake (a bot_outbox row) carries every event that arrived
-- since the owner's last turn, and events for a sleeping owner wait instead of being dropped. Side tables,
-- not columns, so that a replay changes nothing (SQLite has no ADD COLUMN IF NOT EXISTS).
-- An event with a row here went through batching: `batch` is the wake that carries it, `delivered_ms` when
-- that wake was typed (NULL: it still waits). An event without a row was delivered on its own, before 112.
CREATE TABLE IF NOT EXISTS trigger_event_batches (
  event INTEGER PRIMARY KEY REFERENCES trigger_events(id) ON DELETE CASCADE,
  batch INTEGER,
  delivered_ms INTEGER
);
CREATE INDEX IF NOT EXISTS trigger_event_batches_batch ON trigger_event_batches(batch) WHERE batch IS NOT NULL;
CREATE INDEX IF NOT EXISTS trigger_event_batches_waiting ON trigger_event_batches(event) WHERE delivered_ms IS NULL;
-- Waiting events past the keep limits (7 days, 500 per trigger) are dropped oldest first and counted:
-- `waiting` until the next batch reports it, `total` ever.
CREATE TABLE IF NOT EXISTS trigger_drops (
  trigger_id INTEGER PRIMARY KEY REFERENCES triggers(id) ON DELETE CASCADE,
  waiting INTEGER NOT NULL DEFAULT 0,
  total INTEGER NOT NULL DEFAULT 0
);
-- An open hand-off given back to its receiver on its next turn after its session ended.
CREATE TABLE IF NOT EXISTS bot_handoff_resume (
  outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
  message INTEGER NOT NULL,
  sender_told INTEGER NOT NULL DEFAULT 0,
  -- The sender was told the hand-off still waits a day later because its receiver got no turn.
  still_open_told INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS bot_handoff_resume_message ON bot_handoff_resume(message);
PRAGMA user_version=112;
COMMIT;
