BEGIN IMMEDIATE;
-- v100 can be replayed against a later layout. Keep episode timestamps and receipts on replay.
CREATE TABLE IF NOT EXISTS bot_goal_waits (
    goal INTEGER PRIMARY KEY REFERENCES bot_goals(id) ON DELETE CASCADE,
    since_ms INTEGER NOT NULL
);
INSERT OR IGNORE INTO bot_goal_waits SELECT id,updated_ms FROM bot_goals WHERE state='waiting';
CREATE TRIGGER IF NOT EXISTS goal_wait_insert AFTER INSERT ON bot_goals
WHEN NEW.state='waiting' BEGIN
    INSERT INTO bot_goal_waits VALUES(NEW.id,NEW.updated_ms);
END;
CREATE TRIGGER IF NOT EXISTS goal_wait_start AFTER UPDATE OF state ON bot_goals
WHEN NEW.state='waiting' AND OLD.state!='waiting' BEGIN
    INSERT INTO bot_goal_waits VALUES(NEW.id,NEW.updated_ms);
END;
CREATE TABLE IF NOT EXISTS bot_warning_notices (
    code TEXT NOT NULL, item INTEGER NOT NULL, bot TEXT NOT NULL,
    PRIMARY KEY(code,item)
);
CREATE TRIGGER IF NOT EXISTS goal_wait_end AFTER UPDATE OF state ON bot_goals
WHEN OLD.state='waiting' AND NEW.state!='waiting' BEGIN
    DELETE FROM bot_goal_waits WHERE goal=NEW.id;
    DELETE FROM bot_warning_notices WHERE code='stuck_waiting_goal' AND item=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS mission_conflict_end AFTER UPDATE OF state ON bot_missions
WHEN OLD.state='active' AND NEW.state!='active' BEGIN
    DELETE FROM bot_warning_notices WHERE code='sleeping_active_mission' AND item=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS bot_conflict_end AFTER UPDATE OF sleeping,removed_ms ON bots
WHEN NOT NEW.sleeping OR NEW.removed_ms IS NOT NULL BEGIN
    DELETE FROM bot_warning_notices WHERE bot=NEW.id AND code='sleeping_active_mission';
END;
CREATE VIEW IF NOT EXISTS bot_stall_conditions AS
    SELECT b.id AS bot,'sleeping_active_mission' AS code,m.id AS item,NULL AS waiting_since_ms
    FROM bots b JOIN bot_missions m ON m.bot=b.id
    WHERE b.removed_ms IS NULL AND b.sleeping AND m.state='active'
    UNION ALL
    SELECT b.id,'stuck_waiting_goal',g.id,w.since_ms
    FROM bots b JOIN bot_goals g ON g.bot=b.id JOIN bot_goal_waits w ON w.goal=g.id
    WHERE b.removed_ms IS NULL AND g.state='waiting';

CREATE TABLE IF NOT EXISTS bot_context_rotations (
    launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    bot TEXT NOT NULL, handoff TEXT, at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS antigravity_terminals (
    launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
    tty TEXT NOT NULL
);
PRAGMA user_version=102;
COMMIT;
