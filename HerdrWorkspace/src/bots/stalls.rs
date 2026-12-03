use super::{Ctx, Settings};
use rusqlite::{Connection, Result, params};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Warning {
    pub bot: String,
    code: String,
    item: i64,
    waiting_since_ms: Option<i64>,
}

pub(super) fn warnings(
    db: &Connection,
    now: i64,
    set: &Settings,
    bot: Option<&str>,
) -> Result<Vec<Warning>> {
    let cutoff = now.saturating_sub((set.stuck_waiting_goal_seconds as i64).saturating_mul(1000));
    db.prepare_cached(
        "SELECT bot,code,item,waiting_since_ms FROM bot_stall_conditions
        WHERE (?1 IS NULL OR bot=?1) AND (waiting_since_ms IS NULL OR waiting_since_ms<?2)
        ORDER BY bot,code,item",
    )?
    .query_map(params![bot, cutoff], |row| {
        Ok(Warning {
            bot: row.get(0)?,
            code: row.get(1)?,
            item: row.get(2)?,
            waiting_since_ms: row.get(3)?,
        })
    })?
    .collect()
}

pub(super) fn for_item(ctx: &Ctx<'_>, bot: &str, code: &str) -> Result<Vec<Warning>> {
    Ok(warnings(ctx.db, ctx.now, ctx.set, Some(bot))?
        .into_iter()
        .filter(|w| w.code == code)
        .collect())
}

/// Called within the clock transaction. Only the history stream sees this notice.
pub(super) fn notice(ctx: &Ctx<'_>) -> Result<()> {
    for w in warnings(ctx.db, ctx.now, ctx.set, None)? {
        if ctx.db.execute(
            "INSERT OR IGNORE INTO bot_warning_notices(code,item,bot) VALUES(?,?,?)",
            params![w.code, w.item, w.bot],
        )? == 0
        {
            continue;
        }
        let text = match w.waiting_since_ms {
            Some(_) => format!(
                "Goal #{} is still waiting after {} seconds.",
                w.item, ctx.set.stuck_waiting_goal_seconds
            ),
            None => format!("Mission #{} is active while its bot is sleeping.", w.item),
        };
        super::rules::entry(
            ctx,
            &w.bot,
            "notice",
            &text,
            super::rules::About {
                code: Some(&w.code),
                ..Default::default()
            },
            true,
            false,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    #[test]
    fn sleeping_mission_warns_once_and_clears_on_wake_or_pause() {
        let (_tmp, history) = testing::journal(&["Infra"]);
        history.db().unwrap().execute_batch("INSERT INTO bot_missions(bot,objective,interval_seconds,next_ms,report_due_ms,created_ms,updated_ms)
            VALUES('infra-id','Track uptime',60,1,1,1,1);
            UPDATE bots SET sleeping=1;").unwrap();
        let check = |expected: usize, total: usize| {
            testing::at(&history, 10, &Settings::default(), |ctx| {
                notice(ctx)?;
                notice(ctx)?;
                assert_eq!(
                    for_item(ctx, "infra-id", "sleeping_active_mission")?.len(),
                    expected
                );
                assert_eq!(ctx.db.query_row("SELECT count(*) FROM bot_history WHERE code='sleeping_active_mission' AND NOT notify",[],|r|r.get::<_,usize>(0))?,total);
                assert_eq!(
                    ctx.db
                        .query_row("SELECT count(*) FROM bot_outbox", [], |r| r
                            .get::<_, usize>(0))?,
                    0
                );
                Ok(())
            });
        };
        check(1, 1);
        assert!(
            history
                .db()
                .unwrap()
                .query_row("SELECT sleeping FROM bots", [], |r| r.get::<_, bool>(0))
                .unwrap()
        );
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET sleeping=0", [])
            .unwrap();
        check(0, 1);
        history
            .db()
            .unwrap()
            .execute("UPDATE bots SET sleeping=1", [])
            .unwrap();
        check(1, 2);
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_missions SET state='paused'", [])
            .unwrap();
        check(0, 2);
    }

    #[test]
    fn waiting_goal_warns_once_after_ttl_and_clears_on_resume_or_stop() {
        let (_tmp, history) = testing::journal(&["Infra"]);
        history
            .db()
            .unwrap()
            .execute_batch(
                "INSERT INTO bot_goals(bot,objective,step_limit,created_ms,updated_ms)
            VALUES('infra-id','Check service',2,1,1);
            UPDATE bot_goals SET state='waiting',updated_ms=10;",
            )
            .unwrap();
        let check = |now, expected: usize, total: usize| {
            testing::at(&history, now, &Settings::default(), |ctx| {
                notice(ctx)?;
                notice(ctx)?;
                assert_eq!(
                    for_item(ctx, "infra-id", "stuck_waiting_goal")?.len(),
                    expected
                );
                assert_eq!(ctx.db.query_row("SELECT count(*) FROM bot_history WHERE code='stuck_waiting_goal' AND NOT notify",[],|r|r.get::<_,usize>(0))?,total);
                Ok(())
            });
        };
        check(7_200_009, 0, 0);
        check(7_200_010, 0, 0);
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_goals SET updated_ms=7000000", [])
            .unwrap();
        check(7_200_011, 1, 1);
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_goals SET state='queued'", [])
            .unwrap();
        check(7_200_012, 0, 1);
        history
            .db()
            .unwrap()
            .execute(
                "UPDATE bot_goals SET state='waiting',updated_ms=8000000",
                [],
            )
            .unwrap();
        check(15_200_001, 1, 2);
        history
            .db()
            .unwrap()
            .execute("UPDATE bot_goals SET state='stopped'", [])
            .unwrap();
        check(15_200_002, 0, 2);
    }
}
