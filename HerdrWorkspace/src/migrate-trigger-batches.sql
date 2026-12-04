BEGIN IMMEDIATE;
-- A webhook event from a source its trigger does not accept (`accept_sources`) is kept as 'ignored'.
-- SQLite cannot change a CHECK constraint in place, and a rebuild would cascade; the stored definition only
-- gains a state, which every existing row still satisfies (as in migration 105). RESET reloads the schema,
-- and creating and dropping a table bumps the schema cookie for other open connections.
PRAGMA writable_schema=ON;
UPDATE sqlite_schema SET sql=replace(sql, '''escalated'',''suppressed'')', '''escalated'',''suppressed'',''ignored'')')
 WHERE type='table' AND name='trigger_events';
PRAGMA writable_schema=RESET;
CREATE TABLE IF NOT EXISTS migrate_112_schema_bump(x);
DROP TABLE migrate_112_schema_bump;
-- Trigger events reach their owner in batches. One wake (a bot_outbox row) carries every event that arrived
-- since the owner's last turn, and events for a sleeping owner wait for it instead of being dropped.
-- `batch` is the bot_outbox row that carries the event; `delivered_ms` is when that row was typed. An event
-- still waiting has delivered_ms NULL. Everything recorded before this release was delivered on its own.
ALTER TABLE trigger_events ADD COLUMN batch INTEGER;
ALTER TABLE trigger_events ADD COLUMN delivered_ms INTEGER;
UPDATE trigger_events SET delivered_ms=created_ms;
CREATE INDEX trigger_events_batch ON trigger_events(batch) WHERE batch IS NOT NULL;
CREATE INDEX trigger_events_waiting ON trigger_events(trigger_id, id) WHERE delivered_ms IS NULL;
-- Waiting events past the limits (7 days, 500 per trigger) are dropped, oldest first. `waiting_dropped`
-- counts them until the next batch reports it; `dropped_total` keeps the running count.
ALTER TABLE triggers ADD COLUMN waiting_dropped INTEGER NOT NULL DEFAULT 0;
ALTER TABLE triggers ADD COLUMN dropped_total INTEGER NOT NULL DEFAULT 0;
-- An open hand-off given back to its receiver on its next turn after its session ended.
CREATE TABLE bot_handoff_resume (
  outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
  message INTEGER NOT NULL,
  sender_told INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX bot_handoff_resume_message ON bot_handoff_resume(message);
PRAGMA user_version=112;
COMMIT;
