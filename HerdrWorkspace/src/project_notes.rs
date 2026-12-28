//! Project Library. Only approved revisions are inputs to retrieval. The operator uses the
//! workspace bearer API. Bot commands run inside the desk's authenticated launch transaction.
pub(crate) mod chunker;
pub(crate) mod embedder;
mod frontmatter;
mod links;
mod retrieval;
pub(crate) mod secret_scan;
mod stats;
mod sync;
mod web;

pub(crate) use embedder::{VectorCache, compact_legacy_f32_vectors};
#[cfg(test)]
pub(crate) use embedder::prepare_revision_for_embed;
pub(crate) use retrieval::{is_stopword, prepare_search};
pub(crate) use web::routes;

use crate::{Workspace, bots::Bot, history, projects};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

pub(crate) const MAX_BODY_CHARS: usize = 128_000;
const MAX_BULK_IMPORT_ITEMS: usize = 500;
const DEFAULT_LIST_LIMIT: usize = 40;
const MAX_LIST_LIMIT: usize = 200;
const DEFAULT_DELTA_LIMIT: usize = 50;
const MAX_DELTA_LIMIT: usize = 200;
const DEFAULT_CONTEXT_PACK_CHARS: usize = 8_000;
const MIN_CONTEXT_PACK_CHARS: usize = 500;
const MAX_CONTEXT_PACK_CHARS: usize = 64_000;
const DEFAULT_CONTEXT_PACK_LIMIT: usize = 8;
const MAX_CONTEXT_PACK_LIMIT: usize = 20;
const MAX_CROSS_PROJECT_TARGETS: usize = 32;
/// A context-pack passage from an archived or superseded page yields to every current passage that
/// scores at least this share of its score. It stays in the pack, for questions about the past.
const OUTDATED_YIELD_RATIO: f64 = 0.75;
/// Two context-pack scores are close from this share up; the page updated later then goes first.
const CLOSE_SCORE_RATIO: f64 = 0.95;

const IMPORT_AUTHOR_ID: &str = "workspace-operator";
const IMPORT_AUTHOR_NAME: &str = "Workspace operator";
pub(crate) const AUTO_APPROVE_BY: &str = "policy:auto";

const MISSING: &str = "Project or note unavailable.";
const STALE: &str = "The note has changed. Read the current revision before proposing an edit.";

pub(crate) const CLI_USAGE: &str =
    "Notes: notes search '<json>' | notes list '<json>' | notes context-pack '<json>' | notes read '<json>' | notes propose '<json>' | notes sync --project <name|id> --dir <path> [--access-tier <tier>] [--exclude-prefix <prefix>]... [--include-index] [--dry-run] [--json] [--db <sqlite-path>] | notes export --project <name|id> --dir <path> [--db <sqlite-path>] | notes compact --project <name|id> [--older-than-days <N>] [--vacuum] [--db <sqlite-path>]";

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

/// Single project ID or `"all"` (every project explicitly granted to the calling bot/helper).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectSelector {
    One(i64),
    All,
}

impl Serialize for ProjectSelector {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::One(id) => serializer.serialize_i64(*id),
            Self::All => serializer.serialize_str("all"),
        }
    }
}

impl<'de> Deserialize<'de> for ProjectSelector {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SelectorVisitor;

        impl<'de> serde::de::Visitor<'de> for SelectorVisitor {
            type Value = ProjectSelector;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a positive project ID integer or the string \"all\"")
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(ProjectSelector::One(v))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(ProjectSelector::One)
                    .map_err(|_| E::custom("project ID out of range"))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v == "all" {
                    Ok(ProjectSelector::All)
                } else {
                    Err(E::custom("expected positive project ID or \"all\""))
                }
            }
        }

        deserializer.deserialize_any(SelectorVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProjectTarget {
    Single(i64),
    List(Vec<i64>),
    AllGranted,
}

fn validate_project_target(
    project: Option<&ProjectSelector>,
    projects: Option<&[i64]>,
) -> Result<ProjectTarget, String> {
    match (project, projects) {
        (Some(_), Some(_)) => Err("Specify either `project` or `projects`, not both.".into()),
        (None, None) => Err("Specify `project` (ID or \"all\") or `projects` ([IDs]).".into()),
        (Some(ProjectSelector::One(id)), None) => {
            if *id <= 0 {
                return Err("Invalid project ID.".into());
            }
            Ok(ProjectTarget::Single(*id))
        }
        (Some(ProjectSelector::All), None) => Ok(ProjectTarget::AllGranted),
        (None, Some(ids)) => {
            if ids.is_empty() || ids.len() > MAX_CROSS_PROJECT_TARGETS {
                return Err(format!(
                    "Provide between 1 and {MAX_CROSS_PROJECT_TARGETS} project IDs."
                ));
            }
            let mut deduped = Vec::with_capacity(ids.len());
            let mut seen = HashSet::with_capacity(ids.len());
            for &id in ids {
                if id <= 0 {
                    return Err("All project IDs must be positive integers.".into());
                }
                if seen.insert(id) {
                    deduped.push(id);
                }
            }
            Ok(ProjectTarget::List(deduped))
        }
    }
}

/// Resolves target project(s) strictly against the intersection of the caller's registered
/// `bot.projects` and active launch `agent_projects` grants (for helpers: parent bot + parent launch).
/// - `Single(id)` fails closed if `id` is not granted.
/// - `List(ids)` fails closed if ANY requested ID is not granted.
/// - `AllGranted` returns ONLY projects explicitly granted to the caller (never ungranted projects).
fn resolve_target_projects(
    db: &Connection,
    key: &str,
    bot: &Bot,
    target: &ProjectTarget,
) -> rusqlite::Result<Result<Vec<(i64, String)>, String>> {
    let allowed: Vec<(i64, String)> = projects::granted(db, key)?
        .into_iter()
        .filter(|p| bot.projects.contains(&p.id()))
        .map(|p| (p.id(), p.name().to_owned()))
        .collect();
    match target {
        ProjectTarget::Single(id) => {
            if let Some(found) = allowed.iter().find(|(aid, _)| aid == id) {
                Ok(Ok(vec![found.clone()]))
            } else {
                Ok(Err(MISSING.to_owned()))
            }
        }
        ProjectTarget::List(ids) => {
            let mut resolved = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(found) = allowed.iter().find(|(aid, _)| aid == id) {
                    resolved.push(found.clone());
                } else {
                    return Ok(Err(MISSING.to_owned()));
                }
            }
            Ok(Ok(resolved))
        }
        ProjectTarget::AllGranted => {
            if allowed.is_empty() {
                Ok(Err(MISSING.to_owned()))
            } else {
                Ok(Ok(allowed))
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    NoteSearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<ProjectSelector>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projects: Option<Vec<i64>>,
        query: String,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        expand_links: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        note_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<frontmatter::TagFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_tier: Option<String>,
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
    NoteList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<ProjectSelector>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projects: Option<Vec<i64>>,
        #[serde(default)]
        prefix: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        offset: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        note_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<frontmatter::TagFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_tier: Option<String>,
    },
    NoteDelta {
        project: i64,
        #[serde(default)]
        since_ms: Option<i64>,
        #[serde(default)]
        since_revision: Option<i64>,
        #[serde(default)]
        limit: Option<usize>,
    },
    NoteContextPack {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<ProjectSelector>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        projects: Option<Vec<i64>>,
        query: String,
        #[serde(default)]
        max_chars: Option<usize>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        expand_links: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
        #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
        note_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tags: Option<frontmatter::TagFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_tier: Option<String>,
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
        let cmd: Self = serde_json::from_value(Value::Object(args))
            .map_err(|_| "Invalid project note arguments.".to_owned())?;
        let _ = cmd.project_target()?;
        cmd.metadata_filter().validate()?;
        Ok(cmd)
    }

    fn project_target(&self) -> Result<ProjectTarget, String> {
        match self {
            Self::NoteSearch {
                project, projects, ..
            }
            | Self::NoteList {
                project, projects, ..
            }
            | Self::NoteContextPack {
                project, projects, ..
            } => validate_project_target(project.as_ref(), projects.as_deref()),
            Self::NoteGet { project, .. }
            | Self::NotePropose { project, .. }
            | Self::NoteDelta { project, .. } => {
                if *project <= 0 {
                    Err("Invalid project ID.".into())
                } else {
                    Ok(ProjectTarget::Single(*project))
                }
            }
        }
    }

    fn metadata_filter(&self) -> frontmatter::MetadataFilter {
        match self {
            Self::NoteSearch {
                domain,
                note_type,
                status,
                owner,
                tags,
                updated_after,
                access_tier,
                ..
            }
            | Self::NoteList {
                domain,
                note_type,
                status,
                owner,
                tags,
                updated_after,
                access_tier,
                ..
            }
            | Self::NoteContextPack {
                domain,
                note_type,
                status,
                owner,
                tags,
                updated_after,
                access_tier,
                ..
            } => frontmatter::MetadataFilter {
                domain: domain.clone(),
                note_type: note_type.clone(),
                status: status.clone(),
                owner: owner.clone(),
                tags: tags.clone(),
                updated_after: updated_after.clone(),
                access_tier: access_tier.clone(),
            },
            Self::NoteGet { .. } | Self::NotePropose { .. } | Self::NoteDelta { .. } => {
                frontmatter::MetadataFilter::default()
            }
        }
    }

    pub(crate) fn is_read_only(&self) -> bool {
        match self {
            Self::NoteSearch { .. }
            | Self::NoteGet { .. }
            | Self::NoteList { .. }
            | Self::NoteDelta { .. }
            | Self::NoteContextPack { .. } => true,
            Self::NotePropose { .. } => false,
        }
    }
}

pub(crate) fn definitions() -> Vec<Value> {
    let id = json!({"type":"integer","minimum":1});
    let string = |limit| json!({"type":"string","minLength":1,"maxLength":limit});
    let project_or_all = json!({
        "description": "Single granted project ID (integer) or \"all\" to search all projects explicitly granted to this bot/helper. Mutually exclusive with `projects`.",
        "anyOf": [
            {"type": "integer", "minimum": 1},
            {"type": "string", "enum": ["all"]}
        ]
    });
    let project_list = json!({
        "type": "array",
        "description": "Explicit list of granted project IDs to search together (mutually exclusive with `project`). Fails closed if any requested ID is not granted.",
        "minItems": 1,
        "maxItems": MAX_CROSS_PROJECT_TARGETS,
        "items": id
    });
    let filter_str = |desc: &str| {
        json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 128,
            "description": desc
        })
    };
    let tags_filter = json!({
        "description": "Filter by YAML frontmatter tag (single string) or tags (array of strings; note must have all requested tags, case-insensitive).",
        "anyOf": [
            {"type": "string", "minLength": 1, "maxLength": 64},
            {
                "type": "array",
                "minItems": 1,
                "maxItems": 16,
                "items": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        ]
    });
    let updated_after = json!({
        "type": "string",
        "minLength": 4,
        "maxLength": 64,
        "description": "Filter to notes whose YAML frontmatter `updated` date/timestamp is >= this YYYY-MM-DD or ISO-8601 prefix."
    });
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
            "Hybrid lexical + semantic search over approved notes in one granted project, explicit `projects` list, or all granted projects (`project: \"all\"`), with optional YAML frontmatter metadata filters (`domain`, `type`, `status`, `owner`, `tags`, `updated_after`, `access_tier`). Provide either `project` or `projects`. Returns hits (with project_id, project_name, evidence & create_safety) and response meta (confidence, degraded, vector_coverage). Prefer note_context_pack first when reading knowledge; use note_search for create_safety/duplicate checks or fast title/ID lookups.",
            json!({
                "project": project_or_all,
                "projects": project_list,
                "query": string(256),
                "limit": {"type": "integer", "minimum": 1, "maximum": retrieval::MAX_SEARCH_LIMIT},
                "expand_links": {"type": "boolean"},
                "domain": filter_str("Filter by YAML frontmatter domain (exact match, case-insensitive)."),
                "type": filter_str("Filter by YAML frontmatter type (exact match, case-insensitive), e.g. policy, sop, reference, snapshot."),
                "status": filter_str("Filter by YAML frontmatter status (exact match, case-insensitive), e.g. active, draft, superseded, archived."),
                "owner": filter_str("Filter by YAML frontmatter owner (exact match against scalar or list entry, case-insensitive)."),
                "tags": tags_filter,
                "updated_after": updated_after,
                "access_tier": filter_str("Filter by YAML frontmatter access_tier (exact match, case-insensitive), e.g. internal-ops or owner-only.")
            }),
            &["query"],
        ),
        tool(
            "note_get",
            "Read the full body of one project note by ID (supply the cited revision for that exact version). Prefer note_context_pack first to locate relevant sections; use note_get only when you need the complete note or an exact cited revision.",
            json!({"project":id,"note":id,"revision":id}),
            &["project", "note"],
        ),
        tool(
            "note_propose",
            "Propose a draft for operator review (or auto-publish on projects with auto_approve_trusted_bots enabled). Reuse key for retries. For edits supply note and base revision together. Source is a plain-text citation.",
            json!({"project":id,"note":id,"base":id,"key":string(100),"title":string(160),"body":string(MAX_BODY_CHARS),"source":string(512),"provenance":provenance}),
            &["project", "key", "title", "body", "source"],
        ),
        tool(
            "note_list",
            "List active approved notes in one granted project, explicit `projects` list, or all granted projects (`project: \"all\"`) with optional prefix filter, YAML frontmatter metadata filters (`domain`, `type`, `status`, `owner`, `tags`, `updated_after`, `access_tier`), and pagination. Provide either `project` or `projects`. Prefer note_context_pack first for topical lookup; use note_list to browse folder/prefix structure.",
            json!({
                "project": project_or_all,
                "projects": project_list,
                "prefix": {"type": "string", "maxLength": 256},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIST_LIMIT},
                "offset": {"type": "integer", "minimum": 0},
                "domain": filter_str("Filter by YAML frontmatter domain (exact match, case-insensitive)."),
                "type": filter_str("Filter by YAML frontmatter type (exact match, case-insensitive), e.g. policy, sop, reference, snapshot."),
                "status": filter_str("Filter by YAML frontmatter status (exact match, case-insensitive), e.g. active, draft, superseded, archived."),
                "owner": filter_str("Filter by YAML frontmatter owner (exact match against scalar or list entry, case-insensitive)."),
                "tags": tags_filter,
                "updated_after": updated_after,
                "access_tier": filter_str("Filter by YAML frontmatter access_tier (exact match, case-insensitive), e.g. internal-ops or owner-only.")
            }),
            &[],
        ),
        tool(
            "note_delta",
            "List notes created, updated, or archived since a timestamp (since_ms) or revision watermark (since_revision).",
            json!({
                "project": id,
                "since_ms": {"type": "integer", "minimum": 0},
                "since_revision": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_DELTA_LIMIT}
            }),
            &["project"],
        ),
        tool(
            "note_context_pack",
            "PREFERRED FIRST CALL for reading knowledge from one granted brain/project, explicit `projects` list, or all granted projects (`project: \"all\"`). Provide either `project` or `projects`. Hybrid lexical + semantic search with optional YAML frontmatter metadata filters (`domain`, `type`, `status`, `owner`, `tags`, `updated_after`, `access_tier`) that expands winning chunks to their enclosing Markdown sections, deduplicates overlaps, and packs excerpts + 1-hop linked titles within max_chars.",
            json!({
                "project": project_or_all,
                "projects": project_list,
                "query": string(256),
                "max_chars": {"type": "integer", "minimum": MIN_CONTEXT_PACK_CHARS, "maximum": MAX_CONTEXT_PACK_CHARS},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_CONTEXT_PACK_LIMIT},
                "expand_links": {"type": "boolean"},
                "domain": filter_str("Filter by YAML frontmatter domain (exact match, case-insensitive)."),
                "type": filter_str("Filter by YAML frontmatter type (exact match, case-insensitive), e.g. policy, sop, reference, snapshot."),
                "status": filter_str("Filter by YAML frontmatter status (exact match, case-insensitive), e.g. active, draft, superseded, archived."),
                "owner": filter_str("Filter by YAML frontmatter owner (exact match against scalar or list entry, case-insensitive)."),
                "tags": tags_filter,
                "updated_after": updated_after,
                "access_tier": filter_str("Filter by YAML frontmatter access_tier (exact match, case-insensitive), e.g. internal-ops or owner-only.")
            }),
            &["query"],
        ),
    ]
}

