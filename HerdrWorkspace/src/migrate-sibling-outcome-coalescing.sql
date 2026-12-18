BEGIN IMMEDIATE;
-- Sibling-outcome coalescing state and telemetry on bot_outbox.
-- `coalesce_hold_until_ms`: non-zero while a pending outcome row is held waiting for open siblings;
--   cleared to 0 on early flush, window expiry, or delivery so coalesce holds stay distinct from busy/transport retries.
-- `coalesce_started_ms`: timestamp when this row first entered a sibling-outcome coalesce hold (NULL if fast-path).
-- `coalesce_hold_ms`: total milliseconds this outcome row was held by sibling-outcome coalescing (0 on single-flight/bypass).
-- `coalesced_siblings`: count of open outbound siblings observed when this row entered the coalesce hold (0 on fast-path).
ALTER TABLE bot_outbox ADD COLUMN coalesce_hold_until_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_outbox ADD COLUMN coalesce_started_ms INTEGER;
ALTER TABLE bot_outbox ADD COLUMN coalesce_hold_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE bot_outbox ADD COLUMN coalesced_siblings INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS bot_outbox_coalesce_held ON bot_outbox(bot, id)
    WHERE state = 'pending' AND coalesce_hold_until_ms > 0;
PRAGMA user_version = 166;
COMMIT;
