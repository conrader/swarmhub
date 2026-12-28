//! The shell commands that a bot left running in the background: a dev server, a watcher, a long test run
//! (#todo-6702). They are no helpers. The apps list them under the bot with a dot, and they never make it busy.
//!
//! Claude Code names its running commands itself, in the receipt of the call that started one and in the input of every
//! Stop hook. When one ends Claude takes another turn, so the next Stop leaves it out. Antigravity CLI shows its own in
//! its terminal: a line for each by the composer, and their number in the footer. Both also say what a command is for,
//! which is what a person reads (#todo-7026). Codex tells us of none.
use crate::{Workspace, core::Terminal};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

/// As `/api/workspace` and an agent's event stream list it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct BackgroundCommand {
    pub(crate) id: String,
    /// The command itself on one line. Empty when the program says only that something runs.
    pub(crate) command: String,
    /// What it does, for a person (#todo-7026): in the bot's own words when it gave some, else read from the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) started_ms: Option<i64>,
}

/// The apps show the command in full only when someone asks for it.
const COMMAND_CHARS: usize = 1_000;
const SUMMARY_CHARS: usize = 160;
const MOST: usize = 20;

fn one_line(text: &str, most: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= most {
        return line;
    }
    let mut cut: String = line.chars().take(most - 1).collect();
    cut.push('…');
    cut
}

/// The bot's own words about its command. A program that has none can repeat the command there, whole or cut.
fn own_words(description: Option<&str>, command: &str) -> Option<String> {
    let words = one_line(description?, SUMMARY_CHARS);
    let start = words.trim_end_matches(['…', '.']).trim_end();
    (!one_line(command, usize::MAX).starts_with(start)).then_some(words)
}

/// `command` as it was typed: its line breaks tell where one command ends.
fn read_from(command: &str) -> Option<String> {
    crate::command_summary::summary(command).map(|summary| one_line(&summary, SUMMARY_CHARS))
}

fn identifier(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

/// What the launch has running, oldest first; those with an unknown start come last.
pub(crate) fn of(db: &Connection, key: &str) -> rusqlite::Result<Vec<BackgroundCommand>> {
    db.prepare_cached(
        "SELECT c.id, c.command, c.started_ms, c.summary FROM background_commands c JOIN journal p ON p.id=c.launch
         WHERE p.launch_key=?1 ORDER BY c.started_ms IS NULL, c.started_ms, c.id",
    )?
    .query_map([key], |r| {
        let command: String = r.get(1)?;
        // A row of an older server has none.
        let summary = r.get::<_, Option<String>>(3)?.or_else(|| read_from(&command));
        Ok(BackgroundCommand { id: r.get(0)?, command, summary, started_ms: r.get(2)? })
    })?
    .collect()
}

/// What the bot's current session has running, which is the newest that started.
pub(crate) fn of_bot(db: &Connection, bot: &str) -> rusqlite::Result<Vec<BackgroundCommand>> {
    let key: Option<String> = db
        .prepare_cached(
            "SELECT launch_key FROM journal WHERE agent=(SELECT agent_name FROM bots WHERE id=?1)
               AND launch_key IS NOT NULL AND state='sent' ORDER BY id DESC LIMIT 1",
        )?
        .query_row([bot], |r| r.get(0))
        .optional()?;
    key.map_or_else(|| Ok(Vec::new()), |key| of(db, &key))
}

fn same(saved: &[BackgroundCommand], running: &[BackgroundCommand]) -> bool {
    let is = |a: &BackgroundCommand, b: &BackgroundCommand| a.id == b.id && a.command == b.command && a.summary == b.summary;
    saved.len() == running.len()
        && running.iter().all(|now| saved.iter().any(|old| is(old, now)))
        && saved.iter().all(|old| running.iter().any(|now| is(old, now)))
}

/// `running` is all that the launch has running now. A command that was known keeps its first start: a terminal says
/// only the time of day, which is no longer enough after a day.
fn replace(db: &Connection, key: &str, running: &[BackgroundCommand]) -> rusqlite::Result<()> {
    let saved = of(db, key)?;
    if same(&saved, running) {
        return Ok(());
    }
    save(db, key, running, &saved)
}

fn save(db: &Connection, key: &str, running: &[BackgroundCommand], before: &[BackgroundCommand]) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let Some(launch) = tx
        .query_row("SELECT id FROM journal WHERE launch_key=?1", [key], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(());
    };
    for old in before.iter().filter(|old| !running.iter().any(|now| now.id == old.id)) {
        tx.execute("DELETE FROM background_commands WHERE launch=?1 AND id=?2", params![launch, old.id])?;
    }
    for now in running {
        tx.execute(
            "INSERT INTO background_commands(launch,id,command,started_ms,summary) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(launch,id) DO UPDATE SET command=excluded.command, summary=excluded.summary,
                started_ms=coalesce(background_commands.started_ms,excluded.started_ms)",
            params![launch, now.id, now.command, now.started_ms, now.summary],
        )?;
    }
    tx.commit()
}

