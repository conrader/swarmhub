BEGIN IMMEDIATE;
-- Only accepted sb-codejob events have a position. The first is eligible for the normal wake.
CREATE TABLE IF NOT EXISTS trigger_codejob_events (
  event INTEGER PRIMARY KEY REFERENCES trigger_events(id) ON DELETE CASCADE,
  trigger_id INTEGER NOT NULL REFERENCES triggers(id) ON DELETE CASCADE,
  closes_ms INTEGER NOT NULL,
  position INTEGER NOT NULL CHECK(position >= 1),
  window_delivery INTEGER NOT NULL CHECK(window_delivery IN (0,1))
);
CREATE UNIQUE INDEX IF NOT EXISTS trigger_codejob_window
  ON trigger_codejob_events(trigger_id, closes_ms, position);
-- Loose events can be assigned a wake. Preserve every pending, in-flight, typed or uncertain receipt.
-- Drive the clock scan from the partial index of undelivered batch members, even with a long event history.
CREATE VIEW IF NOT EXISTS trigger_loose_events AS
  SELECT b.event, b.batch FROM trigger_event_batches b CROSS JOIN trigger_events e ON e.id=b.event
  WHERE e.state='dispatched' AND b.delivered_ms IS NULL AND (b.batch IS NULL OR NOT EXISTS (
    SELECT 1 FROM bot_outbox o WHERE o.id=b.batch
    AND (o.state IN ('pending','typing','typed') OR o.delivery_receipt IS 'uncertain')
  ));
PRAGMA user_version=116;
COMMIT;
