//! Sibling-outcome coalescing for `bot_outbox`.
//!
//! When a bot fans out multiple parallel outbound `ask` / `handoff` / `helper` tasks, returning
//! `outcome` rows can arrive seconds apart. While at least one sibling is still open/in-flight,
//! non-urgent outcomes are held up to `window_ms()` (default 30s, clamped to 45s, 0 disables)
//! anchored to the *earliest* currently held outcome for that bot so repeated arrivals can never
//! starve delivery. When the last sibling settles (or a human turn / urgent outcome arrives),
//! all held outcomes flush immediately together in one turn via `bot_outbox_rides`.

use super::{Ctx, notes, rules};
use rusqlite::{Connection, params};
use std::collections::HashSet;

pub(crate) const DEFAULT_COALESCE_MS: i64 = 30_000;
pub(crate) const MAX_COALESCE_MS: i64 = 45_000;
pub(crate) const ENV_COALESCE_MS: &str = "SWARMHUB_OUTCOME_COALESCE_MS";

// SQLite's default trim removes only ASCII spaces. Match Rust str::trim (same set as helper_followups).
const WHITESPACE: &str = " \t\n\r\x0b\x0c\u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";

/// Parses `SWARMHUB_OUTCOME_COALESCE_MS` into `[0, MAX_COALESCE_MS]`, defaulting to `DEFAULT_COALESCE_MS`.
pub(crate) fn parse_window_ms(raw: Option<&str>) -> i64 {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => DEFAULT_COALESCE_MS,
        Some(value) => match value.parse::<i64>() {
            Ok(ms) if ms <= 0 => 0,
            Ok(ms) => ms.min(MAX_COALESCE_MS),
            Err(_) => DEFAULT_COALESCE_MS,
        },
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_WINDOW_MS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Active sibling-outcome coalescing window from `SWARMHUB_OUTCOME_COALESCE_MS`.
pub(crate) fn window_ms() -> i64 {
    #[cfg(test)]
    if let Some(ms) = TEST_WINDOW_MS.with(std::cell::Cell::get) {
        return ms;
    }
    let raw = std::env::var(ENV_COALESCE_MS).ok();
    parse_window_ms(raw.as_deref())
}

/// Runs `f` with a deterministic coalesce window override on the current thread so tests never
/// depend on ambient `SWARMHUB_OUTCOME_COALESCE_MS` or mutate process environment variables.
#[cfg(test)]
pub(crate) fn with_window_ms<T>(ms: i64, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<i64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WINDOW_MS.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_WINDOW_MS.with(|cell| cell.replace(Some(ms)));
    let _guard = Reset(prev);
    f()
}

/// Returns true when an outcome body carries urgent, failure, P0, or human-blocking markers
/// that must bypass sibling-outcome coalescing (`0ms` hold).
pub(crate) fn is_urgent_outcome_text(text: &str) -> bool {
    if notes::blocks_work(text) {
        return true;
    }
    if matches!(
        rules::WorkOutcome::classify(text, false, false),
        Some(
            rules::WorkOutcome::BlockedAccess
                | rules::WorkOutcome::BlockedPolicy
                | rules::WorkOutcome::EscalatedHuman
        )
    ) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if [
        "human-blocking",
        "human blocking",
        "blocking human",
        "blocking the person",
        "needs human",
        "sev-0",
        "sev0",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
    {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    for (idx, &word) in words.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|i| words[i]);
        match word {
            "p0" | "outage" | "emergency" => return true,
            "urgent" => {
                if !matches!(prev, Some("non" | "not")) {
                    return true;
                }
            }
            _ => {}
        }
    }
    for line in lower.lines() {
        let trimmed = line.trim_start();
        let trimmed = trimmed.trim_start_matches(['-', '*', '>', ' ']);
        if [
            "failed:",
            "failure:",
            "error:",
            "fatal:",
            "critical:",
            "blocked:",
            "blocker:",
            "p0:",
            "urgent:",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

/// Whether `bot` currently has a pending or delivering human message in `person_pending`.
pub(crate) fn has_person_pending(db: &Connection, bot: &str) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM person_pending
             WHERE bot = ?1 AND state IN ('pending', 'delivering')
         )",
    )?
    .query_row([bot], |row| row.get(0))
}

/// Live unanswered helper terminals belonging to `bot` that have no `helper_followups` row
/// (tracked, staged, and cancelled follow-ups are already handled by `open_db_siblings_count`).
/// Joins from `json_each(?3)` so it only touches live terminals.
const LIVE_UNTRACKED_SIBLING_HELPERS_SQL: &str = "
    SELECT count(DISTINCT j.id)
    FROM json_each(?3) live
    CROSS JOIN journal j ON j.launch_key = live.value
    CROSS JOIN helpers h ON h.launch = j.id
    LEFT JOIN journal p
      ON p.launch_key = h.parent_key
     AND p.core_id = j.core_id
     AND h.parent_key != ''
    WHERE j.core_id = ?1
      AND j.state != 'not_sent'
      AND (
          j.parent_bot_id = ?2
          OR (
              h.parent_key != ''
              AND (
                  p.agent = (SELECT agent_name FROM bots WHERE id = ?2)
                  OR h.parent_key IN (
                      SELECT DISTINCT h2.parent_key
                      FROM helper_followups f2
                      CROSS JOIN helpers h2 ON h2.launch = f2.launch
                      WHERE f2.bot = ?2 AND h2.parent_key != ''
                  )
              )
          )
      )
      AND NOT EXISTS (
          SELECT 1 FROM helper_followups f
          WHERE f.bot = ?2 AND f.launch = j.id
      )
      AND NOT EXISTS (
          SELECT 1 FROM helper_replies r
          WHERE r.reply_for = j.launch_key AND trim(r.text, ?4) != ''
            AND r.boundary >= coalesce((
                SELECT max(t.id) FROM journal t
                WHERE t.kind = 'task' AND t.core_id = j.core_id
                  AND t.address = j.address AND t.created_ms = j.created_ms
                  AND t.state != 'not_sent'
            ), j.id)
      )";

/// Counts DB-tracked open outbound siblings originated by `bot`:
/// 1) Open or accepted outbound `bot_messages` (`sender = bot`, `kind IN ('ask','handoff')`)
///    in an open `bot_work` whose receiver is active (not sleeping/removed).
/// 2) Unstaged, uncancelled `helper_followups` for `bot` whose launch was not `not_sent`.
/// 3) Pending/running `helper_review_chains` for `bot` not already counted in (2).
pub(crate) fn open_db_siblings_count(db: &Connection, bot: &str) -> rusqlite::Result<i64> {
    let open_messages: i64 = db
        .prepare_cached(
            "SELECT count(*)
             FROM bot_messages m
             JOIN bot_work w ON w.id = m.work
             WHERE m.sender = ?1
               AND m.kind IN ('ask', 'handoff')
               AND m.state IN ('open', 'accepted')
               AND w.state = 'open'
               AND NOT EXISTS (
                   SELECT 1 FROM bots r
                   WHERE r.id = m.receiver AND (r.sleeping = 1 OR r.removed_ms IS NOT NULL)
               )",
        )?
        .query_row([bot], |row| row.get(0))?;
    let open_followups: i64 = db
        .prepare_cached(
            "SELECT count(*)
             FROM helper_followups f
             JOIN journal j ON j.id = f.launch
             WHERE f.bot = ?1 AND f.outbox IS NULL AND f.cancelled = 0
               AND j.state != 'not_sent'",
        )?
        .query_row([bot], |row| row.get(0))?;
    let open_chains: i64 = db
        .prepare_cached(
            "SELECT count(*)
             FROM helper_review_chains c
             WHERE c.bot = ?1 AND c.state IN ('pending', 'running')
               AND (
                   c.review_launch IS NULL
                   OR NOT EXISTS (
                       SELECT 1 FROM helper_followups f
                       WHERE f.launch = c.review_launch AND f.bot = ?1
                         AND f.outbox IS NULL AND f.cancelled = 0
                   )
               )",
        )?
        .query_row([bot], |row| row.get(0))?;
    Ok(open_messages + open_followups + open_chains)
}

/// Total open outbound siblings originated by `bot`, including live helper terminals when a Core
/// snapshot `(core_id, live_launch_keys)` is available.
pub(crate) fn open_siblings_count(
    db: &Connection,
    bot: &str,
    live: Option<(&str, &HashSet<&str>)>,
) -> rusqlite::Result<i64> {
    let mut count = open_db_siblings_count(db, bot)?;
    if let Some((core, keys)) = live.filter(|(_, keys)| !keys.is_empty()) {
        let json = serde_json::to_string(keys)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let extra: i64 = db
            .prepare_cached(LIVE_UNTRACKED_SIBLING_HELPERS_SQL)?
            .query_row(params![core, bot, json, WHITESPACE], |row| row.get(0))?;
        count += extra;
    }
    Ok(count)
}

/// Immediately releases all active sibling-outcome coalesce holds for `bot`, finalizing
/// `coalesce_hold_ms` and clearing `retry_after_ms` (unless the row is still held by `bot_outbox_busy`).
/// Returns the number of held rows released.
pub(crate) fn flush_held(ctx: &Ctx<'_>, bot: &str) -> rusqlite::Result<usize> {
    ctx.db.execute(
        "UPDATE bot_outbox
         SET coalesce_hold_ms = max(
                 coalesce_hold_ms,
                 max(0, min(?2, coalesce_hold_until_ms) - coalesce(coalesce_started_ms, ?2))
             ),
             retry_after_ms = CASE
                 WHEN id IN (SELECT outbox FROM bot_outbox_busy WHERE reason != 'ready') THEN retry_after_ms
                 ELSE 0
             END,
             coalesce_hold_until_ms = 0
         WHERE bot = ?1 AND state = 'pending' AND coalesce_hold_until_ms > 0",
        params![bot, ctx.now],
    )
}

/// Finalizes coalesce telemetry on a single row when it is claimed or typed directly.
pub(crate) fn finalize_row(db: &Connection, outbox: i64, now: i64) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE bot_outbox
         SET coalesce_hold_ms = max(
                 coalesce_hold_ms,
                 max(0, min(?2, coalesce_hold_until_ms) - coalesce(coalesce_started_ms, ?2))
             ),
             coalesce_hold_until_ms = 0
         WHERE id = ?1 AND coalesce_hold_until_ms > 0",
        params![outbox, now],
    )?;
    Ok(())
}

