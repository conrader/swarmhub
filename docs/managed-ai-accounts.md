# Managed AI accounts

In Settings → Server → AIs, add a label under an installed program and choose
Sign In on that row. Select the labelled template in the bot’s AI picker.
Renaming preserves the template ID. Move bots and helpers off a template and
end its live sessions before removing the account. Removal deletes its local
data, including CLI history inside the account directory.

Each account has a private directory beside the journal under
`ai-accounts/<id>`. The workspace never changes the login shell's HOME.

| Program | Account storage and sign-in |
| --- | --- |
| Codex | CODEX_HOME and CODEX_SQLITE_HOME, file storage, device login |
| Claude Code | CLAUDE_CONFIG_DIR, claude auth login |
| Gemini CLI | GEMINI_CLI_HOME, interactive login for installations that still support it. Only explicitly managed templates opt in. Legacy templates stay retired. |
| OpenCode | XDG_DATA_HOME, XDG_CONFIG_HOME, XDG_STATE_HOME and OPENCODE_DB, opencode auth login |
| Antigravity | Available on macOS and Linux. Linux requires /usr/bin/bwrap, working mount namespaces and a non-symlink ~/.gemini directory. Sign In runs `agy login --no-browser` when supported and opens the interactive CLI on older versions. |

The Antigravity account check runs `agy login --status` in the same isolated
environment as sign-in. If the CLI confirms it lacks that option, SwarmHub
checks the managed account's unified and legacy token files. A failed probe
leaves status unavailable. The next check retries after an unavailable or
signed-out result.

Antigravity CLI uses a fixed path inside ~/.gemini even when
ANTIGRAVITY_APP_DATA_DIR is set. Each account keeps its own private
`.gemini` directory (mode 0700) for tokens, hooks, settings and conversations.
On Linux, SwarmHub bind-mounts it over the normal directory for the process
and its descendants. On macOS, the account directory becomes HOME for the
managed process. Existing `.ssh`, `.gitconfig`, `.config`, `.local`, `.cargo`,
`.rustup`, `.cache` and `Library` entries link back to the real home, so
changes to those files are shared. SwarmHub never links `.gemini`. If
isolation fails, the managed launch stops.

These settings separate CLI profiles for the same operating system user.
They do not restrict access to the rest of the user's files. Project settings,
external credential helpers and provider-specific environment variables can
still affect authentication. Use a separate OS user when access control is
required.

Codex, Claude subscriptions and Antigravity report usage limits. OpenCode and
Gemini CLI do not provide quota rows. An unrecognized CLI status is shown as
unavailable.