/// Claude Code's `Bash` tool answered at once and left its command running. `description` is the tool's own argument.
pub(crate) fn claude_started(
    db: &Connection,
    key: &str,
    id: &str,
    command: &str,
    description: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    if !identifier(id) {
        return Ok(());
    }
    let summary = own_words(description, command).or_else(|| read_from(command));
    let started = BackgroundCommand { id: id.into(), command: one_line(command, COMMAND_CHARS), summary, started_ms: Some(now) };
    save(db, key, &[started], &[])
}

/// `tasks` is `background_tasks` of a Stop hook. A Claude Code that does not send it cannot say when a command ends,
/// so then nothing is listed.
pub(crate) fn claude_stopped(db: &Connection, key: &str, tasks: Option<&Value>) -> rusqlite::Result<()> {
    let saved = of(db, key)?;
    replace(db, key, &claude_tasks(tasks, &saved))
}

/// Only shell commands: sub-agents and workflows are listed as helpers.
fn claude_tasks(tasks: Option<&Value>, saved: &[BackgroundCommand]) -> Vec<BackgroundCommand> {
    let mut seen = std::collections::HashSet::new();
    tasks
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|task| {
            matches!(task["type"].as_str(), Some("shell" | "monitor"))
                && !matches!(task["status"].as_str(), Some("completed" | "failed" | "killed" | "stopped"))
        })
        .filter_map(|task| {
            let id = task["id"].as_str().filter(|id| identifier(id))?;
            let typed = task["command"].as_str().filter(|command| !command.trim().is_empty())?;
            if !seen.insert(id.to_owned()) {
                return None;
            }
            let summary = own_words(task["description"].as_str(), typed)
                .or_else(|| saved.iter().find(|old| old.id == id)?.summary.clone())
                .or_else(|| read_from(typed));
            Some(BackgroundCommand { id: id.into(), command: one_line(typed, COMMAND_CHARS), summary, started_ms: None })
        })
        .take(MOST)
        .collect()
}

/// Read an Antigravity bot's commands from its terminal. Core says `working` for as long as one runs, so a bot at rest
/// has none. An unreadable screen, or one without the composer, leaves the list as it was.
pub(crate) async fn refresh(w: &Workspace, agent: &Terminal) {
    let Some(key) = agent.launch_key() else { return };
    if !agent.status.as_ref().is_some_and(|status| status.app == "antigravity")
        || !matches!(crate::dispatch::structured::route(&w.history, agent, None), Ok(None))
        || !w.history.reader().is_ok_and(|db| matches!(crate::bots::of_launch(&db, key), Ok(crate::bots::Who::Bot(_))))
    {
        return;
    }
    let shown = if crate::antigravity_agent::working(agent) {
        let Some(shown) = crate::bots::desk::screen(w, agent).await.as_deref().and_then(on_screen) else { return };
        shown
    } else {
        Vec::new()
    };
    let Ok(saved) = w.history.reader().and_then(|db| of(&db, key)) else { return };
    // The terminal shows the command alone, often cut. What it is for stands in the session's own log, which is read
    // only for a line that is not known yet.
    let calls = if shown.iter().any(|line| line.unexplained(&saved)) { launched(w, agent, key).await } else { Vec::new() };
    let now = crate::history::now();
    let running = |db: &Connection| -> rusqlite::Result<Vec<BackgroundCommand>> {
        shown.iter().map(|line| {
            let (command, summary) = line.told(&saved, &calls);
            Ok(BackgroundCommand {
                id: line.id.clone(),
                command,
                summary,
                started_ms: line.clock.as_deref().map_or(Ok(None), |clock| started(db, clock, now))?,
            })
        }).collect()
    };
    // Every poll of the roster comes here: take the writer only for a change.
    let unchanged = w.history.reader().and_then(|db| Ok(same(&of(&db, key)?, &running(&db)?)));
    if matches!(unchanged, Ok(false)) && let Ok(db) = w.history.db() {
        let _ = running(&db).and_then(|running| replace(&db, key, &running));
    }
}

