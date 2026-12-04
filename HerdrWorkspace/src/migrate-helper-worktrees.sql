BEGIN IMMEDIATE;
-- A helper started with `--worktree` makes its own git worktree, `<repo>/.swarmhub-worktrees/<dir>` on `branch`
-- (helpers/worktree.rs). `launch` is the helper's launch row; `repo` the top of the repository. The workspace runs
-- no git: once the helper has ended it only looks whether the folder is still there, to tell the parent bot.
CREATE TABLE IF NOT EXISTS helper_worktrees (
  launch INTEGER PRIMARY KEY REFERENCES journal(id),
  repo TEXT NOT NULL,
  dir TEXT NOT NULL,
  branch TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
PRAGMA user_version = 115;
COMMIT;
