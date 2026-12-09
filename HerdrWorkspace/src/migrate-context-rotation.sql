BEGIN IMMEDIATE;
ALTER TABLE bot_agent_settings ADD COLUMN context_rotation_tokens INTEGER CHECK(context_rotation_tokens IS NULL OR context_rotation_tokens >= 10000);
PRAGMA user_version = 131;
COMMIT;
