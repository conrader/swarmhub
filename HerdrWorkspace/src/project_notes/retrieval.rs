use super::{
    chunker,
    embedder::{ProjectMatrix, QueryVector, VectorCache, configured_model_name},
    frontmatter,
    links::{self, ProjectGraph, hub_weight},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 10;
pub(crate) const MAX_SEARCH_LIMIT: usize = 40;
const RRF_K: f64 = 60.0;
const VEC_WEIGHT: f64 = 1.0;
const BM25_WEIGHT: f64 = 1.15;
const HIGH_VECTOR_COSINE_THRESHOLD: f32 = 0.80;
const MODERATE_VECTOR_COSINE_THRESHOLD: f32 = 0.55;
const QUORUM_VECTOR_AGREE_COSINE_THRESHOLD: f32 = 0.40;
const GRAPH_LINK_MIN_COSINE: f32 = 0.40;
const SNIPPET_WINDOW_CHARS: usize = 400;

#[derive(Debug, Clone)]
pub(crate) struct SearchOptions {
    pub(crate) limit: usize,
    pub(crate) expand_links: bool,
    pub(crate) filters: frontmatter::MetadataFilter,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_SEARCH_LIMIT,
            expand_links: true,
            filters: frontmatter::MetadataFilter::default(),
        }
    }
}

impl SearchOptions {
    pub(crate) fn normalized(self) -> Self {
        Self {
            limit: self.limit.clamp(1, MAX_SEARCH_LIMIT),
            expand_links: self.expand_links,
            filters: self.filters,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Evidence {
    ExactLookup,
    ExactTitleMatch,
    HighVectorMatch,
    KeywordExact,
    WeakSemantic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CreateSafety {
    Exists,
    Probable,
    Unknown,
}

impl CreateSafety {
    pub(crate) fn for_evidence(evidence: Evidence) -> Self {
        match evidence {
            Evidence::ExactLookup | Evidence::ExactTitleMatch | Evidence::HighVectorMatch => {
                Self::Exists
            }
            Evidence::KeywordExact => Self::Probable,
            Evidence::WeakSemantic => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Confidence {
    Strong,
    Moderate,
    Weak,
}

impl Confidence {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Strong => "strong",
            Self::Moderate => "moderate",
            Self::Weak => "weak",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct VectorCoverage {
    pub(crate) indexed: usize,
    pub(crate) total: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchMeta {
    pub(crate) confidence: Confidence,
    pub(crate) degraded: Vec<String>,
    pub(crate) vector_coverage: VectorCoverage,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchedProject {
    pub(crate) project_id: i64,
    pub(crate) project_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchResponse {
    pub(crate) hits: Vec<Hit>,
    pub(crate) meta: SearchMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) projects: Option<Vec<SearchedProject>>,
    /// Elapsed milliseconds spent in local vector matrix load + cosine scan (omitted from JSON).
    #[serde(skip)]
    pub(crate) vector_scan_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Hit {
    pub(crate) project: i64,
    pub(crate) project_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) project_name: Option<String>,
    pub(crate) note: i64,
    pub(crate) revision: i64,
    pub(crate) title: String,
    pub(crate) snippet: String,
    pub(crate) source: String,
    pub(crate) source_system: Option<String>,
    pub(crate) source_project: Option<String>,
    pub(crate) source_id: Option<String>,
    pub(crate) source_revision: Option<String>,
    pub(crate) approved_ms: i64,
    pub(crate) ranking: Ranking,
    pub(crate) links: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) via_link: Option<i64>,
    pub(crate) vector_profile: Option<String>,
    /// Internal fields used by `note_context_pack` (omitted from serialized JSON).
    #[serde(skip)]
    pub(crate) proposal: i64,
    #[serde(skip)]
    pub(crate) best_chunk_span: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Ranking {
    pub(crate) exact_id: bool,
    pub(crate) lexical_rank: Option<usize>,
    pub(crate) semantic_rank: Option<usize>,
    pub(crate) reciprocal_rank_score: f64,
    pub(crate) cosine: Option<f32>,
    pub(crate) evidence: Evidence,
    pub(crate) create_safety: CreateSafety,
}

impl Default for Ranking {
    fn default() -> Self {
        Self {
            exact_id: false,
            lexical_rank: None,
            semantic_rank: None,
            reciprocal_rank_score: 0.0,
            cosine: None,
            evidence: Evidence::WeakSemantic,
            create_safety: CreateSafety::Unknown,
        }
    }
}

/// Checks whether the Phase 2 contentless FTS5 index (`unicode61 remove_diacritics 2`,
/// `content=''`, `contentless_delete=1`, `meta` column) and its four lifecycle triggers are installed.
pub(crate) fn has_fts(db: &Connection) -> rusqlite::Result<bool> {
    let triggers_ok: bool = db.query_row(
        "SELECT count(*) = 4 FROM sqlite_schema
         WHERE type = 'trigger'
           AND name IN ('note_fts_insert','note_fts_archive','note_fts_unarchive','note_fts_project_delete')",
        [],
        |r| r.get(0),
    )?;
    if !triggers_ok {
        return Ok(false);
    }
    let legacy_delete: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'trigger' AND name = 'note_fts_delete')",
        [],
        |r| r.get(0),
    )?;
    if legacy_delete {
        return Ok(false);
    }
    let fts_sql: Option<String> = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'note_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(fts_sql.is_some_and(|sql| {
        sql.contains("content=''")
            && sql.contains("contentless_delete=1")
            && sql.contains("meta")
            && sql.contains("remove_diacritics 2")
    }))
}

fn populate_fts_all(db: &Connection) -> rusqlite::Result<()> {
    let mut stmt = db.prepare(
        "SELECT proposal, project, title, body, json_extract(provenance, '$.record_id')
         FROM current_project_notes",
    )?;
    let rows: Vec<(i64, i64, String, String, Option<String>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<Result<_, _>>()?;
    let mut ins = db.prepare(
        "INSERT INTO note_fts(rowid, project, title, body, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (proposal, project, title, body, source_id) in rows {
        let (fts_title, fts_body, fts_meta) =
            frontmatter::fts_fields(&title, &body, source_id.as_deref());
        ins.execute(params![proposal, project, fts_title, fts_body, fts_meta])?;
    }
    Ok(())
}

/// Refreshes one proposal's FTS5 entry with cleanly parsed frontmatter metadata (`tags`, `aliases`,
/// `domain`, `type`, `truth_layer`, `access_tier`, `owner`, `description`, `source_id`),
/// frontmatter-stripped body text, and Polish `ł`/`Ł` -> `l` folding.
pub(crate) fn sync_fts_row(db: &Connection, proposal: i64) -> rusqlite::Result<()> {
    if !has_fts(db)? {
        return Ok(());
    }
    let row: Option<(i64, String, String, Option<String>)> = db
        .query_row(
            "SELECT project, title, body, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE proposal = ?1",
            [proposal],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    db.execute("DELETE FROM note_fts WHERE rowid = ?1", [proposal])?;
    if let Some((project, title, body, source_id)) = row {
        let (fts_title, fts_body, fts_meta) =
            frontmatter::fts_fields(&title, &body, source_id.as_deref());
        db.execute(
            "INSERT INTO note_fts(rowid, project, title, body, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![proposal, project, fts_title, fts_body, fts_meta],
        )?;
    }
    Ok(())
}

pub(crate) fn prepare_search(db: &Connection) -> rusqlite::Result<()> {
    let supported: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_module_list WHERE name='fts5')",
        [],
        |r| r.get(0),
    )?;
    if supported && !has_fts(db)? {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(include_str!("fts.sql"))?;
        populate_fts_all(&tx)?;
        tx.commit()?;
    } else if !supported {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS note_fts_insert;
             DROP TRIGGER IF EXISTS note_fts_delete;
             DROP TRIGGER IF EXISTS note_fts_archive;
             DROP TRIGGER IF EXISTS note_fts_unarchive;
             DROP TRIGGER IF EXISTS note_fts_project_delete;",
        )?;
        tx.commit()?;
    }
    links::ensure_links_populated(db)?;
    Ok(())
}

#[derive(Clone, Debug)]
struct FtsRow {
    proposal: i64,
    note: i64,
    revision: i64,
}

#[derive(Clone, Debug)]
struct ParsedTerm {
    text: String,
    quoted: bool,
}

// Forced FTS5-first evaluation: materialize the top BM25 hits from `note_fts` first,
// then join directly against `note_revisions` by INTEGER PRIMARY KEY (`CROSS JOIN`)
// without evaluating the correlated `current_project_notes` view.
// `note_fts` columns: 0=project (UNINDEXED), 1=title (4x), 2=body (1x), 3=meta (2.5x).
pub(super) const FTS_QUERY_SQL: &str = "WITH fts_hits AS MATERIALIZED (
       SELECT rowid AS proposal, bm25(note_fts, 0.0, 4.0, 1.0, 2.5) AS rank
       FROM note_fts
       WHERE note_fts MATCH ?1
       ORDER BY rank
       LIMIT ?3
     )
     SELECT r.proposal, r.note, r.revision
     FROM fts_hits
     CROSS JOIN note_revisions r ON r.proposal = fts_hits.proposal
     WHERE r.project = ?2 AND r.archived_ms IS NULL
     ORDER BY fts_hits.rank ASC, r.note ASC
     LIMIT 40";

const FTS_QUERY_SQL_FILTERED: &str = "WITH fts_hits AS MATERIALIZED (
       SELECT rowid AS proposal, bm25(note_fts, 0.0, 4.0, 1.0, 2.5) AS rank
       FROM note_fts
       WHERE note_fts MATCH ?1
       ORDER BY rank
       LIMIT ?3
     )
     SELECT r.proposal, r.note, r.revision
     FROM fts_hits
     CROSS JOIN note_revisions r ON r.proposal = fts_hits.proposal
     WHERE r.project = ?2 AND r.archived_ms IS NULL
     ORDER BY fts_hits.rank ASC, r.note ASC
     LIMIT 200";

pub(crate) fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        // English (superset of sbscan/semantic.py:_STOP)
        "a" | "about"
            | "all"
            | "also"
            | "an"
            | "and"
            | "any"
            | "are"
            | "as"
            | "at"
            | "be"
            | "been"
            | "being"
            | "but"
            | "by"
            | "can"
            | "could"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
            | "he"
            | "her"
            | "him"
            | "his"
            | "how"
            | "i"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "me"
            | "my"
            | "no"
            | "not"
            | "of"
            | "on"
            | "or"
            | "our"
            | "she"
            | "should"
            | "so"
            | "than"
            | "that"
            | "the"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "to"
            | "was"
            | "we"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "will"
            | "with"
            | "would"
            | "you"
            | "your"
            // Polish (including ASCII diacritic-stripped variants & sbscan/semantic.py:_STOP)
            | "aby"
            | "albo"
            | "ale"
            | "bo"
            | "byc"
            | "być"
            | "co"
            | "czy"
            | "dla"
            | "dlaczego"
            | "gdy"
            | "gdzie"
            | "ich"
            | "ile"
            | "im"
            | "ja"
            | "jak"
            | "jaka"
            | "jaki"
            | "jakie"
            | "je"
            | "jego"
            | "jej"
            | "jest"
            | "jestem"
            | "juz"
            | "już"
            | "kiedy"
            | "kto"
            | "lub"
            | "ma"
            | "maja"
            | "mają"
            | "mam"
            | "mi"
            | "mnie"
            | "moze"
            | "może"
            | "na"
            | "nad"
            | "nam"
            | "nas"
            | "nie"
            | "nich"
            | "nim"
            | "niz"
            | "niż"
            | "o"
            | "od"
            | "ona"
            | "one"
            | "oni"
            | "ono"
            | "oraz"
            | "po"
            | "pod"
            | "przed"
            | "przez"
            | "przy"
            | "sa"
            | "sie"
            | "się"
            | "są"
            | "ta"
            | "tak"
            | "tam"
            | "te"
            | "tego"
            | "tej"
            | "ten"
            | "tez"
            | "też"
            | "tu"
            | "ty"
            | "tym"
            | "u"
            | "w"
            | "wiec"
            | "więc"
            | "z"
            | "za"
            | "ze"
            | "że"
    )
}

fn parse_query_terms(term: &str) -> Vec<ParsedTerm> {
    let mut parsed = Vec::new();
    let mut chars = term.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch == '"' {
            chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                phrase.push(c);
            }
            let normalized = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
            if normalized.chars().any(char::is_alphanumeric) {
                parsed.push(ParsedTerm {
                    text: normalized,
                    quoted: true,
                });
            }
        } else if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            let mut token = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    token.push(c);
                    chars.next();
                } else if c == '.' {
                    let mut look = chars.clone();
                    look.next();
                    if look.peek().is_some_and(|n| n.is_alphanumeric()) {
                        token.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            let trimmed = token.trim_matches(|c| c == '-' || c == '_' || c == '.');
            if trimmed.chars().any(char::is_alphanumeric) {
                parsed.push(ParsedTerm {
                    text: trimmed.to_owned(),
                    quoted: false,
                });
            }
        } else {
            chars.next();
        }
    }

    let mut seen = HashSet::new();
    parsed.retain(|t| seen.insert(t.text.to_lowercase()));

    if parsed.len() > 1 {
        let filtered: Vec<ParsedTerm> = parsed
            .iter()
            .filter(|t| t.quoted || !is_stopword(&t.text.to_lowercase()))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            parsed = filtered;
        }
    }

    parsed.into_iter().take(16).collect()
}

