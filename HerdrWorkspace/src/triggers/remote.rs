//! Webhook triggers that also take events at the server's remote address (`"remote": true` in their config, off
//! by default), and the count of remote requests to `/hooks/triggers/…` that were refused.
//!
//! The request check (`main::local_browser`) asks `accepts` before it lets a remote request through; the signature
//! check in `webhook_ingress` comes after it and is the same for local and remote events.

use super::{CreateTrigger, Trigger, create, one, resolve_owner_bot};
use crate::{
    bots::{Bot, Ctx},
    history::{History, StoreError},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

/// The key under a webhook trigger's config that opens it to the remote address.
pub(super) const REMOTE: &str = "remote";
pub(super) const WEBHOOK_ONLY: &str = "remote is only for webhook triggers.";

/// Whether a trigger's config lets it take events at the remote address (`"remote": true`).
pub(crate) fn config_remote(config: &Value) -> bool {
    config.get(REMOTE) == Some(&Value::Bool(true))
}

/// The number in a path that is exactly `/hooks/triggers/{number}`, written the one usual way.
fn hook_id(path: &str) -> Option<i64> {
    let digits = path.strip_prefix("/hooks/triggers/")?;
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether a POST for `path` at the remote address may reach the signature check: the path names an enabled
/// webhook trigger that has a secret and `"remote": true`. When the database cannot say, it may not.
pub(crate) fn accepts(history: &History, path: &str) -> bool {
    let Some(id) = hook_id(path) else { return false };
    history
        .reader()
        .and_then(|db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM triggers WHERE id=?1 AND enabled=1 AND source_kind='webhook'
                 AND trim(coalesce(webhook_secret_hash,''))<>'' AND json_type(config_json,'$.remote') IS 'true')",
                [id],
                |row| row.get(0),
            )
        })
        .unwrap_or(false)
}

/// Turns `"remote"` on or off in a webhook trigger's config, in one statement: its secret and every other
/// setting stay as they are.
pub(crate) fn set(db: &Connection, id: i64, on: bool, now_ms: i64) -> rusqlite::Result<Result<Option<Trigger>, String>> {
    let Some(trigger) = one(db, id)? else { return Ok(Ok(None)) };
    if trigger.source_kind != "webhook" {
        return Ok(Err(WEBHOOK_ONLY.into()));
    }
    db.execute(
        if on {
            "UPDATE triggers SET config_json=json_set(config_json,'$.remote',json('true')),updated_ms=?2 WHERE id=?1"
        } else {
            "UPDATE triggers SET config_json=json_remove(config_json,'$.remote'),updated_ms=?2 WHERE id=?1"
        },
        params![id, now_ms],
    )?;
    Ok(Ok(one(db, id)?))
}

/// `bot trigger-remote ID on|off`: for the trigger's owner and the main bot.
pub(crate) fn set_by_bot(ctx: &Ctx<'_>, bot: &Bot, id: i64, on: bool) -> rusqlite::Result<Result<String, String>> {
    let Some(trigger) = one(ctx.db, id)? else {
        return Ok(Err(format!("There is no trigger #{id}.")));
    };
    if !bot.main && trigger.owner_bot != bot.id {
        return Ok(Err(format!(
            "Only the main bot or {}, the owner of trigger #{id}, can change this.",
            trigger.owner_name
        )));
    }
    Ok(set(ctx.db, id, on, ctx.now)?.map(|_| {
        let now = if on {
            "takes signed events at the server's remote address too"
        } else {
            "takes events only on the server itself"
        };
        let paused = if on && !trigger.enabled { " It is paused, so remote events are refused until it is enabled." } else { "" };
        format!(
            "Trigger #{id} \"{}\" now {now}: /hooks/triggers/{id}. Its secret and other settings are unchanged.{paused}",
            trigger.name
        )
    }))
}

/// `trigger_create`. As with `set_by_bot`, only the trigger's owner and the main bot open it to the remote address.
pub(crate) fn create_by_bot(
    ctx: &Ctx<'_>,
    bot: &Bot,
    request: &CreateTrigger,
) -> rusqlite::Result<Result<(Trigger, Option<String>), String>> {
    let remote = serde_json::from_str::<Value>(&request.config_json).is_ok_and(|config| config_remote(&config));
    if remote && !bot.main && resolve_owner_bot(ctx.db, &request.owner_bot)?.is_some_and(|owner| owner.id != bot.id) {
        return Ok(Err("Only the main bot or the trigger's owner can create it with \"remote\": true.".into()));
    }
    create(ctx.db, request, ctx.now)
}

