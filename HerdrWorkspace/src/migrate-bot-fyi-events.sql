BEGIN IMMEDIATE;
-- The optional bot_state value silent_tell_recipients is a JSON array of bot IDs.
-- Delete that key (or set its value to '[]') to restore waking for every new tell.
CREATE TABLE IF NOT EXISTS bot_fyi_events (
  sender TEXT NOT NULL,
  receiver TEXT NOT NULL,
  event_id TEXT NOT NULL,
  message INTEGER NOT NULL REFERENCES bot_messages(id),
  body_sha256 TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  PRIMARY KEY (sender, receiver, event_id)
) WITHOUT ROWID;
-- Older turn matching marked all tasks between replies as replied, including
-- ambiguous deliveries in mixed turns. That stamp is not proof of receipt.
UPDATE bot_outbox SET outcome=NULL
WHERE state='typing' AND delivery_receipt='uncertain' AND outcome='replied'
  AND cause='message' AND typed_ms IS NULL
  AND EXISTS (SELECT 1 FROM journal WHERE id=bot_outbox.task AND state='start_not_observed')
  AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox=bot_outbox.id);
PRAGMA user_version=98;
COMMIT;