#[cfg(test)]
pub(super) fn parse_terms(term: &str) -> Vec<String> {
    parse_query_terms(term)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

/// Splits compound identifiers like `vps-98fe3bb4` or `api_key_v2` into meaningful subparts
/// (`["vps", "98fe3bb4"]`) while omitting 1-char fragments (`D` in `D-KELM`) and stopwords.
fn compound_subparts(token: &str) -> Vec<String> {
    let raw_parts: Vec<&str> = token
        .split(['-', '_', '.'])
        .filter(|p| !p.is_empty())
        .collect();
    if raw_parts.len() < 2 {
        return vec![];
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in raw_parts {
        let lower = part.to_lowercase();
        if part.chars().count() >= 2
            && part.chars().any(char::is_alphanumeric)
            && !is_stopword(&lower)
            && seen.insert(lower)
        {
            out.push(part.to_owned());
        }
    }
    out
}

fn fts_quote(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

fn fts_term_expr(token: &str) -> String {
    let folded = frontmatter::fold_polish_l(token);
    fts_quote(&folded)
}

/// Lightweight Polish/inflectional stemmer for unquoted pure-alphabetic content tokens (`>= 5` chars).
/// Returns an ASCII diacritic-folded stem (`>= 4` chars) suitable for FTS5 prefix queries (`stem*`).
pub(crate) fn polish_stem(token: &str) -> Option<String> {
    if token.chars().count() < 5 || !token.chars().all(char::is_alphabetic) {
        return None;
    }
    let folded = fold_text(token);
    if is_stopword(&folded) || !folded.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    const SUFFIXES: &[&str] = &[
        "osciach", "osciami", "osciom", "iami", "iach", "ami", "ach", "owi", "ego", "emu", "ych",
        "imi", "osci", "osc", "enia", "enie", "eniu", "ow", "om", "em", "ie", "ia", "ej", "a",
        "e", "i", "o", "u", "y",
    ];
    for suffix in SUFFIXES {
        if let Some(stem) = folded.strip_suffix(suffix)
            && stem.len() >= 4
        {
            return Some(stem.to_owned());
        }
    }
    (folded.len() >= 4).then_some(folded)
}

fn fts_stem_expr(token: &str) -> String {
    if let Some(stem) = polish_stem(token) {
        format!("{stem}*")
    } else {
        fts_term_expr(token)
    }
}

fn run_fts(
    db: &Connection,
    project: i64,
    query: &str,
    expanded_cap: bool,
) -> rusqlite::Result<Vec<FtsRow>> {
    let sql = if expanded_cap {
        FTS_QUERY_SQL_FILTERED
    } else {
        FTS_QUERY_SQL
    };
    let row_cap = if expanded_cap { 200 } else { 40 };
    let mut statement = db.prepare_cached(sql)?;
    for fts_limit in [200_i64, 2_000, 20_000] {
        let rows: Vec<FtsRow> = statement
            .query_map(params![query, project, fts_limit], |r| {
                Ok(FtsRow {
                    proposal: r.get(0)?,
                    note: r.get(1)?,
                    revision: r.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        if rows.len() >= row_cap || fts_limit >= 20_000 {
            return Ok(rows);
        }
        let saturated: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM note_fts WHERE note_fts MATCH ?1 LIMIT 1 OFFSET ?2)",
            params![query, fts_limit - 1],
            |r| r.get(0),
        )?;
        if !saturated {
            return Ok(rows);
        }
    }
    unreachable!()
}

#[derive(Debug, Clone)]
struct LexicalHit {
    proposal: i64,
    strict_and: bool,
    quorum_and: bool,
}

#[derive(Debug, Default)]
struct LexicalOutput {
    hits: Vec<LexicalHit>,
    strict_and_count: usize,
    quorum_and_count: usize,
    used_or_fallback: bool,
}

fn merge_fts_rows(
    hits: &mut Vec<LexicalHit>,
    seen_notes: &mut HashMap<i64, (i64, usize)>,
    rows: Vec<FtsRow>,
    strict_and: bool,
    quorum_and: bool,
    max_hits: usize,
) {
    for row in rows {
        if let Some((prev_rev, idx)) = seen_notes.get_mut(&row.note) {
            if row.revision > *prev_rev {
                *prev_rev = row.revision;
                hits[*idx].proposal = row.proposal;
            }
            if strict_and {
                hits[*idx].strict_and = true;
            }
            if quorum_and {
                hits[*idx].quorum_and = true;
            }
            continue;
        }
        if hits.len() >= max_hits {
            break;
        }
        let idx = hits.len();
        seen_notes.insert(row.note, (row.revision, idx));
        hits.push(LexicalHit {
            proposal: row.proposal,
            strict_and,
            quorum_and,
        });
    }
}

fn lexical_detailed(
    db: &Connection,
    project: i64,
    term: &str,
    expanded_cap: bool,
) -> rusqlite::Result<LexicalOutput> {
    let effective_cap: usize = if expanded_cap { 200 } else { 40 };
    if term.is_empty() {
        let rows: Vec<i64> = db
            .prepare(
                "SELECT proposal FROM current_project_notes WHERE project=?1 ORDER BY proposal DESC LIMIT ?2",
            )?
            .query_map(params![project, effective_cap as i64], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        return Ok(LexicalOutput {
            hits: rows
                .into_iter()
                .map(|proposal| LexicalHit {
                    proposal,
                    strict_and: false,
                    quorum_and: false,
                })
                .collect(),
            strict_and_count: 0,
            quorum_and_count: 0,
            used_or_fallback: false,
        });
    }
    let parsed = parse_query_terms(term);
    if parsed.is_empty() {
        return Ok(LexicalOutput::default());
    }
    if has_fts(db)? {
        let exact_exprs: Vec<String> = parsed.iter().map(|t| fts_term_expr(&t.text)).collect();
        let stem_exprs: Vec<String> = parsed
            .iter()
            .map(|t| {
                if t.quoted {
                    fts_term_expr(&t.text)
                } else {
                    fts_stem_expr(&t.text)
                }
            })
            .collect();
        let and_query = exact_exprs.join(" AND ");
        let mut hits = Vec::new();
        let mut seen_notes = HashMap::new();
        let arm_threshold = if expanded_cap { effective_cap } else { 10 };
        // 1. Exact strict AND (Polish ł->l folded).
        merge_fts_rows(
            &mut hits,
            &mut seen_notes,
            run_fts(db, project, &and_query, expanded_cap)?,
            true,
            false,
            effective_cap,
        );

        // 2. Polish/inflectional prefix stem strict AND (`>= 5` char content tokens).
        let stem_and_query = stem_exprs.join(" AND ");
        if stem_and_query != and_query && hits.len() < arm_threshold {
            merge_fts_rows(
                &mut hits,
                &mut seen_notes,
                run_fts(db, project, &stem_and_query, expanded_cap)?,
                true,
                false,
                effective_cap,
            );
        }

        let mut expanded_and = Vec::new();
        let mut or_terms = Vec::new();
        let mut seen_or = HashSet::new();
        let mut has_compound = false;
        for (t, stem_q) in parsed.iter().zip(stem_exprs.iter()) {
            if seen_or.insert(stem_q.to_lowercase()) {
                or_terms.push(stem_q.clone());
            }
            let subparts = if t.quoted {
                vec![]
            } else {
                compound_subparts(&t.text)
            };
            if subparts.len() >= 2 {
                has_compound = true;
                for sub in &subparts {
                    expanded_and.push(fts_term_expr(sub));
                }
            } else {
                expanded_and.push(fts_term_expr(&t.text));
            }
            for sub in subparts {
                let sub_expr = fts_term_expr(&sub);
                if seen_or.insert(sub_expr.to_lowercase()) {
                    or_terms.push(sub_expr);
                }
            }
        }

        // 3. Compound subpart AND (e.g. `vps-98fe3bb4` -> `vps AND 98fe3bb4`).
        if has_compound && hits.len() < arm_threshold {
            let sub_and_query = expanded_and.join(" AND ");
            if sub_and_query != and_query {
                merge_fts_rows(
                    &mut hits,
                    &mut seen_notes,
                    run_fts(db, project, &sub_and_query, expanded_cap)?,
                    true,
                    false,
                    effective_cap,
                );
            }
        }

        // 4. Quorum-AND (`>= ceil(0.6 * n)` distinct content tokens matched) for multi-word queries (`>= 5` tokens).
        let mut unique_stem_exprs: Vec<&str> = Vec::with_capacity(stem_exprs.len());
        let mut seen_quorum_terms: HashSet<String> = HashSet::new();
        for expr in &stem_exprs {
            if seen_quorum_terms.insert(expr.to_lowercase()) {
                unique_stem_exprs.push(expr.as_str());
            }
        }
        if unique_stem_exprs.len() >= 5 && hits.len() < arm_threshold {
            let quorum_needed = (unique_stem_exprs.len() * 3).div_ceil(5);
            // note -> (proposal, revision, matched_term_count, rank_sum)
            let mut quorum_counts: HashMap<i64, (i64, i64, usize, usize)> = HashMap::new();
            for &term_q in &unique_stem_exprs {
                let rows = run_fts(db, project, term_q, expanded_cap)?;
                let mut seen_in_term = HashSet::new();
                for (rank_idx, row) in rows.into_iter().enumerate() {
                    if !seen_in_term.insert(row.note) {
                        continue;
                    }
                    let entry = quorum_counts
                        .entry(row.note)
                        .or_insert((row.proposal, row.revision, 0, 0));
                    if row.revision > entry.1 {
                        entry.0 = row.proposal;
                        entry.1 = row.revision;
                    }
                    entry.2 += 1;
                    entry.3 += rank_idx;
                }
            }
            let mut qualified: Vec<(FtsRow, usize, usize)> = quorum_counts
                .into_iter()
                .filter(|(_, (_, _, count, _))| *count >= quorum_needed)
                .map(|(note, (proposal, revision, count, rank_sum))| {
                    (
                        FtsRow {
                            proposal,
                            note,
                            revision,
                        },
                        count,
                        rank_sum,
                    )
                })
                .collect();
            qualified.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.0.note.cmp(&b.0.note))
            });
            let quorum_rows: Vec<FtsRow> = qualified.into_iter().map(|(r, _, _)| r).collect();
            merge_fts_rows(
                &mut hits,
                &mut seen_notes,
                quorum_rows,
                false,
                true,
                effective_cap,
            );
        }

        let strict_and_count = hits.iter().filter(|h| h.strict_and).count();
        let quorum_and_count = hits.iter().filter(|h| h.quorum_and).count();
        let mut used_or_fallback = false;
        if or_terms.len() > 1 && hits.len() < arm_threshold {
            let before = hits.len();
            let or_query = or_terms.join(" OR ");
            merge_fts_rows(
                &mut hits,
                &mut seen_notes,
                run_fts(db, project, &or_query, expanded_cap)?,
                false,
                false,
                effective_cap,
            );
            if hits.len() > before {
                used_or_fallback = true;
            }
        }
        return Ok(LexicalOutput {
            hits,
            strict_and_count,
            quorum_and_count,
            used_or_fallback,
        });
    }

    // Fallback when FTS5 is absent: literal bound parameters only.
    let mut fallback_terms = Vec::new();
    let mut seen = HashSet::new();
    for t in &parsed {
        if seen.insert(t.text.to_lowercase()) {
            fallback_terms.push(t.text.clone());
        }
        if !t.quoted {
            for sub in compound_subparts(&t.text) {
                if seen.insert(sub.to_lowercase()) {
                    fallback_terms.push(sub);
                }
            }
        }
    }
    let clauses =
        vec!["instr(lower(title||' '||body),lower(?))>0"; fallback_terms.len()].join(" OR ");
    let fallback_limit = if expanded_cap { 200 } else { 40 };
    let sql = format!(
        "SELECT proposal FROM current_project_notes WHERE project=? AND ({clauses}) ORDER BY proposal DESC LIMIT {fallback_limit}"
    );
    let values = std::iter::once(rusqlite::types::Value::Integer(project))
        .chain(fallback_terms.into_iter().map(rusqlite::types::Value::Text));
    let proposals: Vec<i64> = db
        .prepare(&sql)?
        .query_map(rusqlite::params_from_iter(values), |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let strict_and = parsed.len() == 1;
    let strict_and_count = if strict_and { proposals.len() } else { 0 };
    Ok(LexicalOutput {
        hits: proposals
            .into_iter()
            .map(|proposal| LexicalHit {
                proposal,
                strict_and,
                quorum_and: false,
            })
            .collect(),
        strict_and_count,
        quorum_and_count: 0,
        used_or_fallback: !strict_and,
    })
}

#[cfg(test)]
pub(super) fn lexical(db: &Connection, project: i64, term: &str) -> rusqlite::Result<Vec<i64>> {
    Ok(lexical_detailed(db, project, term, false)?
        .hits
        .into_iter()
        .map(|h| h.proposal)
        .collect())
}

// ---- Structural exact-lookup, identifier probe, and title-phrase matching (#3621 item 2)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentifierKind {
    Email,
    Url,
    Phone,
    Digits,
    Hex,
    Code,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedIdentifier {
    pub(crate) kind: IdentifierKind,
    pub(crate) raw: String,
    /// True iff the entire trimmed query is this single structured identifier.
    pub(crate) is_whole_query: bool,
}

/// Detects whether a trimmed query is slug-shaped (whitespace-free token containing `/`,
/// excluding `http://` / `https://` URLs).
pub(crate) fn is_slug_shaped_query(query: &str) -> bool {
    let q = query.trim();
    !q.is_empty()
        && q.contains('/')
        && !q.chars().any(char::is_whitespace)
        && !q.starts_with("http://")
        && !q.starts_with("https://")
}

/// Probes `current_project_notes` by `provenance.record_id` for a slug-shaped query.
fn slug_probe(db: &Connection, project: i64, query: &str) -> rusqlite::Result<Option<i64>> {
    if !is_slug_shaped_query(query) {
        return Ok(None);
    }
    let norm = query.trim().to_lowercase();
    let no_md = norm.strip_suffix(".md").unwrap_or(&norm);
    let with_md = format!("{no_md}.md");
    let with_wiki = if no_md.starts_with("wiki/") {
        no_md.to_owned()
    } else {
        format!("wiki/{no_md}")
    };
    let with_wiki_md = format!("{with_wiki}.md");

    db.query_row(
        "SELECT proposal FROM current_project_notes
         WHERE project = ?1
           AND provenance IS NOT NULL
           AND lower(json_extract(provenance, '$.record_id')) IN (?2, ?3, ?4, ?5, ?6)
         ORDER BY revision DESC, proposal DESC
         LIMIT 1",
        params![project, norm, no_md, with_md, with_wiki, with_wiki_md],
        |r| r.get(0),
    )
    .optional()
}

fn is_email_token(tok: &str) -> bool {
    let Some((local, domain)) = tok.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return false;
    }
    let local_ok = local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    let domain_ok = domain
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    let tld_ok = domain
        .rsplit('.')
        .next()
        .is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()));
    local_ok && domain_ok && tld_ok
}

fn is_url_token(tok: &str) -> bool {
    let rest = tok
        .strip_prefix("https://")
        .or_else(|| tok.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
        && !tok.chars().any(char::is_whitespace)
        && (host.contains('.') || host.contains(':') || host.eq_ignore_ascii_case("localhost"))
}

fn is_phone_query(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_alphabetic) {
        return false;
    }
    let mut digits = 0usize;
    let mut has_sep_or_plus = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if matches!(ch, '+' | '-' | ' ' | '(' | ')' | '.') {
            has_sep_or_plus = true;
        } else {
            return false;
        }
    }
    (7..=15).contains(&digits) && has_sep_or_plus
}

