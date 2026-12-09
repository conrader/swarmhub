BEGIN IMMEDIATE;
-- Quiet helper chaining (`helper start --worktree --chain-review [BASE]`):
-- When a `--worktree` helper finishes cleanly with commits on its branch, the workspace
-- automatically spawns a 1-pass cross-AI review helper inside that worktree without waking
-- the parent bot in between, then delivers one combined wakeup once the review finishes.
ALTER TABLE helpers ADD COLUMN chain_review_base TEXT;

CREATE TABLE IF NOT EXISTS helper_review_chains (
    source_launch INTEGER PRIMARY KEY REFERENCES journal(id),
    source_task INTEGER NOT NULL REFERENCES journal(id),
    bot TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    base TEXT NOT NULL,
    source_name TEXT NOT NULL,
    source_summary TEXT NOT NULL,
    instruction TEXT NOT NULL,
    review_launch INTEGER REFERENCES journal(id),
    review_name TEXT,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'running', 'completed', 'skipped')),
    created_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS helper_review_chains_review
    ON helper_review_chains(review_launch)
    WHERE review_launch IS NOT NULL;

PRAGMA user_version = 129;
COMMIT;
