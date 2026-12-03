BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS bot_handoff_busy (
    message INTEGER PRIMARY KEY REFERENCES bot_messages(id) ON DELETE CASCADE,
    until_ms INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS bot_handoff_settled AFTER UPDATE OF state ON bot_messages
WHEN NEW.state!='open'
BEGIN
    DELETE FROM bot_handoff_busy WHERE message=NEW.id;
END;
CREATE TABLE IF NOT EXISTS antigravity_sessions (
    launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    conversation TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS antigravity_dispatches (
    task INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    launch TEXT NOT NULL,
    conversation TEXT,
    dispatched_ms INTEGER NOT NULL,
    after_step INTEGER,
    prompt_hash TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS antigravity_dispatch_match ON antigravity_dispatches(launch,prompt_hash,dispatched_ms);
-- Separate from answers_task, which denotes a visible, explicitly threaded reply.
CREATE TABLE IF NOT EXISTS task_reply_receipts (
    task INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    reply INTEGER NOT NULL UNIQUE REFERENCES journal(id) ON DELETE CASCADE
);
CREATE TRIGGER IF NOT EXISTS observed_task_reply AFTER INSERT ON task_reply_receipts
BEGIN
    UPDATE journal SET state='sent' WHERE id=NEW.task AND state='start_not_observed';
END;
CREATE TRIGGER IF NOT EXISTS observed_task_finish AFTER UPDATE OF state ON journal
WHEN NEW.state='start_not_observed' AND EXISTS (SELECT 1 FROM task_reply_receipts WHERE task=NEW.id)
BEGIN
    UPDATE journal SET state='sent' WHERE id=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS explicit_task_reply AFTER INSERT ON journal
WHEN NEW.kind='reply' AND NEW.reply_for IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO task_reply_receipts(task,reply)
    SELECT t.id,NEW.id FROM journal t JOIN journal l ON l.launch_key=NEW.reply_for
    WHERE t.kind='task' AND t.state IN ('pending','start_not_observed') AND
       (t.id=l.id OR (t.core_id=l.core_id AND t.address=l.address AND t.created_ms=l.created_ms)) AND
       (t.id=NEW.answers_task OR (NEW.answers_task IS NULL AND t.id=l.id AND t.text!=''
         AND NOT EXISTS (SELECT 1 FROM antigravity_dispatches WHERE task=t.id)
         AND NOT EXISTS (SELECT 1 FROM journal j WHERE j.id>t.id AND j.id<NEW.id AND
             ((j.reply_for=l.launch_key AND j.kind='reply') OR (j.kind='task' AND j.core_id=l.core_id
                 AND j.address=l.address AND j.created_ms=l.created_ms)))
         AND NOT EXISTS (SELECT 1 FROM bot_state WHERE key='floor:'||l.launch_key AND CAST(value AS INTEGER)>=t.id)));
END;
PRAGMA user_version=101;
COMMIT;
