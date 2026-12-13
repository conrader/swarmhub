BEGIN IMMEDIATE;
-- Pin a live door without storing its credentials or any page URL.
CREATE TABLE IF NOT EXISTS browser_box_handoff (
    bot TEXT PRIMARY KEY REFERENCES browser_box_cleanup(bot) ON DELETE CASCADE,
    since_ms INTEGER NOT NULL,
    handback_seq INTEGER NOT NULL,
    reason TEXT,
    tab_index INTEGER,
    door_digest BLOB NOT NULL
);
CREATE TRIGGER IF NOT EXISTS browser_box_end_handoff
AFTER UPDATE ON browser_box_cleanup WHEN NEW.active=0 OR NEW.deleted=1
BEGIN
    DELETE FROM browser_box_handoff WHERE bot=NEW.bot;
END;
-- Some cleanup connections do not enable foreign key enforcement.
CREATE TRIGGER IF NOT EXISTS browser_box_delete_handoff
AFTER DELETE ON browser_box_cleanup
BEGIN
    DELETE FROM browser_box_handoff WHERE bot=OLD.bot;
END;
PRAGMA user_version = 150;
COMMIT;