fn bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.contains('\0')
}

pub(super) fn combine_vector_ms(embed_ms: Option<i64>, scan_ms: Option<i64>) -> Option<i64> {
    match (embed_ms, scan_ms) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(crate) async fn maybe_embed_query_http(
    history: &crate::history::History,
    project: i64,
    query: &str,
) -> Option<(embedder::QueryVector, Option<i64>)> {
    let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
    maybe_embed_query_http_with(history, project, query, emb).await
}

pub(crate) async fn maybe_embed_query_http_with(
    history: &crate::history::History,
    project: i64,
    query: &str,
    emb: Option<&dyn embedder::Embedder>,
) -> Option<(embedder::QueryVector, Option<i64>)> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some((embedder::QueryVector::Disabled, None));
    }
    if retrieval::is_potential_exact_id_query(trimmed) {
        let permit = history.queued_reader_slot().await?;
        let history_clone = history.clone();
        let q_owned = trimmed.to_owned();
        let skip = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            history_clone
                .read_snapshot(|db| {
                    retrieval::has_authoritative_exact_id_match(db, project, &q_owned)
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if skip {
            return Some((embedder::QueryVector::Disabled, None));
        }
    }
    let started = std::time::Instant::now();
    let qv = embedder::embed_query(emb, trimmed).await;
    let embed_ms = match &qv {
        embedder::QueryVector::Disabled => None,
        embedder::QueryVector::Vector { .. } | embedder::QueryVector::Degraded { .. } => {
            Some(started.elapsed().as_millis().min(i64::MAX as u128) as i64)
        }
    };
    Some((qv, embed_ms))
}

const HELPER_WRITE_DENIED: &str = "A helper may not write to bots, plan check-ins or record promises. Put what you need into your answer: the agent that started you reads it.";
const UNKNOWN_BOT: &str = "This agent does not belong to a bot that SwarmHub knows on this server, so nothing was sent or planned. Tell the person what you wanted to do.";
const STORAGE: &str = "The workspace could not use its saved history. Nothing was changed.";

/// Resolves the authorized bot and telemetry actor name for `key`.
/// Helpers are permitted strictly for read-only note commands using their parent bot's grants;
/// mutating commands (`NotePropose`) remain strictly denied for helpers.
fn resolve_caller(
    db: &Connection,
    key: &str,
    read_only: bool,
) -> rusqlite::Result<Result<(Bot, String), String>> {
    match crate::bots::of_launch(db, key)? {
        crate::bots::Who::Bot(bot) => {
            let actor = bot.name.clone();
            Ok(Ok((*bot, actor)))
        }
        crate::bots::Who::Helper => {
            if !read_only {
                return Ok(Err(HELPER_WRITE_DENIED.to_owned()));
            }
            match crate::bots::helper_parent_bot(db, key)? {
                Some(parent) => {
                    let actor = format!("{} (helper)", parent.name);
                    Ok(Ok((parent, actor)))
                }
                None => Ok(Err(UNKNOWN_BOT.to_owned())),
            }
        }
        crate::bots::Who::Nobody => Ok(Err(UNKNOWN_BOT.to_owned())),
    }
}

/// Async entry point for `bots::desk` so HTTP query embedding runs OUTSIDE SQLite locks,
/// read-only commands execute on non-blocking `read_snapshot` connections (with best-effort
/// async telemetry), and auto-approved revisions trigger background chunk embedding cleanly.
pub(crate) async fn bot_command_async(
    w: &Workspace,
    key: &str,
    command: Command,
) -> Result<String, String> {
    let emb: Option<&dyn embedder::Embedder> = embedder::configured_embedder().map(|e| e as _);
    bot_command_async_with_embedder(&w.history, key, command, emb).await
}

pub(crate) async fn bot_command_async_with_embedder(
    history: &history::History,
    key: &str,
    command: Command,
    emb: Option<&dyn embedder::Embedder>,
) -> Result<String, String> {
    let started = std::time::Instant::now();
    let target = command.project_target()?;
    let filters = command.metadata_filter();
    filters.validate()?;

    if command.is_read_only() {
        // For search / context-pack, pre-embed query text outside SQLite locks.
        // Authorization + exact-ID check runs strictly on `read_snapshot` (never touches writer lock).
        let query_to_embed: Option<String> = match &command {
            Command::NoteSearch { query, .. } | Command::NoteContextPack { query, .. }
                if bounded(query, 256) =>
            {
                Some(query.clone())
            }
            _ => None,
        };

        let (query_vec, embed_ms) = if let Some(ref q) = query_to_embed {
            let history_clone = history.clone();
            let key_owned = key.to_owned();
            let q_owned = q.clone();
            let target_clone = target.clone();
            let has_filters = !filters.is_empty();
            let precheck = tokio::task::spawn_blocking(move || {
                history_clone.read_snapshot(|db| {
                    let (bot, _) = match resolve_caller(db, &key_owned, true)? {
                        Ok(caller) => caller,
                        Err(msg) => return Ok(Err(msg)),
                    };
                    let resolved = match resolve_target_projects(db, &key_owned, &bot, &target_clone)? {
                        Ok(list) => list,
                        Err(msg) => return Ok(Err(msg)),
                    };
                    let skip = if resolved.len() == 1 && !has_filters {
                        retrieval::has_authoritative_exact_id_match(db, resolved[0].0, &q_owned)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    Ok(Ok(skip))
                })
            })
            .await
            .map_err(|_| STORAGE.to_owned())?
            .map_err(|_| STORAGE.to_owned())?;

            let skip_embed = precheck?;
            if skip_embed {
                (embedder::QueryVector::Disabled, None)
            } else {
                let emb_started = std::time::Instant::now();
                let qv = embedder::embed_query(emb, q).await;
                let ms = match &qv {
                    embedder::QueryVector::Disabled => None,
                    embedder::QueryVector::Vector { .. }
                    | embedder::QueryVector::Degraded { .. } => {
                        Some(emb_started.elapsed().as_millis().min(i64::MAX as u128) as i64)
                    }
                };
                (qv, ms)
            }
        } else {
            (embedder::QueryVector::Disabled, None)
        };

        let history_clone = history.clone();
        let key_owned = key.to_owned();
        let now_ms = history::now();
        let (outcome, telemetry_events) = tokio::task::spawn_blocking(move || {
            history_clone.read_snapshot(|db| {
                let (bot, actor_name) = match resolve_caller(db, &key_owned, true)? {
                    Ok(caller) => caller,
                    Err(msg) => return Ok((Err(msg), Vec::new())),
                };
                execute_read_command(
                    db,
                    &key_owned,
                    &bot,
                    &actor_name,
                    command,
                    now_ms,
                    started,
                    &query_vec,
                    embed_ms,
                    Some(history_clone.note_vectors()),
                )
            })
        })
        .await
        .map_err(|_| STORAGE.to_owned())?
        .map_err(|_| STORAGE.to_owned())?;

        stats::record_events_best_effort(history.clone(), telemetry_events).await;
        return outcome;
    }

    // Mutating note commands (`NotePropose`): parent bots only, serialized on writer transaction.
    let ProjectTarget::Single(project) = target else {
        return Err("Mutations require a single project ID.".to_owned());
    };
    let cache = history.note_vectors();
    let mut auto_approved: Option<i64> = None;

    let outcome = crate::bots::write(history, |ctx| {
        let (bot, _) = match resolve_caller(ctx.db, key, false)? {
            Ok(caller) => caller,
            Err(msg) => return Ok(Err(msg)),
        };
        let (res, published) = bot_command_inner(
            ctx.db,
            key,
            &bot,
            command,
            ctx.now,
            &embedder::QueryVector::Disabled,
            None,
            Some(cache),
        )?;
        auto_approved = published;
        Ok(res)
    })
    .map_err(|_| STORAGE.to_owned())?;

    if let Some(proposal) = auto_approved {
        history.note_vectors().invalidate_project(project);
        spawn_background_embed(history.clone(), project, vec![proposal]);
    }
    outcome
}

pub(crate) fn bot_command(
    db: &Connection,
    key: &str,
    bot: &Bot,
    command: Command,
    now: i64,
) -> rusqlite::Result<Result<String, String>> {
    let (res, _) = bot_command_inner(
        db,
        key,
        bot,
        command,
        now,
        &embedder::QueryVector::Disabled,
        None,
        None,
    )?;
    Ok(res)
}

#[allow(clippy::too_many_arguments)]
fn execute_read_command(
    db: &Connection,
    key: &str,
    bot: &Bot,
    actor_name: &str,
    command: Command,
    now: i64,
    started: std::time::Instant,
    query_vec: &embedder::QueryVector,
    embed_ms: Option<i64>,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<(Result<String, String>, Vec<stats::OwnedNoteEvent>)> {
    let target = match command.project_target() {
        Ok(t) => t,
        Err(msg) => return Ok((Err(msg), Vec::new())),
    };
    let filters = command.metadata_filter();
    if let Err(msg) = filters.validate() {
        return Ok((Err(msg), Vec::new()));
    }
    let targets = match resolve_target_projects(db, key, bot, &target)? {
        Ok(list) => list,
        Err(msg) => return Ok((Err(msg), Vec::new())),
    };
    let elapsed_ms = || started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let mut events: Vec<stats::OwnedNoteEvent> = Vec::new();
    let result: Result<Value, String> = match command {
        Command::NoteSearch {
            query,
            limit,
            expand_links,
            ..
        } => {
            if !bounded(&query, 256) {
                return Ok((Err("Use a query of 1–256 characters.".into()), Vec::new()));
            }
            let opts = retrieval::SearchOptions {
                limit: limit.unwrap_or(retrieval::DEFAULT_SEARCH_LIMIT),
                expand_links: expand_links.unwrap_or(true),
                filters,
            };
            let (res, per_project) = retrieval::search_projects_with_vector(
                db, &targets, &query, opts, query_vec, cache,
            )?;
            let latency = elapsed_ms();
            for tel in per_project {
                let vector_ms = combine_vector_ms(embed_ms, tel.vector_scan_ms);
                events.push(stats::OwnedNoteEvent {
                    project: tel.project,
                    event_type: "search",
                    actor_name: actor_name.to_owned(),
                    note_id: None,
                    query_text: Some(query.clone()),
                    confidence: Some(tel.confidence.as_str().to_owned()),
                    hit_count: Some(tel.hit_count as i64),
                    latency_ms: Some(latency),
                    degraded: stats::encode_degraded(&tel.degraded),
                    vector_ms,
                    created_ms: now,
                });
            }
            Ok(json!(res))
        }
        Command::NoteGet {
            project,
            note,
            revision,
        } => {
            let found = get(db, project, note, revision, false)?;
            if found.is_some() {
                events.push(stats::OwnedNoteEvent {
                    project,
                    event_type: "read",
                    actor_name: actor_name.to_owned(),
                    note_id: Some(note),
                    query_text: None,
                    confidence: None,
                    hit_count: None,
                    latency_ms: Some(elapsed_ms()),
                    degraded: None,
                    vector_ms: None,
                    created_ms: now,
                });
            }
            found.ok_or_else(|| MISSING.to_owned())
        }
        Command::NoteList {
            prefix,
            limit,
            offset,
            ..
        } => {
            if let Some(ref p) = prefix
                && (p.chars().count() > 256 || p.contains('\0'))
            {
                return Ok((Err("Invalid prefix filter.".into()), Vec::new()));
            }
            Ok(list_notes_multi(
                db,
                &targets,
                prefix.as_deref(),
                &filters,
                limit.unwrap_or(DEFAULT_LIST_LIMIT),
                offset.unwrap_or(0),
            )?)
        }
        Command::NoteDelta {
            project,
            since_ms,
            since_revision,
            limit,
        } => {
            if since_ms.is_some_and(|v| v < 0) || since_revision.is_some_and(|v| v < 0) {
                return Ok((Err("Invalid delta watermark.".into()), Vec::new()));
            }
            Ok(delta_notes(
                db,
                project,
                since_ms,
                since_revision,
                limit.unwrap_or(DEFAULT_DELTA_LIMIT),
            )?)
        }
        Command::NoteContextPack {
            query,
            max_chars,
            limit,
            expand_links,
            ..
        } => {
            if !bounded(&query, 256) {
                return Ok((Err("Use a query of 1–256 characters.".into()), Vec::new()));
            }
            let max_chars = max_chars
                .unwrap_or(DEFAULT_CONTEXT_PACK_CHARS)
                .clamp(MIN_CONTEXT_PACK_CHARS, MAX_CONTEXT_PACK_CHARS);
            let limit = limit
                .unwrap_or(DEFAULT_CONTEXT_PACK_LIMIT)
                .clamp(1, MAX_CONTEXT_PACK_LIMIT);
            let expand = expand_links.unwrap_or(true);
            let (pack, per_project) = context_pack_multi_with_telemetry(
                db, &targets, &query, max_chars, limit, expand, &filters, query_vec, cache,
            )?;
            let latency = elapsed_ms();
            for tel in per_project {
                let vector_ms = combine_vector_ms(embed_ms, tel.vector_scan_ms);
                events.push(stats::OwnedNoteEvent {
                    project: tel.project,
                    event_type: "context_pack",
                    actor_name: actor_name.to_owned(),
                    note_id: None,
                    query_text: Some(query.clone()),
                    confidence: Some(tel.confidence.as_str().to_owned()),
                    hit_count: Some(tel.hit_count as i64),
                    latency_ms: Some(latency),
                    degraded: stats::encode_degraded(&tel.degraded),
                    vector_ms,
                    created_ms: now,
                });
            }
            Ok(pack)
        }
        Command::NotePropose { .. } => Err(HELPER_WRITE_DENIED.to_owned()),
    };
    Ok((result.map(|v| v.to_string()), events))
}

#[allow(clippy::too_many_arguments)]
fn bot_command_inner(
    db: &Connection,
    key: &str,
    bot: &Bot,
    command: Command,
    now: i64,
    query_vec: &embedder::QueryVector,
    embed_ms: Option<i64>,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<(Result<String, String>, Option<i64>)> {
    let started = std::time::Instant::now();
    if command.is_read_only() {
        let (res, events) = execute_read_command(
            db,
            key,
            bot,
            &bot.name,
            command,
            now,
            started,
            query_vec,
            embed_ms,
            cache,
        )?;
        for ev in events {
            let _ = stats::record_event(db, &ev);
        }
        return Ok((res, None));
    }
    let project = match command.project_target() {
        Ok(ProjectTarget::Single(id)) => id,
        Ok(_) => return Ok((Err("Mutations require a single project ID.".into()), None)),
        Err(msg) => return Ok((Err(msg), None)),
    };
    if !bot.projects.contains(&project) || !projects::can_use(db, key, project)? {
        return Ok((Err(MISSING.into()), None));
    }
    let elapsed_ms = || started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let mut auto_approved_proposal: Option<i64> = None;
    let result: Result<Value, String> = match command {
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
                return Ok((Err("Invalid draft fields or base revision.".into()), None));
            }
            if let Err(violation) = secret_scan::check_note(&title, &body, &source) {
                return Ok((Err(violation.safe_message()), None));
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
                    return Ok((
                        Err("An edit must retain the note's source record identity.".into()),
                        None,
                    ));
                }
            }
            let merged_prov = provenance.or(original);
            let source_id = merged_prov.as_ref().map(|p| p.record_id.clone());
            let provenance_json = merged_prov.map(|p| json!(p).to_string());
            // Resolve retries before checking the head. A commit followed by a lost receipt can
            // be retried even after the operator or auto-policy has published this proposal.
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
                        provenance_json
                    ],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?;
            if let Some((id, same)) = prior {
                if same {
                    proposal_receipt(db, project, id)?.ok_or_else(|| MISSING.to_owned())
                } else {
                    Err("That proposal key already identifies different content.".to_owned())
                }
            } else {
                if let Some(note) = note {
                    match head(db, project, note)? {
                        None => return Ok((Err(MISSING.into()), None)),
                        current if current != base => return Ok((Err(STALE.into()), None)),
                        _ => {}
                    }
                }
                let auto_approve = is_auto_approve_enabled(db, project)?;
                let state = if auto_approve { "approved" } else { "pending" };
                let id: i64 = db.query_row(
                    "INSERT INTO note_proposals
                     (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,state,provenance)
                     VALUES(?1,?2,?3,?4,?5,(SELECT id FROM journal WHERE launch_key=?6),?7,?8,?9,?10,?11,?12,?13)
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
                        state,
                        provenance_json
                    ],
                    |r| r.get(0),
                )?;
                if auto_approve {
                    let target_note = note.unwrap_or(id);
                    let next_rev = base.unwrap_or(0) + 1;
                    db.execute(
                        "INSERT INTO note_revisions
                         (proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
                         SELECT id,project,coalesce(note,id),coalesce(base,0)+1,title,body,source,author,author_name,proposed_ms,?3,?4,provenance
                         FROM note_proposals WHERE project=?1 AND id=?2",
                        params![project, id, AUTO_APPROVE_BY, now],
                    )?;
                    archive_superseded_revisions(db, project, target_note, next_rev, now)?;
                    retrieval::sync_fts_row(db, id)?;
                    links::sync_revision_links(
                        db,
                        project,
                        id,
                        target_note,
                        &title,
                        &body,
                        source_id.as_deref(),
                    )?;
                    if let Some(cache) = cache {
                        cache.invalidate_project(project);
                    }
                    auto_approved_proposal = Some(id);
                    let _ = stats::record_event(
                        db,
                        &stats::OwnedNoteEvent {
                            project,
                            event_type: "write",
                            actor_name: bot.name.clone(),
                            note_id: Some(target_note),
                            query_text: None,
                            confidence: None,
                            hit_count: None,
                            latency_ms: Some(elapsed_ms()),
                            degraded: None,
                            vector_ms: None,
                            created_ms: now,
                        },
                    );
                    Ok(json!({
                        "proposal": id,
                        "state": "approved",
                        "note": target_note,
                        "revision": next_rev,
                        "approved_by": AUTO_APPROVE_BY,
                    }))
                } else {
                    let target_note = note.unwrap_or(id);
                    let _ = stats::record_event(
                        db,
                        &stats::OwnedNoteEvent {
                            project,
                            event_type: "write",
                            actor_name: bot.name.clone(),
                            note_id: Some(target_note),
                            query_text: None,
                            confidence: None,
                            hit_count: None,
                            latency_ms: Some(elapsed_ms()),
                            degraded: None,
                            vector_ms: None,
                            created_ms: now,
                        },
                    );
                    Ok(json!({"proposal": id, "state": "pending"}))
                }
            }
        }
        _ => unreachable!("read-only commands handled above"),
    };
    Ok((result.map(|v| v.to_string()), auto_approved_proposal))
}

