BEGIN;
CREATE TABLE codex_quota (
    core_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    reading TEXT NOT NULL,
    PRIMARY KEY (core_id, account_id)
);
PRAGMA user_version=95;
COMMIT;
