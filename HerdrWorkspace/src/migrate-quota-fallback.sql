BEGIN IMMEDIATE;
-- Bots whose person turned off the quota fallback; every other bot works on the fleet's fallback model when its
-- provider is out of quota. A table, not a column, so a replay changes nothing.
CREATE TABLE IF NOT EXISTS bot_fallback_off (bot TEXT PRIMARY KEY);
PRAGMA user_version=106;
COMMIT;