fn is_digits_token(tok: &str) -> bool {
    tok.len() >= 6 && tok.bytes().all(|b| b.is_ascii_digit())
}

fn is_mixed_hex_token(tok: &str) -> bool {
    (8..=64).contains(&tok.len())
        && tok.bytes().all(|b| b.is_ascii_hexdigit())
        && tok.bytes().any(|b| b.is_ascii_digit())
        && tok.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Code pattern: `[a-z0-9]{1,12}([-_/][a-z0-9]{1,12}){1,5}` with `>= 1` ASCII digit.
fn is_code_token(tok: &str) -> bool {
    if !tok.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut parts = 0usize;
    let mut seg_len = 0usize;
    for b in tok.bytes() {
        if b.is_ascii_alphanumeric() {
            seg_len += 1;
            if seg_len > 12 {
                return false;
            }
        } else if matches!(b, b'-' | b'_' | b'/') {
            if seg_len == 0 {
                return false;
            }
            parts += 1;
            seg_len = 0;
        } else {
            return false;
        }
    }
    if seg_len == 0 {
        return false;
    }
    (1..=5).contains(&parts)
}

fn classify_identifier_token(tok: &str) -> Option<IdentifierKind> {
    let tok = tok.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'));
    if tok.is_empty() {
        return None;
    }
    if is_url_token(tok) {
        return Some(IdentifierKind::Url);
    }
    if is_email_token(tok) {
        return Some(IdentifierKind::Email);
    }
    if is_digits_token(tok) {
        return Some(IdentifierKind::Digits);
    }
    if is_mixed_hex_token(tok) {
        return Some(IdentifierKind::Hex);
    }
    if is_code_token(tok) {
        return Some(IdentifierKind::Code);
    }
    None
}

/// Parses a structured identifier from `query` (`email`, `url`, `phone`, `digits >= 6`,
/// mixed `hex` 8–64, or `code` `[a-z0-9]{1,12}([-_/][a-z0-9]{1,12}){1,5}` with `>= 1` digit).
pub(crate) fn parse_identifier(query: &str) -> Option<ParsedIdentifier> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_phone_query(trimmed) {
        return Some(ParsedIdentifier {
            kind: IdentifierKind::Phone,
            raw: trimmed.to_owned(),
            is_whole_query: true,
        });
    }
    if !trimmed.chars().any(char::is_whitespace) {
        let stripped = trimmed
            .trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'))
            .trim_end_matches(['.', '?', '!']);
        if let Some(kind) = classify_identifier_token(stripped) {
            return Some(ParsedIdentifier {
                kind,
                raw: stripped.to_owned(),
                is_whole_query: true,
            });
        }
        return None;
    }

    // Check embedded structured identifiers in multi-word queries.
    for word in trimmed.split_whitespace() {
        let clean = word
            .trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'))
            .trim_end_matches(['.', '?', '!']);
        if let Some(kind) = classify_identifier_token(clean) {
            return Some(ParsedIdentifier {
                kind,
                raw: clean.to_owned(),
                is_whole_query: false,
            });
        }
    }
    None
}