/// What the session called for lately, from its own log.
async fn launched(w: &Workspace, agent: &Terminal, key: &str) -> Vec<Launched> {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else { return Vec::new() };
    let (history, key, template) = (w.history.clone(), key.to_owned(), agent.template.clone());
    tokio::task::spawn_blocking(move || {
        crate::antigravity_agent::launched_commands(&history, &key, template.as_deref(), &home)
    })
    .await
    .unwrap_or_default()
}

/// Keeps the lists right while no app asks for them (`desk::watch_at`): the wakes about Todos look at them too.
/// A session that has ended runs nothing any more.
pub(crate) async fn refresh_all(w: &Workspace, agents: &[Terminal]) {
    for agent in agents {
        if agent.require_live().is_ok() {
            refresh(w, agent).await;
            continue;
        }
        let Some(key) = agent.launch_key() else { continue };
        // Core can list an ended terminal beside the live one of the same launch.
        if agents.iter().any(|other| other.require_live().is_ok() && other.launch_key() == Some(key)) {
            continue;
        }
        let listed = w.history.reader().is_ok_and(|db| of(&db, key).is_ok_and(|saved| !saved.is_empty()));
        if listed && let Ok(db) = w.history.db() {
            let _ = replace(&db, key, &[]);
        }
    }
}

#[derive(Debug, PartialEq)]
struct Shown {
    id: String,
    command: String,
    /// "18:29:09", where the terminal runs.
    clock: Option<String>,
}

/// A command as the bot called for it, with what it said the command is for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Launched {
    pub(crate) command: String,
    pub(crate) summary: Option<String>,
}

impl Shown {
    /// Whether this line shows `command`, whole or cut by the window.
    fn shows(&self, command: &str) -> bool {
        !self.command.is_empty()
            && (command == self.command
                || self.command.strip_suffix('…').is_some_and(|start| {
                    let prefix = start.trim_end();
                    !prefix.is_empty() && command.starts_with(prefix)
                }))
    }

    fn known<'a>(&self, saved: &'a [BackgroundCommand]) -> Option<&'a BackgroundCommand> {
        saved.iter().find(|old| old.id == self.id && self.shows(&old.command))
    }

    /// Whether nothing better is known of it than what its command says.
    fn unexplained(&self, saved: &[BackgroundCommand]) -> bool {
        !self.command.is_empty() && self.known(saved).is_none_or(|old| old.summary == read_from(&old.command))
    }

    /// The whole command and what it does. `launched` has the newest first.
    fn told(&self, saved: &[BackgroundCommand], launched: &[Launched]) -> (String, Option<String>) {
        let as_saved = |old: &BackgroundCommand| (old.command.clone(), old.summary.clone());
        let known = self.known(saved);
        if let Some(old) = known.filter(|_| !self.unexplained(saved)) {
            return as_saved(old);
        }
        let call = launched.iter().find_map(|call| {
            let command = one_line(&call.command, COMMAND_CHARS);
            self.shows(&command).then(|| {
                let summary = own_words(call.summary.as_deref(), &call.command).or_else(|| read_from(&call.command));
                (command, summary)
            })
        });
        call.or_else(|| known.map(as_saved)).unwrap_or_else(|| (self.command.clone(), read_from(&self.command)))
    }
}

/// The commands by the composer of an Antigravity screen. The footer has the number of them: a command without a
/// readable line of its own is listed without its text. `None`: this screen shows no composer.
fn on_screen(screen: &str) -> Option<Vec<Shown>> {
    let mut tail: Vec<&str> = screen.lines().rev().map(str::trim).filter(|line| !line.is_empty()).take(12).collect();
    tail.reverse();
    let count = tail.iter().rev().take(6).find_map(|line| crate::antigravity_agent::running_tasks(line));
    let Some(count) = count else {
        return tail.iter().rev().take(3).any(|line| crate::core::is_composer_footer(line)).then(Vec::new);
    };
    let count = (count as usize).min(MOST);
    let mut lines: Vec<_> = tail.iter().filter_map(|line| task_line(line)).collect();
    // The answer above the composer can quote such a line; the terminal's own stand lowest.
    lines.drain(..lines.len().saturating_sub(count));
    let mut shown: Vec<Shown> = Vec::new();
    for (clock, command) in lines {
        let twins = shown.iter().filter(|other| other.clock.as_deref() == Some(clock)).count();
        let id = if twins == 0 { format!("agy:{clock}") } else { format!("agy:{clock}#{}", twins + 1) };
        shown.push(Shown { id, command, clock: Some(clock.into()) });
    }
    for unnamed in 1..=count - shown.len() {
        shown.push(Shown { id: format!("agy:+{unnamed}"), command: String::new(), clock: None });
    }
    Some(shown)
}

