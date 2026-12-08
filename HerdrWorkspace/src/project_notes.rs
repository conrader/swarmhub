//! Project Library. Only approved revisions are inputs to retrieval. The operator uses the
//! workspace bearer API. Bot commands run inside the desk's authenticated launch transaction.
mod retrieval;
pub(crate) mod secret_scan;
mod web;
pub(crate) use retrieval::prepare_search;
pub(crate) use web::routes;

use crate::{bots::Bot, projects};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

pub(crate) const MAX_BODY_CHARS: usize = 128_000;
const MAX_BULK_IMPORT_ITEMS: usize = 500;
const IMPORT_AUTHOR_ID: &str = "workspace-operator";
const IMPORT_AUTHOR_NAME: &str = "Workspace operator";

const MISSING: &str = "Project or note unavailable.";
const STALE: &str = "The note has changed. Read the current revision before proposing an edit.";

/// Source-system identities are distinct from the project/note/revision used for authorization.
/// Links and digests are citations, never fetch instructions.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provenance {
    pub(crate) system: String,
    pub(crate) record_id: String,
    pub(crate) source_project: Option<String>,
    pub(crate) revision: Option<String>,
    pub(crate) created_ms: Option<i64>,
    pub(crate) updated_ms: Option<i64>,
    #[serde(default)]
    pub(crate) links: Vec<String>,
    #[serde(default)]
    pub(crate) attachment_sha256: Vec<String>,
}

impl Provenance {
    fn valid(&self) -> bool {
        bounded(&self.system, 100)
            && bounded(&self.record_id, 256)
            && self
                .source_project
                .as_deref()
                .is_none_or(|v| bounded(v, 256))
            && self.revision.as_deref().is_none_or(|v| bounded(v, 128))
            && self.links.len() <= 16
            && self.links.iter().all(|v| bounded(v, 512))
            && self.attachment_sha256.len() <= 16
            && self
                .attachment_sha256
                .iter()
                .all(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()))
    }
}

