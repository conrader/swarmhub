# Open files a bot's reply links to

Approved by Konrad, 2026-12-02.

## Intent

Bots' replies often link files on their server, e.g.
`[study.md](file:///root/swarmhub-agents/264aa7d8-…/research/studies/study.md)`. Until now only files the
reply *published* could be opened on the Mac; clicking any other link showed "… is on the bot’s machine — Ask
the bot to publish the file." The person should be able to open such a file directly, including from old replies.

## Design

**Bridge.** `GET /api/bots/{bot id}/linked-file?path=<absolute path>` (behind the usual bearer-token check)
returns the file's bytes as a download (`application/octet-stream`, `Content-Disposition` with the name), the
same shape as `/api/library/files/{id}/download`, which the app's publication sheet already previews locally
with Quick Look. It sends the file only when all of these hold:

- the bot id is a UUID and the path lies in that bot's own folder, `bot_workspace_root()/<bot id lowercased>`
  (the folder SwarmHub creates for each bot; `SWARMHUB_AGENT_CWD`, default `~/swarmhub-agents`). The path may be
  written with the canonical root or the configured spelling of it; another bot's folder is refused;
- no component is `..` (refused even when it would land back inside), `.` or empty after the folder;
- every component is opened relative to the previous one with `O_NOFOLLOW` (`openat`, as `results.rs` does),
  starting from the canonical root, so neither the bot folder, an intermediate folder nor the file can be a
  symbolic link, and renaming folders mid-walk cannot move the walk elsewhere;
- the entry is a regular file (checked with `fstatat(AT_SYMLINK_NOFOLLOW)` before opening, so a FIFO or device is
  never opened, then again on the opened descriptor, which must be the same inode), with one hard link
  (`bounded_regular_artifact`, as for collected results), no larger than `MAX_FILE` (8 MB).

Otherwise it answers JSON `{"error": "<reason>"}`: 404 only when the file is gone (ENOENT/ENOTDIR), 413 when too
large, 422 for outside the bot's folder / symbolic link / not a plain file / not readable by the server's account
(EACCES/EPERM) / no bot folders on this server, and 500 "could not read this file" for anything else (EMFILE, I/O
errors, a failed task). Never 403, which the app
reads as a refused connection address.

**Mac app.** Clicking a link to a path on a remote Herdr bot's machine that the reply did not publish fetches it
through that route (server: the one stamped on the reply, else the bot's current one; folder: the bot's id), then
opens it in the same sheet as published files (`HerdrResultSheet`, with Open in Default App / Save a copy). The
"on the bot’s machine" alert stays for links nothing can fetch, and when the server refuses, its title says
SwarmHub could not open the file and its text is the server's reason. A bridge without the route (404 without a
reason) gets "update SwarmHub on that server, or ask the bot to publish the file".

## Rejected alternative

Copy linked files into the reply when it arrives. It does nothing for replies already received, and it copies
files nobody opens.

## Decided during the build

- Scoped per bot, not to the whole agents root: the app knows the bot behind each reply and the bot's folder is
  named after its id, so the route takes the bot id. A link into another bot's folder is refused.
- Hard-linked files (more than one link) are refused, like collected results, since a second name can point at a
  file outside the folder.
- Helper agents' replies and demo bots keep the alert (no bot folder to ask for); image and video links keep their
  existing inline previews.
- Fetch before showing: a refusal is the alert with the reason rather than an empty sheet with an error. While the
  fetch runs, a small progress line under the reply says "Opening <name> from the bot’s server…"; clicking another
  linked file replaces it.