/// Evaluates newly posted `outcome` outbox rows for `bot`.
/// Returns `true` when the outbox should wake immediately (fast path, bypass, or early flush),
/// or `false` when the rows are held waiting for open siblings.
pub(crate) fn apply_for_outcomes(
    ctx: &Ctx<'_>,
    bot: &str,
    outbox_ids: &[i64],
    urgent: bool,
    live: Option<(&str, &HashSet<&str>)>,
    window_ms: i64,
) -> rusqlite::Result<bool> {
    if window_ms <= 0 || urgent || has_person_pending(ctx.db, bot)? {
        flush_held(ctx, bot)?;
        return Ok(true);
    }
    let siblings = open_siblings_count(ctx.db, bot, live)?;
    if siblings <= 0 {
        flush_held(ctx, bot)?;
        return Ok(true);
    }
    // Anchor hard cap to the earliest currently held outcome for `bot` so later arrivals
    // can never extend the deadline or starve delivery.
    let earliest: Option<i64> = ctx.db.query_row(
        "SELECT min(coalesce(coalesce_started_ms, created_ms))
         FROM bot_outbox
         WHERE bot = ?1 AND state = 'pending' AND cause = 'outcome' AND coalesce_hold_until_ms > 0",
        [bot],
        |row| row.get(0),
    )?;
    let anchor = earliest.unwrap_or(ctx.now);
    let release_at = anchor
        .saturating_add(window_ms)
        .min(ctx.now.saturating_add(window_ms));
    if release_at <= ctx.now {
        flush_held(ctx, bot)?;
        return Ok(true);
    }
    let mut ready_any = false;
    for &id in outbox_ids {
        let updated = ctx.db.execute(
            "UPDATE bot_outbox
             SET retry_after_ms = max(retry_after_ms, ?2),
                 coalesce_hold_until_ms = ?2,
                 coalesce_started_ms = coalesce(coalesce_started_ms, ?3),
                 coalesced_siblings = CASE WHEN coalesced_siblings = 0 THEN ?4 ELSE coalesced_siblings END
             WHERE id = ?1 AND state = 'pending' AND cause = 'outcome'
               AND goal IS NULL AND mission IS NULL
               AND NOT EXISTS (SELECT 1 FROM vault_wakes WHERE outbox = bot_outbox.id)
               AND NOT EXISTS (SELECT 1 FROM job_deliveries WHERE outbox = bot_outbox.id)
               AND NOT EXISTS (SELECT 1 FROM trigger_event_batches WHERE batch = bot_outbox.id)",
            params![id, release_at, ctx.now, siblings],
        )?;
        ready_any |= updated == 0;
    }
    Ok(outbox_ids.is_empty() || ready_any)
}