pub(super) fn is_auto_approve_enabled(db: &Connection, project: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT auto_approve_trusted_bots FROM projects WHERE id = ?1",
        [project],
        |r| Ok(r.get::<_, i64>(0)? != 0),
    )
    .optional()
    .map(|opt| opt.unwrap_or(false))
}

pub(super) fn set_auto_approve_policy(
    db: &Connection,
    project: i64,
    enabled: bool,
) -> rusqlite::Result<Option<Value>> {
    let changed = db.execute(
        "UPDATE projects SET auto_approve_trusted_bots = ?2 WHERE id = ?1",
        params![project, i64::from(enabled)],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    Ok(Some(json!({
        "project": project,
        "auto_approve_trusted_bots": enabled,
    })))
}

// Run after insertion so FTS has already switched to the new head.
fn archive_superseded_revisions(
    db: &Connection,
    project: i64,
    note: i64,
    revision: i64,
    now: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE note_revisions SET archived_ms=?4
         WHERE project=?1 AND note=?2 AND revision<?3 AND archived_ms IS NULL",
        params![project, note, revision, now],
    )?;
    Ok(())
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
    // Historical citations stay readable while the note's head is active.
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
                Ok(value)
            },
        )
        .optional()?;
    Ok(row)
}

/// Lists active notes in one project with optional prefix & metadata filters and pagination.
pub(super) fn list_notes(
    db: &Connection,
    project: i64,
    prefix: Option<&str>,
    filters: &frontmatter::MetadataFilter,
    limit: usize,
    offset: usize,
) -> rusqlite::Result<Value> {
    let name = projects::one(db, project)?
        .map(|p| p.name().to_owned())
        .unwrap_or_default();
    list_notes_multi(db, &[(project, name)], prefix, filters, limit, offset)
}