/// Where a new webhook trigger's path works, for the message that shows the path.
pub(crate) fn reach(trigger: &Trigger) -> String {
    if config_remote(&trigger.config) {
        "Remote is on: the path works on the server itself and at its remote address.".into()
    } else {
        format!(
            "The path works only on the server itself unless remote is on for this trigger (\"remote\": true in its config, or: bot trigger-remote {} on).",
            trigger.id
        )
    }
}

/// How many remote requests were refused, and when the first and the last one came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Refused {
    pub count: i64,
    pub first_ms: i64,
    pub last_ms: i64,
}

impl Refused {
    fn and(self, other: Self) -> Self {
        Self {
            count: self.count.saturating_add(other.count),
            first_ms: self.first_ms.min(other.first_ms),
            last_ms: self.last_ms.max(other.last_ms),
        }
    }
}

/// The slot that every request without an existing trigger's number shares.
pub(crate) const OTHERS: i64 = 0;
/// A flood of refused requests costs the database at most one write in this time.
const SAVE_EVERY_MS: i64 = 60_000;

/// Refused requests not saved yet, by slot. At most one entry per existing trigger, and `OTHERS`.
#[derive(Default)]
struct Waiting {
    slots: BTreeMap<i64, Refused>,
    saved_ms: Option<i64>,
}

impl Waiting {
    fn add(&mut self, slot: i64, refused: Refused) {
        self.slots.entry(slot).and_modify(|have| *have = have.and(refused)).or_insert(refused);
    }
}

/// By database file, so that two workspaces in one process stay apart.
static WAITING: LazyLock<Mutex<HashMap<String, Waiting>>> = LazyLock::new(Mutex::default);

fn waiting() -> MutexGuard<'static, HashMap<String, Waiting>> {
    WAITING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn file(db: &Connection) -> String {
    db.path().unwrap_or_default().to_owned()
}

/// Counts a refused remote request, in memory only. Requests for anything but trigger hooks are not counted.
pub(crate) fn refused(history: &History, path: &str, at_ms: i64) {
    if !path.starts_with("/hooks/triggers") {
        return;
    }
    let Ok(db) = history.reader() else { return };
    let known = |id: &i64| {
        db.query_row("SELECT EXISTS(SELECT 1 FROM triggers WHERE id=?1)", [id], |row| row.get(0)).unwrap_or(false)
    };
    let slot = hook_id(path).filter(known).unwrap_or(OTHERS);
    waiting().entry(file(&db)).or_default().add(slot, Refused { count: 1, first_ms: at_ms, last_ms: at_ms });
}

/// The refused remote requests of a trigger (or `OTHERS`), saved or not.
pub(crate) fn refusals(db: &Connection, slot: i64) -> rusqlite::Result<Option<Refused>> {
    let saved = db
        .prepare_cached("SELECT count,first_ms,last_ms FROM trigger_refusals WHERE slot=?1")?
        .query_row([slot], |row| Ok(Refused { count: row.get(0)?, first_ms: row.get(1)?, last_ms: row.get(2)? }))
        .optional()?;
    let fresh = waiting().get(&file(db)).and_then(|waiting| waiting.slots.get(&slot).copied());
    Ok(match (saved, fresh) {
        (Some(saved), Some(fresh)) => Some(saved.and(fresh)),
        (saved, fresh) => saved.or(fresh),
    })
}

/// Drops what waits for a deleted trigger: its number may be used again.
pub(super) fn forget(db: &Connection, id: i64) {
    if let Some(waiting) = waiting().get_mut(&file(db)) {
        waiting.slots.remove(&id);
    }
}

