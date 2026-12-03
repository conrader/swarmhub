BEGIN IMMEDIATE;
-- Sleep resets the start of the delivery window, even if the agent wakes offline.
CREATE TABLE IF NOT EXISTS bot_outbox_wake (
    outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
    wake_ms INTEGER NOT NULL
);
-- Only outcomes granted extra time have a row. Preserve each original deadline
-- (including custom delivery settings) across restarts and transport failures.
CREATE TABLE IF NOT EXISTS bot_outbox_busy (
    outbox INTEGER PRIMARY KEY REFERENCES bot_outbox(id) ON DELETE CASCADE,
    original_deadline_ms INTEGER NOT NULL,
    last_live_ms INTEGER NOT NULL,
    refused_task INTEGER,
    reason TEXT NOT NULL DEFAULT 'working' CHECK (reason IN ('working','ready','prompt'))
);
CREATE INDEX IF NOT EXISTS bot_outbox_fifo ON bot_outbox(bot,id)
    WHERE state IN ('pending','typing');
-- An explicit ACK may arrive before a completion was offered. Such a row
-- still says pending in bot_outbox, but no longer occupies a FIFO slot.
CREATE VIEW IF NOT EXISTS bot_outbox_undelivered AS
    SELECT o.bot,o.id FROM bot_outbox o WHERE o.state IN ('pending','typing')
    AND NOT EXISTS (SELECT 1 FROM job_deliveries d WHERE d.outbox=o.id AND d.state='acknowledged');
CREATE TRIGGER IF NOT EXISTS bot_outbox_busy_settled AFTER UPDATE OF state ON bot_outbox
    WHEN NEW.state IN ('typed','failed','dropped')
    BEGIN
        DELETE FROM bot_outbox_busy WHERE outbox=NEW.id;
        DELETE FROM bot_outbox_wake WHERE outbox=NEW.id;
    END;
PRAGMA user_version=100;
COMMIT;
