BEGIN IMMEDIATE;
-- A tell without alert waits as a 'deferred' outbox row and rides with its bot's next task.
-- SQLite cannot change a CHECK constraint in place, and a rebuild would cascade into the rows that
-- reference bot_outbox while foreign keys are on. The stored definition only gains a state, which
-- every existing row still satisfies; RESET reloads this connection's schema. A replay changes nothing.
PRAGMA writable_schema=ON;
UPDATE sqlite_schema SET sql=replace(sql, '''failed'', ''dropped'')', '''failed'', ''dropped'', ''deferred'')')
 WHERE type='table' AND name='bot_outbox';
PRAGMA writable_schema=RESET;
-- An edit of sqlite_schema leaves the schema cookie alone, so connections open across the upgrade would keep
-- the old CHECK. PRAGMA schema_version takes only a literal; creating and dropping a table always bumps it, and
-- leaves nothing behind for a replay.
CREATE TABLE IF NOT EXISTS migrate_104_schema_bump(x);
DROP TABLE migrate_104_schema_bump;
-- The task a deferred row rode with. `carrier` is the row the task was typed for, which alone keeps
-- the task in bot_outbox, so a task still names one outbox row.
CREATE TABLE IF NOT EXISTS bot_outbox_rides (
    outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
    carrier INTEGER NOT NULL REFERENCES bot_outbox(id) ON DELETE CASCADE,
    task INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bot_outbox_deferred ON bot_outbox(bot,id) WHERE state='deferred';
-- Every tell without alert is quiet now, so the per-recipient opt-in to quiet tells has no use.
DELETE FROM bot_state WHERE key='silent_tell_recipients';
PRAGMA user_version=104;
COMMIT;
