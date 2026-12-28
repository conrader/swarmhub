BEGIN IMMEDIATE;
-- WhatsApp numbers owned by one bot. Version 178, after 177 (`migrate-gmail-drafts`).
-- Only new nullable or defaulted columns and one new table: existing accounts stay 'personal' and unchanged.
-- One ADD COLUMN per line: history::migrate leaves out the columns that exist, so a replay changes nothing.
ALTER TABLE whatsapp_accounts ADD COLUMN purpose TEXT NOT NULL DEFAULT 'personal' CHECK(purpose IN ('personal','shared','bot'));
ALTER TABLE whatsapp_accounts ADD COLUMN owner_bot_id TEXT;
ALTER TABLE whatsapp_accounts ADD COLUMN contact_policy TEXT NOT NULL DEFAULT 'anyone' CHECK(contact_policy IN ('approved_only','anyone'));
ALTER TABLE whatsapp_accounts ADD COLUMN inbound_wake_enabled INTEGER NOT NULL DEFAULT 1;
ALTER TABLE whatsapp_accounts ADD COLUMN rate_limit_account_10m INTEGER;
ALTER TABLE whatsapp_accounts ADD COLUMN rate_limit_chat_10m INTEGER;
ALTER TABLE whatsapp_accounts ADD COLUMN active_hours_json TEXT;
ALTER TABLE whatsapp_accounts ADD COLUMN linked_ms INTEGER;

-- Accounts linked before this version: their history was handed over long ago.
UPDATE whatsapp_accounts SET linked_ms = created_ms WHERE linked_ms IS NULL AND jid IS NOT NULL AND status != 'relink_required';

-- At most one number per bot, by the bot's id, so a rename changes nothing.
CREATE UNIQUE INDEX IF NOT EXISTS whatsapp_accounts_owner_bot
    ON whatsapp_accounts(owner_bot_id) WHERE owner_bot_id IS NOT NULL;

-- Who may wake the owner of a bot's number, and to whom it may write.
CREATE TABLE IF NOT EXISTS whatsapp_account_contacts (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    phone TEXT,
    lid TEXT,
    label TEXT NOT NULL DEFAULT '',
    may_wake INTEGER NOT NULL DEFAULT 1 CHECK(may_wake IN (0, 1)),
    may_send INTEGER NOT NULL DEFAULT 1 CHECK(may_send IN (0, 1)),
    active_hours_json TEXT,
    status TEXT NOT NULL DEFAULT 'approved' CHECK(status IN ('approved','request','blocked')),
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    CHECK(phone IS NOT NULL OR lid IS NOT NULL)
);
CREATE UNIQUE INDEX IF NOT EXISTS whatsapp_account_contacts_phone
    ON whatsapp_account_contacts(account_id, phone) WHERE phone IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS whatsapp_account_contacts_lid
    ON whatsapp_account_contacts(account_id, lid) WHERE lid IS NOT NULL;

PRAGMA user_version = 178;
COMMIT;
