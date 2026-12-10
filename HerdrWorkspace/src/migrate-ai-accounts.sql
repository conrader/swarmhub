BEGIN;
CREATE TABLE ai_accounts (
    id TEXT PRIMARY KEY NOT NULL,
    program TEXT NOT NULL,
    label TEXT NOT NULL,
    template_name TEXT NOT NULL UNIQUE,
    cred_dir TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
PRAGMA user_version = 138;
COMMIT;