/// Saves the counts that wait, if the last save is a minute old. Says whether it wrote. What a stopping server
/// has not saved is lost: at most a minute of counts.
pub(super) fn save(history: &History, at_ms: i64) -> Result<bool, StoreError> {
    let file = file(&*history.reader()?);
    let slots = {
        let mut all = waiting();
        let Some(waiting) = all.get_mut(&file) else { return Ok(false) };
        // A clock that was set back does not hold the counts up.
        let recent = waiting.saved_ms.is_some_and(|saved| (0..SAVE_EVERY_MS).contains(&(at_ms - saved)));
        if waiting.slots.is_empty() || recent {
            return Ok(false);
        }
        waiting.saved_ms = Some(at_ms);
        std::mem::take(&mut waiting.slots)
    };
    write(history, &slots).map(|()| true).inspect_err(|_| {
        let mut all = waiting();
        let waiting = all.entry(file).or_default();
        for (slot, refused) in slots {
            waiting.add(slot, refused);
        }
    })
}

fn write(history: &History, slots: &BTreeMap<i64, Refused>) -> Result<(), StoreError> {
    let mut db = history.db()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (&slot, refused) in slots {
        // A trigger deleted since then has no row any more; its requests go to the shared one.
        tx.execute(
            "INSERT INTO trigger_refusals(slot,trigger_id,count,first_ms,last_ms)
             SELECT coalesce(t.id,0),t.id,?2,?3,?4 FROM (SELECT 1) LEFT JOIN triggers t ON t.id=?1 WHERE true
             ON CONFLICT(slot) DO UPDATE SET count=count+excluded.count,
                 first_ms=min(first_ms,excluded.first_ms),last_ms=max(last_ms,excluded.last_ms)",
            params![slot, refused.count, refused.first_ms, refused.last_ms],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{TriggerLimits, events, list_text, set_config, set_limits, set_steer};
    use super::*;
    use crate::bots::testing;
    use ring::hmac;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const T0: i64 = 1_763_400_000_000;
    const SECRET: &str = "hook-secret-0123";
    const REMOTE_HOST: &str = "hooks.example.test:8444";

    fn trigger(db: &Connection, kind: &str, config: Value) -> i64 {
        let request = CreateTrigger {
            name: "Orders".into(), owner_bot: "Infra".into(), source_kind: kind.into(), config_json: config.to_string(),
            remediation_scope: None, poll_interval_secs: None, cooldown_secs: None, max_consecutive_failures: None,
            daily_action_cap: None, webhook_secret: Some(SECRET.into()),
        };
        create(db, &request, T0).unwrap().unwrap().0.id
    }

    fn signature(body: &str) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes());
        hmac::sign(&key, body.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The whole router with its request check, on a real port.
    struct Server {
        _scratch: tempfile::TempDir,
        history: History,
        port: u16,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Server {
        async fn start() -> Self {
            let (scratch, history) = testing::journal(&["Main", "Infra"]);
            crate::save_remote_host(&history.db().unwrap(), REMOTE_HOST).unwrap();
            let mut w = crate::steer_turn_tests::test_workspace(scratch.path().join("core.sock"), history.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            w.port = port;
            let app = crate::workspace_router(w);
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self { _scratch: scratch, history, port, task }
        }

        fn local(&self) -> String {
            format!("127.0.0.1:{}", self.port)
        }

        /// Sends the request line as written (a client library would tidy the path) and returns the status and the
        /// whole answer without its date.
        async fn send(&self, method: &str, path: &str, host: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
            let mut request = format!(
                "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
                body.len()
            );
            for (name, value) in headers {
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            request.push_str("\r\n");
            request.push_str(body);
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.unwrap();
            let answer = String::from_utf8(answer).unwrap();
            let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
            let answer = answer.lines().filter(|line| !line.to_ascii_lowercase().starts_with("date:")).collect::<Vec<_>>();
            (status, answer.join("\n"))
        }

        async fn signed(&self, method: &str, path: &str, host: &str, body: &str) -> (u16, String) {
            self.send(method, path, host, &[("X-SwarmHub-Signature", &format!("sha256={}", signature(body)))], body).await
        }

        fn events(&self, id: i64) -> usize {
            events(&self.history.db().unwrap(), id, 100).unwrap().len()
        }

        fn dispatched(&self, id: i64) -> usize {
            events(&self.history.db().unwrap(), id, 100).unwrap().iter().filter(|event| event.state == "dispatched").count()
        }

        fn refused(&self, slot: i64) -> i64 {
            refusals(&self.history.db().unwrap(), slot).unwrap().map_or(0, |refused| refused.count)
        }
    }

    #[tokio::test]
    async fn an_opened_trigger_takes_signed_events_at_the_remote_address_once() {
        let server = Server::start().await;
        let (id, picky) = {
            let db = server.history.db().unwrap();
            (
                trigger(&db, "webhook", json!({"remote": true})),
                trigger(&db, "webhook", json!({"remote": true, "filters": [{"field": "team", "equals": "PAY"}]})),
            )
        };
        let path = format!("/hooks/triggers/{id}");
        let body = r#"{"id":"evt-1","summary":"Order 1 came in"}"#;
        for headers in [vec![], vec![("X-SwarmHub-Signature", "sha256=00")], vec![("Authorization", "Bearer test-token")]] {
            let (status, answer) = server.send("POST", &path, REMOTE_HOST, &headers, body).await;
            assert_eq!(status, 401, "{answer}");
        }
        let other_body = format!("sha256={}", signature("{}"));
        assert_eq!(server.send("POST", &path, REMOTE_HOST, &[("X-SwarmHub-Signature", &other_body)], body).await.0, 401);
        assert_eq!(server.events(id), 0);
        assert_eq!(server.refused(id), 4, "a refused signature counts too");

        let (status, answer) = server.signed("POST", &path, REMOTE_HOST, body).await;
        assert_eq!(status, 202, "{answer}");
        assert!(answer.contains(r#""dispatched":true"#), "{answer}");
        assert_eq!(server.events(id), 1);
        // The same delivery again, in another letter case of the host and with a query, is a duplicate.
        let (status, answer) = server.signed("POST", &format!("{path}?try=2"), "HOOKS.example.test:8444", body).await;
        assert_eq!(status, 202, "{answer}");
        assert!(answer.contains(r#""dispatched":false"#), "{answer}");
        assert_eq!((server.dispatched(id), server.events(id)), (1, 2), "the copy is kept as suppressed");

        // Filters and the size limit hold as they do locally.
        let (status, answer) = server.signed("POST", &format!("/hooks/triggers/{picky}"), REMOTE_HOST, r#"{"team":"OPS"}"#).await;
        assert_eq!((status, answer.contains("filter_mismatch")), (200, true), "{answer}");
        assert_eq!(server.events(picky), 0);
        let large = format!(r#"{{"id":"evt-2","text":"{}"}}"#, "x".repeat(130 * 1024));
        let sent = reqwest::Client::builder().no_proxy().build().unwrap()
            .post(format!("http://{}{path}", server.local()))
            .header("Host", REMOTE_HOST)
            .header("X-SwarmHub-Signature", format!("sha256={}", signature(&large)))
            .body(large).send().await.unwrap();
        assert_eq!(sent.status().as_u16(), 413);
        assert_eq!((server.events(id), server.refused(id)), (2, 4));
    }

    #[tokio::test]
    async fn every_other_remote_request_gets_the_same_empty_403() {
        let server = Server::start().await;
        let (open, off, paused, bare, probe) = {
            let db = server.history.db().unwrap();
            let open = trigger(&db, "webhook", json!({"remote": true}));
            let off = trigger(&db, "webhook", json!({}));
            let said_no = trigger(&db, "webhook", json!({"remote": false}));
            assert_eq!(said_no, off + 1);
            let paused = trigger(&db, "webhook", json!({"remote": true}));
            db.execute("UPDATE triggers SET enabled=0 WHERE id=?1", [paused]).unwrap();
            let bare = trigger(&db, "webhook", json!({"remote": true}));
            db.execute("UPDATE triggers SET webhook_secret_hash=NULL WHERE id=?1", [bare]).unwrap();
            let probe = trigger(&db, "health_probe", json!({"probe": "systemd", "unit": "a.service"}));
            db.execute("UPDATE triggers SET config_json=json_set(config_json,'$.remote',json('true')),webhook_secret_hash=?2 WHERE id=?1", params![probe, SECRET]).unwrap();
            (open, off, paused, bare, probe)
        };
        let body = r#"{"id":"evt-1","summary":"Order 1 came in"}"#;
        let (status, unknown) = server.signed("POST", "/hooks/triggers/999", REMOTE_HOST, body).await;
        assert_eq!(status, 403);
        assert!(unknown.contains("content-length: 0") && unknown.ends_with('\n'), "{unknown:?}");
        for id in [off, off + 1, paused, bare, probe] {
            let answer = server.signed("POST", &format!("/hooks/triggers/{id}"), REMOTE_HOST, body).await;
            assert_eq!(answer, (403, unknown.clone()), "trigger {id}");
            // Unsigned looks no different.
            assert_eq!(server.send("POST", &format!("/hooks/triggers/{id}"), REMOTE_HOST, &[], body).await, answer);
        }
        for method in ["GET", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            // The router names the allowed method, for every number alike.
            let answer = server.signed(method, &format!("/hooks/triggers/{open}"), REMOTE_HOST, body).await;
            assert_eq!(answer, server.signed(method, "/hooks/triggers/999", REMOTE_HOST, body).await, "{method}");
            assert_eq!((answer.0, answer.1.contains("content-length: 0")), (403, true), "{method}");
        }
        for host in ["elsewhere.example.test:8444", "hooks.example.test", "hooks.example.test:8444.evil.test", "127.0.0.1:1", ""] {
            let answer = server.signed("POST", &format!("/hooks/triggers/{open}"), host, body).await;
            assert_eq!(answer, (403, unknown.clone()), "host {host:?}");
        }
        for origin in ["https://hooks.example.test:8444", "null", ""] {
            let sign = format!("sha256={}", signature(body));
            let headers = [("Origin", origin), ("X-SwarmHub-Signature", sign.as_str())];
            let answer = server.send("POST", &format!("/hooks/triggers/{open}"), REMOTE_HOST, &headers, body).await;
            assert_eq!(answer, (403, unknown.clone()), "origin {origin:?}");
        }
        for path in [
            "/hooks/triggers", "/hooks/triggers/", "/hooks/triggers/ID/", "/hooks/triggers/ID/x", "/hooks/triggers/ID//",
            "/hooks/triggers//ID", "/hooks//triggers/ID", "//hooks/triggers/ID", "/hooks/triggers%2fID", "/hooks/triggers%2FID",
            "/hooks%2ftriggers/ID", "/hooks/triggers/ID%2f", "/hooks/triggers/ID%00", "/hooks/triggers/ID%20", "/hooks/triggers/%3ID",
            "/hooks/triggers/./ID", "/hooks/triggers/../triggers/ID", "/hooks/routines/../triggers/ID", "/hooks/triggers/ID/..",
            "/hooks/triggers/0ID", "/hooks/triggers/+ID", "/hooks/triggers/-ID", "/hooks/triggers/ID;x", "/hooks/triggers/ID.0",
            "/hooks/triggers/0", "/hooks/triggers/99999999999999999999", "/HOOKS/TRIGGERS/ID", "/hooks/routines/ID", "/hooks/slack",
            "/hooks/other/ID", "/hooks/ID", "/api/triggersID",
        ] {
            let path = path.replace("ID", &open.to_string());
            let answer = server.signed("POST", &path, REMOTE_HOST, body).await;
            assert_eq!(answer, (403, unknown.clone()), "{path}");
        }
        for id in open..=probe {
            assert_eq!(server.events(id), 0, "trigger {id}");
        }
        // The check itself still lets the opened trigger's own path through.
        assert_eq!(server.signed("POST", &format!("/hooks/triggers/{open}"), REMOTE_HOST, body).await.0, 202);
    }

    #[tokio::test]
    async fn local_requests_are_answered_as_before_and_not_counted() {
        let server = Server::start().await;
        let (id, open, paused) = {
            let db = server.history.db().unwrap();
            let made = (
                trigger(&db, "webhook", json!({})),
                trigger(&db, "webhook", json!({"remote": true})),
                trigger(&db, "webhook", json!({})),
            );
            db.execute("UPDATE triggers SET enabled=0 WHERE id=?1", [made.2]).unwrap();
            made
        };
        let (local, body) = (server.local(), r#"{"id":"evt-1","summary":"Order 1 came in"}"#);
        for id in [id, open] {
            let path = format!("/hooks/triggers/{id}");
            assert_eq!(server.send("POST", &path, &local, &[], body).await.0, 401);
            assert_eq!(server.signed("POST", &path, &local, body).await.0, 202);
            assert_eq!(server.events(id), 1);
            assert_eq!(server.signed("GET", &path, &local, "").await.0, 405);
            assert_eq!(server.send("POST", &path, &local, &[("Origin", "https://elsewhere.example.test")], body).await.0, 403);
        }
        let (status, answer) = server.signed("POST", &format!("/hooks/triggers/{paused}"), &local, body).await;
        assert_eq!((status, answer.contains("trigger_paused_or_circuit_open")), (202, true), "{answer}");
        assert_eq!(server.dispatched(paused), 1, "a 202 says that the event is stored");
        assert_eq!(server.signed("POST", "/hooks/triggers/999", &local, body).await.0, 404);
        for slot in [OTHERS, id, open, paused] {
            assert_eq!(server.refused(slot), 0);
        }
    }

    #[tokio::test]
    async fn a_paused_or_stopped_trigger_answers_202_only_for_what_it_stores_and_sends_it_on_when_it_runs_again() {
        let server = Server::start().await;
        let id = trigger(&server.history.db().unwrap(), "webhook", json!({}));
        let (hook, local, origin) = (format!("/hooks/triggers/{id}"), server.local(), format!("http://{}", server.local()));
        let api = async |path: &str, body: &str| {
            let headers = [("Authorization", "Bearer test-token"), ("Origin", origin.as_str())];
            server.send("POST", &format!("/api/triggers/{id}/{path}"), &local, &headers, body).await
        };
        let sent_on = |at: i64| {
            testing::at(&server.history, at, &crate::bots::Settings::default(), super::super::release_waiting);
            events(&server.history.db().unwrap(), id, 100).unwrap().iter().filter(|event| event.batch.is_some()).count()
        };
        let stopped = "UPDATE triggers SET circuit_open=1,circuit_reason='boom' WHERE id=?1";
        for (n, (circuit, resume)) in [(false, ("enabled", r#"{"enabled":true}"#)), (true, ("reset", ""))].into_iter().enumerate() {
            if circuit {
                server.history.db().unwrap().execute(stopped, [id]).unwrap();
            } else {
                assert_eq!(api("enabled", r#"{"enabled":false}"#).await.0, 200);
            }
            let body = json!({"id": format!("evt-{n}"), "summary": format!("Order {n} came in")}).to_string();
            assert_eq!(server.send("POST", &hook, &local, &[], &body).await.0, 401, "the signature still counts");
            assert_eq!(server.events(id), n);
            let (status, answer) = server.signed("POST", &hook, &local, &body).await;
            assert_eq!(status, 202, "{answer}");
            for part in [r#""dispatched":false"#, r#""held":true"#, r#""event_id":"#, "trigger_paused_or_circuit_open"] {
                assert!(answer.contains(part), "{part} in {answer}");
            }
            assert_eq!(server.events(id), n + 1, "stored");
            assert_eq!(sent_on(crate::history::now()), n, "no turn while it does not run");
            assert_eq!(api(resume.0, resume.1).await.0, 200);
            assert_eq!(sent_on(crate::history::now()), n + 1, "sent on once it runs again");
        }
    }

    #[tokio::test]
    async fn the_api_sets_and_clears_remote_and_lists_refusals() {
        let server = Server::start().await;
        let id = trigger(&server.history.db().unwrap(), "webhook", json!({"steer": true}));
        let hook = format!("/hooks/triggers/{id}");
        let (body, origin) = (r#"{"id":"evt-1","summary":"Order 1"}"#, format!("http://{}", server.local()));
        let api = async |method: &str, path: &str, body: &str| {
            let headers = [("Authorization", "Bearer test-token"), ("Origin", origin.as_str())];
            server.send(method, path, &server.local(), &headers, body).await
        };
        assert_eq!(server.signed("POST", &hook, REMOTE_HOST, body).await.0, 403);
        assert_eq!(server.signed("POST", "/hooks/triggers/999", REMOTE_HOST, body).await.0, 403);
        let (status, answer) = api("GET", "/api/triggers", "").await;
        assert_eq!(status, 200);
        assert!(answer.contains(r#""remote_refused":{"count":1,"#) && answer.contains(r#""remote_refused_others":{"count":1,"#), "{answer}");
        assert!(!answer.contains(SECRET), "{answer}");

        let remote = format!("/api/triggers/{id}/remote");
        let (status, answer) = api("POST", &remote, r#"{"remote":true}"#).await;
        assert_eq!(status, 200, "{answer}");
        assert!(answer.contains(r#""config":{"remote":true,"steer":true}"#), "{answer}");
        assert_eq!(server.signed("POST", &hook, REMOTE_HOST, body).await.0, 202);
        assert_eq!(api("POST", &remote, r#"{"remote":"yes"}"#).await.0, 422);
        assert_eq!(api("POST", "/api/triggers/999/remote", r#"{"remote":true}"#).await.0, 404);
        assert_eq!(api("POST", &remote, r#"{"remote":false}"#).await.0, 200);
        assert_eq!(server.signed("POST", &hook, REMOTE_HOST, body).await.0, 403);
        // The settings routes stay closed to the remote address without the access token.
        assert_eq!(server.send("POST", &remote, REMOTE_HOST, &[], r#"{"remote":true}"#).await.0, 403);

        let request = json!({"name": "New", "owner_bot": "Infra", "source_kind": "webhook", "config_json": "{}"}).to_string();
        let (status, answer) = api("POST", "/api/triggers", &request).await;
        assert_eq!(status, 201, "{answer}");
        assert!(answer.contains("works only on the server itself unless remote is on"), "{answer}");
        // Deleting a trigger drops its count, saved or not.
        assert_eq!(api("POST", &format!("/api/triggers/{id}/delete"), "").await.0, 200);
        assert_eq!(server.refused(id), 0);
    }

    #[test]
    fn remote_is_checked_and_keeps_the_secret_and_every_other_setting() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let db = history.db().unwrap();
        let config = json!({
            "filters": [{"field": "data.team", "equals": "PAY"}], "accept_sources": ["shop"], "only_if": "only paid orders", "steer": true
        });
        let id = trigger(&db, "webhook", config.clone());
        db.execute("UPDATE triggers SET consecutive_failures=1,circuit_open=1,circuit_reason='boom' WHERE id=?1", [id]).unwrap();
        let before = one(&db, id).unwrap().unwrap();
        assert!(!config_remote(&before.config), "off by default");
        assert!(!accepts(&history, &format!("/hooks/triggers/{id}")));

        let on = set(&db, id, true, T0 + 5).unwrap().unwrap().unwrap();
        assert!(config_remote(&on.config) && accepts(&history, &format!("/hooks/triggers/{id}")));
        let mut expected = config.clone();
        expected["remote"] = json!(true);
        assert_eq!(on, Trigger { config: expected.clone(), updated_ms: T0 + 5, ..before.clone() });
        assert_eq!(on.webhook_secret_hash.as_deref(), Some(SECRET));
        // The other ways to edit a trigger keep it, and the source parser never sees it.
        set_steer(&db, id, false, T0 + 6).unwrap();
        let limits = TriggerLimits { cooldown_secs: Some(9), steer: Some(true), ..Default::default() };
        assert_eq!(set_limits(&db, id, &limits, T0 + 7).unwrap().unwrap().config, expected);
        assert!(serde_json::from_value::<super::super::webhooks::WebhookConfig>(super::super::source_config(&expected)).is_ok());

        let off = set(&db, id, false, T0 + 8).unwrap().unwrap().unwrap();
        assert_eq!((off.config, off.webhook_secret_hash), (config.clone(), before.webhook_secret_hash));
        assert!(set_config(&db, id, &json!({"remote": true}), T0 + 9).unwrap().is_ok());
        assert!(accepts(&history, &format!("/hooks/triggers/{id}")));
        assert!(set_config(&db, id, &json!({}), T0 + 9).unwrap().is_ok());
        assert!(!accepts(&history, &format!("/hooks/triggers/{id}")));
        for bad in [json!("true"), json!(1), json!(null)] {
            let why = set_config(&db, id, &json!({"remote": bad}), T0 + 9).unwrap().unwrap_err();
            assert_eq!(why, "remote must be a JSON boolean (true or false).");
        }

        let probe = trigger(&db, "health_probe", json!({"probe": "systemd", "unit": "a.service"}));
        assert_eq!(set(&db, probe, true, T0).unwrap().unwrap_err(), WEBHOOK_ONLY);
        let config = json!({"probe": "systemd", "unit": "a.service", "remote": true});
        assert_eq!(set_config(&db, probe, &config, T0).unwrap().unwrap_err(), WEBHOOK_ONLY);
        assert!(set(&db, 999, true, T0).unwrap().unwrap().is_none());
    }

    #[test]
    fn refusals_are_counted_in_memory_and_saved_at_most_once_a_minute() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        let (a, b) = {
            let db = history.db().unwrap();
            (trigger(&db, "webhook", json!({})), trigger(&db, "webhook", json!({})))
        };
        let saved = || -> Vec<(i64, i64, i64, i64)> {
            let db = history.db().unwrap();
            let mut rows = db.prepare("SELECT slot,count,first_ms,last_ms FROM trigger_refusals ORDER BY slot").unwrap();
            rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
        };
        let shown = |slot| refusals(&history.db().unwrap(), slot).unwrap();
        let path = |id: i64| format!("/hooks/triggers/{id}");
        assert!(!save(&history, T0).unwrap(), "nothing to save");

        // A flood over many numbers takes one slot, and nothing reaches the database.
        for n in 0..500 {
            refused(&history, &path(a), T0 + n);
            refused(&history, &path(1_000 + n), T0 + n);
        }
        refused(&history, "/hooks/triggers/1/x", T0 + 500);
        refused(&history, "/api/triggers", T0 + 500);
        refused(&history, "/hooks/slack", T0 + 500);
        assert!(saved().is_empty());
        assert_eq!(waiting()[&file(&history.db().unwrap())].slots.len(), 2);
        assert_eq!(shown(a), Some(Refused { count: 500, first_ms: T0, last_ms: T0 + 499 }));
        assert_eq!(shown(OTHERS), Some(Refused { count: 501, first_ms: T0, last_ms: T0 + 500 }));
        assert_eq!(shown(b), None);

        assert!(save(&history, T0 + 1_000).unwrap());
        let first = [(OTHERS, 501, T0, T0 + 500), (a, 500, T0, T0 + 499)];
        assert_eq!(saved(), first);
        assert_eq!(shown(a).unwrap().count, 500, "not counted twice");
        // Within the next minute nothing is written, and the list still shows the newest count.
        refused(&history, &path(a), T0 + 2_000);
        assert!(!save(&history, T0 + 60_999).unwrap());
        assert_eq!(saved(), first);
        assert_eq!(shown(a), Some(Refused { count: 501, first_ms: T0, last_ms: T0 + 2_000 }));
        assert!(save(&history, T0 + 61_000).unwrap());
        assert_eq!(saved()[1], (a, 501, T0, T0 + 2_000));
        // A clock set back does not stop the saving.
        refused(&history, &path(b), T0 - 5_000);
        assert!(save(&history, T0 - 5_000).unwrap());

        let text = list_text(&history.db().unwrap(), chrono_tz::UTC).unwrap();
        assert!(text.contains("· refused remote requests: 501 (first 17 Nov 17:20, last 17 Nov 17:20)"), "{text}");
        assert!(text.contains("Refused remote requests to other /hooks/triggers paths: 501 (first "), "{text}");

        // A trigger deleted before the save adds to the shared row, and its own row goes with it.
        refused(&history, &path(a), T0 + 3_000);
        history.db().unwrap().execute("DELETE FROM triggers WHERE id=?1", [a]).unwrap();
        assert!(save(&history, T0 + 200_000).unwrap());
        assert_eq!(saved(), [(OTHERS, 502, T0, T0 + 3_000), (b, 1, T0 - 5_000, T0 - 5_000)]);
        refused(&history, &path(b), T0 + 4_000);
        forget(&history.db().unwrap(), b);
        assert_eq!(shown(b).unwrap().count, 1);
    }

    #[test]
    fn counts_that_could_not_be_saved_are_kept() {
        let (_scratch, history) = testing::journal(&["Main", "Infra"]);
        refused(&history, "/hooks/triggers/5", T0);
        history.db().unwrap().execute_batch("ALTER TABLE trigger_refusals RENAME TO away").unwrap();
        assert!(save(&history, T0).is_err());
        history.db().unwrap().execute_batch("ALTER TABLE away RENAME TO trigger_refusals").unwrap();
        refused(&history, "/hooks/triggers/5", T0 + 1);
        assert!(save(&history, T0 + SAVE_EVERY_MS).unwrap());
        assert_eq!(refusals(&history.db().unwrap(), OTHERS).unwrap().unwrap().count, 2);
    }
}
