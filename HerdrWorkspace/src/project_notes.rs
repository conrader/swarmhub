//! Project Library. Only approved revisions are inputs to retrieval. The operator uses the
//! workspace bearer API. Bot commands run inside the desk's authenticated launch transaction.
mod retrieval;
mod web;
pub(crate) use retrieval::prepare_search;
pub(crate) use web::routes;

use crate::{bots::Bot, projects};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MISSING: &str = "Project or note unavailable.";
const STALE: &str = "The note has changed. Read the current revision before proposing an edit.";

/// Source-system identities are distinct from the project/note/revision used for authorization.
/// Links and digests are citations, never fetch instructions.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provenance {
    system: String,
    record_id: String,
    source_project: Option<String>,
    revision: Option<String>,
    created_ms: Option<i64>,
    updated_ms: Option<i64>,
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    attachment_sha256: Vec<String>,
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
            json!({"project":id,"note":id,"base":id,"key":string(100),"title":string(160),"body":string(12000),"source":string(512),"provenance":provenance}),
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
        Command::NoteGet { note, revision, .. } => get(db, project, note, revision)?.ok_or(MISSING),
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
                || !bounded(&body, 12000)
                || !bounded(&source, 512)
                || provenance.as_ref().is_some_and(|p| !p.valid())
                || note.is_some() != base.is_some()
                || note.is_some_and(|id| id <= 0)
                || base.is_some_and(|id| id <= 0)
            {
                return Ok(Err("Invalid draft fields or base revision.".into()));
            }
            let original = match (note,base) {
                (Some(note),Some(base)) => db.query_row(
                    "SELECT provenance FROM note_revisions WHERE project=?1 AND note=?2 AND revision=?3",
                    params![project,note,base], |r| provenance_at(r,0)).optional()?.flatten(),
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
            let prior = db.query_row("SELECT id,note IS ?4 AND base IS ?5 AND title=?6 AND body=?7 AND source=?8 AND provenance IS ?9
                FROM note_proposals WHERE project=?1 AND author=?2 AND request_key=?3",
                params![project,bot.id,request,note,base,title,body,source,provenance],
                |r| Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?))).optional()?;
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
                let id: i64 = db.query_row("INSERT INTO note_proposals
                    (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,provenance)
                    VALUES(?1,?2,?3,?4,?5,(SELECT id FROM journal WHERE launch_key=?6),?7,?8,?9,?10,?11,?12)
                    RETURNING id", params![project,note,base,bot.id,bot.name,key,request,title,body,source,now,provenance], |r| r.get(0))?;
                Ok(json!({"proposal":id,"state":"pending"}))
            }
        }
    };
    Ok(result.map(|v| v.to_string()).map_err(str::to_owned))
}

fn head(db: &Connection, project: i64, note: i64) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT max(revision) FROM note_revisions WHERE project=?1 AND note=?2",
        params![project, note],
        |r| r.get(0),
    )
}

fn get(
    db: &Connection,
    project: i64,
    note: i64,
    revision: Option<i64>,
) -> rusqlite::Result<Option<Value>> {
    db.query_row("SELECT revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance
        FROM note_revisions WHERE project=?1 AND note=?2 AND (?3 IS NULL OR revision=?3)
        ORDER BY revision DESC LIMIT 1", params![project,note,revision], |r| Ok(json!({
            "project":project,"note":note,"revision":r.get::<_,i64>(0)?,"title":r.get::<_,String>(1)?,
            "body":r.get::<_,String>(2)?,"source":r.get::<_,String>(3)?,"author":r.get::<_,String>(4)?,
            "author_name":r.get::<_,String>(5)?,"proposed_ms":r.get::<_,i64>(6)?,
            "approved_by":r.get::<_,String>(7)?,"approved_ms":r.get::<_,i64>(8)?,"provenance":provenance_at(r,9)?
        }))).optional()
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

fn review(
    db: &Connection,
    project: i64,
    id: i64,
    approve: bool,
    now: i64,
) -> rusqlite::Result<Result<Value, &'static str>> {
    let draft = db
        .query_row(
            "SELECT note,base,state,author,launch FROM note_proposals WHERE project=?1 AND id=?2",
            params![project, id],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((target, base, state, author, launch)) = draft else {
        return Ok(Err(MISSING));
    };
    let next = if approve { "approved" } else { "declined" };
    if state == next {
        return Ok(proposal_receipt(db, project, id)?.ok_or(MISSING));
    }
    if state != "pending" {
        return Ok(Err("This proposal was already reviewed."));
    }
    if approve {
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
            return Ok(Err(MISSING));
        };
        let crate::bots::Who::Bot(bot) = crate::bots::of_launch(db, &key)? else {
            return Ok(Err(MISSING));
        };
        if bot.id != author
            || !bot.projects.contains(&project)
            || !projects::can_use(db, &key, project)?
        {
            return Ok(Err(MISSING));
        }
        if let Some(note) = target {
            if head(db, project, note)? != base {
                return Ok(Err(STALE));
            }
        }
        db.execute("INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
            SELECT id,project,coalesce(note,id),coalesce(base,0)+1,title,body,source,author,author_name,proposed_ms,'workspace operator',?3,provenance
            FROM note_proposals WHERE project=?1 AND id=?2", params![project,id,now])?;
        retrieval::index_revision(db, project, id, retrieval::model())?;
    }
    db.execute(
        "UPDATE note_proposals SET state=?3 WHERE project=?1 AND id=?2",
        params![project, id, next],
    )?;
    Ok(proposal_receipt(db, project, id)?.ok_or(MISSING))
}

#[cfg(test)]
mod tests;