/// `● [18:29:09] cargo test ... running`, or cut short by a narrow window: `● [18:29:09] cargo test --workspa…`.
fn task_line(line: &str) -> Option<(&str, String)> {
    if !crate::core::is_background_task_banner(line) && !line.ends_with('…') {
        return None;
    }
    let rest = line.strip_prefix(['●', '•', '⏺', '▸', '⏵', '◦'])?.trim_start().strip_prefix('[')?;
    let (clock, command) = rest.split_once(']')?;
    let digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    if clock.split(':').count() != 3 || !clock.split(':').all(digits) {
        return None;
    }
    let mut command = command.trim();
    for state in ["(running)", "(background)", " running", " background"] {
        if let Some(cut) = command.strip_suffix(state) {
            command = cut.trim_end();
            command = command.strip_suffix("...").or_else(|| command.strip_suffix('…')).unwrap_or(command).trim_end();
            break;
        }
    }
    Some((clock, one_line(command, COMMAND_CHARS)))
}

/// The latest moment not after `now` at which the clock here showed `clock`.
fn started(db: &Connection, clock: &str, now: i64) -> rusqlite::Result<Option<i64>> {
    for day in ["+0 days", "-1 day"] {
        let at: Option<i64> = db.query_row(
            "SELECT CAST(strftime('%s', date(?1,'unixepoch','localtime',?2) || ' ' || ?3, 'utc') AS INTEGER)",
            params![now / 1000, day, clock],
            |r| r.get(0),
        )?;
        match at {
            None => return Ok(None),
            Some(at) if at <= now / 1000 => return Ok(Some(at * 1000)),
            Some(_) => {}
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn commands(rows: &[BackgroundCommand]) -> Vec<(&str, Option<i64>)> {
        rows.iter().map(|row| (row.command.as_str(), row.started_ms)).collect()
    }

    /// The receipt says when a command started, every Stop which ones still run. A sub-agent is no command.
    #[test]
    fn claude_commands_are_listed_until_a_stop_leaves_them_out() {
        let (_scratch, history) = crate::bots::testing::journal(&["Oskar"]);
        let key = crate::bots::testing::session(&history, "Oskar", "t1");
        let db = history.db().unwrap();
        claude_started(&db, &key, "b1", "npm run\n  dev", None, 1_000).unwrap();
        assert_eq!(commands(&of(&db, &key).unwrap()), [("npm run dev", Some(1_000))]);

        let stop = json!([
            {"id":"b1","type":"shell","status":"running","description":"dev server","command":"npm run dev"},
            {"id":"b2","type":"monitor","status":"running","description":"log","command":"tail -f app.log"},
            {"id":"b3","type":"shell","status":"completed","description":"done","command":"true"},
            {"id":"a1","type":"subagent","status":"running","description":"Review","agent_type":"Explore"},
            {"id":"w1","type":"workflow","status":"running","description":"Audit","name":"audit"}
        ]);
        claude_stopped(&db, &key, Some(&stop)).unwrap();
        assert_eq!(commands(&of(&db, &key).unwrap()), [("npm run dev", Some(1_000)), ("tail -f app.log", None)]);

        claude_stopped(&db, &key, Some(&json!([]))).unwrap();
        assert!(of(&db, &key).unwrap().is_empty());
        // An older Claude Code never says that a command ended.
        claude_started(&db, &key, "b4", "npm run dev", None, 2_000).unwrap();
        claude_stopped(&db, &key, None).unwrap();
        assert!(of(&db, &key).unwrap().is_empty());
        claude_started(&db, "no such launch", "b5", "npm run dev", None, 2_000).unwrap();
    }

    fn summaries(rows: &[BackgroundCommand]) -> Vec<&str> {
        rows.iter().map(|row| row.summary.as_deref().unwrap_or_default()).collect()
    }

    /// #todo-7026: a command is told in the bot's own words, else by what it does. The command itself stays beside it.
    #[test]
    fn a_command_has_the_bots_words_or_else_a_reading_of_it() {
        let (_scratch, history) = crate::bots::testing::journal(&["Oskar"]);
        let key = crate::bots::testing::session(&history, "Oskar", "t1");
        let db = history.db().unwrap();
        let remote = "ssh -o BatchMode=yes mini-m4 'cd ~/app && ./release-preflight.sh'";
        claude_started(&db, &key, "b1", remote, Some("Check the release\n on the Mac mini"), 1_000).unwrap();
        claude_started(&db, &key, "b2", remote, None, 2_000).unwrap();
        // Two lines: read before they become one.
        claude_started(&db, &key, "b3", "make assets\nnpm run dev", Some("  "), 3_000).unwrap();
        let words = ["Check the release on the Mac mini", "Running release-preflight.sh on mini-m4", "Running make assets and npm run dev"];
        let rows = of(&db, &key).unwrap();
        assert_eq!(summaries(&rows), words);
        assert_eq!((rows[0].command.as_str(), rows[2].command.as_str()), (remote, "make assets npm run dev"));

        // A Stop without a description, or with the command in its place, takes no words away.
        let task = |id: &str, command: &str| json!({"id":id,"type":"shell","status":"running","command":command});
        let mut stop = json!([task("b1", remote), task("b2", remote), task("b3", "make assets\nnpm run dev")]);
        stop[1]["description"] = json!("ssh -o BatchMode=yes mini-m4 'cd ~/a…");
        claude_stopped(&db, &key, Some(&stop)).unwrap();
        assert_eq!(summaries(&of(&db, &key).unwrap()), words);
        // New words replace the old ones.
        stop[1]["description"] = json!("Release check");
        claude_stopped(&db, &key, Some(&stop)).unwrap();
        assert_eq!(summaries(&of(&db, &key).unwrap()), [words[0], "Release check", words[2]]);

        let sent = serde_json::to_value(&of(&db, &key).unwrap()[1]).unwrap();
        assert_eq!(sent, json!({"id":"b2","command":remote,"summary":"Release check","started_ms":2_000}));
    }

    /// The column came later than the table. An older server writes rows without it.
    #[test]
    fn a_list_of_an_older_server_is_read() {
        let (_scratch, history) = crate::bots::testing::journal(&["Oskar"]);
        let key = crate::bots::testing::session(&history, "Oskar", "t1");
        let db = history.db().unwrap();
        db.execute_batch("ALTER TABLE background_commands DROP COLUMN summary").unwrap();
        for _ in 0..2 {
            crate::history::migrate(&db, None).unwrap();
        }
        db.execute(
            "INSERT INTO background_commands(launch,id,command) SELECT id,'b1','cd app && cargo test' FROM journal WHERE launch_key=?1",
            [&key],
        ).unwrap();
        db.execute(
            "INSERT INTO background_commands(launch,id,command) SELECT id,'b2','' FROM journal WHERE launch_key=?1",
            [&key],
        ).unwrap();
        let rows = of(&db, &key).unwrap();
        assert_eq!(rows.iter().map(|row| row.summary.as_deref()).collect::<Vec<_>>(), [Some("Running cargo test"), None]);
    }

    /// The terminal has the command only, cut by its window. The log of the session has the rest.
    #[test]
    fn antigravity_lines_get_the_words_of_the_call_that_started_them() {
        let line = |command: &str| Shown { id: "agy:17:44:02".into(), command: command.into(), clock: Some("17:44:02".into()) };
        let call = |command: &str, summary: Option<&str>| Launched { command: command.into(), summary: summary.map(Into::into) };
        let whole = "ssh mini-m4 ./release-preflight.sh";
        let calls = [call("ssh mini-m4\n ./release-preflight.sh", Some("Check the release")), call(whole, Some("An older try")), call("make", None)];
        let told = |line: &Shown, saved: &[BackgroundCommand], calls: &[Launched]| line.told(saved, calls);
        let words = |command: &str, summary: &str| (command.to_owned(), Some(summary.to_owned()));

        let cut = line("ssh mini-m4 ./rel…");
        assert!(cut.unexplained(&[]));
        assert_eq!(told(&cut, &[], &calls), words(whole, "Check the release"));
        assert_eq!(told(&line("make"), &[], &calls), words("make", "Running make"));
        assert_eq!(told(&cut, &[], &[]), words("ssh mini-m4 ./rel…", "Running rel… on mini-m4"));

        // Known by now: the log is not read again, and nothing gets lost when it has moved on.
        let saved = |command: &str, summary: &str| [BackgroundCommand {
            id: "agy:17:44:02".into(), command: command.into(), summary: Some(summary.into()), started_ms: None,
        }];
        let known = saved(whole, "Check the release");
        assert!(!cut.unexplained(&known));
        assert_eq!(told(&cut, &known, &[]), words(whole, "Check the release"));
        let read = saved(whole, "Running release-preflight.sh on mini-m4");
        assert!(cut.unexplained(&read));
        assert_eq!(told(&cut, &read, &[]), words(whole, "Running release-preflight.sh on mini-m4"));
        // Another command of the same second, a day later.
        assert_eq!(told(&line("make"), &known, &[]), words("make", "Running make"));
        let unnamed = Shown { id: "agy:+1".into(), command: String::new(), clock: None };
        assert!(!unnamed.unexplained(&[]));
        assert_eq!(told(&unnamed, &[], &calls), (String::new(), None));
    }

    #[test]
    fn a_known_command_keeps_its_first_start() {
        let (_scratch, history) = crate::bots::testing::journal(&["Oskar"]);
        let key = crate::bots::testing::session(&history, "Oskar", "t1");
        let db = history.db().unwrap();
        let row = |command: &str, started_ms| BackgroundCommand {
            id: "agy:18:29:09".into(), command: command.into(), summary: None, started_ms,
        };
        replace(&db, &key, &[row("cargo te…", Some(5_000))]).unwrap();
        replace(&db, &key, &[row("cargo test", Some(86_405_000))]).unwrap();
        assert_eq!(commands(&of(&db, &key).unwrap()), [("cargo test", Some(5_000))]);
        replace(&db, &key, &[]).unwrap();
        assert!(of(&db, &key).unwrap().is_empty());
    }

    const RULE: &str = "────────────────────────────────────────";

    fn screen(lines: &str, footer: &str) -> String {
        format!("I started the dev server in the background.\n{RULE}\n>\n{RULE}\n{lines}  {footer}\n")
    }

    #[test]
    fn antigravity_commands_are_read_beside_the_composer() {
        let read = |screen: &str| on_screen(screen).map(|shown| {
            shown.into_iter().map(|line| (line.id, line.command)).collect::<Vec<_>>()
        });
        let line = |id: &str, command: &str| (id.to_owned(), command.to_owned());
        assert_eq!(
            read(&screen("● [18:29:09] npm run dev ... running\n● [18:29:09] npm run css (running)\n",
                         "esc to cancel · 2 task(s) · /tasks    auto · Gemini 4 Neon · high")).unwrap(),
            [line("agy:18:29:09", "npm run dev"), line("agy:18:29:09#2", "npm run css")]
        );
        // One line is cut by the window and one has no line at all.
        assert_eq!(
            read(&screen("● [17:44:02] ssh mini-m4 very-long-comm…\n", "? for shortcuts · 2 tasks · /tasks")).unwrap(),
            [line("agy:17:44:02", "ssh mini-m4 very-long-comm…"), line("agy:+1", "")]
        );
        // A quoted line in the answer is not one more command.
        let quoted = format!("● [10:00:00] old job ... running\n{}",
                             screen("● [18:29:09] npm run dev ... running\n", "? for shortcuts · 1 task(s) · /tasks"));
        assert_eq!(read(&quoted).unwrap(), [line("agy:18:29:09", "npm run dev")]);
        assert!(read(&screen("", "? for shortcuts    auto · Gemini 4 Neon · high")).unwrap().is_empty());
        assert_eq!(read("Loading…\n"), None, "no composer: nothing is known");
    }

    #[test]
    fn a_time_of_day_is_the_last_one_that_passed() {
        let db = Connection::open_in_memory().unwrap();
        let now = 1_766_900_000_000;
        for ago in [0, 3_600, 23 * 3_600] {
            let clock: String = db.query_row("SELECT strftime('%H:%M:%S',?1,'unixepoch','localtime')",
                                             [now / 1000 - ago], |r| r.get(0)).unwrap();
            assert_eq!(started(&db, &clock, now).unwrap(), Some(now - ago * 1000), "{clock}");
        }
        assert_eq!(started(&db, "99:99:99", now).unwrap(), None);
    }
}
