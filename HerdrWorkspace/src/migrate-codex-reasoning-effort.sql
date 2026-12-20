BEGIN IMMEDIATE;
ALTER TABLE bot_agent_settings ADD COLUMN reasoning_effort TEXT CHECK(length(reasoning_effort) BETWEEN 1 AND 64 AND reasoning_effort GLOB '[A-Za-z0-9]*' AND reasoning_effort NOT GLOB '*[^A-Za-z0-9_.-]*');
ALTER TABLE bot_agent_settings ADD COLUMN helper_reasoning_effort TEXT CHECK(length(helper_reasoning_effort) BETWEEN 1 AND 64 AND helper_reasoning_effort GLOB '[A-Za-z0-9]*' AND helper_reasoning_effort NOT GLOB '*[^A-Za-z0-9_.-]*');
PRAGMA user_version = 174;
COMMIT;
