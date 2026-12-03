BEGIN IMMEDIATE;
-- updated_ms can change while a goal is waiting. Preserve the start of the episode.
ALTER TABLE bot_goals ADD COLUMN waiting_since_ms INTEGER;
UPDATE bot_goals SET waiting_since_ms=updated_ms WHERE state='waiting';
CREATE TRIGGER goal_wait_start AFTER UPDATE OF state ON bot_goals
WHEN NEW.state='waiting' AND OLD.state!='waiting' BEGIN
    UPDATE bot_goals SET waiting_since_ms=NEW.updated_ms WHERE id=NEW.id;
END;
CREATE TABLE bot_warning_notices (
    code TEXT NOT NULL, item INTEGER NOT NULL, bot TEXT NOT NULL,
    PRIMARY KEY(code,item)
);
CREATE TRIGGER goal_wait_end AFTER UPDATE OF state ON bot_goals
WHEN OLD.state='waiting' AND NEW.state!='waiting' BEGIN
    DELETE FROM bot_warning_notices WHERE code='stuck_waiting_goal' AND item=NEW.id;
END;
CREATE TRIGGER mission_conflict_end AFTER UPDATE OF state ON bot_missions
WHEN OLD.state='active' AND NEW.state!='active' BEGIN
    DELETE FROM bot_warning_notices WHERE code='sleeping_active_mission' AND item=NEW.id;
END;
CREATE TRIGGER bot_conflict_end AFTER UPDATE OF sleeping,removed_ms ON bots
WHEN NOT NEW.sleeping OR NEW.removed_ms IS NOT NULL BEGIN
    DELETE FROM bot_warning_notices WHERE bot=NEW.id AND code='sleeping_active_mission';
END;
CREATE VIEW bot_stall_conditions AS
    SELECT b.id AS bot,'sleeping_active_mission' AS code,m.id AS item,NULL AS waiting_since_ms
    FROM bots b JOIN bot_missions m ON m.bot=b.id
    WHERE b.removed_ms IS NULL AND b.sleeping AND m.state='active'
    UNION ALL
    SELECT b.id,'stuck_waiting_goal',g.id,coalesce(g.waiting_since_ms,g.updated_ms)
    FROM bots b JOIN bot_goals g ON g.bot=b.id
    WHERE b.removed_ms IS NULL AND g.state='waiting';

CREATE TABLE bot_context_rotations (
    launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    bot TEXT NOT NULL, handoff TEXT, at_ms INTEGER NOT NULL
);
CREATE TABLE antigravity_terminals (
    launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    tty TEXT NOT NULL
);
PRAGMA user_version=102;
COMMIT;