/// Verifies literal word-boundary containment of `ident` in `text` (case-insensitive).
pub(crate) fn text_contains_identifier(text: &str, ident: &ParsedIdentifier) -> bool {
    if ident.kind == IdentifierKind::Phone {
        let q_digits: String = ident.raw.chars().filter(char::is_ascii_digit).collect();
        if q_digits.len() < 7 {
            return false;
        }
        // Scan digit runs separated only by phone punctuation (`-`, space, `(`, `)`, `.`).
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            if chars[i].is_ascii_digit() {
                let left_ok = i == 0 || !chars[i - 1].is_alphanumeric();
                if left_ok {
                    let mut collected = String::new();
                    let mut j = i;
                    let mut last_digit_end = i;
                    while j < chars.len() {
                        if chars[j].is_ascii_digit() {
                            collected.push(chars[j]);
                            last_digit_end = j + 1;
                            j += 1;
                        } else if matches!(chars[j], '-' | ' ' | '(' | ')' | '.') {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    let right_ok =
                        last_digit_end >= chars.len() || !chars[last_digit_end].is_alphanumeric();
                    if right_ok && collected == q_digits {
                        return true;
                    }
                }
            }
            i += 1;
        }
        return false;
    }

    let hay = text.to_lowercase();
    let needle = ident.raw.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = hay[offset..].find(&needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let left_ok = hay[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = hay[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        offset = start + hay[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Runs quoted FTS5 lookup for `ident` and filters to notes passing literal word-boundary verification.
fn identifier_probe(
    db: &Connection,
    project: i64,
    ident: &ParsedIdentifier,
) -> rusqlite::Result<Vec<i64>> {
    let candidates: Vec<i64> = if has_fts(db)? {
        let fts_q = if ident.kind == IdentifierKind::Phone {
            // Query digit groups as quoted AND terms in FTS5.
            let groups: Vec<String> = ident
                .raw
                .split(|c: char| !c.is_ascii_digit())
                .filter(|g| !g.is_empty())
                .map(fts_quote)
                .collect();
            if groups.is_empty() {
                return Ok(vec![]);
            }
            groups.join(" AND ")
        } else {
            fts_term_expr(&ident.raw)
        };
        run_fts(db, project, &fts_q, false)?
            .into_iter()
            .map(|r| r.proposal)
            .collect()
    } else {
        let needle = if ident.kind == IdentifierKind::Phone {
            ident
                .raw
                .split(|c: char| !c.is_ascii_digit())
                .max_by_key(|g| g.len())
                .unwrap_or(&ident.raw)
                .to_owned()
        } else {
            ident.raw.clone()
        };
        db.prepare(
            "SELECT proposal FROM current_project_notes
             WHERE project = ?1 AND instr(lower(title || ' ' || body), lower(?2)) > 0
             ORDER BY proposal DESC LIMIT 40",
        )?
        .query_map(params![project, needle], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?
    };

    if candidates.is_empty() {
        return Ok(vec![]);
    }

    let mut verified = Vec::new();
    let mut stmt = db.prepare_cached(
        "SELECT title, body FROM current_project_notes WHERE project = ?1 AND proposal = ?2",
    )?;
    for proposal in candidates {
        if let Some((title, body)) = stmt
            .query_row(params![project, proposal], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            if text_contains_identifier(&title, ident) || text_contains_identifier(&body, ident) {
                verified.push(proposal);
            }
        }
    }
    Ok(verified)
}

fn fold_diacritic(c: char) -> char {
    match c {
        'ą' | 'Ą' | 'à' | 'À' | 'á' | 'Á' | 'â' | 'Â' | 'ã' | 'Ã' | 'ä' | 'Ä' | 'å' | 'Å' => 'a',
        'ć' | 'Ć' | 'ç' | 'Ç' | 'č' | 'Č' => 'c',
        'ď' | 'Ď' | 'đ' | 'Đ' => 'd',
        'ę' | 'Ę' | 'è' | 'È' | 'é' | 'É' | 'ê' | 'Ê' | 'ë' | 'Ë' | 'ě' | 'Ě' => 'e',
        'ì' | 'Ì' | 'í' | 'Í' | 'î' | 'Î' | 'ï' | 'Ï' => 'i',
        'ł' | 'Ł' | 'ľ' | 'Ľ' | 'ĺ' | 'Ĺ' => 'l',
        'ń' | 'Ń' | 'ñ' | 'Ñ' | 'ň' | 'Ň' => 'n',
        'ó' | 'Ó' | 'ò' | 'Ò' | 'ô' | 'Ô' | 'õ' | 'Õ' | 'ö' | 'Ö' | 'ø' | 'Ø' => 'o',
        'ř' | 'Ř' | 'ŕ' | 'Ŕ' => 'r',
        'ś' | 'Ś' | 'š' | 'Š' => 's',
        'ť' | 'Ť' => 't',
        'ù' | 'Ù' | 'ú' | 'Ú' | 'û' | 'Û' | 'ü' | 'Ü' | 'ů' | 'Ů' => 'u',
        'ý' | 'Ý' | 'ÿ' | 'Ÿ' => 'y',
        'ź' | 'Ź' | 'ż' | 'Ż' | 'ž' | 'Ž' => 'z',
        other => other.to_lowercase().next().unwrap_or(other),
    }
}

pub(crate) fn fold_text(s: &str) -> String {
    s.chars().map(fold_diacritic).collect()
}

/// Tokenizes text into normalized, diacritic-folded lowercase alphanumeric word tokens.
fn normalized_word_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            cur.push(fold_diacritic(ch));
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub(crate) fn normalize_title(s: &str) -> String {
    normalized_word_tokens(s).join(" ")
}

/// Exact normalized title equality check (`#3621` item 2).
pub(crate) fn is_exact_title_match(query: &str, title: &str) -> bool {
    let q = normalize_title(query);
    let t = normalize_title(title);
    !q.is_empty() && q == t
}

fn is_single_non_stopword_token(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = fold_text(trimmed);
    let no_md = lower.strip_suffix(".md").unwrap_or(&lower);
    if no_md.chars().count() < 2 || is_stopword(no_md) {
        return None;
    }
    Some(no_md.to_owned())
}

pub(super) fn is_canonical_hub(source_id: Option<&str>) -> bool {
    let Some(src) = source_id else {
        return false;
    };
    let lower = src
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_lowercase();
    lower == "context.md"
        || lower.ends_with("/context.md")
        || lower.starts_with("00-exec/")
        || lower.starts_with("06-sops/")
        || lower.starts_with("wiki/cases/")
        || lower.starts_with("wiki/projects/")
        || lower.starts_with("wiki/synthesis/")
        || lower.starts_with("cases/")
        || lower.starts_with("projects/")
        || lower.starts_with("synthesis/")
}

fn is_exact_source_id_match(query: &str, source_id: Option<&str>) -> bool {
    let Some(src) = source_id else {
        return false;
    };
    let q = query.trim().trim_start_matches("./").to_lowercase();
    if q.is_empty() || q.chars().any(char::is_whitespace) {
        return false;
    }
    let q_no_md = q.strip_suffix(".md").unwrap_or(&q);
    let norm_src = src.trim().trim_start_matches("./").to_lowercase();
    let src_no_md = norm_src.strip_suffix(".md").unwrap_or(&norm_src);
    let src_no_wiki = src_no_md.strip_prefix("wiki/").unwrap_or(src_no_md);
    let filename = norm_src.rsplit('/').next().unwrap_or(&norm_src);
    let stem = src_no_md.rsplit('/').next().unwrap_or(src_no_md);

    q == norm_src
        || q_no_md == src_no_md
        || q_no_md == src_no_wiki
        || q == filename
        || q_no_md == stem
}

fn is_slug_prefix_match(query: &str, source_id: Option<&str>) -> bool {
    let Some(q_no_md) = is_single_non_stopword_token(query) else {
        return false;
    };
    let Some(src) = source_id else {
        return false;
    };
    let norm_src = src.trim().trim_start_matches("./").to_lowercase();
    let src_no_md = norm_src.strip_suffix(".md").unwrap_or(&norm_src);
    let stem = src_no_md.rsplit('/').next().unwrap_or(src_no_md);
    if stem == q_no_md {
        return true;
    }
    stem.strip_prefix(&q_no_md)
        .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
}

fn is_title_prefix_match(query: &str, title: &str) -> bool {
    let Some(q_no_md) = is_single_non_stopword_token(query) else {
        return false;
    };
    let folded_title = fold_text(title.trim());
    let Some(rest) = folded_title.strip_prefix(&q_no_md) else {
        return false;
    };
    rest.chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric())
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Direct SQLite probe for exact/prefix `title` or `source_id` stem/slug matches so large
/// documents (75KB+) are never dropped by FTS5 BM25 length normalization `LIMIT 40`.
/// Exact matches are queried separately from prefix matches so newer prefix-only hits
/// cannot evict an older exact match.
fn structural_note_probe(db: &Connection, project: i64, query: &str) -> rusqlite::Result<Vec<i64>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(q_no_md) = is_single_non_stopword_token(trimmed) {
        let escaped = escape_like(&q_no_md);
        let title_prefix_pat = format!("{escaped}%");
        let with_md = format!("{q_no_md}.md");
        let slash_exact_md = format!("%/{escaped}.md");
        let slash_exact = format!("%/{escaped}");
        let slash_prefix = format!("%/{escaped}-%");
        let root_prefix = format!("{escaped}-%");

        let mut out = Vec::new();
        let mut seen = HashSet::new();

        // 1. Exact stem/filename/title matches (reserved window, never evicted by prefix hits).
        let mut exact_stmt = db.prepare_cached(
            "SELECT proposal, title, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE project = ?1
               AND (
                 lower(title) = ?2
                 OR (
                   provenance IS NOT NULL AND (
                     lower(json_extract(provenance, '$.record_id')) IN (?2, ?3)
                     OR lower(json_extract(provenance, '$.record_id')) LIKE ?4 ESCAPE '\\'
                     OR lower(json_extract(provenance, '$.record_id')) LIKE ?5 ESCAPE '\\'
                   )
                 )
               )
             ORDER BY proposal DESC
             LIMIT 20",
        )?;
        for row in exact_stmt.query_map(
            params![project, q_no_md, with_md, slash_exact_md, slash_exact],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )? {
            let (proposal, title, source_id) = row?;
            if (is_exact_source_id_match(trimmed, source_id.as_deref())
                || is_exact_title_match(trimmed, &title))
                && seen.insert(proposal)
            {
                out.push(proposal);
            }
        }

        // 2. Title/slug prefix matches (e.g. D-EUGA -> D-EUGA — Ubezpieczenie / d-euga-ubezpieczenie.md).
        let mut prefix_stmt = db.prepare_cached(
            "SELECT proposal, title, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE project = ?1
               AND (
                 lower(title) LIKE ?2 ESCAPE '\\'
                 OR (
                   provenance IS NOT NULL AND (
                     lower(json_extract(provenance, '$.record_id')) LIKE ?3 ESCAPE '\\'
                     OR lower(json_extract(provenance, '$.record_id')) LIKE ?4 ESCAPE '\\'
                   )
                 )
               )
             ORDER BY proposal DESC
             LIMIT 40",
        )?;
        for row in prefix_stmt.query_map(
            params![project, title_prefix_pat, slash_prefix, root_prefix],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )? {
            let (proposal, title, source_id) = row?;
            if (is_slug_prefix_match(trimmed, source_id.as_deref())
                || is_title_prefix_match(trimmed, &title))
                && seen.insert(proposal)
            {
                out.push(proposal);
            }
        }
        return Ok(out);
    }

    // Multi-word exact title fallback (case-insensitive) for long docs.
    let lower_q = trimmed.to_lowercase();
    let mut stmt = db.prepare_cached(
        "SELECT proposal FROM current_project_notes
         WHERE project = ?1 AND lower(trim(title)) = ?2
         ORDER BY proposal DESC LIMIT 10",
    )?;
    let rows = stmt
        .query_map(params![project, lower_q], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Fast pre-filter: true iff `query` could be a pure exact-ID / slug lookup (single token or `note:<id>` / `#<id>`).
pub(crate) fn is_potential_exact_id_query(query: &str) -> bool {
    let trimmed = query.trim();
    !trimmed.is_empty() && !trimmed.chars().any(char::is_whitespace)
}

/// Checks whether `query` is a pure exact-ID lookup with an authoritative exact match in `project`
/// (numeric note ID, slug probe, or exact `source_id` stem/filename or exact single-token title).
pub(crate) fn has_authoritative_exact_id_match(
    db: &Connection,
    project: i64,
    query: &str,
) -> rusqlite::Result<bool> {
    let term = query.trim();
    if !is_potential_exact_id_query(term) {
        return Ok(false);
    }
    let explicit_id = term
        .strip_prefix("note:")
        .or_else(|| term.strip_prefix('#'));
    let raw_id = explicit_id.unwrap_or(term);
    if let Ok(note_id) = raw_id.parse::<i64>() {
        return Ok(fetch_current_proposal_by_note(db, project, note_id)?.is_some());
    }
    if explicit_id.is_some() {
        return Ok(false);
    }
    if slug_probe(db, project, term)?.is_some() {
        return Ok(true);
    }
    let candidates = structural_note_probe(db, project, term)?;
    if candidates.is_empty() {
        return Ok(false);
    }
    let mut stmt = db.prepare_cached(
        "SELECT title, json_extract(provenance, '$.record_id')
         FROM current_project_notes WHERE project = ?1 AND proposal = ?2",
    )?;
    for proposal in candidates {
        if let Some((title, source_id)) = stmt
            .query_row(params![project, proposal], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()?
        {
            if is_exact_source_id_match(term, source_id.as_deref())
                || is_exact_title_match(term, &title)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn slice_body_span(body: &str, byte_start: usize, byte_end: usize) -> Option<&str> {
    if byte_start >= byte_end || byte_end > body.len() {
        return None;
    }
    if body.is_char_boundary(byte_start) && body.is_char_boundary(byte_end) {
        return body.get(byte_start..byte_end);
    }
    let mut start = byte_start;
    while start > 0 && !body.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = byte_end;
    while end < body.len() && !body.is_char_boundary(end) {
        end += 1;
    }
    (start < end).then(|| &body[start..end])
}

/// Token-boundary title phrase match (`#3621` item 2):
/// Returns `true` iff `query` and `title` have exact full-title token equality, OR `title` contains
/// a contiguous run of tokens from `query` that includes `>= 2` non-stopword tokens
/// (prevents `"art"` matching `"Bartholomew"` or single-word accidental matches).
pub(crate) fn is_title_phrase_match(query: &str, title: &str) -> bool {
    let q_toks = normalized_word_tokens(query);
    let t_toks = normalized_word_tokens(title);
    if q_toks.is_empty() || t_toks.is_empty() {
        return false;
    }
    if q_toks == t_toks {
        return true;
    }
    // Find longest contiguous token run shared between `q_toks` and `t_toks` with >= 2 non-stopword tokens.
    for qi in 0..q_toks.len() {
        for ti in 0..t_toks.len() {
            if q_toks[qi] != t_toks[ti] {
                continue;
            }
            let mut len = 0usize;
            let mut content_words = 0usize;
            while qi + len < q_toks.len()
                && ti + len < t_toks.len()
                && q_toks[qi + len] == t_toks[ti + len]
            {
                if !is_stopword(&q_toks[qi + len]) {
                    content_words += 1;
                }
                len += 1;
                if content_words >= 2 {
                    return true;
                }
            }
        }
    }
    false
}

/// Checks whether an OR-fallback top hit is corroborated (`#3621` item 3):
/// True iff at most 1 non-name query term is missing and at least 1 term is matched on this hit.
fn relaxed_top_corroborated(raw_query: &str, title: &str, body: &str) -> bool {
    let terms = parse_query_terms(raw_query);
    if terms.len() < 2 {
        return false;
    }
    let hay_tokens: HashSet<String> = normalized_word_tokens(title)
        .into_iter()
        .chain(normalized_word_tokens(body))
        .collect();
    let hay_folded = format!("{} {}", fold_text(title), fold_text(body));

    // Track whether a term appears capitalized mid-query (proper name) or looks like an identifier.
    let raw_words: Vec<&str> = raw_query.split_whitespace().collect();
    let is_name_or_ident = |term: &str| -> bool {
        if classify_identifier_token(term).is_some() {
            return true;
        }
        // Any uppercase char after the first word (or all-caps acronym >= 2 chars).
        if term.chars().count() >= 2
            && term.chars().any(char::is_alphabetic)
            && term
                .chars()
                .all(|c| !c.is_alphabetic() || c.is_uppercase())
        {
            return true;
        }
        raw_words.iter().skip(1).any(|w| {
            let clean = w.trim_matches(|c: char| !c.is_alphanumeric());
            clean.eq_ignore_ascii_case(term)
                && clean.chars().next().is_some_and(char::is_uppercase)
        })
    };

    let mut matched = 0usize;
    let mut missing_count = 0usize;
    for t in &terms {
        let folded = fold_text(&t.text);
        let stem_hit = (!t.quoted)
            .then(|| polish_stem(&t.text))
            .flatten()
            .is_some_and(|stem| hay_tokens.iter().any(|ht| ht.starts_with(&stem)));
        let found = hay_tokens.contains(&folded) || hay_folded.contains(&folded) || stem_hit;
        if found {
            matched += 1;
        } else {
            if is_name_or_ident(&t.text) {
                return false;
            }
            missing_count += 1;
            if missing_count > 1 {
                return false;
            }
        }
    }
    matched >= 1 && missing_count <= 1
}

/// Builds a ~400-character query-centered snippet from `body`, handling Unicode and Polish
/// diacritics safely.
pub(crate) fn query_snippet(body: &str, terms: &[String]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let char_offsets: Vec<usize> = body.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_offsets.len();
    let fallback = || -> String {
        let end_byte = if total_chars > SNIPPET_WINDOW_CHARS {
            char_offsets[SNIPPET_WINDOW_CHARS]
        } else {
            body.len()
        };
        body[..end_byte].trim().to_owned()
    };

    if terms.is_empty() {
        return fallback();
    }

    let folded_body: Vec<char> = body.chars().map(fold_diacritic).collect();
    let folded_terms: Vec<Vec<char>> = terms
        .iter()
        .map(|t| fold_text(t).chars().collect::<Vec<_>>())
        .filter(|t| !t.is_empty())
        .collect();
    if folded_terms.is_empty() {
        return fallback();
    }

    let mut all_positions: Vec<(usize, usize)> = Vec::new();
    for (ti, needle) in folded_terms.iter().enumerate() {
        let nlen = needle.len();
        if nlen > folded_body.len() {
            continue;
        }
        let mut found = 0usize;
        let mut i = 0usize;
        while i + nlen <= folded_body.len() {
            if folded_body[i..i + nlen] == needle[..] {
                all_positions.push((i, ti));
                found += 1;
                if found >= 24 {
                    break;
                }
                i += nlen;
            } else {
                i += 1;
            }
        }
    }

    if all_positions.is_empty() {
        return fallback();
    }

    all_positions.sort_unstable_by_key(|&(pos, _)| pos);
    let mut best_center = all_positions[0].0;
    let mut best_distinct = 0usize;
    let half = SNIPPET_WINDOW_CHARS / 2;
    for &(anchor, _) in &all_positions {
        let win_start = anchor.saturating_sub(half);
        let win_end = (win_start + SNIPPET_WINDOW_CHARS).min(total_chars);
        let mut seen_terms = 0u64;
        for &(pos, ti) in &all_positions {
            if pos >= win_start && pos < win_end && ti < 64 {
                seen_terms |= 1u64 << ti;
            }
        }
        let distinct = seen_terms.count_ones() as usize;
        if distinct > best_distinct {
            best_distinct = distinct;
            best_center = anchor;
        }
    }

    let mut start_ch = best_center.saturating_sub(half);
    let mut end_ch = (start_ch + SNIPPET_WINDOW_CHARS).min(total_chars);
    if end_ch == total_chars {
        start_ch = total_chars.saturating_sub(SNIPPET_WINDOW_CHARS);
    }

    let body_chars: Vec<char> = body.chars().collect();
    if start_ch > 0 {
        let limit = (start_ch + 24).min(best_center);
        if let Some(rel) = body_chars[start_ch..limit]
            .iter()
            .position(|c| c.is_whitespace())
        {
            start_ch += rel + 1;
        }
    }
    if end_ch < total_chars {
        let floor = end_ch.saturating_sub(24).max(best_center + 1);
        if let Some(rel) = body_chars[floor..end_ch]
            .iter()
            .rposition(|c| c.is_whitespace())
        {
            end_ch = floor + rel;
        }
    }

    let start_byte = char_offsets.get(start_ch).copied().unwrap_or(0);
    let end_byte = char_offsets.get(end_ch).copied().unwrap_or(body.len());
    let slice = body[start_byte..end_byte]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if slice.is_empty() {
        return fallback();
    }
    let mut out = String::with_capacity(slice.len() + 6);
    if start_ch > 0 {
        out.push('…');
    }
    out.push_str(&slice);
    if end_ch < total_chars {
        out.push('…');
    }
    out
}

/// Finds the byte span of the best lexical match inside `body` (used by `note_context_pack` when
/// no vector chunk span is available for a note).
pub(crate) fn best_lexical_span(body: &str, query: &str) -> (usize, usize) {
    if body.is_empty() {
        return (0, 0);
    }
    let terms = snippet_terms_for(query);
    if terms.is_empty() {
        let end = body
            .char_indices()
            .nth(chunker::TARGET_CHARS)
            .map_or(body.len(), |(i, _)| i);
        return (0, end);
    }
    let folded_body = fold_text(body);
    let mut best_byte = None;
    for t in &terms {
        let needle = fold_text(t);
        if !needle.is_empty()
            && let Some(pos) = folded_body.find(&needle)
        {
            // Map folded char index back to original byte offset safely.
            let char_idx = folded_body[..pos].chars().count();
            let orig_start = body
                .char_indices()
                .nth(char_idx)
                .map_or(0, |(i, _)| i);
            let orig_end = body
                .char_indices()
                .nth(char_idx + needle.chars().count())
                .map_or(body.len(), |(i, _)| i);
            best_byte = Some((orig_start, orig_end));
            break;
        }
    }
    best_byte.unwrap_or_else(|| {
        let end = body
            .char_indices()
            .nth(chunker::TARGET_CHARS)
            .map_or(body.len(), |(i, _)| i);
        (0, end)
    })
}

fn snippet_terms_for(term: &str) -> Vec<String> {
    let parsed = parse_query_terms(term);
    let mut snippet_terms = Vec::new();
    let mut seen = HashSet::new();
    for t in &parsed {
        if seen.insert(t.text.to_lowercase()) {
            snippet_terms.push(t.text.clone());
        }
        if !t.quoted {
            if let Some(stem) = polish_stem(&t.text)
                && seen.insert(stem.clone())
            {
                snippet_terms.push(stem);
            }
            for sub in compound_subparts(&t.text) {
                if seen.insert(sub.to_lowercase()) {
                    snippet_terms.push(sub);
                }
            }
        }
    }
    snippet_terms
}

fn chunk_snippet(heading: &str, chunk_text: &str, terms: &[String]) -> String {
    let base = if !terms.is_empty() && chunk_text.chars().count() > SNIPPET_WINDOW_CHARS {
        query_snippet(chunk_text, terms)
    } else {
        chunker::truncate_clean(chunk_text, SNIPPET_WINDOW_CHARS)
    };
    if heading.trim().is_empty() || base.contains(heading.trim()) {
        base
    } else {
        chunker::truncate_clean(&format!("[{}] {}", heading.trim(), base), SNIPPET_WINDOW_CHARS)
    }
}

struct NoteRecord {
    proposal: i64,
    note: i64,
    revision: i64,
    title: String,
    body: String,
    source: String,
    approved_ms: i64,
    source_system: Option<String>,
    source_id: Option<String>,
    source_revision: Option<String>,
    source_project: Option<String>,
}

fn fetch_note_record(
    db: &Connection,
    project: i64,
    proposal: i64,
) -> rusqlite::Result<Option<NoteRecord>> {
    let mut stmt = db.prepare_cached(
        "SELECT proposal,note,revision,title,body,source,approved_ms,
         json_extract(provenance,'$.system'),json_extract(provenance,'$.record_id'),
         json_extract(provenance,'$.revision'),json_extract(provenance,'$.source_project')
         FROM current_project_notes WHERE project=?1 AND proposal=?2",
    )?;
    stmt.query_row(params![project, proposal], |r| {
        Ok(NoteRecord {
            proposal: r.get(0)?,
            note: r.get(1)?,
            revision: r.get(2)?,
            title: r.get(3)?,
            body: r.get(4)?,
            source: r.get(5)?,
            approved_ms: r.get(6)?,
            source_system: r.get(7)?,
            source_id: r.get(8)?,
            source_revision: r.get(9)?,
            source_project: r.get(10)?,
        })
    })
    .optional()
}

struct NoteMeta {
    proposal: i64,
    note: i64,
    revision: i64,
    title: String,
    source: String,
    approved_ms: i64,
    source_system: Option<String>,
    source_id: Option<String>,
    source_revision: Option<String>,
    source_project: Option<String>,
}

fn fetch_note_meta(
    db: &Connection,
    project: i64,
    proposal: i64,
) -> rusqlite::Result<Option<NoteMeta>> {
    let mut stmt = db.prepare_cached(
        "SELECT proposal,note,revision,title,source,approved_ms,
         json_extract(provenance,'$.system'),json_extract(provenance,'$.record_id'),
         json_extract(provenance,'$.revision'),json_extract(provenance,'$.source_project')
         FROM current_project_notes WHERE project=?1 AND proposal=?2",
    )?;
    stmt.query_row(params![project, proposal], |r| {
        Ok(NoteMeta {
            proposal: r.get(0)?,
            note: r.get(1)?,
            revision: r.get(2)?,
            title: r.get(3)?,
            source: r.get(4)?,
            approved_ms: r.get(5)?,
            source_system: r.get(6)?,
            source_id: r.get(7)?,
            source_revision: r.get(8)?,
            source_project: r.get(9)?,
        })
    })
    .optional()
}

fn fetch_note_body(
    db: &Connection,
    project: i64,
    proposal: i64,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT body FROM current_project_notes WHERE project=?1 AND proposal=?2",
    )?;
    stmt.query_row(params![project, proposal], |r| r.get(0))
        .optional()
}

fn fetch_current_proposal_by_note(
    db: &Connection,
    project: i64,
    note: i64,
) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT proposal FROM current_project_notes WHERE project=?1 AND note=?2",
        params![project, note],
        |r| r.get(0),
    )
    .optional()
}

fn vector_coverage_from(
    db: &Connection,
    project: i64,
    model: &str,
    cache: Option<&VectorCache>,
    loaded_matrix: Option<&ProjectMatrix>,
) -> rusqlite::Result<VectorCoverage> {
    if let Some(m) = loaded_matrix {
        return Ok(VectorCoverage {
            indexed: m.indexed_notes,
            total: m.total_notes,
        });
    }
    if let Some(cache) = cache
        && let Some((indexed, total)) = cache.cached_coverage(project, model)
    {
        return Ok(VectorCoverage { indexed, total });
    }
    let total: i64 = db.query_row(
        "SELECT count(*) FROM current_project_notes WHERE project = ?1",
        [project],
        |r| r.get(0),
    )?;
    let has_chunk_table: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_chunk_vectors')",
        [],
        |r| r.get(0),
    )?;
    let indexed: i64 = if has_chunk_table {
        db.query_row(
            "SELECT count(DISTINCT r.note)
             FROM current_project_notes r
             JOIN note_chunk_vectors c ON c.proposal = r.proposal
             WHERE r.project = ?1 AND c.model = ?2",
            params![project, model],
            |r| r.get(0),
        )?
    } else {
        0
    };
    Ok(VectorCoverage {
        indexed: indexed.max(0) as usize,
        total: total.max(0) as usize,
    })
}

fn fetch_project_name(db: &Connection, project: i64) -> Option<String> {
    db.query_row(
        "SELECT name FROM projects WHERE id = ?1",
        [project],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Phase 2 hybrid search: structural exact-lookup + identifier probe + FTS5 BM25 +
/// in-memory `Vec<f32>` chunk cosine RRF + vector-only boost gate + hub-dampened 1-hop
/// `[[wikilink]]` graph expansion + structured YAML frontmatter filtering +
/// evidence/create_safety/confidence/degraded metadata.
pub(crate) fn search_with_vector(
    db: &Connection,
    project: i64,
    term: &str,
    options: SearchOptions,
    query_vec: &QueryVector,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<SearchResponse> {
    let options = options.normalized();
    let has_filters = !options.filters.is_empty();
    let project_name = fetch_project_name(db, project);
    let term = term.trim();
    let snippet_terms = snippet_terms_for(term);
    let mut degraded: Vec<String> = Vec::new();
    let mut active_model: Option<String> = None;

    // Resolve matrix & vector coverage (O(1) when cached).
    let mut vector_scan_ms: Option<i64> = None;
    let (matrix_arc, owned_matrix): (Option<std::sync::Arc<ProjectMatrix>>, Option<ProjectMatrix>) =
        match query_vec {
            QueryVector::Vector { model, .. } => {
                active_model = Some(model.clone());
                let t0 = std::time::Instant::now();
                let loaded = if let Some(cache) = cache {
                    (Some(cache.get_or_load(db, project, model)?), None)
                } else {
                    (None, Some(ProjectMatrix::load(db, project, model)?))
                };
                vector_scan_ms = Some(t0.elapsed().as_millis().min(i64::MAX as u128) as i64);
                loaded
            }
            QueryVector::Degraded { model, code } => {
                active_model = Some(model.clone());
                degraded.push((*code).to_owned());
                (None, None)
            }
            QueryVector::Disabled => (None, None),
        };
    let matrix_ref: Option<&ProjectMatrix> = matrix_arc.as_deref().or(owned_matrix.as_ref());
    let coverage_model = active_model
        .clone()
        .unwrap_or_else(configured_model_name);
    let vector_coverage = vector_coverage_from(db, project, &coverage_model, cache, matrix_ref)?;
    if matches!(query_vec, QueryVector::Vector { .. })
        && vector_coverage.total > 0
        && vector_coverage.indexed < vector_coverage.total
    {
        degraded.push("vectors_backfilling".to_owned());
    }

    let graph = ProjectGraph::load(db, project)?;

    // 1. Explicit ID lookup (`note:<id>`, `#<id>`, or pure numeric `<id>`).
    let explicit_id = term
        .strip_prefix("note:")
        .or_else(|| term.strip_prefix('#'));
    let raw_id = explicit_id.unwrap_or(term);
    if let Ok(note_id) = raw_id.parse::<i64>() {
        if let Some(proposal) = fetch_current_proposal_by_note(db, project, note_id)? {
            if let Some(rec) = fetch_note_record(db, project, proposal)? {
                if !options.filters.matches_body(&rec.body) {
                    return Ok(SearchResponse {
                        hits: vec![],
                        meta: SearchMeta {
                            confidence: Confidence::Weak,
                            degraded,
                            vector_coverage,
                        },
                        projects: None,
                        vector_scan_ms,
                    });
                }
                let hit = Hit {
                    project,
                    project_id: project,
                    project_name: project_name.clone(),
                    note: rec.note,
                    revision: rec.revision,
                    title: rec.title,
                    snippet: query_snippet(&rec.body, &[]),
                    source: rec.source,
                    source_system: rec.source_system,
                    source_project: rec.source_project,
                    source_id: rec.source_id,
                    source_revision: rec.source_revision,
                    approved_ms: rec.approved_ms,
                    ranking: Ranking {
                        exact_id: true,
                        lexical_rank: None,
                        semantic_rank: None,
                        reciprocal_rank_score: 1.0,
                        cosine: None,
                        evidence: Evidence::ExactLookup,
                        create_safety: CreateSafety::Exists,
                    },
                    links: graph.top_links(rec.note, 4),
                    via_link: None,
                    vector_profile: active_model,
                    proposal: rec.proposal,
                    best_chunk_span: None,
                };
                return Ok(SearchResponse {
                    hits: vec![hit],
                    meta: SearchMeta {
                        confidence: Confidence::Strong,
                        degraded,
                        vector_coverage,
                    },
                    projects: None,
                    vector_scan_ms,
                });
            }
        }
        if explicit_id.is_some() {
            return Ok(SearchResponse {
                hits: vec![],
                meta: SearchMeta {
                    confidence: Confidence::Weak,
                    degraded,
                    vector_coverage,
                },
                projects: None,
                vector_scan_ms,
            });
        }
    }
    if explicit_id.is_some() {
        return Ok(SearchResponse {
            hits: vec![],
            meta: SearchMeta {
                confidence: Confidence::Weak,
                degraded,
                vector_coverage,
            },
            projects: None,
            vector_scan_ms,
        });
    }

    // 2. Empty query: browse recent notes.
    if term.is_empty() {
        let mut hits = Vec::new();
        if has_filters {
            let mut stmt = db.prepare(
                "SELECT proposal FROM current_project_notes WHERE project = ?1 ORDER BY proposal DESC",
            )?;
            let proposals: Vec<i64> = stmt
                .query_map([project], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for proposal in proposals {
                if hits.len() >= options.limit {
                    break;
                }
                if let Some(rec) = fetch_note_record(db, project, proposal)? {
                    if !options.filters.matches_body(&rec.body) {
                        continue;
                    }
                    let idx = hits.len();
                    hits.push(Hit {
                        project,
                        project_id: project,
                        project_name: project_name.clone(),
                        note: rec.note,
                        revision: rec.revision,
                        title: rec.title,
                        snippet: query_snippet(&rec.body, &[]),
                        source: rec.source,
                        source_system: rec.source_system,
                        source_project: rec.source_project,
                        source_id: rec.source_id,
                        source_revision: rec.source_revision,
                        approved_ms: rec.approved_ms,
                        ranking: Ranking {
                            exact_id: false,
                            lexical_rank: Some(idx + 1),
                            semantic_rank: None,
                            reciprocal_rank_score: BM25_WEIGHT / (RRF_K + idx as f64),
                            cosine: None,
                            evidence: Evidence::WeakSemantic,
                            create_safety: CreateSafety::Unknown,
                        },
                        links: graph.top_links(rec.note, 4),
                        via_link: None,
                        vector_profile: active_model.clone(),
                        proposal: rec.proposal,
                        best_chunk_span: None,
                    });
                }
            }
        } else {
            let lex = lexical_detailed(db, project, "", false)?;
            for (idx, item) in lex.hits.into_iter().take(options.limit).enumerate() {
                if let Some(rec) = fetch_note_record(db, project, item.proposal)? {
                    hits.push(Hit {
                        project,
                        project_id: project,
                        project_name: project_name.clone(),
                        note: rec.note,
                        revision: rec.revision,
                        title: rec.title,
                        snippet: query_snippet(&rec.body, &[]),
                        source: rec.source,
                        source_system: rec.source_system,
                        source_project: rec.source_project,
                        source_id: rec.source_id,
                        source_revision: rec.source_revision,
                        approved_ms: rec.approved_ms,
                        ranking: Ranking {
                            exact_id: false,
                            lexical_rank: Some(idx + 1),
                            semantic_rank: None,
                            reciprocal_rank_score: BM25_WEIGHT / (RRF_K + idx as f64),
                            cosine: None,
                            evidence: Evidence::WeakSemantic,
                            create_safety: CreateSafety::Unknown,
                        },
                        links: graph.top_links(rec.note, 4),
                        via_link: None,
                        vector_profile: active_model.clone(),
                        proposal: rec.proposal,
                        best_chunk_span: None,
                    });
                }
            }
        }
        return Ok(SearchResponse {
            hits,
            meta: SearchMeta {
                confidence: Confidence::Weak,
                degraded,
                vector_coverage,
            },
            projects: None,
            vector_scan_ms,
        });
    }

    // 3. Structural probes (#3621 item 2): slug probe + structured identifier probe + direct stem/title probe.
    let slug_match = slug_probe(db, project, term)?;
    let structural_matches = structural_note_probe(db, project, term)?;
    let parsed_ident = parse_identifier(term);
    let ident_matches: Vec<i64> = if let Some(ref ident) = parsed_ident {
        identifier_probe(db, project, ident)?
    } else {
        Vec::new()
    };
    let ident_match_set: HashSet<i64> = ident_matches.iter().copied().collect();
    let pure_ident_match = parsed_ident
        .as_ref()
        .is_some_and(|id| id.is_whole_query && !ident_matches.is_empty());

    // 4. Lexical FTS5 BM25 arm (strict AND first, then compound sub-AND, then OR-fallback).
    let lex = lexical_detailed(db, project, term, has_filters)?;

    // 5. Vector cosine scan across full in-memory project matrix (no LIMIT 128).
    let mut vec_best: HashMap<i64, (f32, usize, usize)> = HashMap::new(); // proposal -> (cosine, best_chunk_idx, vec_rank)
    if let (QueryVector::Vector { values, .. }, Some(matrix)) = (query_vec, matrix_ref) {
        let t0 = std::time::Instant::now();
        let scanned = matrix.cosine_scan(values);
        let scan_ms = t0.elapsed().as_millis().min(i64::MAX as u128) as i64;
        vector_scan_ms = Some(vector_scan_ms.unwrap_or(0).saturating_add(scan_ms));
        for (v_rank, hit) in scanned.into_iter().take(200).enumerate() {
            vec_best.insert(hit.proposal, (hit.cosine, hit.best_chunk_idx, v_rank));
        }
    }

    // 6. Combine candidate pool and fetch records for title-equality / phrase checking (0 extra round-trips beyond hit fetch).
    #[derive(Default)]
    struct Cand {
        lexical_rank: Option<usize>, // 0-based
        strict_and: bool,
        quorum_and: bool,
        semantic_rank: Option<usize>, // 0-based
        cosine: Option<f32>,
        best_chunk_idx: Option<usize>,
        exact_id: bool,
        exact_lookup: bool,
        ident_verified: bool,
        exact_title: bool,
        title_or_slug_prefix: bool,
        title_phrase: bool,
        canonical_hub: bool,
        in_degree: usize,
        rrf: f64,
    }

    let mut cands: BTreeMap<i64, Cand> = BTreeMap::new();

    if let Some(p) = slug_match {
        let c = cands.entry(p).or_default();
        c.exact_id = true;
        c.exact_lookup = true;
    }
    for &p in &structural_matches {
        cands.entry(p).or_default();
    }
    for &p in &ident_matches {
        let c = cands.entry(p).or_default();
        c.ident_verified = true;
        if pure_ident_match {
            c.exact_lookup = true;
        }
    }
    for (idx, lhit) in lex.hits.iter().enumerate() {
        let c = cands.entry(lhit.proposal).or_default();
        c.lexical_rank = Some(idx);
        c.strict_and = c.strict_and || lhit.strict_and;
        c.quorum_and = c.quorum_and || lhit.quorum_and;
    }
    for (&proposal, &(cos, chunk_idx, v_rank)) in &vec_best {
        let c = cands.entry(proposal).or_default();
        c.semantic_rank = Some(v_rank);
        c.cosine = Some(cos);
        c.best_chunk_idx = Some(chunk_idx);
    }

    // Fetch lightweight NoteMeta (without full body blobs) for candidate ranking;
    // when structured metadata filters are active, pre-filter candidates against parsed YAML
    // frontmatter and cache matched bodies so `build_hit` avoids redundant reads.
    let mut records: HashMap<i64, NoteMeta> = HashMap::with_capacity(cands.len());
    let mut cached_bodies: HashMap<i64, String> = HashMap::new();
    for &proposal in cands.keys() {
        if let Some(rec) = fetch_note_meta(db, project, proposal)? {
            if has_filters {
                let body = fetch_note_body(db, project, proposal)?.unwrap_or_default();
                if !options.filters.matches_body(&body) {
                    continue;
                }
                cached_bodies.insert(proposal, body);
            }
            records.insert(proposal, rec);
        }
    }
    cands.retain(|p, _| records.contains_key(p));

    // Exact source_id/stem, exact normalized title, prefix match, and hub/degree metadata.
    let mut any_exact_title_or_phrase = false;
    let mut any_structural_prefix = false;
    let is_single_token_query = is_single_non_stopword_token(term).is_some();
    for (&proposal, cand) in cands.iter_mut() {
        if let Some(rec) = records.get(&proposal) {
            cand.canonical_hub = is_canonical_hub(rec.source_id.as_deref());
            cand.in_degree = graph.in_degree(rec.note);

            if is_exact_source_id_match(term, rec.source_id.as_deref()) {
                cand.exact_id = true;
                cand.exact_lookup = true;
            }
            if is_exact_title_match(term, &rec.title) {
                cand.exact_title = true;
                cand.title_phrase = true;
                any_exact_title_or_phrase = true;
                if parsed_ident.as_ref().is_some_and(|id| id.is_whole_query)
                    || is_single_token_query
                {
                    cand.exact_id = true;
                    cand.exact_lookup = true;
                }
            } else if is_title_phrase_match(term, &rec.title) {
                cand.title_phrase = true;
                any_exact_title_or_phrase = true;
            }
            if is_title_prefix_match(term, &rec.title)
                || is_slug_prefix_match(term, rec.source_id.as_deref())
            {
                cand.title_or_slug_prefix = true;
                cand.title_phrase = true;
                any_structural_prefix = true;
            }
        }
    }

    // Track `strict_lexical_voted` (#3621 item 4):
    // True iff strict AND FTS5, quorum-AND FTS5, exact-lookup, verified identifier, structural prefix,
    // or exact-title/title-phrase arm returned hits (post-filter when metadata filters are active).
    let surviving_strict_and = cands.values().any(|c| c.strict_and);
    let surviving_quorum_and = cands.values().any(|c| c.quorum_and);
    let strict_lexical_voted = surviving_strict_and
        || surviving_quorum_and
        || slug_match.is_some_and(|p| cands.contains_key(&p))
        || structural_matches.iter().any(|p| cands.contains_key(p))
        || ident_match_set.iter().any(|p| cands.contains_key(p))
        || any_exact_title_or_phrase
        || any_structural_prefix;

    // Compute RRF scores.
    for cand in cands.values_mut() {
        let mut rrf = 0.0;
        if let Some(v_rank) = cand.semantic_rank {
            rrf += VEC_WEIGHT / (RRF_K + v_rank as f64);
        }
        if let Some(b_rank) = cand.lexical_rank {
            rrf += BM25_WEIGHT / (RRF_K + b_rank as f64);
        }
        // Only apply lexical/title-phrase/identifier/hub boosts when `strict_lexical_voted` is true.
        // When false (paraphrase / cross-lingual vector-only queries), preserve pure bge-m3 order!
        if strict_lexical_voted {
            if cand.title_phrase {
                rrf += 0.35 / RRF_K;
            }
            if cand.title_or_slug_prefix {
                rrf += 0.55 / RRF_K;
            }
            if cand.ident_verified {
                rrf += 0.75 / RRF_K;
            }
            // Single-token entity/ID queries and broad/OR-fallback queries with no strict-AND
            // lexical match get full canonical-hub and link-authority promotion to surface
            // authoritative project/case pages above noisy task or mention hits.
            // For multi-word queries with strict-AND lexical matches, cap the combined hub boost
            // at 0.015 / RRF_K, below the first RRF rank step of (1/61) / RRF_K, so hub
            // promotion cannot displace the top exact match.
            let full_hub_boost = is_single_token_query
                || (lex.strict_and_count == 0 && lex.quorum_and_count == 0);
            let hub_scale = if full_hub_boost { 1.0 } else { 0.015 };
            let canonical_hub_weight = if cand.canonical_hub { 0.25 } else { 0.0 };
            rrf += (canonical_hub_weight * hub_scale) / RRF_K;
            if cand.in_degree > 0 {
                let in_degree_factor = (cand.in_degree as f64).ln_1p() / 4.0;
                if full_hub_boost {
                    rrf += in_degree_factor * ((0.30 * hub_scale) / RRF_K);
                } else {
                    let in_degree_weight = in_degree_factor * 0.30;
                    rrf += (in_degree_weight.min(1.0 - canonical_hub_weight) * hub_scale) / RRF_K;
                }
            }
        }
        if cand.exact_lookup {
            rrf = rrf.max(1.0);
        } else if cand.exact_title {
            rrf = rrf.max(0.5);
        }
        cand.rrf = rrf;
    }

    let mut ordered: Vec<(i64, Cand)> = cands.into_iter().collect();
    ordered.sort_by(|(pa, a), (pb, b)| {
        // Structural promotion tiers:
        // exact_id > exact_lookup > exact_title > title_or_slug_prefix > ident_verified > RRF > lexical_rank ASC > raw cosine > approved_ms DESC > proposal ASC.
        b.exact_id
            .cmp(&a.exact_id)
            .then_with(|| b.exact_lookup.cmp(&a.exact_lookup))
            .then_with(|| b.exact_title.cmp(&a.exact_title))
            .then_with(|| b.title_or_slug_prefix.cmp(&a.title_or_slug_prefix))
            .then_with(|| {
                if strict_lexical_voted {
                    b.ident_verified.cmp(&a.ident_verified)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.rrf.total_cmp(&a.rrf))
            .then_with(|| {
                a.lexical_rank
                    .unwrap_or(usize::MAX)
                    .cmp(&b.lexical_rank.unwrap_or(usize::MAX))
            })
            .then_with(|| {
                b.cosine
                    .unwrap_or(-1.0)
                    .total_cmp(&a.cosine.unwrap_or(-1.0))
            })
            .then_with(|| {
                let ma = records.get(pa).map_or(0, |r| r.approved_ms);
                let mb = records.get(pb).map_or(0, |r| r.approved_ms);
                mb.cmp(&ma)
            })
            .then_with(|| pa.cmp(pb))
    });

    // Helper to build a Hit from a NoteMeta + Cand, fetching body lazily only for returned hits.
    let build_hit = |rec: &NoteMeta, cand: &Cand, via_link: Option<i64>, bodies: &HashMap<i64, String>| -> rusqlite::Result<Hit> {
        let owned_body;
        let body: &str = if let Some(cached) = bodies.get(&rec.proposal) {
            cached.as_str()
        } else {
            owned_body = fetch_note_body(db, project, rec.proposal)?.unwrap_or_default();
            owned_body.as_str()
        };
        let evidence = if cand.exact_lookup {
            Evidence::ExactLookup
        } else if cand.exact_title {
            Evidence::ExactTitleMatch
        } else if cand
            .cosine
            .is_some_and(|c| c >= HIGH_VECTOR_COSINE_THRESHOLD)
        {
            Evidence::HighVectorMatch
        } else if cand.strict_and || cand.ident_verified || cand.title_or_slug_prefix {
            Evidence::KeywordExact
        } else {
            Evidence::WeakSemantic
        };
        let create_safety = CreateSafety::for_evidence(evidence);

        let (snippet, best_chunk_span) =
            if let (Some(cidx), Some(matrix)) = (cand.best_chunk_idx, matrix_ref) {
                if let Some(chunk) = matrix.chunks.get(cidx)
                    && let Some(chunk_slice) =
                        slice_body_span(body, chunk.byte_start, chunk.byte_end)
                {
                    (
                        chunk_snippet(&chunk.heading, chunk_slice, &snippet_terms),
                        Some((chunk.byte_start, chunk.byte_end)),
                    )
                } else {
                    (query_snippet(body, &snippet_terms), None)
                }
            } else {
                (query_snippet(body, &snippet_terms), None)
            };

        Ok(Hit {
            project,
            project_id: project,
            project_name: project_name.clone(),
            note: rec.note,
            revision: rec.revision,
            title: rec.title.clone(),
            snippet,
            source: rec.source.clone(),
            source_system: rec.source_system.clone(),
            source_project: rec.source_project.clone(),
            source_id: rec.source_id.clone(),
            source_revision: rec.source_revision.clone(),
            approved_ms: rec.approved_ms,
            ranking: Ranking {
                exact_id: cand.exact_id,
                lexical_rank: cand.lexical_rank.map(|r| r + 1),
                semantic_rank: cand.semantic_rank.map(|r| r + 1),
                reciprocal_rank_score: cand.rrf,
                cosine: cand.cosine,
                evidence,
                create_safety,
            },
            links: graph.top_links(rec.note, 4),
            via_link,
            vector_profile: active_model.clone(),
            proposal: rec.proposal,
            best_chunk_span,
        })
    };

    // Reserve at most 1 slot for 1-hop [[wikilink]] expansion when `expand_links && limit >= 4`
    // AND `strict_lexical_voted` is true (when `!strict_lexical_voted`, never evict primary bge-m3 hits!).
    let reserve_graph =
        usize::from(options.expand_links && options.limit >= 4 && strict_lexical_voted);
    let primary_cap = options.limit.saturating_sub(reserve_graph);

    let mut out: Vec<Hit> = Vec::with_capacity(options.limit);
    let mut seen_notes: HashSet<i64> = HashSet::new();
    let mut overflow: Vec<(i64, Cand)> = Vec::new();
    let mut lex_proposal_set: HashSet<i64> = lex.hits.iter().map(|h| h.proposal).collect();
    if let Some(p) = slug_match {
        lex_proposal_set.insert(p);
    }

    // Track metadata of top primary hit for zero-LLM CRAG confidence grading.
    let mut top_primary_strict_and = false;
    let mut top_primary_quorum_and = false;
    let mut top_primary_title_phrase = false;
    let mut top_primary_proposal: Option<i64> = None;

    for (proposal, cand) in ordered {
        let Some(rec) = records.get(&proposal) else {
            continue;
        };
        if seen_notes.contains(&rec.note) {
            continue;
        }
        if out.len() < primary_cap {
            let hit = build_hit(rec, &cand, None, &cached_bodies)?;
            if out.is_empty() {
                top_primary_strict_and = cand.strict_and;
                top_primary_quorum_and = cand.quorum_and;
                top_primary_title_phrase = cand.title_phrase;
                top_primary_proposal = Some(proposal);
            }
            seen_notes.insert(hit.note);
            out.push(hit);
        } else {
            overflow.push((proposal, cand));
        }
    }

    // 7. 1-hop bidirectional [[wikilink]] graph expansion with hub dampening (#3621 item 4).
    // When `!strict_lexical_voted`, only expand if spare slots exist (< limit) so bge-m3 order is untouched.
    if options.expand_links
        && options.limit >= 4
        && out.len() < options.limit
        && !out.is_empty()
        && (strict_lexical_voted || out.len() < options.limit)
    {
        let mut support: HashMap<i64, Vec<i64>> = HashMap::new(); // neighbor_note -> [primary_source_notes]
        for h in out.iter().take(5) {
            for &nb in graph.neighbors_of(h.note) {
                if !seen_notes.contains(&nb) {
                    support.entry(nb).or_default().push(h.note);
                }
            }
        }

        let top_note = out[0].note;
        let mut exp_cands: Vec<(i64, Vec<i64>, f64, Option<i64>, Option<f32>, Option<usize>)> =
            Vec::new();

        for (nb_note, srcs) in support {
            let Some(nb_proposal) = fetch_current_proposal_by_note(db, project, nb_note)? else {
                continue;
            };
            if has_filters && !cached_bodies.contains_key(&nb_proposal) {
                let nb_body = fetch_note_body(db, project, nb_proposal)?.unwrap_or_default();
                if !options.filters.matches_body(&nb_body) {
                    continue;
                }
                cached_bodies.insert(nb_proposal, nb_body);
            }
            let (nb_cos, nb_chunk) = vec_best
                .get(&nb_proposal)
                .map_or((None, None), |&(c, ci, _)| (Some(c), Some(ci)));
            let in_bm25 = lex_proposal_set.contains(&nb_proposal);
            let linked_by_top = srcs.contains(&top_note);

            // Qualification gate (Spec 2B):
            // Either linked by >= 2 primary hits, OR linked by the #1 hit with cosine >= 0.40 or a BM25 match.
            let qualifies = srcs.len() >= 2
                || (linked_by_top
                    && (nb_cos.is_some_and(|c| c >= GRAPH_LINK_MIN_COSINE) || in_bm25));
            if !qualifies {
                continue;
            }

            // Hub dampening score (#3621 item 4).
            let deg = graph.degree(nb_note);
            let damp = hub_weight(deg);
            let raw_support =
                srcs.len() as f64 + nb_cos.unwrap_or(0.0).max(0.0) as f64 + if in_bm25 { 0.25 } else { 0.0 };
            let score = damp * raw_support;
            exp_cands.push((nb_note, srcs, score, Some(nb_proposal), nb_cos, nb_chunk));
        }

        exp_cands.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

        // At most 1 expanded graph slot.
        if let Some((nb_note, srcs, _score, Some(nb_proposal), nb_cos, nb_chunk)) =
            exp_cands.into_iter().next()
        {
            if let std::collections::hash_map::Entry::Vacant(e) = records.entry(nb_proposal)
                && let Some(rec) = fetch_note_meta(db, project, nb_proposal)?
            {
                e.insert(rec);
            }
            let last_rrf = out.last().map_or(0.01, |h| h.ranking.reciprocal_rank_score);
            let graph_cand = Cand {
                lexical_rank: None,
                strict_and: false,
                quorum_and: false,
                semantic_rank: vec_best.get(&nb_proposal).map(|&(_, _, r)| r),
                cosine: nb_cos,
                best_chunk_idx: nb_chunk,
                exact_id: false,
                exact_lookup: false,
                ident_verified: false,
                exact_title: false,
                title_or_slug_prefix: false,
                title_phrase: false,
                canonical_hub: false,
                in_degree: 0,
                rrf: last_rrf * 0.9,
            };
            if let Some(rec) = records.get(&nb_proposal) {
                let hit = build_hit(rec, &graph_cand, Some(srcs[0]), &cached_bodies)?;
                seen_notes.insert(nb_note);
                out.push(hit);
            }
        }
    }

    // Fill any remaining reserved slot from primary overflow.
    for (proposal, cand) in overflow {
        if out.len() >= options.limit {
            break;
        }
        let Some(rec) = records.get(&proposal) else {
            continue;
        };
        if seen_notes.contains(&rec.note) {
            continue;
        }
        let hit = build_hit(rec, &cand, None, &cached_bodies)?;
        seen_notes.insert(hit.note);
        out.push(hit);
    }

    // 8. Zero-LLM response-level CRAG confidence grade (#3621 item 3 + Phase 2 item 5).
    let confidence = grade_confidence(
        db,
        project,
        term,
        &out,
        top_primary_proposal.and_then(|p| records.get(&p)),
        top_primary_strict_and,
        top_primary_quorum_and,
        top_primary_title_phrase,
        lex.used_or_fallback,
    )?;

    Ok(SearchResponse {
        hits: out,
        meta: SearchMeta {
            confidence,
            degraded,
            vector_coverage,
        },
        projects: None,
        vector_scan_ms,
    })
}

pub(crate) struct PerProjectSearchTelemetry {
    pub(crate) project: i64,
    pub(crate) confidence: Confidence,
    pub(crate) hit_count: usize,
    pub(crate) degraded: Vec<String>,
    pub(crate) vector_scan_ms: Option<i64>,
}

fn evidence_rank(evidence: Evidence) -> u8 {
    match evidence {
        Evidence::ExactLookup => 5,
        Evidence::ExactTitleMatch => 4,
        Evidence::HighVectorMatch => 3,
        Evidence::KeywordExact => 2,
        Evidence::WeakSemantic => 1,
    }
}

fn confidence_rank(confidence: Confidence) -> u8 {
    match confidence {
        Confidence::Strong => 3,
        Confidence::Moderate => 2,
        Confidence::Weak => 1,
    }
}

/// Runs hybrid search across 1 or more explicitly authorized `(project_id, project_name)` targets,
/// stamping `project_id` and `project_name` on every hit and merging/ranking cross-project results
/// deterministically.
pub(crate) fn search_projects_with_vector(
    db: &Connection,
    targets: &[(i64, String)],
    term: &str,
    options: SearchOptions,
    query_vec: &QueryVector,
    cache: Option<&VectorCache>,
) -> rusqlite::Result<(SearchResponse, Vec<PerProjectSearchTelemetry>)> {
    let options = options.normalized();
    if targets.len() == 1 {
        let (project_id, ref project_name) = targets[0];
        let mut res = search_with_vector(db, project_id, term, options, query_vec, cache)?;
        for hit in &mut res.hits {
            hit.project_id = project_id;
            hit.project_name = Some(project_name.clone());
        }
        let tel = vec![PerProjectSearchTelemetry {
            project: project_id,
            confidence: res.meta.confidence,
            hit_count: res.hits.len(),
            degraded: res.meta.degraded.clone(),
            vector_scan_ms: res.vector_scan_ms,
        }];
        return Ok((res, tel));
    }

    let mut all_hits: Vec<Hit> = Vec::new();
    let mut degraded: Vec<String> = Vec::new();
    let mut seen_degraded: HashSet<String> = HashSet::new();
    let mut total_indexed: usize = 0;
    let mut total_notes: usize = 0;
    let mut total_scan_ms: Option<i64> = None;
    let mut project_confidences: HashMap<i64, Confidence> = HashMap::with_capacity(targets.len());
    let mut telemetry: Vec<PerProjectSearchTelemetry> = Vec::with_capacity(targets.len());

    for (project_id, project_name) in targets {
        let mut res = search_with_vector(db, *project_id, term, options.clone(), query_vec, cache)?;
        total_indexed = total_indexed.saturating_add(res.meta.vector_coverage.indexed);
        total_notes = total_notes.saturating_add(res.meta.vector_coverage.total);
        if let Some(ms) = res.vector_scan_ms {
            total_scan_ms = Some(total_scan_ms.unwrap_or(0).saturating_add(ms));
        }
        for flag in &res.meta.degraded {
            if seen_degraded.insert(flag.clone()) {
                degraded.push(flag.clone());
            }
        }
        project_confidences.insert(*project_id, res.meta.confidence);
        telemetry.push(PerProjectSearchTelemetry {
            project: *project_id,
            confidence: res.meta.confidence,
            hit_count: res.hits.len(),
            degraded: res.meta.degraded,
            vector_scan_ms: res.vector_scan_ms,
        });
        for hit in &mut res.hits {
            hit.project_id = *project_id;
            hit.project_name = Some(project_name.clone());
        }
        all_hits.extend(res.hits);
    }

    all_hits.sort_by(|a, b| {
        b.ranking
            .exact_id
            .cmp(&a.ranking.exact_id)
            .then_with(|| evidence_rank(b.ranking.evidence).cmp(&evidence_rank(a.ranking.evidence)))
            .then_with(|| a.via_link.is_some().cmp(&b.via_link.is_some()))
            .then_with(|| {
                b.ranking
                    .reciprocal_rank_score
                    .total_cmp(&a.ranking.reciprocal_rank_score)
            })
            .then_with(|| {
                b.ranking
                    .cosine
                    .unwrap_or(-1.0)
                    .total_cmp(&a.ranking.cosine.unwrap_or(-1.0))
            })
            .then_with(|| {
                a.ranking
                    .lexical_rank
                    .unwrap_or(usize::MAX)
                    .cmp(&b.ranking.lexical_rank.unwrap_or(usize::MAX))
            })
            .then_with(|| b.approved_ms.cmp(&a.approved_ms))
            .then_with(|| a.project_id.cmp(&b.project_id))
            .then_with(|| a.note.cmp(&b.note))
    });
    all_hits.truncate(options.limit);

    let confidence = if all_hits.is_empty() {
        Confidence::Weak
    } else {
        all_hits
            .iter()
            .filter_map(|h| project_confidences.get(&h.project_id).copied())
            .max_by_key(|c| confidence_rank(*c))
            .unwrap_or(Confidence::Weak)
    };

    let searched_projects: Vec<SearchedProject> = targets
        .iter()
        .map(|(id, name)| SearchedProject {
            project_id: *id,
            project_name: name.clone(),
        })
        .collect();

    Ok((
        SearchResponse {
            hits: all_hits,
            meta: SearchMeta {
                confidence,
                degraded,
                vector_coverage: VectorCoverage {
                    indexed: total_indexed,
                    total: total_notes,
                },
            },
            projects: Some(searched_projects),
            vector_scan_ms: total_scan_ms,
        },
        telemetry,
    ))
}

fn grade_confidence(
    db: &Connection,
    project: i64,
    raw_query: &str,
    hits: &[Hit],
    top_rec: Option<&NoteMeta>,
    top_strict_and: bool,
    top_quorum_and: bool,
    top_title_phrase: bool,
    used_or_fallback: bool,
) -> rusqlite::Result<Confidence> {
    let Some(top) = hits.first() else {
        return Ok(Confidence::Weak);
    };
    let confidence = match top.ranking.evidence {
        Evidence::ExactLookup | Evidence::ExactTitleMatch | Evidence::HighVectorMatch => {
            Confidence::Strong
        }
        Evidence::KeywordExact => {
            let vec_corroborated = top
                .ranking
                .cosine
                .is_some_and(|c| c >= MODERATE_VECTOR_COSINE_THRESHOLD);
            let multi_term_strict = top_strict_and && parse_query_terms(raw_query).len() >= 2;
            if vec_corroborated || top_title_phrase || multi_term_strict {
                Confidence::Strong
            } else {
                Confidence::Moderate
            }
        }
        Evidence::WeakSemantic => {
            if let Some(cos) = top.ranking.cosine {
                if cos >= MODERATE_VECTOR_COSINE_THRESHOLD {
                    return Ok(Confidence::Moderate);
                }
                // Avoid immediate `confidence = weak` cap when semantic + quorum-AND lexical agree.
                if top_quorum_and && cos >= QUORUM_VECTOR_AGREE_COSINE_THRESHOLD {
                    return Ok(Confidence::Moderate);
                }
            }
            // OR-fallback or quorum-AND top hit is AT MOST `moderate` and ONLY if <=1 non-name term
            // is missing on a single corroborated hit (#3621 item 3).
            if (used_or_fallback || top_quorum_and)
                && !top_strict_and
                && let Some(rec) = top_rec
            {
                let body = fetch_note_body(db, project, rec.proposal)?.unwrap_or_default();
                if relaxed_top_corroborated(raw_query, &rec.title, &body) {
                    return Ok(Confidence::Moderate);
                }
            }
            Confidence::Weak
        }
    };
    Ok(confidence)
}

/// Convenience lexical-only search helper (used by sync callers & tests without vectors).
#[cfg(test)]
pub(super) fn search(
    db: &Connection,
    project: i64,
    term: &str,
    options: SearchOptions,
) -> rusqlite::Result<SearchResponse> {
    search_with_vector(db, project, term, options, &QueryVector::Disabled, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                auto_approve_trusted_bots INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO projects(id) VALUES(1),(2),(3);
             CREATE TABLE note_revisions (
                proposal INTEGER PRIMARY KEY,
                project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                note INTEGER NOT NULL,
                revision INTEGER NOT NULL,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                source TEXT NOT NULL,
                provenance TEXT,
                author TEXT NOT NULL,
                author_name TEXT NOT NULL,
                proposed_ms INTEGER NOT NULL,
                approved_by TEXT NOT NULL,
                approved_ms INTEGER NOT NULL,
                archived_ms INTEGER,
                UNIQUE(project, note, revision)
            );
            CREATE TABLE note_vectors (
                proposal INTEGER PRIMARY KEY REFERENCES note_revisions(proposal) ON DELETE CASCADE,
                model TEXT NOT NULL,
                vector BLOB NOT NULL
            );
            CREATE TABLE note_chunk_vectors (
                proposal INTEGER NOT NULL REFERENCES note_revisions(proposal) ON DELETE CASCADE,
                chunk_index INTEGER NOT NULL,
                heading TEXT NOT NULL DEFAULT '',
                text TEXT NOT NULL,
                byte_start INTEGER NOT NULL,
                byte_end INTEGER NOT NULL,
                input_hash TEXT NOT NULL,
                model TEXT NOT NULL,
                dim INTEGER NOT NULL,
                vector BLOB NOT NULL,
                PRIMARY KEY (proposal, chunk_index)
            );
            CREATE TABLE note_links (
                project INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                from_proposal INTEGER NOT NULL REFERENCES note_revisions(proposal) ON DELETE CASCADE,
                from_note INTEGER NOT NULL,
                to_slug TEXT NOT NULL,
                to_note INTEGER,
                PRIMARY KEY (from_proposal, to_slug)
            );
            CREATE VIEW current_project_notes AS
                SELECT r.* FROM note_revisions r
                WHERE r.archived_ms IS NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM note_revisions newer WHERE newer.project = r.project
                    AND newer.note = r.note AND newer.revision > r.revision
                  );",
        )
        .unwrap();
        prepare_search(&db).unwrap();
        db
    }

    fn insert_note(
        db: &Connection,
        proposal: i64,
        project: i64,
        note: i64,
        revision: i64,
        title: &str,
        body: &str,
    ) {
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,provenance,author,author_name,proposed_ms,approved_by,approved_ms)
             VALUES(?1,?2,?3,?4,?5,?6,'test',NULL,'bot','Bot',1,'operator',2)",
            params![proposal, project, note, revision, title, body],
        )
        .unwrap();
    }

    #[test]
    fn explain_query_plan_scans_note_fts_first_never_note_revisions() {
        let db = test_db();
        for i in 1..=250 {
            insert_note(
                &db,
                i,
                1,
                i,
                1,
                &format!("Note {i}"),
                &format!("Body content for note {i} mentioning turbine maintenance"),
            );
        }
        db.execute_batch("ANALYZE note_revisions;").unwrap();

        let explain_sql = format!("EXPLAIN QUERY PLAN {FTS_QUERY_SQL}");
        let mut stmt = db.prepare(&explain_sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["\"turbine\"", 1_i64, 200_i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let joined = details.join(" | ");

        let fts_idx = details
            .iter()
            .position(|d| d.contains("note_fts") && d.contains("VIRTUAL TABLE INDEX"))
            .unwrap_or_else(|| {
                panic!("expected note_fts VIRTUAL TABLE INDEX scan, got: {joined}")
            });

        let pk_idx = details
            .iter()
            .position(|d| d.contains("USING INTEGER PRIMARY KEY"))
            .unwrap_or_else(|| {
                panic!("expected INTEGER PRIMARY KEY lookup on note_revisions, got: {joined}")
            });
        assert!(
            fts_idx < pk_idx,
            "note_fts must be scanned before note_revisions lookup, got: {joined}"
        );

        for d in &details {
            assert!(
                !d.starts_with("SCAN r") && !d.starts_with("SCAN note_revisions"),
                "unexpected outer scan on note_revisions in plan: {joined}"
            );
            assert!(
                !d.contains("current_project_notes"),
                "FTS path must not evaluate correlated current_project_notes view: {joined}"
            );
        }
    }

    #[test]
    fn external_content_fts_has_no_content_shadow_table() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            1,
            1,
            "Storage hygiene",
            "External content body text",
        );
        let has_content_shadow: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'note_fts_content')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !has_content_shadow,
            "external-content FTS5 must not create note_fts_content shadow table"
        );
    }

    #[test]
    fn polish_diacritics_match_bidirectionally_with_remove_diacritics_2() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            10,
            1,
            "Zgłoszenia serwisowe",
            "Rejestr zgłoszeń i procedury zmiany hasła dla zespołu w Łodzi.",
        );
        insert_note(
            &db,
            2,
            1,
            11,
            1,
            "Krótki przewodnik",
            "Instrukcja obsługi sprzętu oraz główne założenia projektu.",
        );

        for (query, expected_note) in [
            ("zgloszenia", 10),
            ("zgłoszenia", 10),
            ("hasla", 10),
            ("hasła", 10),
            ("lodzi", 10),
            ("Łodzi", 10),
            ("zalozenia", 11),
            ("założenia", 11),
            ("obslugi", 11),
        ] {
            let res = search(&db, 1, query, SearchOptions::default()).unwrap();
            assert!(
                !res.hits.is_empty() && res.hits[0].note == expected_note,
                "Polish diacritic query '{query}' expected note {expected_note}, got: {:?}",
                res.hits.iter().map(|h| h.note).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn compound_id_matches_exact_and_subparts() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            100,
            1,
            "OVH host vps-98fe3bb4",
            "Primary production host vps-98fe3bb4 running Debian.",
        );
        insert_note(
            &db,
            2,
            1,
            101,
            1,
            "Incident report",
            "Restarted OVH VPS container with id 98fe3bb4 after kernel upgrade.",
        );
        insert_note(
            &db,
            3,
            1,
            102,
            1,
            "Backup ledger",
            "Snapshot taken from node 98fe3bb4 overnight.",
        );
        insert_note(
            &db,
            4,
            1,
            103,
            1,
            "VPS checklist",
            "Generic checklist for provisioning a fresh VPS instance.",
        );

        let res = search(&db, 1, "vps-98fe3bb4", SearchOptions::default()).unwrap();
        let notes: Vec<i64> = res.hits.iter().map(|h| h.note).collect();
        assert_eq!(notes[0], 100, "exact compound ID must rank #1: {notes:?}");
        assert_eq!(res.hits[0].ranking.evidence, Evidence::ExactLookup);
        assert_eq!(res.hits[0].ranking.create_safety, CreateSafety::Exists);
        assert_eq!(
            notes[1], 101,
            "note matching both subparts 'vps' and '98fe3bb4' must rank #2: {notes:?}"
        );
        assert!(notes.contains(&102), "expected subpart match 102: {notes:?}");
        assert!(notes.contains(&103), "expected subpart match 103: {notes:?}");

        let sub_res = search(&db, 1, "98fe3bb4", SearchOptions::default()).unwrap();
        let sub_notes: Vec<i64> = sub_res.hits.iter().map(|h| h.note).collect();
        assert!(sub_notes.contains(&100));
        assert!(sub_notes.contains(&101));
        assert!(sub_notes.contains(&102));
        assert!(!sub_notes.contains(&103));
    }

    #[test]
    fn bm25_prefers_multi_term_and_matches_and_title_hits_over_or_only() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            1,
            1,
            "General log",
            "turbine turbine turbine turbine turbine check without the other word",
        );
        insert_note(
            &db,
            2,
            1,
            2,
            1,
            "Weekly report",
            "Replaced turbine bearing assembly during scheduled overhaul.",
        );
        insert_note(
            &db,
            3,
            1,
            3,
            1,
            "Turbine bearing inspection",
            "Standard checklist completed with nominal readings.",
        );

        let res = search(&db, 1, "the turbine and bearing", SearchOptions::default()).unwrap();
        let notes: Vec<i64> = res.hits.iter().map(|h| h.note).collect();
        assert_eq!(notes, vec![3, 2, 1]);
    }

    #[test]
    fn hyphenated_identifiers_match_without_fts_syntax_errors() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            10,
            1,
            "Aircraft D-KELM",
            "Transponder code PZ7W068 verified on D-KELM before departure.",
        );
        insert_note(
            &db,
            2,
            1,
            11,
            1,
            "Other entry",
            "Mentions D alone without the rest of the registration.",
        );

        for query in [
            "D-KELM",
            "\"D-KELM\"",
            "D-KELM PZ7W068",
            "what is D-KELM - status?",
        ] {
            let res = search(&db, 1, query, SearchOptions::default()).unwrap();
            assert!(!res.hits.is_empty(), "expected match for query: {query}");
            assert_eq!(res.hits[0].note, 10, "wrong top hit for query: {query}");
        }

        let exact = search(&db, 1, "D-KELM", SearchOptions::default()).unwrap();
        assert_eq!(exact.hits.len(), 1);
        assert_eq!(exact.hits[0].note, 10);
    }

    #[test]
    fn snippet_returns_query_centered_region_in_long_note() {
        let db = test_db();
        let prefix = "Routine daily hangar status entry. ".repeat(24);
        assert!(prefix.len() > 800);
        let body = format!(
            "{prefix}Critical finding: magnetos on D-KELM require replacement before flight. Additional closing remarks."
        );
        insert_note(&db, 1, 1, 42, 1, "Maintenance log", &body);

        let res = search(&db, 1, "D-KELM magnetos", SearchOptions::default()).unwrap();
        assert_eq!(res.hits.len(), 1);
        assert!(res.hits[0].snippet.contains("D-KELM"));
        assert!(res.hits[0].snippet.contains("magnetos"));
        assert!(!res.hits[0].snippet.starts_with(&body[..180]));
    }

    #[test]
    fn multi_project_isolation_strictly_isolates_scopes_even_under_saturation() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            10,
            1,
            "Project one D-KELM",
            "Project one record for PZ7W068.",
        );
        insert_note(
            &db,
            2,
            2,
            20,
            1,
            "Project two D-KELM",
            "Project two record for PZ7W068.",
        );
        insert_note(
            &db,
            3,
            2,
            21,
            1,
            "Spoofed scope:p1",
            "p1 D-KELM PZ7W068 inside project two body.",
        );

        let p1_hits = search(&db, 1, "D-KELM PZ7W068", SearchOptions::default()).unwrap();
        assert_eq!(
            p1_hits.hits.iter().map(|h| h.note).collect::<Vec<_>>(),
            vec![10]
        );

        let p2_hits = search(&db, 2, "D-KELM PZ7W068", SearchOptions::default()).unwrap();
        let p2_notes: Vec<i64> = p2_hits.hits.iter().map(|h| h.note).collect();
        assert!(p2_notes.contains(&20));
        assert!(p2_notes.contains(&21));
        assert!(!p2_notes.contains(&10));

        assert!(
            search(&db, 3, "D-KELM", SearchOptions::default())
                .unwrap()
                .hits
                .is_empty()
        );

        for i in 100..350 {
            insert_note(
                &db,
                i,
                1,
                i,
                1,
                "Docker Docker Docker",
                "Docker deployment guide in shared project.",
            );
        }
        insert_note(
            &db,
            400,
            2,
            400,
            1,
            "Personal note",
            "Notes about docker compose on home lab.",
        );
        let p2_docker = search(&db, 2, "docker", SearchOptions::default()).unwrap();
        assert_eq!(
            p2_docker.hits.iter().map(|h| h.note).collect::<Vec<_>>(),
            vec![400]
        );
    }

    #[test]
    fn parse_terms_filters_stopwords_and_caps_at_16() {
        assert_eq!(
            parse_terms("jak działa silnik w D-KELM"),
            vec!["działa", "silnik", "D-KELM"]
        );
        assert_eq!(parse_terms("the and of"), vec!["the", "and", "of"]);
        let many = (0..25)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(parse_terms(&many).len(), 16);
    }

    #[test]
    fn polish_stem_handles_core_inflections_and_ignores_short_tokens() {
        assert_eq!(polish_stem("faktura").as_deref(), Some("faktur"));
        assert_eq!(polish_stem("faktury").as_deref(), Some("faktur"));
        assert_eq!(polish_stem("faktur").as_deref(), Some("faktur"));
        assert_eq!(polish_stem("wypłata").as_deref(), Some("wyplat"));
        assert_eq!(polish_stem("wypłaty").as_deref(), Some("wyplat"));
        assert_eq!(polish_stem("zaległości").as_deref(), Some("zalegl"));
        assert_eq!(polish_stem("zaległość").as_deref(), Some("zalegl"));
        assert_eq!(polish_stem("zaległościach").as_deref(), Some("zalegl"));
        assert_eq!(polish_stem("umowa").as_deref(), Some("umow"));
        assert_eq!(polish_stem("umowy").as_deref(), Some("umow"));
        assert_eq!(polish_stem("umowie").as_deref(), Some("umow"));
        // Short (<5 chars) or non-alphabetic tokens do not stem.
        assert_eq!(polish_stem("dom"), None);
        assert_eq!(polish_stem("vat7"), None);
        assert_eq!(polish_stem("D-KELM"), None);
    }

    #[test]
    fn polish_inflections_and_l_folding_match_via_stem_arm() {
        let db = test_db();
        insert_note(
            &db,
            1,
            1,
            10,
            1,
            "Rozliczenie faktur VAT",
            "Wypłata wynagrodzeń oraz kontrola zaległości i aneks umowy najmu.",
        );
        sync_fts_row(&db, 1).unwrap();

        for query in [
            "faktura",
            "faktury",
            "faktur",
            "wyplata",
            "wypłaty",
            "wyplaty",
            "zaleglosc",
            "zaległości",
            "umowa najmu",
            "umowy najmu",
            "faktura wypłaty zaległość",
        ] {
            let res = search(&db, 1, query, SearchOptions::default()).unwrap();
            assert!(
                !res.hits.is_empty() && res.hits[0].note == 10,
                "Polish stem/l-fold query '{query}' expected note 10, got: {:?}",
                res.hits.iter().map(|h| h.note).collect::<Vec<_>>()
            );
            assert_eq!(
                res.hits[0].ranking.evidence,
                Evidence::KeywordExact,
                "stem-AND match for '{query}' should earn KeywordExact evidence"
            );
        }
    }

    #[test]
    fn quorum_and_ranks_sixty_percent_matches_and_avoids_weak_cap_with_semantic_agreement() {
        let db = test_db();
        // 5-token query: "faktura zaleglosc wyplata umowa termin" (quorum >= 3 of 5).
        // Note 1 matches 4/5 via inflections ("faktur", "zaległości", "wypłaty", "umowy").
        // Note 2 matches 3/5 ("faktury", "wypłata", "termin").
        // Note 3 matches only 1/5 ("termin").
        insert_note(
            &db,
            1,
            1,
            1,
            1,
            "Zestawienie rozliczeń",
            "Kontrola faktur oraz zaległości po wypłaty i podpisaniu umowy.",
        );
        insert_note(
            &db,
            2,
            1,
            2,
            1,
            "Harmonogram",
            "Wystawienie faktury i wypłata mają stały termin.",
        );
        insert_note(
            &db,
            3,
            1,
            3,
            1,
            "Notatka poboczna",
            "Ustalono termin spotkania w przyszłym tygodniu.",
        );
        for p in 1..=3 {
            sync_fts_row(&db, p).unwrap();
        }

        let lex =
            lexical_detailed(&db, 1, "faktura zaleglosc wyplata umowa termin", false).unwrap();
        assert_eq!(lex.strict_and_count, 0);
        assert_eq!(lex.quorum_and_count, 2);
        let quorum_proposals: Vec<i64> = lex
            .hits
            .iter()
            .filter(|h| h.quorum_and)
            .map(|h| h.proposal)
            .collect();
        assert_eq!(quorum_proposals, vec![1, 2]);
        assert_eq!(lex.hits[0].proposal, 1, "4/5 match must rank above 3/5");
        assert_eq!(lex.hits[1].proposal, 2, "3/5 quorum match must rank above 1/5 OR");

        // Duplicate tokens in a query must not inflate quorum count on Note 3.
        let dup_lex =
            lexical_detailed(&db, 1, "termin termin termin alpha beta", false).unwrap();
        assert_eq!(dup_lex.quorum_and_count, 0);

        // Seed chunk vector for proposal 2 (3/5 quorum match -> missing 2 terms so lexical-only
        // would be capped at Weak) with cosine = 0.48 against query vector [1, 0].
        // Unit vector [0.48, sqrt(1 - 0.48^2)] gives cosine 0.48 (below 0.55, above 0.40).
        let cos_48 = vec![0.48_f32, (1.0_f32 - 0.48_f32 * 0.48_f32).sqrt()];
        let vec_blob = crate::project_notes::embedder::encode_f16_le(&cos_48);
        db.execute(
            "INSERT INTO note_chunk_vectors(proposal,chunk_index,heading,text,byte_start,byte_end,input_hash,model,dim,vector)
             VALUES(2,0,'','Wystawienie faktury i wypłata mają stały termin.',0,48,'h2','bge-m3',2,?1)",
            params![vec_blob],
        )
        .unwrap();

        // Query where ONLY proposal 2 matches 3/5 tokens ("faktura wyplata termin kontrola audyt"):
        // proposal 1 matches only 2/5 ("faktur", "wypłaty"), proposal 2 matches 3/5 ("faktury", "wypłata", "termin").
        let query_5 = "faktura wyplata termin kontrola audyt";
        let qv = QueryVector::Vector {
            model: "bge-m3".into(),
            values: vec![1.0, 0.0],
        };
        let res_sem = search_with_vector(&db, 1, query_5, SearchOptions::default(), &qv, None)
            .unwrap();
        assert_eq!(res_sem.hits[0].note, 2);
        assert_eq!(
            res_sem.meta.confidence,
            Confidence::Moderate,
            "semantic (cos=0.48) + quorum-AND agreement must avoid immediate confidence=weak cap"
        );

        // When semantic disagrees (orthogonal vector, cos ~ 0.0) on the same 3/5 match, confidence stays Weak.
        let qv_orth = QueryVector::Vector {
            model: "bge-m3".into(),
            values: vec![-(1.0_f32 - 0.48_f32 * 0.48_f32).sqrt(), 0.48],
        };
        let res_disagree =
            search_with_vector(&db, 1, query_5, SearchOptions::default(), &qv_orth, None)
                .unwrap();
        assert_eq!(res_disagree.hits[0].note, 2);
        assert_eq!(res_disagree.meta.confidence, Confidence::Weak);
    }

    #[test]
    fn frontmatter_metadata_and_source_id_are_indexed_in_note_fts_without_yaml_key_noise() {
        let db = test_db();
        let body = "---\n\
domain: księgowość\n\
type: runbook\n\
truth_layer: canonical\n\
access_tier: executive\n\
owner: [\"Łukasz Nowak\"]\n\
tags: [rozliczenia, ksef]\n\
aliases: [\"e-faktury\", \"bramka MF\"]\n\
---\n\
## Instrukcja\n\
Wysłanie dokumentu do systemu.\n";
        db.execute(
            "INSERT INTO note_revisions(proposal,project,note,revision,title,body,source,provenance,author,author_name,proposed_ms,approved_by,approved_ms)
             VALUES(1,1,77,1,'Bramka podatkowa',?1,'vault',?2,'bot','Bot',1,'operator',2)",
            params![
                body,
                r#"{"system":"vault","record_id":"06-sops/ksef-bramka.md"}"#
            ],
        )
        .unwrap();
        sync_fts_row(&db, 1).unwrap();

        for query in [
            "ksef",
            "rozliczenia",
            "e-faktury",
            "ksiegowosc",
            "runbook",
            "canonical",
            "executive",
            "lukasz",
            "Łukasz",
            "06-sops/ksef-bramka.md",
        ] {
            let res = search(&db, 1, query, SearchOptions::default()).unwrap();
            assert!(
                !res.hits.is_empty() && res.hits[0].note == 77,
                "frontmatter/source_id query '{query}' expected note 77, got: {:?}",
                res.hits.iter().map(|h| h.note).collect::<Vec<_>>()
            );
        }

        // Raw YAML key names stripped from fts_body must not produce spurious matches.
        let noise = search(&db, 1, "truth_layer", SearchOptions::default()).unwrap();
        assert!(
            noise.hits.is_empty(),
            "YAML key name 'truth_layer' must not pollute note_fts: {:?}",
            noise.hits.iter().map(|h| h.note).collect::<Vec<_>>()
        );
    }
}
