//! How the Mac app arranges its sidebar, kept on the workspace so the iPhone app can show the same list.
//!
//! One layout per workspace: pinned bot ids, named sections with their bots and folds, and each bot's look as the
//! Mac stores it. The Mac writes it, the phone only reads it. Every accepted write gets the next revision, and a
//! write carries the revision it was based on: one based on an older copy is refused with the current copy, so a
//! Mac never overwrites a change another Mac made. Fields this server does not know are kept as they came.

use crate::{
    Workspace,
    history::{self, StoreError},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};

/// The largest request body, and so the largest layout, the workspace keeps.
pub(crate) const MAX_BYTES: usize = 64 * 1024;
/// The Mac's `SidebarOrganisation.maxPinned`.
pub(crate) const MAX_PINNED: usize = 9;
const MAX_ID: usize = 128;
const MAX_NAME: usize = 48;

pub(crate) fn routes() -> Router<Workspace> {
    Router::new().route("/api/app/layout", get(read).put(write))
}

/// The stored layout and its revision; revision 0 and no layout while nothing was saved.
pub(crate) fn load(db: &Connection) -> rusqlite::Result<(i64, Value)> {
    let row: Option<(i64, String)> = db
        .query_row("SELECT revision, layout FROM app_layout WHERE id=1", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    Ok(match row {
        Some((revision, text)) => (revision, serde_json::from_str(&text).unwrap_or(Value::Null)),
        None => (0, Value::Null),
    })
}

#[derive(Debug, PartialEq)]
pub(crate) enum Saved {
    Accepted(i64),
    /// The write was based on another revision: here is the current copy.
    Stale(i64, Value),
}

/// Keeps `layout` when `base` is the stored revision.
pub(crate) fn save(db: &mut Connection, base: i64, layout: &Value, now: i64) -> rusqlite::Result<Saved> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (current, stored) = load(&tx)?;
    if base != current {
        return Ok(Saved::Stale(current, stored));
    }
    let next = current + 1;
    tx.execute(
        "INSERT INTO app_layout (id, revision, layout, updated_ms) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET revision=excluded.revision, layout=excluded.layout, updated_ms=excluded.updated_ms",
        params![next, layout.to_string(), now],
    )?;
    tx.commit()?;
    Ok(Saved::Accepted(next))
}

fn id(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty() && text.len() <= MAX_ID)
}

fn optional_text(object: &Map<String, Value>, key: &str) -> bool {
    object.get(key).is_none_or(|value| value.is_null() || value.as_str().is_some_and(|text| text.len() <= MAX_ID))
}

/// What is wrong with a layout, or None when it can be kept. Only the fields the apps read are checked.
pub(crate) fn problem(layout: &Value) -> Option<&'static str> {
    let Some(layout) = layout.as_object() else { return Some("The layout is an object.") };
    if let Some(pinned) = layout.get("pinned") {
        let Some(pinned) = pinned.as_array() else { return Some("pinned is a list of bot ids.") };
        if pinned.len() > MAX_PINNED {
            return Some("At most 9 bots can be pinned.");
        }
        if !pinned.iter().all(id) {
            return Some("pinned is a list of bot ids.");
        }
    }
    if let Some(sections) = layout.get("sections") {
        let Some(sections) = sections.as_array() else { return Some("sections is a list.") };
        for section in sections {
            let Some(section) = section.as_object() else { return Some("Each section is an object.") };
            if !section.get("id").is_some_and(id) {
                return Some("Each section has an id.");
            }
            let name = section.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default();
            if name.is_empty() || name.chars().count() > MAX_NAME {
                return Some("Each section has a name up to 48 characters.");
            }
            if section.get("collapsed").is_some_and(|value| !value.is_boolean()) {
                return Some("collapsed is true or false.");
            }
            if !section.get("bots").is_none_or(|bots| bots.as_array().is_some_and(|bots| bots.iter().all(id))) {
                return Some("A section's bots is a list of bot ids.");
            }
        }
    }
    if layout.get("unsectioned_collapsed").is_some_and(|value| !value.is_boolean()) {
        return Some("unsectioned_collapsed is true or false.");
    }
    if let Some(bots) = layout.get("bots") {
        let Some(bots) = bots.as_object() else { return Some("bots maps a bot id to its look.") };
        for (key, look) in bots {
            let Some(look) = look.as_object() else { return Some("Each bot's look is an object.") };
            if key.is_empty() || key.len() > MAX_ID || !optional_text(look, "avatar_name") || !optional_text(look, "colour") {
                return Some("A bot's look has an avatar_name and a colour.");
            }
            match look.get("avatar_mark") {
                None | Some(Value::Null) => {}
                Some(Value::Object(mark)) if mark.get("shape").is_some_and(id) && mark.get("colour").is_some_and(id) => {}
                _ => return Some("avatar_mark has a shape and a colour."),
            }
        }
    }
    None
}

fn refusal(status: StatusCode, kind: &str, error: &str) -> Response {
    (status, Json(json!({"error": error, "kind": kind}))).into_response()
}

async fn read(State(w): State<Workspace>) -> Result<Response, StoreError> {
    let (revision, layout) = load(&*w.history.db()?)?;
    Ok(Json(json!({"revision": revision, "layout": layout})).into_response())
}

