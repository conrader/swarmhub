BEGIN IMMEDIATE;
-- Retain each Chrome create until its outcome and removal can be verified.
CREATE TABLE IF NOT EXISTS browser_chrome_cleanup (
    bot TEXT NOT NULL,
    session TEXT NOT NULL,
    daemon TEXT NOT NULL,
    create_finished INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (bot, session)
);
PRAGMA user_version = 128;
COMMIT;
