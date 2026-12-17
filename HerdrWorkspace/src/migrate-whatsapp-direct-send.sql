BEGIN IMMEDIATE;
-- Allow `send_only` and `read_send` direct-send tiers in `whatsapp_bot_grants`
-- (matching Gmail, Telegram, LINE, and WeChat). Version 165, after 164 (`migrate-mission-gaps`).

CREATE TABLE whatsapp_bot_grants_new (
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    access TEXT NOT NULL CHECK(access IN ('none','read','read_draft','send_only','read_send')),
    allow_groups INTEGER NOT NULL DEFAULT 0,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

INSERT INTO whatsapp_bot_grants_new (account_id, bot_name, access, allow_groups, updated_ms)
SELECT account_id, bot_name, access, allow_groups, updated_ms
FROM whatsapp_bot_grants;

DROP TABLE whatsapp_bot_grants;
ALTER TABLE whatsapp_bot_grants_new RENAME TO whatsapp_bot_grants;

PRAGMA user_version = 165;
COMMIT;
