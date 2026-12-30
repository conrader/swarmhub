use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// Counts from the provider. The latest model call measures context. The cumulative total can exceed its window.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<i64>,
    pub window_tokens: Option<i64>,
    pub total_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncached_input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
}

impl SessionUsage {
    pub(crate) fn codex(data: &Value) -> Option<Self> {
        let context_tokens = data["last"]["totalTokens"].as_i64().filter(|n| *n >= 0)?;
        let total_tokens = data["total"]["totalTokens"].as_i64().filter(|n| *n >= 0)?;
        let window_tokens = data["modelContextWindow"].as_i64().filter(|n| *n > 0);
        Some(Self {
            context_tokens: Some(context_tokens),
            window_tokens,
            total_tokens,
            ..Self::default()
        })
    }
}

/// Usage from the JSON Claude Code gives its status line, for helpers only: in a terminal nothing else reports it.
/// A bot's row stays as it is, because its saved context size can start a rotation.
///
/// `context_window.current_usage` is the newest model call, and `total_input_tokens` is that call's input again, not
/// a sum over the session. So the calls are added up here, as `claude_stream::ContextMeter` does. Claude Code draws
/// the line at most every 300 ms, so a call can be missed and the total can be too low, never too high.
pub(crate) fn save_claude_helper(journal: &Path, key: &str, status: &Value) -> rusqlite::Result<()> {
    let window = &status["context_window"];
    let count = |name: &str| window["current_usage"][name].as_i64().filter(|n| *n >= 0);
    // `null` or zeros before the first answer, and after a compaction until the next one.
    let (Some(session), Some(fresh)) = (status["session_id"].as_str(), count("input_tokens")) else { return Ok(()) };
    let cache_read = count("cache_read_input_tokens").unwrap_or(0);
    let uncached = fresh.saturating_add(count("cache_creation_input_tokens").unwrap_or(0));
    let input = uncached.saturating_add(cache_read);
    if input == 0 { return Ok(()); }
    let output = count("output_tokens").unwrap_or(0);
    let context = input.saturating_add(output);

    let db = Connection::open_with_flags(journal, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::from_millis(60))?;
    crate::history::leave_checkpoints_to_the_server(&db)?;
    let Some(saved) = db.query_row(
        "SELECT j.session_usage FROM journal j JOIN helpers h ON h.launch=j.id
             WHERE j.launch_key=?1 AND (j.usage_thread IS NULL OR j.usage_thread=?2)",
        params![key, session], |row| row.get::<_, Option<String>>(0),
    ).optional()? else { return Ok(()) };
    let saved: SessionUsage = saved.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    // The same call is drawn again with the same input. Only its output can have grown.
    let same_call = (saved.uncached_input_tokens, saved.cache_read_tokens) == (Some(uncached), Some(cache_read));
    let earlier = saved.total_tokens - if same_call { saved.context_tokens.unwrap_or(0) } else { 0 };
    let usage = SessionUsage {
        context_tokens: Some(context),
        window_tokens: window["context_window_size"].as_i64().filter(|n| *n > 0),
        total_tokens: earlier.max(0).saturating_add(context),
        model: status["model"]["id"].as_str().map(str::to_owned),
        input_tokens: Some(input),
        cache_read_tokens: Some(cache_read),
        uncached_input_tokens: Some(uncached),
        output_tokens: Some(output),
        ..SessionUsage::default()
    };
    // The line is drawn often: an unchanged report takes no write lock.
    if usage != saved { Change::Report(session.to_owned(), usage).save_to(&db, key)?; }
    Ok(())
}

pub(crate) enum Change {
    Start(String, Option<String>),
    Configured(String, String),
    Turn { thread: String, turn: String, rerouted: Option<String> },
    Close(String),
    Report(String, SessionUsage),
}

