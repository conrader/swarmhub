BEGIN IMMEDIATE;
ALTER TABLE bot_agent_settings ADD COLUMN helper_review_template TEXT;
ALTER TABLE bot_agent_settings ADD COLUMN helper_review_model TEXT
    CHECK ((helper_review_template IS NULL) = (helper_review_model IS NULL));
PRAGMA user_version = 137;
COMMIT;
