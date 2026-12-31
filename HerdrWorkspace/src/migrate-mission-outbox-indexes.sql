BEGIN IMMEDIATE;
-- Covering indexes for mission wake/delta queries (`bots::missions`) so `last_cycle_start_ms`,
-- `last_wake_ms`, `drop_pending`, and `new_delta_for_bot` never scan `bot_outbox` by `state`
-- or full-scan `person_pending` while holding `History::db` / `BEGIN IMMEDIATE`. Version 183.
CREATE INDEX IF NOT EXISTS bot_outbox_by_mission
    ON bot_outbox(mission, state, created_ms, typed_ms)
    WHERE mission IS NOT NULL;
CREATE INDEX IF NOT EXISTS person_pending_by_bot_created
    ON person_pending(bot, created_at_ms)
    WHERE bot IS NOT NULL;
PRAGMA user_version = 183;
COMMIT;
