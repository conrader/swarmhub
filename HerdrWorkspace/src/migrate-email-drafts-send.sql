PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;

CREATE TABLE email_drafts_new (
  message INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
  launch TEXT NOT NULL REFERENCES journal(launch_key),
  recipients TEXT,
  subject TEXT,
  body TEXT,
  fingerprint BLOB NOT NULL,
  revision INTEGER NOT NULL DEFAULT 1,
  state TEXT NOT NULL DEFAULT 'suggested' CHECK(state IN ('suggested','reviewed','sending','sent','uncertain','dismissed')),
  sent_account TEXT,
  sent_at_ms INTEGER,
  sent_message_id TEXT,
  CHECK((state='dismissed')=(recipients IS NULL AND subject IS NULL AND body IS NULL)),
  CHECK(state='dismissed' OR (recipients IS NOT NULL AND subject IS NOT NULL AND body IS NOT NULL)),
  UNIQUE(launch,fingerprint)
);

INSERT INTO email_drafts_new (
  message, launch, recipients, subject, body, fingerprint, revision, state
)
SELECT
  message, launch, recipients, subject, body, fingerprint, revision, state
FROM email_drafts;

DROP TABLE email_drafts;
ALTER TABLE email_drafts_new RENAME TO email_drafts;

CREATE INDEX IF NOT EXISTS email_drafts_by_state_message
  ON email_drafts(state, message DESC);

PRAGMA user_version = 168;
COMMIT;
PRAGMA foreign_keys = ON;