/// Lists active notes across one or more authorized projects with optional case-insensitive prefix
/// filter, structured YAML frontmatter metadata filters, and pagination.
pub(super) fn list_notes_multi(
    db: &Connection,
    targets: &[(i64, String)],
    prefix: Option<&str>,
    filters: &frontmatter::MetadataFilter,
    limit: usize,
    offset: usize,
) -> rusqlite::Result<Value> {
    let limit = limit.clamp(1, MAX_LIST_LIMIT);
    let prefix_norm = prefix
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let has_filters = !filters.is_empty();

    if targets.len() == 1 && !has_filters {
        let (project, ref project_name) = targets[0];
        let (total, items): (i64, Vec<Value>) = if let Some(ref pfx) = prefix_norm {
            let like_pat = format!("{}%", escape_like(pfx));
            let total: i64 = db.query_row(
                "SELECT count(*) FROM current_project_notes
                 WHERE project = ?1
                   AND (
                     lower(coalesce(json_extract(provenance, '$.record_id'), '')) LIKE ?2 ESCAPE '\\'
                     OR lower(source) LIKE ?2 ESCAPE '\\'
                     OR lower(title) LIKE ?2 ESCAPE '\\'
                   )",
                params![project, like_pat],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare(
                "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms
                 FROM current_project_notes
                 WHERE project = ?1
                   AND (
                     lower(coalesce(json_extract(provenance, '$.record_id'), '')) LIKE ?2 ESCAPE '\\'
                     OR lower(source) LIKE ?2 ESCAPE '\\'
                     OR lower(title) LIKE ?2 ESCAPE '\\'
                   )
                 ORDER BY approved_ms DESC, note ASC
                 LIMIT ?3 OFFSET ?4",
            )?;
            let rows = stmt
                .query_map(params![project, like_pat, limit as i64, offset as i64], |r| {
                    let approved_ms: i64 = r.get(5)?;
                    Ok(json!({
                        "project": project,
                        "project_id": project,
                        "project_name": project_name,
                        "note": r.get::<_, i64>(0)?,
                        "revision": r.get::<_, i64>(1)?,
                        "title": r.get::<_, String>(2)?,
                        "source": r.get::<_, String>(3)?,
                        "source_id": r.get::<_, Option<String>>(4)?,
                        "approved_ms": approved_ms,
                        "updated_ms": approved_ms,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (total, rows)
        } else {
            let total: i64 = db.query_row(
                "SELECT count(*) FROM current_project_notes WHERE project = ?1",
                [project],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare(
                "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms
                 FROM current_project_notes
                 WHERE project = ?1
                 ORDER BY approved_ms DESC, note ASC
                 LIMIT ?2 OFFSET ?3",
            )?;
            let rows = stmt
                .query_map(params![project, limit as i64, offset as i64], |r| {
                    let approved_ms: i64 = r.get(5)?;
                    Ok(json!({
                        "project": project,
                        "project_id": project,
                        "project_name": project_name,
                        "note": r.get::<_, i64>(0)?,
                        "revision": r.get::<_, i64>(1)?,
                        "title": r.get::<_, String>(2)?,
                        "source": r.get::<_, String>(3)?,
                        "source_id": r.get::<_, Option<String>>(4)?,
                        "approved_ms": approved_ms,
                        "updated_ms": approved_ms,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            (total, rows)
        };
        return Ok(json!({
            "project": project,
            "project_id": project,
            "project_name": project_name,
            "total": total,
            "offset": offset,
            "limit": limit,
            "items": items,
        }));
    }

    struct ListRow {
        project_id: i64,
        project_name: String,
        note: i64,
        revision: i64,
        title: String,
        source: String,
        source_id: Option<String>,
        approved_ms: i64,
    }

    let mut matched: Vec<ListRow> = Vec::new();
    let like_pat = prefix_norm.as_deref().map(|pfx| format!("{}%", escape_like(pfx)));

    for (project_id, project_name) in targets {
        let rows: Vec<(i64, i64, String, String, Option<String>, i64, Option<String>)> =
            if let Some(ref pat) = like_pat {
                let sql = if has_filters {
                    "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms, body
                     FROM current_project_notes
                     WHERE project = ?1
                       AND (
                         lower(coalesce(json_extract(provenance, '$.record_id'), '')) LIKE ?2 ESCAPE '\\'
                         OR lower(source) LIKE ?2 ESCAPE '\\'
                         OR lower(title) LIKE ?2 ESCAPE '\\'
                       )"
                } else {
                    "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms, NULL
                     FROM current_project_notes
                     WHERE project = ?1
                       AND (
                         lower(coalesce(json_extract(provenance, '$.record_id'), '')) LIKE ?2 ESCAPE '\\'
                         OR lower(source) LIKE ?2 ESCAPE '\\'
                         OR lower(title) LIKE ?2 ESCAPE '\\'
                       )"
                };
                let mut stmt = db.prepare(sql)?;
                stmt.query_map(params![project_id, pat], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
            } else {
                let sql = if has_filters {
                    "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms, body
                     FROM current_project_notes
                     WHERE project = ?1"
                } else {
                    "SELECT note, revision, title, source, json_extract(provenance, '$.record_id'), approved_ms, NULL
                     FROM current_project_notes
                     WHERE project = ?1"
                };
                let mut stmt = db.prepare(sql)?;
                stmt.query_map([project_id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };

        for (note, revision, title, source, source_id, approved_ms, body) in rows {
            if has_filters && !filters.matches_body(body.as_deref().unwrap_or("")) {
                continue;
            }
            matched.push(ListRow {
                project_id: *project_id,
                project_name: project_name.clone(),
                note,
                revision,
                title,
                source,
                source_id,
                approved_ms,
            });
        }
    }

    matched.sort_by(|a, b| {
        b.approved_ms
            .cmp(&a.approved_ms)
            .then_with(|| a.project_id.cmp(&b.project_id))
            .then_with(|| a.note.cmp(&b.note))
    });
    let total = matched.len() as i64;
    let items: Vec<Value> = matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|r| {
            json!({
                "project": r.project_id,
                "project_id": r.project_id,
                "project_name": r.project_name,
                "note": r.note,
                "revision": r.revision,
                "title": r.title,
                "source": r.source,
                "source_id": r.source_id,
                "approved_ms": r.approved_ms,
                "updated_ms": r.approved_ms,
            })
        })
        .collect();

    if targets.len() == 1 {
        Ok(json!({
            "project": targets[0].0,
            "project_id": targets[0].0,
            "project_name": targets[0].1,
            "total": total,
            "offset": offset,
            "limit": limit,
            "items": items,
        }))
    } else {
        let projects_meta: Vec<Value> = targets
            .iter()
            .map(|(id, name)| json!({"project_id": id, "project_name": name}))
            .collect();
        Ok(json!({
            "projects": projects_meta,
            "total": total,
            "offset": offset,
            "limit": limit,
            "items": items,
        }))
    }
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Lists notes created, updated, or archived since `since_ms` and/or `since_revision` (2C).
pub(super) fn delta_notes(
    db: &Connection,
    project: i64,
    since_ms: Option<i64>,
    since_revision: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Value> {
    let limit = limit.clamp(1, MAX_DELTA_LIMIT);
    let effective_since_ms = since_ms.unwrap_or(0);

    let mut stmt = db.prepare(
        "SELECT r.proposal, r.note, r.revision, r.title, r.source,
                json_extract(r.provenance, '$.record_id'), r.approved_ms, r.archived_ms
         FROM note_revisions r
         WHERE r.project = ?1
           AND NOT EXISTS (
             SELECT 1 FROM note_revisions newer
             WHERE newer.project = r.project AND newer.note = r.note AND newer.revision > r.revision
           )
           AND (?2 IS NULL OR coalesce(r.archived_ms, r.approved_ms) >= ?2)
           AND (?3 IS NULL OR r.proposal > ?3)
         ORDER BY coalesce(r.archived_ms, r.approved_ms) DESC, r.proposal DESC
         LIMIT ?4",
    )?;
    let filter_ms = if since_ms.is_some() || since_revision.is_none() {
        Some(effective_since_ms)
    } else {
        None
    };

    let items: Vec<Value> = stmt
        .query_map(params![project, filter_ms, since_revision, limit as i64], |r| {
            let proposal: i64 = r.get(0)?;
            let note: i64 = r.get(1)?;
            let revision: i64 = r.get(2)?;
            let title: String = r.get(3)?;
            let source: String = r.get(4)?;
            let source_id: Option<String> = r.get(5)?;
            let approved_ms: i64 = r.get(6)?;
            let archived_ms: Option<i64> = r.get(7)?;
            let status = if archived_ms.is_some() {
                "archived"
            } else if revision == 1 {
                "created"
            } else {
                "updated"
            };
            Ok(json!({
                "proposal": proposal,
                "note": note,
                "revision": revision,
                "title": title,
                "source": source,
                "source_id": source_id,
                "status": status,
                "approved_ms": approved_ms,
                "archived_ms": archived_ms,
                "updated_ms": archived_ms.unwrap_or(approved_ms),
            }))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({
        "project": project,
        "since_ms": filter_ms,
        "since_revision": since_revision,
        "count": items.len(),
        "items": items,
    }))
}

/// True when a title or section heading says that its own text is archived or superseded.
///
/// "Archive" counts only as a label ("Archive: old plan", "Old plan (archive)"), because pages about
/// archives ("Archive server: disk check", "Copy to archive-1") are current. "Supersedes" marks the
/// newer page, so only "superseded" counts.
fn heading_says_outdated(heading: &str) -> bool {
    let mut text = heading.to_lowercase();
    if text
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == "superseded")
    {
        return true;
    }
    for separator in [" - ", " – ", " — ", " / "] {
        text = text.replace(separator, ":");
    }
    text.split([':', ',', ';', '.', '(', ')', '[', ']', '|'])
        .map(|part| part.trim_matches(|c: char| !c.is_alphanumeric()))
        .any(|part| {
            matches!(part, "archive" | "archived" | "archiwum")
                || part.starts_with("archiwum ")
                || part.starts_with("archive of ")
        })
}

/// What decides whether one context-pack hit moves ahead of another.
#[derive(Debug, Clone, Default)]
struct Freshness {
    score: f64,
    /// 2 for an exact ID or path, 1 for an exact title, 0 for any other hit. The caller named that
    /// page, so a hit with a lower value never moves ahead of it.
    exactness: u8,
    outdated: bool,
    /// Front matter `updated` day (`YYYY-MM-DD`). Approval time is no substitute: a bulk import
    /// gives old pages a new one.
    updated: Option<String>,
}

impl Freshness {
    /// `byte_start` is where the winning passage starts in `body`.
    fn of(hit: &retrieval::Hit, body: &str, byte_start: usize) -> Self {
        let fm = frontmatter::parse(body);
        let section_says_outdated = chunker::parse_headings(body)
            .iter()
            .rev()
            .find(|h| h.level <= 2 && h.byte_start <= byte_start)
            .is_some_and(|h| heading_says_outdated(&h.text));
        Self {
            score: hit.ranking.reciprocal_rank_score,
            exactness: match hit.ranking.evidence {
                retrieval::Evidence::ExactLookup => 2,
                retrieval::Evidence::ExactTitleMatch => 1,
                _ => 0,
            },
            outdated: fm.is_outdated() || heading_says_outdated(&hit.title) || section_says_outdated,
            updated: fm.updated_day().map(str::to_owned),
        }
    }

    /// Whether this hit moves ahead of `above`, which the search ranked higher.
    fn overtakes(&self, above: &Self) -> bool {
        if self.exactness < above.exactness {
            return false;
        }
        match (self.outdated, above.outdated) {
            (false, true) => self.score >= above.score * OUTDATED_YIELD_RATIO,
            (true, false) => false,
            _ => {
                self.score >= above.score * CLOSE_SCORE_RATIO
                    && matches!((&self.updated, &above.updated), (Some(own), Some(other)) if own > other)
            }
        }
    }
}

/// Moves current and recently updated hits ahead of outdated ones, and otherwise keeps the search
/// order. That order is not sorted by score alone, so each hit is compared only with its neighbours.
fn rank_current_first<T>(hits: Vec<T>, freshness: impl Fn(&T) -> &Freshness) -> Vec<T> {
    let mut ranked: Vec<T> = Vec::with_capacity(hits.len());
    for hit in hits {
        let mut at = ranked.len();
        while at > 0 && freshness(&hit).overtakes(freshness(&ranked[at - 1])) {
            at -= 1;
        }
        ranked.insert(at, hit);
    }
    ranked
}

/// Hybrid search + enclosing ATX `##` section packing within `max_chars` for one project.
#[allow(clippy::too_many_arguments)]
pub(super) fn context_pack_with_telemetry(
    db: &Connection,
    project: i64,
    query: &str,
    max_chars: usize,
    limit: usize,
    expand_links: bool,
    filters: &frontmatter::MetadataFilter,
    query_vec: &embedder::QueryVector,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<(Value, Vec<String>, Option<i64>)> {
    let name = projects::one(db, project)?
        .map(|p| p.name().to_owned())
        .unwrap_or_default();
    let (pack, per_project) = context_pack_multi_with_telemetry(
        db,
        &[(project, name)],
        query,
        max_chars,
        limit,
        expand_links,
        filters,
        query_vec,
        cache,
    )?;
    let (degraded, scan_ms) = per_project
        .into_iter()
        .next()
        .map_or((Vec::new(), None), |t| (t.degraded, t.vector_scan_ms));
    Ok((pack, degraded, scan_ms))
}

/// Hybrid search + enclosing ATX `##` section packing within `max_chars` across 1 or more
/// authorized projects, carrying `project_id` and `project_name` on every packed item.
#[allow(clippy::too_many_arguments)]
pub(super) fn context_pack_multi_with_telemetry(
    db: &Connection,
    targets: &[(i64, String)],
    query: &str,
    max_chars: usize,
    limit: usize,
    expand_links: bool,
    filters: &frontmatter::MetadataFilter,
    query_vec: &embedder::QueryVector,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<(Value, Vec<retrieval::PerProjectSearchTelemetry>)> {
    let (search_res, per_project) = retrieval::search_projects_with_vector(
        db,
        targets,
        query,
        retrieval::SearchOptions {
            limit: limit.clamp(1, MAX_CONTEXT_PACK_LIMIT),
            expand_links,
            filters: filters.clone(),
        },
        query_vec,
        cache,
    )?;

    struct SectionDraft {
        hit: retrieval::Hit,
        freshness: Freshness,
        section_text: String,
        spans: Vec<(usize, usize)>,
        linked_notes: Vec<Value>,
    }

    let mut drafts: Vec<SectionDraft> = Vec::with_capacity(search_res.hits.len());
    let mut chunk_stmt = db.prepare(
        "SELECT byte_start, byte_end FROM note_chunk_vectors WHERE proposal = ?1 ORDER BY chunk_index ASC",
    )?;
    let mut body_stmt = db.prepare(
        "SELECT body FROM current_project_notes WHERE project = ?1 AND proposal = ?2",
    )?;
    let mut title_stmt = db.prepare(
        "SELECT note, title FROM current_project_notes WHERE project = ?1 AND note = ?2",
    )?;

    for hit in search_res.hits {
        let hit_project = hit.project_id;
        let Some(body) = body_stmt
            .query_row(params![hit_project, hit.proposal], |r| r.get::<_, String>(0))
            .optional()?
        else {
            continue;
        };
        let stored_chunks: Vec<(usize, usize)> = chunk_stmt
            .query_map([hit.proposal], |r| {
                Ok((
                    r.get::<_, i64>(0)?.max(0) as usize,
                    r.get::<_, i64>(1)?.max(0) as usize,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        // Expand winning chunk(s) to enclosing ATX `##` section (fallback ±1 neighbor chunk if unheaded).
        let winning_span = hit
            .best_chunk_span
            .unwrap_or_else(|| retrieval::best_lexical_span(&body, query));
        let expanded = chunker::enclosing_section_span(
            &body,
            winning_span.0,
            winning_span.1,
            &stored_chunks,
        );
        let merged_spans = chunker::merge_spans(vec![expanded]);
        let section_text = merged_spans
            .iter()
            .filter_map(|&(s, e)| {
                let s = s.min(body.len());
                let e = e.min(body.len());
                (s < e && body.is_char_boundary(s) && body.is_char_boundary(e))
                    .then(|| body[s..e].trim())
                    .filter(|t| !t.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let section_text = if section_text.is_empty() {
            hit.snippet.clone()
        } else {
            section_text
        };

        // Resolve 1-hop linked titles/IDs within the hit's own project.
        let mut linked_notes = Vec::new();
        for &link_id in hit.links.iter().take(4) {
            if let Some((nid, ntitle)) = title_stmt
                .query_row(params![hit_project, link_id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .optional()?
            {
                linked_notes.push(json!({"note": nid, "title": ntitle}));
            }
        }

        drafts.push(SectionDraft {
            freshness: Freshness::of(&hit, &body, winning_span.0),
            hit,
            section_text,
            spans: merged_spans,
            linked_notes,
        });
    }

    // Before the budgets: the first hits get the most room.
    let drafts = rank_current_first(drafts, |d| &d.freshness);

    let lengths: Vec<usize> = drafts
        .iter()
        .map(|d| d.section_text.chars().count())
        .collect();
    let budgets = chunker::allocate_pack_budgets(&lengths, max_chars);

    let mut items = Vec::with_capacity(drafts.len());
    let mut total_chars = 0usize;
    for (draft, budget) in drafts.into_iter().zip(budgets) {
        if budget == 0 {
            continue;
        }
        let packed = chunker::truncate_clean(&draft.section_text, budget);
        let char_count = packed.chars().count();
        total_chars += char_count;
        let spans_json: Vec<Value> = draft
            .spans
            .iter()
            .map(|&(s, e)| json!({"byte_start": s, "byte_end": e}))
            .collect();
        let mut item = json!({
            "project": draft.hit.project,
            "project_id": draft.hit.project_id,
            "project_name": draft.hit.project_name,
            "note": draft.hit.note,
            "revision": draft.hit.revision,
            "title": draft.hit.title,
            "source": draft.hit.source,
            "source_id": draft.hit.source_id,
            "approved_ms": draft.hit.approved_ms,
            "ranking": draft.hit.ranking,
            "content": packed,
            "chars": char_count,
            "spans": spans_json,
            "links": draft.hit.links,
            "linked_notes": draft.linked_notes,
        });
        if let Some(via) = draft.hit.via_link {
            item["via_link"] = json!(via);
        }
        items.push(item);
    }

    let pack = if targets.len() == 1 {
        json!({
            "project": targets[0].0,
            "project_id": targets[0].0,
            "project_name": targets[0].1,
            "query": query,
            "max_chars": max_chars,
            "total_chars": total_chars,
            "items": items,
            "meta": search_res.meta,
        })
    } else {
        let projects_meta: Vec<Value> = targets
            .iter()
            .map(|(id, name)| json!({"project_id": id, "project_name": name}))
            .collect();
        json!({
            "projects": projects_meta,
            "query": query,
            "max_chars": max_chars,
            "total_chars": total_chars,
            "items": items,
            "meta": search_res.meta,
        })
    };

    Ok((pack, per_project))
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
             WHERE project=?1 AND note=?2 AND archived_ms IS NOT NULL
               AND revision=(SELECT max(revision) FROM note_revisions WHERE project=?1 AND note=?2)",
            params![project, note],
        )?;
        links::sync_unarchived_note(db, project, note)?;
        if let Some(proposal) = db
            .query_row(
                "SELECT proposal FROM current_project_notes WHERE project=?1 AND note=?2",
                params![project, note],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            retrieval::sync_fts_row(db, proposal)?;
        }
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
) -> rusqlite::Result<Result<(Value, Vec<i64>), ImportError>> {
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
    let mut imported_proposals = Vec::new();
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
        retrieval::sync_fts_row(db, id)?;
        links::sync_revision_links(
            db,
            project,
            id,
            id,
            &item.title,
            &item.body,
            item.provenance.as_ref().map(|p| p.record_id.as_str()),
        )?;
        imported += 1;
        imported_proposals.push(id);
        receipts.push(json!({
            "key": item.key,
            "proposal": id,
            "note": id,
            "revision": 1,
            "status": "imported",
        }));
    }
    Ok(Ok((
        json!({
            "imported": imported,
            "unchanged": unchanged,
            "items": receipts,
        }),
        imported_proposals,
    )))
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
pub(crate) enum ReviewError {
    Missing,
    Conflict(&'static str),
    SecretRejected(String),
}

impl ReviewError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Missing => "No matching project note proposal was found.".to_owned(),
            Self::Conflict(msg) => (*msg).to_owned(),
            Self::SecretRejected(msg) => msg.clone(),
        }
    }
}

pub(crate) fn review_proposal_by_id(
    db: &Connection,
    id: i64,
    approve: bool,
    now: i64,
    actor_name: &str,
) -> rusqlite::Result<Result<(i64, bool, Value), ReviewError>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT project, state FROM note_proposals WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((project, state)) = row else {
        return Ok(Err(ReviewError::Missing));
    };
    let next = if approve { "approved" } else { "declined" };
    let already_in_state = state == next;
    match review_as(db, project, id, approve, now, actor_name)? {
        Ok(receipt) => Ok(Ok((project, already_in_state, receipt))),
        Err(err) => Ok(Err(err)),
    }
}

/// Invalidates cached note vectors for `project` and schedules background embedding for the
/// newly approved revision.
///
/// `proposal_id` MUST be `note_proposals.id` (which is stored as `note_revisions.proposal` and
/// matched in `current_project_notes` by `embedder::prepare_revision_for_embed`), NOT
/// `note_revisions.note` — on edit proposals `proposal_id != note_id`.
pub(crate) fn trigger_background_embed(
    history: history::History,
    project: i64,
    proposal_id: i64,
) {
    history.note_vectors().invalidate_project(project);
    spawn_background_embed(history, project, vec![proposal_id]);
}

#[cfg_attr(not(test), allow(dead_code))]
fn review(
    db: &Connection,
    project: i64,
    id: i64,
    approve: bool,
    now: i64,
) -> rusqlite::Result<Result<Value, ReviewError>> {
    review_as(db, project, id, approve, now, "operator")
}

fn review_as(
    db: &Connection,
    project: i64,
    id: i64,
    approve: bool,
    now: i64,
    actor_name: &str,
) -> rusqlite::Result<Result<Value, ReviewError>> {
    let started = std::time::Instant::now();
    let draft = db
        .query_row(
            "SELECT note,base,state,author,launch,title,body,source,json_extract(provenance,'$.record_id')
             FROM note_proposals WHERE project=?1 AND id=?2",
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
                    r.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((target, base, state, author, launch, title, body, source, source_id)) = draft else {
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
        if let Err(violation) = secret_scan::check_note(&title, &body, &source) {
            return Ok(Err(ReviewError::SecretRejected(violation.safe_message())));
        }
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
        let published_note = target.unwrap_or(id);
        archive_superseded_revisions(db, project, published_note, base.unwrap_or(0) + 1, now)?;
        retrieval::sync_fts_row(db, id)?;
        links::sync_revision_links(
            db,
            project,
            id,
            published_note,
            &title,
            &body,
            source_id.as_deref(),
        )?;
        let _ = stats::record_event(
            db,
            &stats::OwnedNoteEvent {
                project,
                event_type: "write",
                actor_name: actor_name.to_owned(),
                note_id: Some(published_note),
                query_text: None,
                confidence: None,
                hit_count: None,
                latency_ms: Some(started.elapsed().as_millis().min(i64::MAX as u128) as i64),
                degraded: None,
                vector_ms: None,
                created_ms: now,
            },
        );
    }
    db.execute(
        "UPDATE note_proposals SET state=?3 WHERE project=?1 AND id=?2",
        params![project, id, next],
    )?;
    Ok(proposal_receipt(db, project, id)?.ok_or(ReviewError::Missing))
}

// ---- Background incremental embedding & bounded reindex (2A + #3621 item 1)

pub(super) fn spawn_background_embed(
    history: history::History,
    project: i64,
    proposals: Vec<i64>,
) {
    if proposals.is_empty() {
        return;
    }
    let Some(embedder) = embedder::configured_embedder() else {
        return;
    };
    tokio::spawn(async move {
        use embedder::Embedder as _;
        let model = embedder.model().to_owned();
        let mut any_committed = false;
        for proposal in proposals {
            let prepared = {
                let Ok(db) = history.db() else {
                    break;
                };
                match embedder::prepare_revision_for_embed(&db, project, proposal, &model) {
                    Ok(Some(p)) => p,
                    _ => continue,
                }
            };
            let (new_vecs, _stats) =
                match embedder::compute_missing_vectors(&prepared, embedder, 32).await {
                    Ok(res) => res,
                    Err(err) => {
                        eprintln!(
                            "SwarmHub background note embed paused for project {project} proposal {proposal}: {err:?}"
                        );
                        break;
                    }
                };
            if let Ok(db) = history.db()
                && embedder::commit_revision_vectors(&db, &prepared, &model, &new_vecs)
                    .unwrap_or(false)
            {
                any_committed = true;
            }
        }
        if any_committed && let Ok(db) = history.db() {
            let _ = history.note_vectors().refresh_project(&db, project, &model);
        }
    });
}

#[derive(Debug, Clone)]
pub(super) struct ReindexOptions {
    pub(super) batch_size: usize,
    pub(super) max_notes: usize,
    pub(super) force: bool,
}

impl Default for ReindexOptions {
    fn default() -> Self {
        Self {
            batch_size: 32,
            max_notes: 256,
            force: false,
        }
    }
}

/// Bounded, resumable, idempotent backfill for `note_links` and `note_chunk_vectors`.
/// Never holds the SQLite writer lock while calling the HTTP embedder.
pub(super) async fn reindex_project(
    history: &history::History,
    project: i64,
    embedder: Option<&dyn embedder::Embedder>,
    options: ReindexOptions,
) -> Result<Value, history::StoreError> {
    let batch_size = options.batch_size.clamp(1, 128);
    let max_notes = options.max_notes.clamp(1, 2000);
    let model = embedder
        .map(|e| e.model().to_owned())
        .unwrap_or_else(embedder::configured_model_name);

    // Step 1: Always refresh `note_links` and collect candidate proposals.
    let (links_count, candidates, total_active) = {
        let db = history.db()?;
        let links_count = links::rebuild_project_links(&db, project)?;
        let total_active: i64 = db.query_row(
            "SELECT count(*) FROM current_project_notes WHERE project = ?1",
            [project],
            |r| r.get(0),
        )?;
        let candidates: Vec<i64> = if options.force {
            let mut stmt = db.prepare(
                "SELECT proposal FROM current_project_notes WHERE project = ?1 ORDER BY proposal ASC LIMIT ?2",
            )?;
            stmt.query_map(params![project, max_notes as i64], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = db.prepare(
                "SELECT r.proposal
                 FROM current_project_notes r
                 WHERE r.project = ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM note_chunk_vectors c
                     WHERE c.proposal = r.proposal AND c.model = ?2
                   )
                 ORDER BY r.proposal ASC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![project, model, max_notes as i64], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        (links_count, candidates, total_active.max(0) as usize)
    };

    let mut processed_notes = 0usize;
    let mut embedded_chunks = 0usize;
    let mut reused_chunks = 0usize;
    let mut skipped_secret_chunks = 0usize;
    let mut degraded: Vec<String> = Vec::new();

    if let Some(embedder) = embedder {
        for proposal in candidates {
            let prepared = {
                let db = history.db()?;
                embedder::prepare_revision_for_embed(&db, project, proposal, &model)?
            };
            let Some(prepared) = prepared else {
                continue;
            };
            match embedder::compute_missing_vectors(&prepared, embedder, batch_size).await {
                Ok((new_vecs, stats)) => {
                    let db = history.db()?;
                    if embedder::commit_revision_vectors(&db, &prepared, &model, &new_vecs)? {
                        processed_notes += 1;
                        embedded_chunks += stats.embedded_chunks;
                        reused_chunks += stats.reused_chunks;
                        skipped_secret_chunks += stats.skipped_secret_chunks;
                    }
                }
                Err(err) => {
                    degraded.push(err.degraded_code().to_owned());
                    break;
                }
            }
        }
    } else {
        degraded.push("embed_disabled".to_owned());
    }

    let (indexed, total, remaining) = {
        let db = history.db()?;
        let matrix = history.note_vectors().refresh_project(&db, project, &model)?;
        let remaining = total_active.saturating_sub(matrix.indexed_notes);
        (matrix.indexed_notes, matrix.total_notes, remaining)
    };

    Ok(json!({
        "project": project,
        "model": model,
        "links_indexed": links_count,
        "processed_notes": processed_notes,
        "embedded_chunks": embedded_chunks,
        "reused_chunks": reused_chunks,
        "skipped_secret_chunks": skipped_secret_chunks,
        "remaining_notes": remaining,
        "vector_coverage": {
            "indexed": indexed,
            "total": total,
        },
        "degraded": degraded,
    }))
}

// ---- Markdown Export & CLI (2D)

#[derive(Debug, Clone, Serialize)]
pub(super) struct ExportedFile {
    pub(super) path: String,
    pub(super) note: i64,
    pub(super) revision: i64,
    pub(super) title: String,
    pub(super) content: String,
}

fn yaml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn slugify_filename(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "note".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn safe_relative_md_path(candidate: &str) -> Option<String> {
    let trimmed = candidate.trim().trim_start_matches("./");
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let path = Path::new(trimmed);
    let mut clean_parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str()?;
                if s.is_empty() || s.starts_with('.') {
                    return None;
                }
                clean_parts.push(s.to_owned());
            }
            _ => return None,
        }
    }
    if clean_parts.is_empty() {
        return None;
    }
    let mut joined = clean_parts.join("/");
    if !joined.to_ascii_lowercase().ends_with(".md") {
        joined.push_str(".md");
    }
    Some(joined)
}

pub(super) fn export_project_markdown(
    db: &Connection,
    project: i64,
) -> rusqlite::Result<Vec<ExportedFile>> {
    let mut stmt = db.prepare(
        "SELECT note, revision, title, body, source, author, author_name, approved_by, approved_ms,
                json_extract(provenance, '$.record_id')
         FROM current_project_notes
         WHERE project = ?1
         ORDER BY note ASC",
    )?;
    let mut rows = stmt.query([project])?;
    let mut used_paths: HashMap<String, usize> = HashMap::new();
    let mut files = Vec::new();

    while let Some(r) = rows.next()? {
        let note: i64 = r.get(0)?;
        let revision: i64 = r.get(1)?;
        let title: String = r.get(2)?;
        let body: String = r.get(3)?;
        let source: String = r.get(4)?;
        let author: String = r.get(5)?;
        let author_name: String = r.get(6)?;
        let approved_by: String = r.get(7)?;
        let approved_ms: i64 = r.get(8)?;
        let source_id: Option<String> = r.get(9)?;

        let base_path = source_id
            .as_deref()
            .and_then(safe_relative_md_path)
            .unwrap_or_else(|| format!("{}-{note}.md", slugify_filename(&title)));
        let key_lower = base_path.to_lowercase();
        let path = match used_paths.get_mut(&key_lower) {
            None => {
                used_paths.insert(key_lower, 1);
                base_path
            }
            Some(count) => {
                *count += 1;
                let stem = base_path.strip_suffix(".md").unwrap_or(&base_path);
                format!("{stem}-{note}.md")
            }
        };

        let mut content = String::with_capacity(body.len() + 320);
        content.push_str("---\n");
        content.push_str(&format!("note: {note}\n"));
        content.push_str(&format!("revision: {revision}\n"));
        content.push_str(&format!("title: {}\n", yaml_quote(&title)));
        content.push_str(&format!("source: {}\n", yaml_quote(&source)));
        if let Some(ref sid) = source_id {
            content.push_str(&format!("source_id: {}\n", yaml_quote(sid)));
        }
        content.push_str(&format!("author: {}\n", yaml_quote(&author)));
        content.push_str(&format!("author_name: {}\n", yaml_quote(&author_name)));
        content.push_str(&format!("approved_by: {}\n", yaml_quote(&approved_by)));
        content.push_str(&format!("approved_ms: {approved_ms}\n"));
        content.push_str("---\n\n");
        content.push_str(&body);
        if !body.ends_with('\n') {
            content.push('\n');
        }

        files.push(ExportedFile {
            path,
            note,
            revision,
            title,
            content,
        });
    }
    Ok(files)
}

pub(super) fn export_project_to_dir(
    db: &Connection,
    project: i64,
    dir: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(dir)?;
    let canonical_root = std::fs::canonicalize(dir)?;
    let files = export_project_markdown(db, project)?;
    for file in &files {
        let dest = canonical_root.join(&file.path);
        if !dest.starts_with(&canonical_root) {
            return Err(format!("Refusing unsafe export path: {}", file.path).into());
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
            let canonical_parent = std::fs::canonicalize(parent)?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(format!("Refusing symlink-escaping export path: {}", file.path).into());
            }
        }
        if std::fs::symlink_metadata(&dest)
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(format!("Refusing to overwrite symlink export target: {}", file.path).into());
        }
        std::fs::write(&dest, file.content.as_bytes())?;
    }
    Ok(files.len())
}


/// Operator-only compaction: permanently purges archived notes (where every revision of the note
/// is archived and `MAX(archived_ms) <= cutoff_ms`) from `note_proposals` (cascading to
/// `note_revisions`, `note_chunk_vectors`, `note_links`) and optionally optimizes `note_fts`.
/// Active notes remain strictly protected both by query predicates and by `note_revision_no_delete`.
pub(crate) fn compact_archived_notes(
    db: &Connection,
    project: i64,
    older_than_ms: Option<i64>,
    optimize_fts: bool,
) -> rusqlite::Result<Value> {
    let cutoff_ms = older_than_ms.unwrap_or(i64::MAX);
    let mut stmt = db.prepare(
        "SELECT note, count(*) AS rev_count
         FROM note_revisions
         WHERE project = ?1
         GROUP BY note
         HAVING sum(CASE WHEN archived_ms IS NULL THEN 1 ELSE 0 END) = 0
            AND max(archived_ms) <= ?2",
    )?;
    let purgeable: Vec<(i64, i64)> = stmt
        .query_map(params![project, cutoff_ms], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut purged_notes: usize = 0;
    let mut purged_revisions: usize = 0;
    let mut purged_proposals: usize = 0;

    if !purgeable.is_empty() {
        let mut prop_stmt = db.prepare(
            "SELECT proposal FROM note_revisions
             WHERE project = ?1 AND note = ?2 AND archived_ms IS NOT NULL",
        )?;
        let mut del_prop_stmt = db.prepare(
            "DELETE FROM note_proposals WHERE project = ?1 AND id = ?2",
        )?;
        for (note_id, rev_cnt) in &purgeable {
            let proposals: Vec<i64> = prop_stmt
                .query_map(params![project, note_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if proposals.is_empty() {
                continue;
            }
            for prop_id in proposals {
                purged_proposals += del_prop_stmt.execute(params![project, prop_id])?;
            }
            purged_notes += 1;
            purged_revisions += *rev_cnt as usize;
        }
    }

    let mut fts_optimized = false;
    if optimize_fts && purged_revisions > 0 {
        let has_fts: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_fts')",
            [],
            |r| r.get(0),
        )?;
        if has_fts {
            db.execute("INSERT INTO note_fts(note_fts) VALUES('optimize')", [])?;
            fts_optimized = true;
        }
    }

    let pruned_events = stats::prune_events(
        db,
        project,
        history::now(),
        stats::EVENT_RETENTION_MS,
        stats::MAX_EVENTS_PER_PROJECT,
    )?;

    let remaining_archived_revisions: i64 = db.query_row(
        "SELECT count(*) FROM note_revisions WHERE project = ?1 AND archived_ms IS NOT NULL",
        [project],
        |r| r.get(0),
    )?;

    Ok(json!({
        "project": project,
        "purged_notes": purged_notes,
        "purged_revisions": purged_revisions,
        "purged_proposals": purged_proposals,
        "pruned_events": pruned_events,
        "fts_optimized": fts_optimized,
        "remaining_archived_revisions": remaining_archived_revisions,
    }))
}

fn resolve_cli_db_and_project(
    db_path: Option<PathBuf>,
    project_spec: &str,
) -> Result<(Connection, i64), Box<dyn std::error::Error>> {
    let sqlite_path = match db_path {
        Some(p) => p,
        None => match std::env::var_os("SWARMHUB_JOURNAL") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => history::History::default_db_path()?,
        },
    };
    let db = history::connection(&sqlite_path)?;
    let project_id: i64 = if let Ok(id) = project_spec.parse::<i64>() {
        db.query_row("SELECT id FROM projects WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| format!("No project found with id {id}."))?
    } else {
        db.query_row(
            "SELECT id FROM projects WHERE lower(name) = lower(?1)",
            [project_spec],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| format!("No project found named '{project_spec}'."))?
    };
    Ok((db, project_id))
}

fn parse_note_cli_request(
    subcommand: &str,
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<Command, String> {
    let tool = match subcommand {
        "search" => "note_search",
        "list" => "note_list",
        "context-pack" | "context_pack" => "note_context_pack",
        "read" => "note_get",
        "propose" => "note_propose",
        _ => return Err(format!("Unknown notes subcommand. {CLI_USAGE}")),
    };
    let input = args.next()
        .and_then(|arg| arg.into_string().ok())
        .filter(|_| args.next().is_none())
        .ok_or_else(|| format!("Provide one JSON argument object. {CLI_USAGE}"))?;
    let fields = serde_json::from_str(&input).map_err(|_| "Invalid note arguments JSON.")?;
    Command::parse(tool, &fields)
}

/// Handles project note commands for operators and authenticated agent sessions.
pub(crate) fn cli() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(2);
    let Some(sub) = args.next() else {
        return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into());
    };
    match sub.to_str() {
        Some(subcommand @ ("search" | "list" | "context-pack" | "context_pack" | "read" | "propose")) => {
            use crate::{bots::cli::Ask, helpers::{Action, cli as road}};
            let command = parse_note_cli_request(subcommand, args)?;
            let said = road::ask(Action::Bot(Ask::ProjectNote { command }), road::PATIENCE)?;
            println!("{}", said.text);
            Ok(())
        }
        Some("sync") => sync::run_cli(args),
        Some("export") => {
            let mut project_spec: Option<String> = None;
            let mut dir: Option<PathBuf> = None;
            let mut db_path: Option<PathBuf> = None;

            while let Some(flag) = args.next() {
                match flag.to_str() {
                    Some("--project") => {
                        project_spec = Some(
                            args.next()
                                .and_then(|v| v.into_string().ok())
                                .ok_or("Provide a project name or ID after --project.")?,
                        );
                    }
                    Some("--dir") => {
                        dir = Some(PathBuf::from(
                            args.next().ok_or("Provide an output directory after --dir.")?,
                        ));
                    }
                    Some("--db") => {
                        db_path = Some(PathBuf::from(
                            args.next().ok_or("Provide a SQLite path after --db.")?,
                        ));
                    }
                    _ => return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into()),
                }
            }

            let project_spec = project_spec.ok_or(format!("Missing --project. Usage: swarmhub-herdr {CLI_USAGE}"))?;
            let dir = dir.ok_or(format!("Missing --dir. Usage: swarmhub-herdr {CLI_USAGE}"))?;
            let (db, project_id) = resolve_cli_db_and_project(db_path, &project_spec)?;
            let count = export_project_to_dir(&db, project_id, &dir)?;
            println!("Exported {count} notes from project '{project_spec}' to {}.", dir.display());
            Ok(())
        }
        Some("compact") => {
            let mut project_spec: Option<String> = None;
            let mut older_than_days: Option<u64> = None;
            let mut vacuum = false;
            let mut db_path: Option<PathBuf> = None;

            while let Some(flag) = args.next() {
                match flag.to_str() {
                    Some("--project") => {
                        project_spec = Some(
                            args.next()
                                .and_then(|v| v.into_string().ok())
                                .ok_or("Provide a project name or ID after --project.")?,
                        );
                    }
                    Some("--older-than-days") => {
                        let raw = args
                            .next()
                            .and_then(|v| v.into_string().ok())
                            .ok_or("Provide a non-negative integer after --older-than-days.")?;
                        older_than_days = Some(
                            raw.parse::<u64>()
                                .map_err(|_| "Provide a non-negative integer after --older-than-days.")?,
                        );
                    }
                    Some("--vacuum") => {
                        vacuum = true;
                    }
                    Some("--db") => {
                        db_path = Some(PathBuf::from(
                            args.next().ok_or("Provide a SQLite path after --db.")?,
                        ));
                    }
                    _ => return Err(format!("Usage: swarmhub-herdr {CLI_USAGE}").into()),
                }
            }

            let project_spec = project_spec.ok_or(format!("Missing --project. Usage: swarmhub-herdr {CLI_USAGE}"))?;
            let (mut db, project_id) = resolve_cli_db_and_project(db_path, &project_spec)?;
            let older_than_ms = older_than_days.map(|days| {
                let delta_ms = (days as i64).saturating_mul(86_400_000);
                history::now().saturating_sub(delta_ms)
            });
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let receipt = compact_archived_notes(&tx, project_id, older_than_ms, true)?;
            tx.commit()?;
            if vacuum && receipt["purged_revisions"].as_u64().unwrap_or(0) > 0 {
                db.execute_batch("VACUUM;")?;
            }
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        _ => Err(format!("Unknown notes subcommand. Usage: swarmhub-herdr {CLI_USAGE}").into()),
    }
}

#[cfg(test)]
mod tests;