fn provenance_at(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<Provenance>> {
    row.get::<_, Option<String>>(index)?
        .map(|s| {
            serde_json::from_str(&s).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    NoteSearch {
        project: i64,
        query: String,
    },
    NoteGet {
        project: i64,
        note: i64,
        revision: Option<i64>,
    },
    NotePropose {
        project: i64,
        note: Option<i64>,
        base: Option<i64>,
        key: String,
        title: String,
        body: String,
        source: String,
        provenance: Option<Provenance>,
    },
}

impl Command {
    pub(crate) fn parse(name: &str, args: &Value) -> Result<Self, String> {
        let mut args = args
            .as_object()
            .cloned()
            .ok_or("Expected note arguments.")?;
        if args.insert("tool".into(), json!(name)).is_some() {
            return Err("Unexpected tool argument.".into());
        }
        serde_json::from_value(Value::Object(args))
            .map_err(|_| "Invalid project note arguments.".into())
    }
    fn project(&self) -> i64 {
        match self {
            Self::NoteSearch { project, .. }
            | Self::NoteGet { project, .. }
            | Self::NotePropose { project, .. } => *project,
        }
    }
}

pub(crate) fn definitions() -> Vec<Value> {
    let id = json!({"type":"integer","minimum":1});
    let string = |limit| json!({"type":"string","minLength":1,"maxLength":limit});
    let provenance = json!({"type":"object","additionalProperties":false,"required":["system","record_id"],
        "properties":{"system":string(100),"record_id":string(256),"source_project":string(256),"revision":string(128),
        "created_ms":{"type":"integer"},"updated_ms":{"type":"integer"},
        "links":{"type":"array","maxItems":16,"items":string(512)},
        "attachment_sha256":{"type":"array","maxItems":16,"items":{"type":"string","pattern":"^[a-fA-F0-9]{64}$"}}}});
    let tool = |name, description, properties: Value, required: &[&str]| {
        json!({
            "name":name,"description":description,"inputSchema":{
                "type":"object","properties":properties,"required":required,"additionalProperties":false
            }
        })
    };
    vec![
        tool(
            "note_search",
            "Search approved notes in one granted project. Results cite the exact revision.",
            json!({"project":id,"query":string(256)}),
            &["project", "query"],
        ),
        tool(
            "note_get",
            "Read a project note. Supply the cited revision to read that exact version.",
            json!({"project":id,"note":id,"revision":id}),
            &["project", "note"],
        ),
        tool(
            "note_propose",
            "Propose a private draft for operator review. Reuse key for retries. For edits supply note and base revision together. Source is a plain-text citation.",
            json!({"project":id,"note":id,"base":id,"key":string(100),"title":string(160),"body":string(MAX_BODY_CHARS),"source":string(512),"provenance":provenance}),
            &["project", "key", "title", "body", "source"],
        ),
    ]
}

fn bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.contains('\0')
}

pub(crate) fn bot_command(
    db: &Connection,
    key: &str,
    bot: &Bot,
    command: Command,
    now: i64,
) -> rusqlite::Result<Result<String, String>> {
    let project = command.project();
    if !bot.projects.contains(&project) || !projects::can_use(db, key, project)? {
        return Ok(Err(MISSING.into()));
    }
    let result = match command {
        Command::NoteSearch { query, .. } => {
            if !bounded(&query, 256) {
                return Ok(Err("Use a query of 1–256 characters.".into()));
            }
            Ok(json!(retrieval::search(
                db,
                project,
                &query,
                retrieval::model()
            )?))
        }
        Command::NoteGet { note, revision, .. } => {
            get(db, project, note, revision, false)?.ok_or(MISSING)
        }
        Command::NotePropose {
            note,
            base,
            key: request,
            title,
            body,
            source,
            provenance,
            ..
        } => {
            if !bounded(&request, 100)
                || !bounded(&title, 160)
                || !bounded(&body, MAX_BODY_CHARS)
                || !bounded(&source, 512)
                || provenance.as_ref().is_some_and(|p| !p.valid())
                || note.is_some() != base.is_some()
                || note.is_some_and(|id| id <= 0)
                || base.is_some_and(|id| id <= 0)
            {
                return Ok(Err("Invalid draft fields or base revision.".into()));
            }
            if let Err(violation) = secret_scan::check_note(&title, &body, &source) {
                return Ok(Err(violation.safe_message()));
            }
            let original = match (note, base) {
                (Some(note), Some(base)) => db
                    .query_row(
                        "SELECT provenance FROM note_revisions WHERE project=?1 AND note=?2 AND revision=?3",
                        params![project, note, base],
                        |r| provenance_at(r, 0),
                    )
                    .optional()?
                    .flatten(),
                _ => None,
            };
            if let (Some(prior), Some(next)) = (&original, &provenance) {
                if prior.system != next.system
                    || prior.record_id != next.record_id
                    || prior.source_project != next.source_project
                {
                    return Ok(Err(
                        "An edit must retain the note's source record identity.".into(),
                    ));
                }
            }
            let provenance = provenance.or(original).map(|p| json!(p).to_string());
            // Resolve retries before checking the head. A commit followed by a lost receipt can
            // be retried even after the operator has published this proposal.
            let prior = db
                .query_row(
                    "SELECT id,note IS ?4 AND base IS ?5 AND title=?6 AND body=?7 AND source=?8 AND provenance IS ?9
                     FROM note_proposals WHERE project=?1 AND author=?2 AND request_key=?3",
                    params![
                        project,
                        bot.id,
                        request,
                        note,
                        base,
                        title,
                        body,
                        source,
                        provenance
                    ],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?;
            if let Some((id, same)) = prior {
                if same {
                    proposal_receipt(db, project, id)?.ok_or(MISSING)
                } else {
                    Err("That proposal key already identifies different content.")
                }
            } else {
                if let Some(note) = note {
                    match head(db, project, note)? {
                        None => return Ok(Err(MISSING.into())),
                        current if current != base => return Ok(Err(STALE.into())),
                        _ => {}
                    }
                }
                let id: i64 = db.query_row(
                    "INSERT INTO note_proposals
                     (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,provenance)
                     VALUES(?1,?2,?3,?4,?5,(SELECT id FROM journal WHERE launch_key=?6),?7,?8,?9,?10,?11,?12)
                     RETURNING id",
                    params![
                        project,
                        note,
                        base,
                        bot.id,
                        bot.name,
                        key,
                        request,
                        title,
                        body,
                        source,
                        now,
                        provenance
                    ],
                    |r| r.get(0),
                )?;
                Ok(json!({"proposal":id,"state":"pending"}))
            }
        }
    };
    Ok(result.map(|v| v.to_string()).map_err(str::to_owned))
}

fn head(db: &Connection, project: i64, note: i64) -> rusqlite::Result<Option<i64>> {
    let latest: Option<(i64, Option<i64>)> = db
        .query_row(
            "SELECT revision, archived_ms FROM note_revisions
             WHERE project=?1 AND note=?2
             ORDER BY revision DESC LIMIT 1",
            params![project, note],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match latest {
        Some((revision, None)) => Some(revision),
        _ => None,
    })
}

fn get(
    db: &Connection,
    project: i64,
    note: i64,
    revision: Option<i64>,
    include_archived: bool,
) -> rusqlite::Result<Option<Value>> {
    if !include_archived {
        let latest_archived: Option<Option<i64>> = db
            .query_row(
                "SELECT archived_ms FROM note_revisions
                 WHERE project=?1 AND note=?2
                 ORDER BY revision DESC LIMIT 1",
                params![project, note],
                |r| r.get(0),
            )
            .optional()?;
        match latest_archived {
            None | Some(Some(_)) => return Ok(None),
            Some(None) => {}
        }
    }
    let row = db
        .query_row(
            "SELECT revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance,archived_ms
             FROM note_revisions WHERE project=?1 AND note=?2 AND (?3 IS NULL OR revision=?3)
             ORDER BY revision DESC LIMIT 1",
            params![project, note, revision],
            |r| {
                let archived_ms: Option<i64> = r.get(10)?;
                if !include_archived && archived_ms.is_some() {
                    return Ok(None);
                }
                let mut value = json!({
                    "project": project,
                    "note": note,
                    "revision": r.get::<_, i64>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "body": r.get::<_, String>(2)?,
                    "source": r.get::<_, String>(3)?,
                    "author": r.get::<_, String>(4)?,
                    "author_name": r.get::<_, String>(5)?,
                    "proposed_ms": r.get::<_, i64>(6)?,
                    "approved_by": r.get::<_, String>(7)?,
                    "approved_ms": r.get::<_, i64>(8)?,
                    "provenance": provenance_at(r, 9)?,
                });
                if include_archived {
                    value["archived_ms"] = json!(archived_ms);
                }
                Ok(Some(value))
            },
        )
        .optional()?
        .flatten();
    Ok(row)
}

pub(super) fn archive_note(
    db: &Connection,
    project: i64,
    note: i64,
    archived: bool,
    now: i64,
) -> rusqlite::Result<Option<Value>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_revisions WHERE project=?1 AND note=?2)",
        params![project, note],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    if archived {
        db.execute(
            "UPDATE note_revisions SET archived_ms=?3
             WHERE project=?1 AND note=?2 AND archived_ms IS NULL",
            params![project, note, now],
        )?;
    } else {
        db.execute(
            "UPDATE note_revisions SET archived_ms=NULL
             WHERE project=?1 AND note=?2 AND archived_ms IS NOT NULL",
            params![project, note],
        )?;
    }
    let current_archived_ms: Option<i64> = db
        .query_row(
            "SELECT archived_ms FROM note_revisions
             WHERE project=?1 AND note=?2
             ORDER BY revision DESC LIMIT 1",
            params![project, note],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(Some(json!({
        "project": project,
        "note": note,
        "archived": current_archived_ms.is_some(),
        "archived_ms": current_archived_ms,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BulkImportItem {
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) source: String,
    #[serde(default)]
    pub(crate) provenance: Option<Provenance>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ImportError {
    Input(String),
    Conflict(&'static str),
}

pub(crate) fn bulk_import(
    db: &Connection,
    project: i64,
    items: &[BulkImportItem],
    now: i64,
) -> rusqlite::Result<Result<Value, ImportError>> {
    if items.is_empty() || items.len() > MAX_BULK_IMPORT_ITEMS {
        return Ok(Err(ImportError::Input(format!(
            "Import between 1 and {MAX_BULK_IMPORT_ITEMS} notes per request."
        ))));
    }
    let mut seen_keys = HashSet::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        if !bounded(&item.key, 100)
            || !bounded(&item.title, 160)
            || !bounded(&item.body, MAX_BODY_CHARS)
            || !bounded(&item.source, 512)
            || item.provenance.as_ref().is_some_and(|p| !p.valid())
        {
            return Ok(Err(ImportError::Input(format!(
                "Invalid note fields in import item {idx}."
            ))));
        }
        if !seen_keys.insert(item.key.as_str()) {
            return Ok(Err(ImportError::Input(format!(
                "Duplicate import key in batch at item {idx}."
            ))));
        }
        if let Err(violation) = secret_scan::check_note(&item.title, &item.body, &item.source) {
            return Ok(Err(ImportError::Input(format!(
                "Import item {idx} (key '{}'): {}",
                item.key,
                violation.safe_message()
            ))));
        }
        let provenance = item.provenance.as_ref().map(|p| json!(p).to_string());
        let conflict: Option<bool> = db
            .query_row(
                "SELECT NOT (title=?4 AND body=?5 AND source=?6 AND provenance IS ?7)
                 FROM note_proposals
                 WHERE project=?1 AND author=?2 AND request_key=?3",
                params![
                    project,
                    IMPORT_AUTHOR_ID,
                    item.key,
                    item.title,
                    item.body,
                    item.source,
                    provenance
                ],
                |r| r.get(0),
            )
            .optional()?;
        if conflict == Some(true) {
            return Ok(Err(ImportError::Conflict(
                "That import key already identifies different content.",
            )));
        }
    }

    let mut receipts = Vec::with_capacity(items.len());
    let mut imported = 0usize;
    let mut unchanged = 0usize;
    for item in items {
        let provenance = item.provenance.as_ref().map(|p| json!(p).to_string());
        let prior = db
            .query_row(
                "SELECT p.id, p.title=?4 AND p.body=?5 AND p.source=?6 AND p.provenance IS ?7, r.note, r.revision
                 FROM note_proposals p
                 LEFT JOIN note_revisions r ON r.project=p.project AND r.proposal=p.id
                 WHERE p.project=?1 AND p.author=?2 AND p.request_key=?3",
                params![
                    project,
                    IMPORT_AUTHOR_ID,
                    item.key,
                    item.title,
                    item.body,
                    item.source,
                    provenance
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, bool>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, same, note, revision)) = prior {
            if !same {
                return Ok(Err(ImportError::Conflict(
                    "That import key already identifies different content.",
                )));
            }
            unchanged += 1;
            receipts.push(json!({
                "key": item.key,
                "proposal": id,
                "note": note.unwrap_or(id),
                "revision": revision.unwrap_or(1),
                "status": "unchanged",
            }));
            continue;
        }
        let id: i64 = db.query_row(
            "INSERT INTO note_proposals
             (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,state,provenance)
             VALUES(?1,NULL,NULL,?2,?3,0,?4,?5,?6,?7,?8,'approved',?9)
             RETURNING id",
            params![
                project,
                IMPORT_AUTHOR_ID,
                IMPORT_AUTHOR_NAME,
                item.key,
                item.title,
                item.body,
                item.source,
                now,
                provenance
            ],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO note_revisions
             (proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
             SELECT id,project,id,1,title,body,source,author,author_name,proposed_ms,'workspace operator',?3,provenance
             FROM note_proposals WHERE project=?1 AND id=?2",
            params![project, id, now],
        )?;
        retrieval::index_revision(db, project, id, retrieval::model())?;
        imported += 1;
        receipts.push(json!({
            "key": item.key,
            "proposal": id,
            "note": id,
            "revision": 1,
            "status": "imported",
        }));
    }
    Ok(Ok(json!({
        "imported": imported,
        "unchanged": unchanged,
        "items": receipts,
    })))
}

fn proposal_receipt(db: &Connection, project: i64, id: i64) -> rusqlite::Result<Option<Value>> {
    db.query_row(
        "SELECT p.state,r.note,r.revision
         FROM note_proposals p LEFT JOIN note_revisions r ON r.project=p.project AND r.proposal=p.id
         WHERE p.project=?1 AND p.id=?2",
        params![project, id],
        |r| {
            let state: String = r.get(0)?;
            Ok(if state == "approved" {
                json!({"proposal":id,"state":state,"note":r.get::<_,i64>(1)?,"revision":r.get::<_,i64>(2)?})
            } else {
                json!({"proposal":id,"state":state})
            })
        },
    )
    .optional()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReviewError {
    Missing,
    Conflict(&'static str),
    SecretRejected(String),
}

fn review(
    db: &Connection,
    project: i64,
    id: i64,
    approve: bool,
    now: i64,
) -> rusqlite::Result<Result<Value, ReviewError>> {
    let draft = db
        .query_row(
            "SELECT note,base,state,author,launch,title,body,source FROM note_proposals WHERE project=?1 AND id=?2",
            params![project, id],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((target, base, state, author, launch, title, body, source)) = draft else {
        return Ok(Err(ReviewError::Missing));
    };
    let next = if approve { "approved" } else { "declined" };
    if state == next {
        return Ok(proposal_receipt(db, project, id)?.ok_or(ReviewError::Missing));
    }
    if state != "pending" {
        return Ok(Err(ReviewError::Conflict(
            "This proposal was already reviewed.",
        )));
    }
    if approve {
        // Defense-in-depth: refuse publishing any draft containing secret-shaped values
        // (including drafts queued before the secret-scan gate was installed).
        if let Err(violation) = secret_scan::check_note(&title, &body, &source) {
            return Ok(Err(ReviewError::SecretRejected(violation.safe_message())));
        }
        // A queued draft cannot publish after its bot loses either its registration or its grant.
        let key = db
            .query_row(
                "SELECT launch_key FROM journal WHERE id=?1",
                [launch],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let Some(key) = key else {
            return Ok(Err(ReviewError::Missing));
        };
        let crate::bots::Who::Bot(bot) = crate::bots::of_launch(db, &key)? else {
            return Ok(Err(ReviewError::Missing));
        };
        if bot.id != author
            || !bot.projects.contains(&project)
            || !projects::can_use(db, &key, project)?
        {
            return Ok(Err(ReviewError::Missing));
        }
        if let Some(note) = target {
            if head(db, project, note)? != base {
                return Ok(Err(ReviewError::Conflict(STALE)));
            }
        }
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
             SELECT id,project,coalesce(note,id),coalesce(base,0)+1,title,body,source,author,author_name,proposed_ms,'workspace operator',?3,provenance
             FROM note_proposals WHERE project=?1 AND id=?2",
            params![project, id, now],
        )?;
        retrieval::index_revision(db, project, id, retrieval::model())?;
    }
    db.execute(
        "UPDATE note_proposals SET state=?3 WHERE project=?1 AND id=?2",
        params![project, id, next],
    )?;
    Ok(proposal_receipt(db, project, id)?.ok_or(ReviewError::Missing))
}

#[cfg(test)]
mod tests;
