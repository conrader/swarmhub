BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS bot_playbooks (
    id INTEGER PRIMARY KEY,
    bot_id TEXT NOT NULL,
    slug TEXT NOT NULL,
    title TEXT NOT NULL,
    triggers_json TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 50,
    body_md TEXT NOT NULL CHECK(length(CAST(body_md AS BLOB)) <= 3072),
    verified_at_ms INTEGER NOT NULL,
    stale_after_d INTEGER NOT NULL DEFAULT 14,
    enabled INTEGER NOT NULL DEFAULT 1,
    version INTEGER NOT NULL DEFAULT 1,
    UNIQUE(bot_id, slug)
);
ALTER TABLE bot_outbox ADD COLUMN playbook_retry_error TEXT;
PRAGMA user_version = 140;
COMMIT;
