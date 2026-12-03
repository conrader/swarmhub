BEGIN IMMEDIATE;
-- Retain daemon affinity even while an ordinary stop preserves a profile.
CREATE TABLE IF NOT EXISTS browser_box_cleanup (
    bot TEXT PRIMARY KEY,
    daemon TEXT NOT NULL,
    active INTEGER NOT NULL DEFAULT 0,
    pending INTEGER NOT NULL DEFAULT 0,
    remove_network INTEGER NOT NULL DEFAULT 0,
    remove_profile INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    recheck_ms INTEGER NOT NULL DEFAULT 0
);
PRAGMA user_version=102;
COMMIT;