impl Change {
    pub(crate) fn save(self, journal: &Path, key: &str) -> rusqlite::Result<()> {
        let db = Connection::open_with_flags(journal, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Telemetry shares the reply follower. A busy journal must not stall incoming chat text.
        db.busy_timeout(std::time::Duration::from_millis(60))?;
        crate::history::leave_checkpoints_to_the_server(&db)?;
        self.save_to(&db, key)
    }

    pub(crate) fn save_to(self, db: &Connection, key: &str) -> rusqlite::Result<()> {
        match self {
            Self::Configured(thread, model) => {
                db.execute("UPDATE journal SET codex_session_model=?3 WHERE launch_key=?1 AND usage_thread=?2",
                    params![key, thread, model])?;
            }
            Self::Turn { thread, turn, rerouted } => {
                // Preserve the first setting observed in this turn. Codex can explicitly report a later reroute.
                db.execute("INSERT INTO codex_turn_models (launch,event,model,rerouted)
                    SELECT launch_key,?3,coalesce(?4,codex_session_model),?4 IS NOT NULL
                    FROM journal WHERE launch_key=?1 AND usage_thread=?2
                      AND coalesce(?4,codex_session_model) IS NOT NULL
                    ON CONFLICT(launch,event) DO UPDATE SET model=excluded.model, rerouted=1
                    WHERE excluded.rerouted=1",
                    params![key, thread, format!("codex:{turn}"), rerouted])?;
            }
            Self::Start(thread, model) => {
                db.execute(
                    "UPDATE journal SET usage_thread=?2, session_usage=NULL, codex_session_model=?3
                    WHERE launch_key=?1 AND usage_thread IS NOT ?2",
                    params![key, thread, model],
                )?;
            }
            Self::Close(thread) => {
                db.execute(
                    "UPDATE journal SET usage_thread=NULL, session_usage=NULL, codex_session_model=NULL
                    WHERE launch_key=?1 AND usage_thread=?2",
                    params![key, thread],
                )?;
            }
            Self::Report(thread, report) => {
                db.execute(
                    "UPDATE journal SET usage_thread=?2, session_usage=?3
                    WHERE launch_key=?1 AND (usage_thread IS NULL OR usage_thread=?2)",
                    params![key, thread, serde_json::json!(report).to_string()],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claude_status_line_saves_usage_for_helpers_only() {
        let (_scratch, history) = crate::bots::testing::journal(&["Main"]);
        for key in ["helper-key", "bot-key"] {
            history.db().unwrap().execute("INSERT INTO journal(launch_key,core_id,agent,kind,state,text,at_ms) VALUES(?1,'core',?1,'task','sent','x',1)", [key]).unwrap();
        }
        history.db().unwrap().execute("INSERT INTO helpers(launch,parent_key,name,difficulty,template,model)
            SELECT id,'bot-key','h','hard','swarmhub-claude','opus' FROM journal WHERE launch_key='helper-key'", []).unwrap();
        // The fields as https://code.claude.com/docs/en/statusline documents them.
        let status = |cache_read: i64, output: i64| serde_json::json!({"session_id":"s","model":{"id":"claude-opus-5-6"},"context_window":{
            "total_input_tokens":30 + cache_read,"total_output_tokens":output,"context_window_size":200000,"used_percentage":8,
            "current_usage":{"input_tokens":10,"output_tokens":output,"cache_creation_input_tokens":20,"cache_read_input_tokens":cache_read}}});
        let saved = |key: &str| history.db().unwrap().query_row("SELECT session_usage FROM journal WHERE launch_key=?1", [key], |row| row.get::<_, Option<String>>(0)).unwrap();
        let read = || -> SessionUsage { serde_json::from_str(&saved("helper-key").unwrap()).unwrap() };
        let draw = |status: &Value| for key in ["helper-key", "bot-key"] { save_claude_helper(history.file(), key, status).unwrap(); };
        // Before the first answer there is nothing to save.
        draw(&serde_json::json!({"session_id":"s","context_window":{"total_input_tokens":0,"current_usage":null}}));
        assert_eq!(saved("helper-key"), None);
        // One call, drawn twice while its answer grows: it counts once.
        draw(&status(30, 5));
        draw(&status(30, 40));
        assert_eq!((read().total_tokens, read().context_tokens, read().window_tokens), (100, Some(100), Some(200_000)));
        // The next call reads the context again, and its tokens add to the total.
        draw(&status(90, 10));
        draw(&status(90, 10));
        assert_eq!((read().total_tokens, read().context_tokens, read().cache_read_tokens), (230, Some(130), Some(90)));
        // After a compaction the counts are zeros until the next call.
        draw(&serde_json::json!({"session_id":"s","context_window":{"current_usage":{"input_tokens":0,"output_tokens":0}}}));
        assert_eq!(read().total_tokens, 230);
        assert_eq!(saved("bot-key"), None);
    }

    #[test]
    fn legacy_usage_json() {
        for raw in [serde_json::json!({"context_tokens":8,"window_tokens":100,"total_tokens":12}),
                    serde_json::json!({"window_tokens":null,"total_tokens":55,"opencode_cost_usd":0.5})] {
            let report: SessionUsage = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(serde_json::to_value(report).unwrap(), raw);
        }
    }
}
