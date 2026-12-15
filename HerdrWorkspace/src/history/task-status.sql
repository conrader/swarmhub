-- One active, replaceable receipt per task. Never participates in reply attribution.
CREATE TABLE IF NOT EXISTS task_status (
    bot TEXT NOT NULL,
    client_id TEXT NOT NULL,
    task INTEGER NOT NULL UNIQUE REFERENCES journal(id) ON DELETE CASCADE,
    revision TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    state TEXT NOT NULL,
    ack TEXT,
    observed_launch TEXT,
    PRIMARY KEY(bot,client_id,task,revision)
);

-- Deletion is the publication fence. A worker only UPDATEs its original revision.
CREATE TRIGGER IF NOT EXISTS task_status_invalidated AFTER UPDATE OF state,text,client_message_id ON journal
WHEN NEW.state='not_sent' OR OLD.text IS NOT NEW.text OR OLD.client_message_id IS NOT NEW.client_message_id
BEGIN
    DELETE FROM task_status WHERE task=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS task_status_cancelled AFTER UPDATE OF state ON person_pending
WHEN NEW.state IN ('cancelled','failed')
BEGIN
    DELETE FROM task_status WHERE task=NEW.task;
END;
CREATE TRIGGER IF NOT EXISTS task_status_link AFTER INSERT ON journal_reply_links
WHEN EXISTS (SELECT 1 FROM journal WHERE id=NEW.reply_id AND kind='reply'
             AND detail IS NOT 'fast_desk' AND trim(text)!='')
BEGIN
    DELETE FROM task_status WHERE task=NEW.task_id;
END;
CREATE TRIGGER IF NOT EXISTS task_status_receipt AFTER INSERT ON task_reply_receipts
WHEN EXISTS (SELECT 1 FROM journal WHERE id=NEW.reply AND kind='reply'
             AND detail IS NOT 'fast_desk' AND trim(text)!='')
BEGIN
    DELETE FROM task_status WHERE task=NEW.task OR task IN
        (SELECT task FROM person_turn_members WHERE lead=NEW.task);
END;
CREATE TRIGGER IF NOT EXISTS task_status_delivery AFTER UPDATE OF state ON person_pending
WHEN NEW.state IN ('delivering','delivered')
BEGIN
    UPDATE task_status SET state='received' WHERE task=NEW.task
        AND state IN ('queued_behind_active_work','awaiting_approval');
END;
CREATE INDEX IF NOT EXISTS active_by_task ON session_active_task(task_id);
