BEGIN IMMEDIATE;
-- GitHub integration: connected accounts, per-bot grants with a repository allowlist, and drafts that wait for a
-- person's approval (`github_auth`, `github_integration`). Version 182. Tokens stay in the Vault.
CREATE TABLE IF NOT EXISTS github_accounts (
    id TEXT PRIMARY KEY,
    github_user_id INTEGER NOT NULL,
    login TEXT NOT NULL COLLATE NOCASE,
    label TEXT NOT NULL DEFAULT '',
    auth_kind TEXT NOT NULL CHECK(auth_kind IN ('app','pat')),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
    vault_token_key TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'connected' CHECK(status IN ('connected','needs_install','needs_reconnect')),
    last_sync_ms INTEGER,
    last_error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

-- Signing in again as the same person renews their App account. Tokens cover one owner each, so several may coexist.
CREATE UNIQUE INDEX IF NOT EXISTS github_accounts_one_app_per_user
    ON github_accounts(github_user_id) WHERE auth_kind = 'app';

CREATE TABLE IF NOT EXISTS github_bot_grants (
    account_id TEXT NOT NULL REFERENCES github_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL COLLATE NOCASE,
    access TEXT NOT NULL CHECK(access IN ('none','read','comment','write')),
    -- Kept apart from the list so that an empty list means no repositories, never all of them.
    repo_scope TEXT NOT NULL DEFAULT 'selected' CHECK(repo_scope IN ('selected','all')),
    -- [{"id":123,"full_name":"owner/repo"}]
    repo_allowlist TEXT NOT NULL DEFAULT '[]',
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, bot_name)
);

CREATE INDEX IF NOT EXISTS github_bot_grants_by_bot
    ON github_bot_grants(bot_name, account_id);

CREATE TABLE IF NOT EXISTS github_drafts (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES github_accounts(id) ON DELETE CASCADE,
    bot_name TEXT NOT NULL,
    repo_id INTEGER NOT NULL,
    repo_full_name TEXT NOT NULL,
    action TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    expected_head_sha TEXT,
    card_id INTEGER,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK(status IN ('pending','approved','sending','sent','rejected','failed','unknown')),
    provider_id TEXT,
    provider_url TEXT,
    decided_by TEXT,
    error TEXT,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS github_drafts_by_status
    ON github_drafts(status, created_ms);

PRAGMA user_version = 182;
COMMIT;