async fn write(State(w): State<Workspace>, bytes: Bytes) -> Result<Response, StoreError> {
    if bytes.len() > MAX_BYTES {
        return Ok(refusal(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "The layout is larger than 64 KiB."));
    }
    let shape = "Send {\"base_revision\": number, \"layout\": {...}}.";
    let Ok(Value::Object(mut body)) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid", shape));
    };
    let (Some(base), Some(layout)) = (body.get("base_revision").and_then(Value::as_i64), body.remove("layout")) else {
        return Ok(refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid", shape));
    };
    if let Some(problem) = problem(&layout) {
        return Ok(refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid", problem));
    }
    let saved = save(&mut *w.history.db()?, base, &layout, history::now())?;
    Ok(match saved {
        Saved::Accepted(revision) => Json(json!({"revision": revision, "layout": layout})).into_response(),
        Saved::Stale(revision, current) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "The layout changed on the workspace since this copy was read.",
                "kind": "revision_conflict",
                "revision": revision,
                "layout": current,
            })),
        )
            .into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::testing;

    fn layout() -> Value {
        json!({
            "pinned": ["jarvis-id"],
            "sections": [{"id": "6c1f", "name": "Infra", "collapsed": true, "bots": ["dmt-id"]}],
            "unsectioned_collapsed": false,
            "bots": {"dmt-id": {"avatar_name": "faceSky", "avatar_mark": {"shape": "blob", "colour": "green"}, "colour": null}},
            "from_a_later_mac": {"kept": true}
        })
    }

    #[test]
    fn a_write_based_on_the_stored_revision_is_kept_and_an_older_one_is_refused_with_the_current_copy() {
        let (_scratch, history) = testing::journal(&["Jarvis", "DMT"]);
        let mut db = history.db().unwrap();
        assert_eq!(load(&db).unwrap(), (0, Value::Null), "nothing stored yet");
        assert_eq!(save(&mut db, 0, &layout(), 1).unwrap(), Saved::Accepted(1));
        assert_eq!(load(&db).unwrap(), (1, layout()), "unknown fields are kept");
        let other = json!({"pinned": []});
        assert_eq!(save(&mut db, 0, &other, 2).unwrap(), Saved::Stale(1, layout()), "a second Mac with the old copy");
        assert_eq!(save(&mut db, 1, &other, 3).unwrap(), Saved::Accepted(2));
        assert_eq!(load(&db).unwrap(), (2, other));
        assert_eq!(save(&mut db, 7, &layout(), 4).unwrap(), Saved::Stale(2, json!({"pinned": []})), "a revision from the future");
    }

    #[test]
    fn only_a_layout_the_apps_can_read_is_kept() {
        assert_eq!(problem(&layout()), None);
        assert_eq!(problem(&json!({})), None);
        let ten: Vec<String> = (0..10).map(|n| format!("bot-{n}")).collect();
        for (bad, why) in [
            (json!([]), "not an object"),
            (json!({"pinned": ten}), "ten pins"),
            (json!({"pinned": [1]}), "pin not an id"),
            (json!({"sections": [{"id": "a", "name": "  ", "bots": []}]}), "blank name"),
            (json!({"sections": [{"id": "a", "name": "x".repeat(49), "bots": []}]}), "long name"),
            (json!({"sections": [{"name": "x", "bots": []}]}), "no id"),
            (json!({"sections": [{"id": "a", "name": "x", "bots": "dmt"}]}), "bots not a list"),
            (json!({"sections": [{"id": "a", "name": "x", "collapsed": "yes"}]}), "collapsed not a flag"),
            (json!({"unsectioned_collapsed": 1}), "fold not a flag"),
            (json!({"bots": {"dmt-id": {"avatar_mark": {"shape": "blob"}}}}), "mark without colour"),
            (json!({"bots": {"dmt-id": {"colour": 3}}}), "colour not text"),
        ] {
            assert!(problem(&bad).is_some(), "{why}");
        }
    }

    #[tokio::test]
    async fn the_route_reads_writes_and_refuses_a_stale_or_oversized_write() {
        let scratch = tempfile::tempdir().unwrap();
        let (_journal, history) = testing::journal(&["Jarvis"]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "b".repeat(64);
        let app = crate::workspace_router(crate::Workspace {
            core: crate::Core(scratch.path().join("core.sock")),
            history,
            worker_core: None,
            fleet_policy: Ok(None),
            parks: crate::parks::Service::default(),
            approvals: Default::default(),
            drafts: Default::default(),
            connected_files: None,
            drive_access: Default::default(),
            browser_boxes: Default::default(),
            drive_files: None,
            github_project: None,
            vault: None,
            slack: None,
            port,
            token: token.clone(),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{port}/api/app/layout");
        let origin = format!("http://127.0.0.1:{port}");
        async fn json_of(response: reqwest::Response) -> Value {
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
        }
        let put = |body: String| client.put(&url).bearer_auth(&token).header("Origin", &origin).header("Content-Type", "application/json").body(body).send();

        let empty = json_of(client.get(&url).bearer_auth(&token).send().await.unwrap()).await;
        assert_eq!(empty, json!({"revision": 0, "layout": null}));

        let first = put(json!({"base_revision": 0, "layout": layout()}).to_string()).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(json_of(first).await["revision"], 1);

        let stale = put(json!({"base_revision": 0, "layout": {"pinned": []}}).to_string()).await.unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let stale = json_of(stale).await;
        assert_eq!((stale["kind"].clone(), stale["revision"].clone(), stale["layout"].clone()), (json!("revision_conflict"), json!(1), layout()));

        let bad = put(json!({"base_revision": 1, "layout": {"pinned": "jarvis"}}).to_string()).await.unwrap();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let big = put(json!({"base_revision": 1, "layout": {"note": "x".repeat(MAX_BYTES)}}).to_string()).await.unwrap();
        assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let missing = put(json!({"layout": {}}).to_string()).await.unwrap();
        assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let read = json_of(client.get(&url).bearer_auth(&token).send().await.unwrap()).await;
        assert_eq!(read, json!({"revision": 1, "layout": layout()}));
        let anonymous = client.get(&url).send().await.unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        server.abort();
    }
}
