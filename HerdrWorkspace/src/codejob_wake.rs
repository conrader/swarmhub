//! Tells a bot when an sb-codejob job it started on this host has ended.
//!
//! sb-codejob's own completion webhook goes to whatever `wake.env` names, which need not reach the
//! workspace bot at all. The workspace reads the status files sb-codejob writes under its work root
//! (`<root>/<bot name>/<stamp>-<slug>.json`) and posts each finished job to its bot's chat once.

use crate::{
    bots::{self, rules},
    history::{History, now},
};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const SWEEP: Duration = Duration::from_secs(15);
/// Jobs that ended before the first sweep, or longer ago than this, are history, not news.
const RECENT_MS: i64 = 3 * 86_400_000;
/// A job whose supervisor never recorded its wake (killed host, crash) is still reported after this.
const WAKE_GRACE_MS: i64 = 20 * 60_000;
const MAX_STATUS: u64 = 256 * 1024;
const MAX_TAIL: usize = 2_000;
const MAX_FIELD_BYTES: usize = 512;
const SINCE: &str = "codejob_wake_since";
const SEEN: &str = "codejob_wake:";

pub(crate) fn start(history: History) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let history = history.clone();
            let Some(root) = work_root() else { continue };
            match tokio::task::spawn_blocking(move || sweep(&history, &root, now())).await {
                Ok(Ok(true)) => bots::desk::kick(),
                Ok(Ok(false)) => {}
                Ok(Err(error)) => eprintln!("Could not tell a bot its sb-codejob job ended: {error:?}"),
                Err(_) => {}
            }
        }
    });
}

