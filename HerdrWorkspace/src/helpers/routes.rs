//! Why each helper runs on its model and how it ended (`helper_routes`), and the report made from it.

use super::{matrix::Kind, policy::Difficulty, salvage};
use crate::{ai_quota::PoolState, history::{History, StoreError}};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS helper_routes (
        launch INTEGER PRIMARY KEY REFERENCES journal(id) ON DELETE CASCADE,
        source TEXT NOT NULL, kind TEXT, difficulty TEXT NOT NULL, effort TEXT, config_rev INTEGER,
        choice_rank INTEGER, skipped TEXT, would_pick TEXT, pool TEXT, pool_week INTEGER, pool_5h INTEGER,
        author_provider TEXT, reviewed_launch INTEGER, created_ms INTEGER NOT NULL,
        finish TEXT, verdict TEXT, ended_ms INTEGER, pool_projected REAL, pick_reason TEXT
    );
    CREATE INDEX IF NOT EXISTS helper_routes_open ON helper_routes(launch) WHERE finish IS NULL;
    CREATE INDEX IF NOT EXISTS helper_routes_by_time ON helper_routes(created_ms);";

/// Creates the table, and gives one made before the quota was projected the columns it lacks.
pub(crate) fn prepare(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    for (column, holds) in [("pool_projected", "REAL"), ("pick_reason", "TEXT")] {
        let known = db.prepare("SELECT 1 FROM pragma_table_info('helper_routes') WHERE name=?1")?.exists([column])?;
        match (!known).then(|| db.execute_batch(&format!("ALTER TABLE helper_routes ADD COLUMN {column} {holds}"))) {
            // Another process that opened the database at the same moment was first.
            Some(Err(error)) if !error.to_string().contains("duplicate column") => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Route {
    /// `kind`, `difficulty`, `bot_pin` or `review`.
    pub(super) source: &'static str,
    pub(super) kind: Option<Kind>,
    pub(super) effort: Option<String>,
    pub(super) config_rev: Option<i64>,
    pub(super) choice_rank: Option<i64>,
    pub(super) skipped: Option<String>,
    /// While the matrix is off: the model it would have picked.
    pub(super) would_pick: Option<String>,
    /// Why the matrix picks its model (`matrix::Pick::reason`), in the trial too.
    pub(super) pick_reason: Option<String>,
    pub(super) pool: Option<PoolState>,
    pub(super) author_provider: Option<String>,
    pub(super) reviewed_launch: Option<i64>,
}

pub(super) fn save(db: &Connection, launch: i64, difficulty: Difficulty, route: &Route, at: i64) -> rusqlite::Result<()> {
    let pool = route.pool.as_ref();
    db.execute(
        "INSERT INTO helper_routes (launch,source,kind,difficulty,effort,config_rev,choice_rank,skipped,would_pick,
             pool,pool_week,pool_5h,author_provider,reviewed_launch,created_ms,pool_projected,pick_reason)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        params![
            launch, route.source, route.kind.map(Kind::name), difficulty.name(), route.effort, route.config_rev,
            route.choice_rank, route.skipped, route.would_pick,
            // A pool without a recent reading is saved as unknown, not as one with room.
            pool.map(|pool| if pool.unknown { "unknown" } else { pool.pool.as_deref().unwrap_or("unknown") }),
            pool.and_then(|pool| pool.week), pool.and_then(|pool| pool.five_hour),
            route.author_provider, route.reviewed_launch, at,
            pool.and_then(|pool| pool.projected_pct), route.pick_reason
        ],
    )?;
    Ok(())
}

/// Saves how a helper ended: `timeout`, `budget` or `killed`. The first ending counts.
pub(super) fn finish(db: &Connection, key: &str, finish: &str, now: i64) {
    let saved = db.execute(
        "UPDATE helper_routes SET finish=?2, ended_ms=?3,
             verdict=CASE WHEN (SELECT is_review FROM helpers h WHERE h.launch=helper_routes.launch)=1 THEN 'none' END
         WHERE launch IN (SELECT id FROM journal WHERE launch_key=?1) AND finish IS NULL",
        params![key, finish, now],
    );
    if let Err(error) = saved {
        eprintln!("Could not record how a helper ended: {error}");
    }
}

/// The first line of a review that gives a verdict.
fn verdict(text: &str) -> &'static str {
    text.lines()
        .filter_map(|line| line.trim_start_matches(|c: char| !c.is_alphanumeric()).split(|c: char| !c.is_alphanumeric()).next())
        .find_map(|word| ["PASS", "CONCERNS", "FAIL"].into_iter().find(|verdict| *verdict == word))
        .unwrap_or("none")
}

/// Records the ending of every helper that has answered or whose task was never sent.
pub(super) fn settle(history: &History) -> Result<(), StoreError> {
    let db = history.db()?;
    let ended: Vec<(i64, bool, String, i64, Option<String>, Option<String>, Option<i64>)> = db
        .prepare_cached(
            "SELECT r.launch,h.is_review,j.state,j.at_ms,a.text,a.detail,a.at_ms
             FROM helper_routes r JOIN helpers h ON h.launch=r.launch JOIN journal j ON j.id=r.launch
             LEFT JOIN journal a ON a.id=(SELECT min(id) FROM helper_replies WHERE reply_for=j.launch_key AND id>j.id)
             WHERE r.finish IS NULL AND (a.id IS NOT NULL OR j.state='not_sent')",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (launch, review, state, sent, text, source, answered) in ended {
        let finish = match (state.as_str(), source.as_deref()) {
            _ if text.is_none() => "not_sent",
            (_, Some(salvage::SOURCE)) => "timeout",
            (_, Some(salvage::SOURCE_CLOSED)) => "killed",
            _ => "answered",
        };
        let verdict = review.then(|| if finish == "answered" { verdict(text.as_deref().unwrap_or_default()) } else { "none" });
        db.execute(
            "UPDATE helper_routes SET finish=?2,verdict=?3,ended_ms=?4 WHERE launch=?1 AND finish IS NULL",
            params![launch, finish, verdict, answered.unwrap_or(sent)],
        )?;
    }
    Ok(())
}

/// Starts of the last `days` days per kind, difficulty and model, and review verdicts per reviewer and author.
pub(super) fn report(db: &Connection, days: i64, now: i64) -> rusqlite::Result<Value> {
    #[derive(Default)]
    struct Group {
        starts: i64, not_first: i64, busier_skipped: i64, projected: Vec<f64>, ended: i64, answered: i64,
        minutes: Vec<f64>, tokens: i64, measured: i64,
    }
    let since = now.saturating_sub(days.saturating_mul(24 * 3_600_000));
    let mut groups: BTreeMap<(String, String, String), Group> = BTreeMap::new();
    let mut verdicts: BTreeMap<(String, String), BTreeMap<String, i64>> = BTreeMap::new();
    let mut query = db.prepare(
        "SELECT coalesce(r.kind,'none'),r.difficulty,h.model,r.source,r.choice_rank,r.finish,r.verdict,r.created_ms,r.ended_ms,
                coalesce(r.author_provider,'unknown'),
                json_extract(CASE WHEN json_valid(j.session_usage) THEN j.session_usage END,'$.total_tokens'),
                r.skipped,r.pool_projected
         FROM helper_routes r JOIN helpers h ON h.launch=r.launch JOIN journal j ON j.id=r.launch
         WHERE r.created_ms>=?1",
    )?;
    let mut rows = query.query([since])?;
    while let Some(row) = rows.next()? {
        let model: String = row.get(2)?;
        let finish: Option<String> = row.get(5)?;
        if row.get::<_, String>(3)? == "review" {
            if let Some(verdict) = row.get::<_, Option<String>>(6)? {
                *verdicts.entry((model, row.get(9)?)).or_default().entry(verdict).or_default() += 1;
            }
            continue;
        }
        let group = groups.entry((row.get(0)?, row.get(1)?, model)).or_default();
        group.starts += 1;
        group.not_first += i64::from(row.get::<_, Option<i64>>(4)?.is_some_and(|rank| rank > 1));
        // `matrix::Skipped`: an equally good model was passed over because more of its quota will be used.
        group.busier_skipped += i64::from(row.get::<_, Option<String>>(11)?.is_some_and(|skipped| skipped.contains(r#""why":"busier""#)));
        group.projected.extend(row.get::<_, Option<f64>>(12)?);
        if let Some(finish) = finish {
            group.ended += 1;
            if finish == "answered" {
                group.answered += 1;
                if let Some(ended) = row.get::<_, Option<i64>>(8)? {
                    group.minutes.push((ended - row.get::<_, i64>(7)?) as f64 / 60_000.0);
                }
            }
        }
        if let Some(tokens) = row.get::<_, Option<i64>>(10)? {
            group.tokens += tokens;
            group.measured += 1;
        }
    }
    let share = |part: i64, of: i64| (of > 0).then(|| part as f64 / of as f64);
    let helpers: Vec<_> = groups.into_iter().map(|((kind, difficulty, model), mut group)| {
        group.minutes.sort_by(f64::total_cmp);
        let median = match group.minutes.len() {
            0 => None,
            n if n % 2 == 1 => Some(group.minutes[n / 2]),
            n => Some((group.minutes[n / 2 - 1] + group.minutes[n / 2]) / 2.0),
        };
        json!({"kind": kind, "difficulty": difficulty, "model": model, "starts": group.starts,
            "not_first_choice": share(group.not_first, group.starts), "ended": group.ended,
            "busier_equal_skipped": share(group.busier_skipped, group.starts),
            "mean_projected_pct": (!group.projected.is_empty())
                .then(|| group.projected.iter().sum::<f64>() / group.projected.len() as f64),
            "finish_rate": share(group.answered, group.ended), "median_minutes": median,
            "tokens": group.tokens, "with_tokens": group.measured})
    }).collect();
    let reviews: Vec<_> = verdicts.into_iter()
        .map(|((reviewer, author), counts)| json!({"reviewer": reviewer, "author_provider": author, "verdicts": counts}))
        .collect();
    Ok(json!({"days": days, "helpers": helpers, "reviews": reviews}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_ending_and_verdict_is_recorded_once() {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        // `helpers.parent_key` refers to the parent's launch.
        history.db().unwrap().execute(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES('p','core','p',1,'p','task','sent','Lead',1000)", []).unwrap();
        let start = |key: &str, state: &str, review: bool| {
            let db = history.db().unwrap();
            let id: i64 = db.query_row(
                "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES(?1,'core',?1,1,?1,'task',?2,'Do it',1000) RETURNING id",
                params![key, state], |row| row.get(0)).unwrap();
            db.execute("INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review) VALUES(?1,'p',?2,'medium','swarmhub-claude','opus',?3)",
                params![id, key, review]).unwrap();
            let route = Route { source: if review { "review" } else { "kind" }, kind: (!review).then_some(Kind::Coding), choice_rank: Some(2), ..Route::default() };
            save(&db, id, Difficulty::Medium, &route, 1000).unwrap();
            id
        };
        let answered = start("answered", "sent", false);
        let review = start("review", "sent", true);
        let ids = [start("timeout", "sent", false), start("budget", "sent", false), start("killed", "sent", false)];
        start("unsent", "not_sent", false);
        start("open", "sent", false);
        crate::history::publish_reply(history.file(), "answered", "Claude", "Done", Some("a")).unwrap();
        crate::history::publish_reply(history.file(), "review", "Claude", "I read it.\n**CONCERNS** one\nPASS", Some("r")).unwrap();
        for (key, id) in ["timeout", "budget", "killed"].into_iter().zip(ids) {
            assert!(salvage::save(&history, key, id, "Stopped").unwrap());
            finish(&history.db().unwrap(), key, key, 61_000);
        }
        settle(&history).unwrap();
        settle(&history).unwrap();
        let db = history.db().unwrap();
        let ended = |key: &str| db.query_row(
            "SELECT finish,verdict FROM helper_routes WHERE launch=(SELECT id FROM journal WHERE launch_key=?1)", [key],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?))).unwrap();
        for key in ["answered", "timeout", "budget", "killed"] {
            assert_eq!(ended(key), (Some(key.to_owned()), None));
        }
        assert_eq!(ended("review"), (Some("answered".into()), Some("CONCERNS".into())));
        assert_eq!((ended("unsent").0.as_deref(), ended("open").0), (Some("not_sent"), None));
        assert!(answered < review);
        let report = report(&db, 14, 2000).unwrap();
        assert_eq!(report["helpers"][0]["starts"], 6);
        assert_eq!(report["helpers"][0]["finish_rate"], 0.2);
        assert_eq!(report["reviews"][0]["verdicts"]["CONCERNS"], 1);
        assert_eq!(["Looks fine", "FAILED", "- FAIL: x"].map(verdict), ["none", "none", "FAIL"]);
    }

    #[test]
    fn a_helpers_ending_is_recorded_when_another_journal_row_has_its_key() {
        // The journal keeps `launch_key` unique, so these tables leave that out: the ending may not depend on it.
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE journal(id INTEGER PRIMARY KEY, launch_key TEXT);
             CREATE TABLE helpers(launch INTEGER PRIMARY KEY, is_review INTEGER NOT NULL);
             INSERT INTO journal VALUES(1,'same'),(2,'same'),(3,'other');
             INSERT INTO helpers VALUES(2,1),(3,0);",
        ).unwrap();
        prepare(&db).unwrap();
        for launch in [2, 3] {
            save(&db, launch, Difficulty::Medium, &Route { source: "review", ..Route::default() }, 1000).unwrap();
        }
        finish(&db, "same", "timeout", 5000);
        finish(&db, "same", "killed", 6000);
        let ended = |launch: i64| db.query_row(
            "SELECT finish,verdict,ended_ms FROM helper_routes WHERE launch=?1", [launch],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<i64>>(2)?))).unwrap();
        assert_eq!(ended(2), (Some("timeout".into()), Some("none".into()), Some(5000)));
        assert_eq!(ended(3), (None, None, None), "another helper is still open");
    }

    #[test]
    fn the_report_says_how_often_an_equal_model_was_busier() {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES('p','core','p',1,'p','task','sent','Lead',1000)", []).unwrap();
        let start = |key: &str, projected: Option<f64>, skipped: &str| {
            let id: i64 = db.query_row(
                "INSERT INTO journal(launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES(?1,'core',?1,1,?1,'task','sent','Do it',1000) RETURNING id",
                [key], |row| row.get(0)).unwrap();
            db.execute("INSERT INTO helpers(launch,parent_key,name,difficulty,template,model,is_review) VALUES(?1,'p',?2,'medium','swarmhub-claude','opus',0)",
                params![id, key]).unwrap();
            let route = Route {
                source: "kind", kind: Some(Kind::Coding), choice_rank: Some(1), skipped: Some(skipped.to_owned()),
                pick_reason: Some("1st choice".into()),
                pool: Some(PoolState {
                    pool: Some("Claude".into()), level: crate::ai_quota::PoolLevel::Ok, unknown: projected.is_none(),
                    week: None, five_hour: None, projected_pct: projected, resets_ms: None,
                }),
                ..Route::default()
            };
            save(&db, id, Difficulty::Medium, &route, 1000).unwrap();
        };
        start("one", Some(20.0), r#"[{"model":"neon-high","why":"busier","projected_pct":140.0}]"#);
        start("two", Some(50.0), "[]");
        start("three", None, r#"[{"model":"neon-high","why":"near"}]"#);
        start("four", None, "[]");
        let saved: (Option<f64>, Option<String>) = db.query_row(
            "SELECT pool_projected,pick_reason FROM helper_routes ORDER BY launch LIMIT 1", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(saved, (Some(20.0), Some("1st choice".into())));
        let report = report(&db, 14, 2000).unwrap();
        let coding = &report["helpers"][0];
        assert_eq!((&coding["starts"], &coding["busier_equal_skipped"], &coding["mean_projected_pct"]), (&json!(4), &json!(0.25), &json!(35.0)));
    }

    #[test]
    fn a_table_from_before_the_projection_gets_its_columns() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE helper_routes (launch INTEGER PRIMARY KEY, source TEXT NOT NULL, created_ms INTEGER NOT NULL, finish TEXT);
             INSERT INTO helper_routes VALUES(1,'kind',5,NULL);",
        ).unwrap();
        for _ in 0..2 {
            prepare(&db).unwrap();
        }
        let row: (String, Option<f64>, Option<String>) = db.query_row(
            "SELECT source,pool_projected,pick_reason FROM helper_routes", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(row, ("kind".into(), None, None));
    }
}
