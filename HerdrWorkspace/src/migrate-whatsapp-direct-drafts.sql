BEGIN IMMEDIATE;
-- Track 2: Direct WhatsApp draft cards, quote-replies (`reply_to`), audit metadata
-- (`decided_by`, `policy_ref`, `sent_ms`), and `cancelled` status on card withdrawal.
-- Version 157, after 156 (`migrate-mission-hybrid`).
CREATE TABLE whatsapp_outbound_drafts_new (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES whatsapp_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    chat_jid TEXT NOT NULL,
    recipient_name TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    reply_to TEXT,
    status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','sent','rejected','cancelled','failed')),
    card_id TEXT,
    provider_msg_id TEXT,
    decided_by TEXT,
    policy_ref TEXT,
    sent_ms INTEGER,
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

INSERT INTO whatsapp_outbound_drafts_new (
    id, account_id, bot_name, chat_jid, recipient_name, body, reply_to,
    status, card_id, provider_msg_id, decided_by, policy_ref, sent_ms,
    error, created_ms, updated_ms
)
SELECT
    id, account_id, bot_name, chat_jid, recipient_name, body, NULL,
    status, card_id, provider_msg_id, NULL, NULL,
    CASE WHEN status = 'sent' THEN updated_ms ELSE NULL END,
    error, created_ms, updated_ms
FROM whatsapp_outbound_drafts;

DROP TABLE whatsapp_outbound_drafts;
ALTER TABLE whatsapp_outbound_drafts_new RENAME TO whatsapp_outbound_drafts;

CREATE INDEX IF NOT EXISTS whatsapp_outbound_drafts_account_status
    ON whatsapp_outbound_drafts(account_id, status, created_ms DESC);
CREATE INDEX IF NOT EXISTS whatsapp_outbound_drafts_card_id
    ON whatsapp_outbound_drafts(card_id);
CREATE INDEX IF NOT EXISTS whatsapp_outbound_drafts_rate_limit
    ON whatsapp_outbound_drafts(account_id, status, sent_ms DESC);

PRAGMA user_version = 157;
COMMIT;