fn work_root() -> Option<PathBuf> {
    std::env::var_os("SB_CODEJOB_WORKROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("work")))
        .filter(|p| p.is_dir())
}

#[derive(Deserialize)]
struct Status {
    tool: Option<String>,
    ended: Option<String>,
    exit_code: Option<i64>,
    minutes: Option<f64>,
    log: Option<String>,
    workdir: Option<String>,
    label: Option<String>,
    wake: Option<String>,
    wake_reason: Option<String>,
    review: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    summary_tail: Option<String>,
}

struct Ended {
    key: String,
    bot: String,
    ended_ms: i64,
    text: String,
}

fn norm(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn status_name(name: &str) -> bool {
    let b = name.as_bytes();
    name.len() > 22
        && name.ends_with(".json")
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && &b[15..17] == b"Z-"
        && b[17..b.len() - 5]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// The last `max` characters, cut at a line start when one is near.
fn tail(text: &str, max: usize) -> &str {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let start = text.char_indices().nth(count - max).map_or(0, |(i, _)| i);
    let cut = &text[start..];
    cut.find('\n').filter(|i| *i < 200).map_or(cut, |i| &cut[i + 1..])
}

/// Status metadata occupies one bounded line per field, leaving room for the end of the log.
fn field(raw: &str) -> String {
    let line = clean(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() <= MAX_FIELD_BYTES { return line; }
    format!("{}…", &line[..line.floor_char_boundary(MAX_FIELD_BYTES - '…'.len_utf8())])
}

fn message(file: &str, s: &Status) -> String {
    let label = field(s.label.as_deref().unwrap_or_default());
    let slug = if label.is_empty() { &file[17..file.len() - 5] } else { &label };
    let outcome = match s.exit_code {
        Some(0) => "succeeded (exit 0)".to_owned(),
        Some(code) => format!("failed (exit {code})"),
        None => "ended without an exit code".to_owned(),
    };
    let mut text = format!("[From SwarmHub] Your sb-codejob job {slug} {outcome}");
    if let Some(minutes) = s.minutes {
        text.push_str(&format!(" after {minutes:.1} min"));
    }
    text.push('.');
    match s.wake_reason.as_deref() {
        Some("review_fail") => text.push_str(" Its review failed or raised concerns."),
        Some("then_fail") => text.push_str(" Its follow-up command (--then) failed."),
        _ => {}
    }
    if let Some(review) = s.review.as_deref().filter(|r| !matches!(*r, "none" | "")) {
        text.push_str(&format!(" Review: {}.", field(review)));
    }
    if let Some(workdir) = &s.workdir {
        text.push_str(&format!("\nWorkdir: {}", field(workdir)));
    }
    if let Some(log) = &s.log {
        text.push_str(&format!("\nLog: {}", field(log)));
    }
    text.push_str(
        "\nRead its result, carry on with what it was for, and tell the person about any changes that matter.",
    );
    if let Some(summary) = s.payload.as_ref().and_then(|p| p.summary_tail.as_deref()) {
        let summary = clean(summary);
        let summary = tail(summary.trim(), MAX_TAIL);
        if !summary.is_empty() {
            text.push_str(&format!(
                "\n\nLast lines of its log (secrets redacted, up to 2,000 characters):\n{summary}"
            ));
        }
    }
    text
}

fn read_status(path: &Path) -> Option<Status> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_STATUS {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Finished jobs under `root`, for folders named after a bot.
fn ended(root: &Path, bots: &[bots::Bot], since: i64, at: i64) -> Vec<Ended> {
    let mut found = Vec::new();
    let Ok(folders) = fs::read_dir(root) else {
        return found;
    };
    for folder in folders.flatten() {
        if !folder.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = folder.file_name();
        let key = norm(&name.to_string_lossy());
        let key = key.strip_suffix("caretaker").filter(|k| !k.is_empty()).unwrap_or(&key);
        let Some(bot) = bots
            .iter()
            .find(|b| norm(&b.name) == key || norm(&b.agent_name) == key)
        else {
            continue;
        };
        let Ok(files) = fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.flatten().take(16_384) {
            let file_name = file.file_name();
            let Some(file_name) = file_name.to_str() else { continue };
            if !status_name(file_name) {
                continue;
            }
            let Some(status) = read_status(&file.path()) else { continue };
            if status.tool.as_deref() != Some("sb-codejob") {
                continue;
            }
            let Some(ended_ms) = status
                .ended
                .as_deref()
                .and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok())
                .map(|e| e.timestamp_millis())
            else {
                continue;
            };
            if ended_ms <= since || ended_ms < at - RECENT_MS {
                continue;
            }
            // The supervisor records its wake after any review and --then step; report the whole chain.
            if status.wake.is_none() && ended_ms > at - WAKE_GRACE_MS {
                continue;
            }
            let digest = Sha256::digest(file.path().as_os_str().as_encoded_bytes());
            let key = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
            found.push(Ended {
                key,
                bot: bot.id.clone(),
                ended_ms,
                text: message(file_name, &status),
            });
        }
    }
    found.sort_by_key(|e| e.ended_ms);
    found
}

/// Posts each newly finished job to its bot once. True when something was posted.
pub(crate) fn sweep(history: &History, root: &Path, at: i64) -> Result<bool, crate::history::StoreError> {
    let (since, bots) = {
        let db = history.db()?;
        let since: Option<i64> = db
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM bot_state WHERE key=?1",
                [SINCE],
                |row| row.get(0),
            )
            .optional()?;
        (since, bots::all(&db)?)
    };
    let Some(since) = since else {
        // First run: jobs that ended before the workspace watched are not news.
        bots::write(history, |ctx| {
            ctx.db.execute(
                "INSERT OR IGNORE INTO bot_state (key,value) VALUES (?1,?2)",
                params![SINCE, at],
            )
        })?;
        return Ok(false);
    };
    if bots.is_empty() {
        return Ok(false);
    }
    let jobs = ended(root, &bots, since, at);
    if jobs.is_empty() {
        return Ok(false);
    }
    bots::write(history, |ctx| {
        let mut posted = false;
        for job in &jobs {
            let seen = format!("{SEEN}{}", job.key);
            let fresh = ctx.db.execute(
                "INSERT OR IGNORE INTO bot_state (key,value) VALUES (?1,?2)",
                params![seen, job.ended_ms],
            )? == 1;
            if fresh {
                rules::post(
                    ctx,
                    rules::Post {
                        bot: &job.bot,
                        text: &job.text,
                        cause: "outcome",
                        ..Default::default()
                    },
                )?;
                posted = true;
            }
        }
        ctx.db.execute(
            "DELETE FROM bot_state WHERE key LIKE 'codejob\\_wake:%' ESCAPE '\\'
             AND CAST(value AS INTEGER) < ?1",
            [at - 2 * RECENT_MS],
        )?;
        Ok(posted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    const T0: i64 = 1_796_090_000_000;

    fn job(dir: &Path, file: &str, body: serde_json::Value) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(file), serde_json::to_vec(&body).unwrap()).unwrap();
    }

    fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    }

    fn outbox(history: &History) -> Vec<(String, String, String)> {
        let db = history.db().unwrap();
        let mut rows = db.prepare("SELECT bot,cause,text FROM bot_outbox ORDER BY id").unwrap();
        rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_finished_job_reaches_its_bot_once_and_old_or_running_jobs_do_not() {
        let (scratch, history) = testing::journal(&["SwarmHub", "Infra"]);
        let swarm = testing::bot(&history, "SwarmHub").id;
        let infra = testing::bot(&history, "Infra").id;
        let root = scratch.path().join("work");
        fs::create_dir_all(&root).unwrap();

        // The first sweep only records when watching started.
        assert!(!sweep(&history, &root, T0).unwrap());

        let done = json!({"tool":"sb-codejob","ended":iso(T0 + 60_000),"exit_code":0,"minutes":6.7,
            "label":"rel-sign","log":"/w/SwarmHub/x.log","workdir":"/w/SwarmHub/rel","wake":"HTTP 200",
            "payload":{"summary_tail":"line one\nBLOCKED for publication."}});
        job(&root.join("SwarmHub"), "20261201T024456Z-rel-sign.json", done);
        job(&root.join("SwarmHub"), "20261201T024457Z-before.json",
            json!({"tool":"sb-codejob","ended":iso(T0 - 1_000),"exit_code":0,"wake":"HTTP 200"}));
        job(&root.join("SwarmHub"), "20261201T024458Z-running.json",
            json!({"tool":"sb-codejob","ended":null,"exit_code":null}));
        job(&root.join("SwarmHub"), "20261201T024459Z-reviewing.json",
            json!({"tool":"sb-codejob","ended":iso(T0 + 61_000),"exit_code":0}));
        job(&root.join("InfraCaretaker"), "20261201T024500Z-disk.json",
            json!({"tool":"sb-codejob","ended":iso(T0 + 62_000),"exit_code":3,"wake":"dormant"}));
        job(&root.join("Stranger"), "20261201T024501Z-x.json",
            json!({"tool":"sb-codejob","ended":iso(T0 + 62_000),"exit_code":0,"wake":"HTTP 200"}));
        job(&root.join("SwarmHub"), "notes.json",
            json!({"tool":"sb-codejob","ended":iso(T0 + 62_000),"exit_code":0,"wake":"HTTP 200"}));

        assert!(sweep(&history, &root, T0 + 120_000).unwrap());
        let posted = outbox(&history);
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert_eq!(posted[0].0, swarm);
        assert_eq!(posted[0].1, "outcome");
        assert!(posted[0].2.contains("rel-sign succeeded (exit 0) after 6.7 min"), "{}", posted[0].2);
        assert!(posted[0].2.contains("BLOCKED for publication."));
        assert_eq!(posted[1].0, infra);
        assert!(posted[1].2.contains("disk failed (exit 3)"), "{}", posted[1].2);

        // Nothing twice.
        assert!(!sweep(&history, &root, T0 + 135_000).unwrap());
        assert_eq!(outbox(&history).len(), 2);

        // A job whose wake never got recorded is still reported once the grace period passes.
        assert!(sweep(&history, &root, T0 + 61_000 + WAKE_GRACE_MS + 1).unwrap());
        let posted = outbox(&history);
        assert_eq!(posted.len(), 3);
        assert!(posted[2].2.contains("reviewing succeeded"));
    }

    #[test]
    fn sleeping_preserves_finished_codejob_until_wake() {
        let (scratch, history) = testing::journal(&["Owner"]);
        let owner = testing::bot(&history, "Owner");
        let root = scratch.path().join("work");
        let at = crate::history::now();
        assert!(!sweep(&history, &root, at - 1).unwrap());
        testing::set_sleeping(&history.db().unwrap(), &owner, true, at).unwrap();
        job(&root.join(&owner.name), "20261201T024456Z-result.json",
            json!({"tool":"sb-codejob","ended":iso(at),"exit_code":0,"wake":"done"}));
        assert!(sweep(&history, &root, at + 1).unwrap());
        assert!(!sweep(&history, &root, at + 2).unwrap());
        let wake = at + 7 * 86_400_000;
        testing::at(&history, wake, &bots::Settings::default(), |ctx| {
            assert_eq!(rules::give_up(ctx)?, 0);
            testing::set_sleeping(ctx.db, &owner, false, ctx.now)?;
            let ready: i64 = ctx.db.query_row("SELECT count(*) FROM bot_outbox WHERE bot=?1
                AND cause='outcome' AND state='pending' AND give_up_ms>?2", params![owner.id, wake], |r| r.get(0))?;
            assert_eq!(ready, 1);
            Ok(())
        });
    }

    #[test]
    fn wake_cleans_metadata_and_preserves_a_bounded_unicode_tail() {
        let huge = "🦀".repeat(12_000);
        let status = serde_json::from_value(json!({"label":"  CI\u{1b}\n check ", "review":huge, "workdir":huge,
            "log":huge, "exit_code":0, "payload":{"summary_tail":format!("{huge}END")}})).unwrap();
        let wake = message("20261201T024456Z-ci.json", &status);
        assert!(wake.contains("CI check succeeded") && wake.contains("tell the person"));
        assert!(!wake.contains("Konrad") && !wake.contains('\u{1b}'));
        assert!(wake.ends_with("END") && wake.len() < 11_000);
        assert!(crate::core::validate_task(&wake).is_ok());
    }

    #[test]
    fn the_tail_keeps_the_end_and_starts_on_a_line() {
        let text = format!("{}\nlast line", "x".repeat(3_000));
        assert_eq!(tail(&text, 20), "last line");
        assert_eq!(tail("short", 20), "short");
    }

    use serde_json::json;
}
