BEGIN IMMEDIATE;
-- Each bot's revision: one more on every change to what the person sets for it, whoever made the change (the app,
-- the person's command line, a bot). The app sends the revision it last read, so a change made on the server is not
-- overwritten by an older copy. Side tables and triggers, not columns, so that a replay changes nothing.
CREATE TABLE IF NOT EXISTS bot_revisions (bot TEXT PRIMARY KEY, revision INTEGER NOT NULL);
-- A bot from before revisions starts at 1, so a client's base revision 0 ("never read") is older than every bot.
INSERT INTO bot_revisions(bot,revision) SELECT id,1 FROM bots WHERE id NOT IN (SELECT bot FROM bot_revisions);
-- No OR IGNORE in these triggers: the conflict rule of the statement that fires a trigger overrides its own.
CREATE TRIGGER IF NOT EXISTS bot_revision_new AFTER INSERT ON bots BEGIN
  INSERT INTO bot_revisions(bot,revision) SELECT NEW.id,0
    WHERE NOT EXISTS(SELECT 1 FROM bot_revisions WHERE bot=NEW.id);
  UPDATE bot_revisions SET revision=revision+1 WHERE bot=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS bot_revision_changed AFTER UPDATE ON bots
WHEN OLD.name IS NOT NEW.name OR OLD.main IS NOT NEW.main OR OLD.template IS NOT NEW.template
  OR OLD.model IS NOT NEW.model OR OLD.instructions IS NOT NEW.instructions OR OLD.projects IS NOT NEW.projects
  OR OLD.may_message IS NOT NEW.may_message OR OLD.takes_messages IS NOT NEW.takes_messages
  OR OLD.takes_initiative IS NOT NEW.takes_initiative OR OLD.notifications IS NOT NEW.notifications
  OR OLD.removed_ms IS NOT NEW.removed_ms
BEGIN
  INSERT INTO bot_revisions(bot,revision) SELECT NEW.id,0
    WHERE NOT EXISTS(SELECT 1 FROM bot_revisions WHERE bot=NEW.id);
  UPDATE bot_revisions SET revision=revision+1 WHERE bot=NEW.id;
END;
-- The bot's own quota fallback switch (`bot_fallback_off`) is one of its settings. Working on the fallback model
-- while a provider is out of quota changes no setting and no revision.
CREATE TRIGGER IF NOT EXISTS bot_revision_fallback_off AFTER INSERT ON bot_fallback_off BEGIN
  INSERT INTO bot_revisions(bot,revision) SELECT NEW.bot,0
    WHERE NOT EXISTS(SELECT 1 FROM bot_revisions WHERE bot=NEW.bot);
  UPDATE bot_revisions SET revision=revision+1 WHERE bot=NEW.bot;
END;
CREATE TRIGGER IF NOT EXISTS bot_revision_fallback_on AFTER DELETE ON bot_fallback_off BEGIN
  INSERT INTO bot_revisions(bot,revision) SELECT OLD.bot,0
    WHERE NOT EXISTS(SELECT 1 FROM bot_revisions WHERE bot=OLD.bot);
  UPDATE bot_revisions SET revision=revision+1 WHERE bot=OLD.bot;
END;
PRAGMA user_version=107;
COMMIT;