/// Checks if a sibling closing allows `bot`'s held outcomes to early-flush immediately.
/// Returns `true` if any held outcomes were released.
pub(crate) fn on_sibling_closed(
    ctx: &Ctx<'_>,
    bot: &str,
    live: Option<(&str, &HashSet<&str>)>,
) -> rusqlite::Result<bool> {
    let has_held: bool = ctx
        .db
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM bot_outbox
                 WHERE bot = ?1 AND state = 'pending' AND coalesce_hold_until_ms > 0
             )",
        )?
        .query_row([bot], |row| row.get(0))?;
    if !has_held {
        return Ok(false);
    }
    if has_person_pending(ctx.db, bot)? || open_siblings_count(ctx.db, bot, live)? == 0 {
        return Ok(flush_held(ctx, bot)? > 0);
    }
    Ok(false)
}

/// Whether any bot has an active coalesce hold that cannot be explained by DB-tracked siblings
/// (i.e., may only be waiting on a live helper terminal without a `helper_followups` row).
pub(crate) fn needs_live_check(db: &Connection) -> rusqlite::Result<bool> {
    let bots: Vec<String> = db
        .prepare_cached(
            "SELECT DISTINCT bot FROM bot_outbox
             WHERE state = 'pending' AND coalesce_hold_until_ms > 0",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for bot in bots {
        if open_db_siblings_count(db, &bot)? == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Periodic desk tick sweep for sibling-outcome coalescing:
/// 1) Finalizes and releases any holds whose hard cap (`coalesce_hold_until_ms <= ctx.now`) expired.
/// 2) Releases holds for any bot with active `person_pending` or zero remaining open siblings.
/// Returns `true` if any held rows became ready to deliver.
pub(crate) fn sweep(
    ctx: &Ctx<'_>,
    live: Option<(&str, &HashSet<&str>)>,
) -> rusqlite::Result<bool> {
    let mut released = ctx.db.execute(
        "UPDATE bot_outbox
         SET coalesce_hold_ms = max(
                 coalesce_hold_ms,
                 max(0, coalesce_hold_until_ms - coalesce(coalesce_started_ms, coalesce_hold_until_ms))
             ),
             retry_after_ms = CASE
                 WHEN id IN (SELECT outbox FROM bot_outbox_busy WHERE reason != 'ready') THEN retry_after_ms
                 ELSE 0
             END,
             coalesce_hold_until_ms = 0
         WHERE state = 'pending' AND coalesce_hold_until_ms > 0 AND coalesce_hold_until_ms <= ?1",
        [ctx.now],
    )?;
    let bots: Vec<String> = ctx
        .db
        .prepare_cached(
            "SELECT DISTINCT bot FROM bot_outbox
             WHERE state = 'pending' AND coalesce_hold_until_ms > 0",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for bot in bots {
        if has_person_pending(ctx.db, &bot)? || open_siblings_count(ctx.db, &bot, live)? == 0 {
            released += flush_held(ctx, &bot)?;
        }
    }
    Ok(released > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::{Settings, cli::TellOptions, rules::Kind, testing};

    #[test]
    fn parses_and_clamps_coalesce_window_env() {
        assert_eq!(parse_window_ms(None), DEFAULT_COALESCE_MS);
        assert_eq!(parse_window_ms(Some("")), DEFAULT_COALESCE_MS);
        assert_eq!(parse_window_ms(Some("bogus")), DEFAULT_COALESCE_MS);
        assert_eq!(parse_window_ms(Some("0")), 0);
        assert_eq!(parse_window_ms(Some("-500")), 0);
        assert_eq!(parse_window_ms(Some("15000")), 15_000);
        assert_eq!(parse_window_ms(Some("30000")), 30_000);
        assert_eq!(parse_window_ms(Some("45000")), 45_000);
        assert_eq!(parse_window_ms(Some("120000")), MAX_COALESCE_MS);
    }

    #[test]
    fn urgent_outcome_text_detects_p0_urgent_failures_and_human_blockers_without_false_positives() {
        assert!(is_urgent_outcome_text("P0: checkout down in prod"));
        assert!(is_urgent_outcome_text("[P0] DB replica lagged"));
        assert!(is_urgent_outcome_text("URGENT: rotate token now"));
        assert!(is_urgent_outcome_text("Failed: migration aborted with constraint error"));
        assert!(is_urgent_outcome_text("Human-blocking issue requires Konrad approval"));
        assert!(is_urgent_outcome_text("Escalated to the person for decision"));
        assert!(is_urgent_outcome_text(
            "Need choice:\n```choices\nquestion: Deploy?\ndefault: yes\ndeadline: 10m\n- yes\n- no\n```"
        ));
        assert!(!is_urgent_outcome_text("All 12 tests passed with 0 failures and no errors."));
        assert!(!is_urgent_outcome_text("Non-urgent status update: synced 4 rows cleanly."));
        assert!(!is_urgent_outcome_text("Verified: cargo test passed (0 failed)."));
    }

    #[test]
    fn open_siblings_counts_active_asks_handoffs_and_helpers_accurately() {
        let (_tmp, history) = testing::journal(&["Parent", "Comms", "Operator"]);
        let parent = testing::bot(&history, "Parent");
        let set = Settings::default();
        let t0 = 1_000_000;

        let db = history.db().unwrap();
        assert_eq!(open_siblings_count(&db, &parent.id, None).unwrap(), 0);
        drop(db);

        // Send 1 ask + 1 handoff from Parent -> 2 open siblings.
        let (ask_id, handoff_id) = testing::at(&history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64)> {
            let ask = rules::send_with_options(
                ctx, &parent, None, Kind::Ask, "Comms", "Check inbox", "test", &TellOptions::default(),
            )?
            .unwrap()
            .id;
            let ho = rules::send_with_options(
                ctx, &parent, None, Kind::Handoff, "Operator", "Run sync", "test", &TellOptions::default(),
            )?
            .unwrap()
            .id;
            Ok((ask, ho))
        });

        let db = history.db().unwrap();
        assert_eq!(open_siblings_count(&db, &parent.id, None).unwrap(), 2);
        drop(db);

        // Operator accepts handoff -> state='accepted' still counts as open sibling (2 total).
        let operator = testing::bot(&history, "Operator");
        testing::at(&history, t0 + 1_000, &set, |ctx| {
            rules::close(ctx, &operator, handoff_id, rules::Closing::Accept, "test").map(|_| ())
        });
        let db = history.db().unwrap();
        assert_eq!(open_siblings_count(&db, &parent.id, None).unwrap(), 2);

        // Add an unstaged helper_followup -> 3 open siblings.
        db.execute_batch(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                 (10,'parent-k','core','t1',1,'parent','task','sent','work',1),
                 (11,'helper-k','core','t2',2,'helper','task','sent','subtask',2);
             INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
                 VALUES(11,'parent-k','h1','easy','code','default');
             INSERT INTO helper_followups(task,launch,bot,instruction)
                 VALUES(11,11,'parent-id','summarize');",
        )
        .unwrap();
        assert_eq!(open_siblings_count(&db, &parent.id, None).unwrap(), 3);
        drop(db);

        // Comms answers ask -> drops to 2.
        let comms = testing::bot(&history, "Comms");
        testing::at(&history, t0 + 2_000, &set, |ctx| {
            rules::close(ctx, &comms, ask_id, rules::Closing::Reply("Inbox clear"), "test").map(|_| ())
        });
        let db = history.db().unwrap();
        assert_eq!(open_siblings_count(&db, &parent.id, None).unwrap(), 2);
    }

    #[test]
    fn live_untracked_helpers_exclude_cancelled_staged_other_core_and_empty_parent() {
        let (_tmp, history) = testing::journal(&["Parent"]);
        let parent = testing::bot(&history, "Parent");
        let set = Settings::default();
        let t0 = 1_000_000;

        let staged_outbox = testing::at(&history, t0, &set, |ctx| {
            rules::post(
                ctx,
                rules::Post {
                    bot: &parent.id,
                    text: "Staged helper result.",
                    cause: "outcome",
                    ..Default::default()
                },
            )
        });

        let db = history.db().unwrap();
        db.execute(
            "INSERT INTO journal(id,launch_key,core_id,address,created_ms,agent,kind,state,text,at_ms) VALUES
                 (10,'parent-k','core','t1',1,?1,'task','sent','work',1),
                 (11,'h-cancelled','core','t2',2,'helper','task','sent','sub1',2),
                 (12,'h-staged','core','t3',3,'helper','task','sent','sub2',3),
                 (13,'h-other-core','core','t4',4,'helper','task','sent','sub3',4),
                 (14,'parent-other','other-core','t5',5,?1,'task','sent','other',5),
                 (15,'h-empty-parent','core','t6',6,'helper','task','sent','sub4',6),
                 (16,'','core','t7',7,?1,'task','sent','empty-key',7),
                 (17,'h-live-untracked','core','t8',8,'helper','task','sent','sub5',8)",
            [&parent.agent_name],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO helpers(launch,parent_key,name,difficulty,template,model) VALUES
                 (11,'parent-k','h-cancelled','easy','code','default'),
                 (12,'parent-k','h-staged','easy','code','default'),
                 (13,'parent-other','h-other-core','easy','code','default'),
                 (15,'','h-empty-parent','easy','code','default'),
                 (17,'parent-k','h-live-untracked','easy','code','default');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO helper_followups(task,launch,bot,instruction,outbox,cancelled) VALUES
                 (11,11,?1,'cancelled followup',NULL,1),
                 (12,12,?1,'staged followup',?2,0)",
            params![&parent.id, staged_outbox],
        )
        .unwrap();

        let excluded_only = HashSet::from([
            "h-cancelled",
            "h-staged",
            "h-other-core",
            "h-empty-parent",
        ]);
        assert_eq!(
            open_siblings_count(&db, &parent.id, Some(("core", &excluded_only))).unwrap(),
            0,
            "cancelled, already-staged, cross-core, and empty-parent helpers must not count"
        );

        let with_untracked = HashSet::from([
            "h-cancelled",
            "h-staged",
            "h-other-core",
            "h-empty-parent",
            "h-live-untracked",
        ]);
        assert_eq!(
            open_siblings_count(&db, &parent.id, Some(("core", &with_untracked))).unwrap(),
            1,
            "only the genuinely untracked live sibling helper should count"
        );
    }

    #[test]
    fn apply_for_outcomes_wakes_on_mixed_batch_with_ineligible_row() {
        let (_tmp, history) = testing::journal(&["Parent", "Comms"]);
        let parent = testing::bot(&history, "Parent");
        let set = Settings::default();
        let t0 = 1_000_000;

        testing::at(&history, t0, &set, |ctx| {
            rules::send_with_options(
                ctx,
                &parent,
                None,
                Kind::Ask,
                "Comms",
                "Still open sibling",
                "test",
                &TellOptions::default(),
            )
            .map(|_| ())
        });

        let (eligible_id, goal_id, solo_eligible_id) =
            testing::at(&history, t0, &set, |ctx| -> rusqlite::Result<(i64, i64, i64)> {
                let eligible = rules::post(
                    ctx,
                    rules::Post {
                        bot: &parent.id,
                        text: "Routine helper output.",
                        cause: "outcome",
                        ..Default::default()
                    },
                )?;
                let goal = rules::post(
                    ctx,
                    rules::Post {
                        bot: &parent.id,
                        text: "Goal step outcome.",
                        cause: "outcome",
                        goal: Some(1),
                        ..Default::default()
                    },
                )?;
                let wake_mixed = apply_for_outcomes(
                    ctx,
                    &parent.id,
                    &[eligible, goal],
                    false,
                    None,
                    DEFAULT_COALESCE_MS,
                )?;
                assert!(wake_mixed, "mixed batch containing an ineligible row must wake immediately");

                let solo = rules::post(
                    ctx,
                    rules::Post {
                        bot: &parent.id,
                        text: "Another routine helper output.",
                        cause: "outcome",
                        ..Default::default()
                    },
                )?;
                let wake_solo = apply_for_outcomes(
                    ctx,
                    &parent.id,
                    &[solo],
                    false,
                    None,
                    DEFAULT_COALESCE_MS,
                )?;
                assert!(!wake_solo, "batch with only held eligible rows must not wake");

                let wake_empty =
                    apply_for_outcomes(ctx, &parent.id, &[], false, None, DEFAULT_COALESCE_MS)?;
                assert!(wake_empty, "empty batch returns true");
                Ok((eligible, goal, solo))
            });

        let db = history.db().unwrap();
        let row_hold = |id: i64| -> (i64, i64) {
            db.query_row(
                "SELECT retry_after_ms, coalesce_hold_until_ms FROM bot_outbox WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(row_hold(eligible_id), (t0 + DEFAULT_COALESCE_MS, t0 + DEFAULT_COALESCE_MS));
        assert_eq!(row_hold(goal_id), (0, 0));
        assert_eq!(row_hold(solo_eligible_id), (t0 + DEFAULT_COALESCE_MS, t0 + DEFAULT_COALESCE_MS));
    }
}
