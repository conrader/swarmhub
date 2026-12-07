use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::OnceLock;

// An optional, operator-installed JSON word-vector profile. No subprocess, network or model
// download. A content digest separates cached vectors across model replacements and restores.
pub(super) struct Model {
    words: HashMap<String, Vec<f32>>,
    dimension: usize,
    digest: String,
}

impl Model {
    pub(super) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let words: HashMap<String, Vec<f32>> = serde_json::from_slice(bytes).ok()?;
        let dimension = words.values().next()?.len();
        if !(1..=256).contains(&dimension)
            || words
                .values()
                .any(|v| v.len() != dimension || v.iter().any(|n| !n.is_finite() || n.abs() > 1e5))
        {
            return None;
        }
        Some(Self {
            words,
            dimension,
            digest: format!("mean-v1:{:x}", Sha256::digest(bytes)),
        })
    }

    fn embed(&self, text: &str) -> Option<Vec<f32>> {
        let mut vector = vec![0.0; self.dimension];
        for word in text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            if let Some(weights) = self.words.get(&word.to_lowercase()) {
                for (v, w) in vector.iter_mut().zip(weights) {
                    *v += w;
                }
            }
        }
        let norm = vector.iter().map(|n| n * n).sum::<f32>().sqrt();
        if norm <= 0.0 || !norm.is_finite() {
            return None;
        }
        for n in &mut vector {
            *n /= norm;
        }
        Some(vector)
    }
}

pub(super) fn model() -> Option<&'static Model> {
    static MODEL: OnceLock<Option<Model>> = OnceLock::new();
    MODEL
        .get_or_init(|| {
            let path = std::env::var_os("SWARMHUB_NOTE_WORD_VECTORS")?;
            let load = || {
                const MAX: u64 = 4 * 1024 * 1024;
                if !std::fs::metadata(&path).ok()?.is_file() {
                    return None;
                }
                let mut bytes = Vec::new();
                std::fs::File::open(&path)
                    .ok()?
                    .take(MAX + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                if bytes.len() as u64 > MAX {
                    return None;
                }
                Model::from_bytes(&bytes)
            };
            let result = load();
            if result.is_none() {
                eprintln!("Project notes: local vector profile unavailable. Using keyword search.");
            }
            result
        })
        .as_ref()
}

fn has_fts(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("SELECT count(*)=3 FROM sqlite_schema WHERE name IN ('note_fts','note_fts_insert','note_fts_delete')",[], |r|r.get(0))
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
        tx.commit()?;
    } else if !supported {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS note_fts_insert; DROP TRIGGER IF EXISTS note_fts_delete;",
        )?;
        tx.commit()?;
    }
    Ok(())
}

pub(super) fn index_revision(
    db: &Connection,
    project: i64,
    proposal: i64,
    model: Option<&Model>,
) -> rusqlite::Result<()> {
    let Some(model) = model else {
        return Ok(());
    };
    let text: Option<String> = db
        .query_row(
            "SELECT title||' '||body FROM current_project_notes WHERE project=?1 AND proposal=?2",
            params![project, proposal],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(vector) = text.and_then(|text| model.embed(&text)) {
        store_current_vector(db, project, proposal, model, &vector)?;
    }
    Ok(())
}

// Bind the write to the exact approved revision. Replaying a delayed cache fill after an
// edit or deletion is a no-op, even when the new revision belongs to the same note.
pub(super) fn store_current_vector(
    db: &Connection,
    project: i64,
    proposal: i64,
    model: &Model,
    vector: &[f32],
) -> rusqlite::Result<()> {
    let bytes: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
    db.execute(
        "INSERT INTO note_vectors(proposal,model,vector)
        SELECT proposal,?3,?4 FROM current_project_notes WHERE project=?1 AND proposal=?2
        ON CONFLICT(proposal) DO UPDATE SET model=excluded.model,vector=excluded.vector",
        params![project, proposal, model.digest, bytes],
    )?;
    Ok(())
}

#[derive(Serialize)]
pub(super) struct Hit {
    project: i64,
    pub(super) note: i64,
    pub(super) revision: i64,
    title: String,
    snippet: String,
    source: String,
    source_system: Option<String>,
    source_project: Option<String>,
    source_id: Option<String>,
    source_revision: Option<String>,
    approved_ms: i64,
    ranking: Ranking,
    vector_profile: Option<String>,
}

#[derive(Default, Serialize)]
struct Ranking {
    exact_id: bool,
    lexical_rank: Option<usize>,
    semantic_rank: Option<usize>,
    reciprocal_rank_score: f64,
}

struct LexicalHit {
    proposal: i64,
    snippet: Option<String>,
}

struct FtsRow {
    proposal: i64,
    note: i64,
    revision: i64,
    snippet: String,
}

struct ParsedTerm {
    text: String,
    quoted: bool,
}

fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        // English
        "a" | "an"
            | "and"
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
            // Polish
            | "aby"
            | "ale"
            | "bo"
            | "być"
            | "co"
            | "czy"
            | "dla"
            | "gdy"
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
            | "już"
            | "kiedy"
            | "kto"
            | "lub"
            | "ma"
            | "mam"
            | "mają"
            | "mi"
            | "mnie"
            | "może"
            | "na"
            | "nad"
            | "nam"
            | "nas"
            | "nie"
            | "nich"
            | "nim"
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
            | "się"
            | "są"
            | "ta"
            | "tak"
            | "tam"
            | "te"
            | "tego"
            | "tej"
            | "ten"
            | "też"
            | "tu"
            | "ty"
            | "tym"
            | "u"
            | "w"
            | "więc"
            | "z"
            | "za"
            | "ze"
            | "że"
    )
}

fn parse_terms(term: &str) -> Vec<String> {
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
                } else {
                    break;
                }
            }
            let trimmed = token.trim_matches(|c| c == '-' || c == '_');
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
            .map(|t| ParsedTerm {
                text: t.text.clone(),
                quoted: t.quoted,
            })
            .collect();
        if !filtered.is_empty() {
            parsed = filtered;
        }
    }

    parsed.into_iter().take(16).map(|t| t.text).collect()
}

fn fts_quote(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

fn run_fts(db: &Connection, project: i64, query: &str) -> rusqlite::Result<Vec<FtsRow>> {
    // note_fts columns: 0=scope, 1=title, 2=body.
    // Native BM25 (title weight 4, body weight 1) + query-centered body snippet.
    let mut statement = db.prepare(
        "SELECT r.proposal, r.note, r.revision,
                COALESCE(NULLIF(snippet(note_fts, 2, '', '', '…', 24), ''), substr(r.body, 1, 180))
         FROM note_fts
         JOIN current_project_notes r ON r.proposal = note_fts.rowid
         WHERE note_fts MATCH ?1 AND r.project = ?2
         ORDER BY bm25(note_fts, 0.0, 4.0, 1.0), r.note ASC
         LIMIT 40",
    )?;
    statement
        .query_map(params![query, project], |r| {
            Ok(FtsRow {
                proposal: r.get(0)?,
                note: r.get(1)?,
                revision: r.get(2)?,
                snippet: r.get(3)?,
            })
        })?
        .collect()
}

fn merge_fts_rows(
    hits: &mut Vec<LexicalHit>,
    seen_notes: &mut HashMap<i64, (i64, usize)>,
    rows: Vec<FtsRow>,
) {
    for row in rows {
        if let Some((prev_rev, idx)) = seen_notes.get_mut(&row.note) {
            if row.revision > *prev_rev {
                *prev_rev = row.revision;
                hits[*idx] = LexicalHit {
                    proposal: row.proposal,
                    snippet: (!row.snippet.is_empty()).then_some(row.snippet),
                };
            }
            continue;
        }
        if hits.len() >= 40 {
            break;
        }
        let idx = hits.len();
        seen_notes.insert(row.note, (row.revision, idx));
        hits.push(LexicalHit {
            proposal: row.proposal,
            snippet: (!row.snippet.is_empty()).then_some(row.snippet),
        });
    }
}

fn lexical_hits(db: &Connection, project: i64, term: &str) -> rusqlite::Result<Vec<LexicalHit>> {
    if term.is_empty() {
        return db
            .prepare(
                "SELECT proposal FROM current_project_notes WHERE project=?1 ORDER BY proposal DESC LIMIT 40",
            )?
            .query_map([project], |r| {
                Ok(LexicalHit {
                    proposal: r.get(0)?,
                    snippet: None,
                })
            })?
            .collect();
    }
    let tokens = parse_terms(term);
    if tokens.is_empty() {
        return Ok(vec![]);
    }
    if has_fts(db)? {
        let quoted: Vec<String> = tokens.iter().map(|w| fts_quote(w)).collect();
        let and_query = format!(
            "scope:p{project} AND {{title body}}:({})",
            quoted.join(" AND ")
        );
        let mut hits = Vec::new();
        let mut seen_notes = HashMap::new();
        merge_fts_rows(&mut hits, &mut seen_notes, run_fts(db, project, &and_query)?);
        if quoted.len() > 1 && hits.len() < 20 {
            let or_query = format!(
                "scope:p{project} AND {{title body}}:({})",
                quoted.join(" OR ")
            );
            merge_fts_rows(&mut hits, &mut seen_notes, run_fts(db, project, &or_query)?);
        }
        return Ok(hits);
    }
    // Literal bound parameters only, even when a query contains SQL or FTS punctuation.
    let clauses = vec!["instr(lower(title||' '||body),lower(?))>0"; tokens.len()].join(" OR ");
    let sql = format!(
        "SELECT proposal FROM current_project_notes WHERE project=? AND ({clauses}) ORDER BY proposal DESC LIMIT 40"
    );
    let values = std::iter::once(rusqlite::types::Value::Integer(project))
        .chain(tokens.into_iter().map(rusqlite::types::Value::Text));
    db.prepare(&sql)?
        .query_map(rusqlite::params_from_iter(values), |r| {
            Ok(LexicalHit {
                proposal: r.get(0)?,
                snippet: None,
            })
        })?
        .collect()
}

pub(super) fn lexical(db: &Connection, project: i64, term: &str) -> rusqlite::Result<Vec<i64>> {
    Ok(lexical_hits(db, project, term)?
        .into_iter()
        .map(|h| h.proposal)
        .collect())
}

// The bounded scan only sees approved current revisions of this project. A model change or
// a missing vector in a restored backup causes local recomputation from the canonical revision.
fn semantic(
    db: &Connection,
    project: i64,
    term: &str,
    model: &Model,
) -> rusqlite::Result<Vec<i64>> {
    let Some(query) = model.embed(term) else {
        return Ok(vec![]);
    };
    let mut statement = db.prepare("SELECT r.proposal,v.vector,
        CASE WHEN v.vector IS NULL THEN r.title||' '||r.body END
        FROM current_project_notes r LEFT JOIN note_vectors v ON v.proposal=r.proposal AND v.model=?2
        WHERE r.project=?1 ORDER BY r.approved_ms DESC,r.proposal DESC LIMIT 128")?;
    let mut rows = statement.query(params![project, model.digest])?;
    let mut scores = Vec::new();
    while let Some(row) = rows.next()? {
        let bytes: Option<Vec<u8>> = row.get(1)?;
        let vector = match bytes {
            Some(bytes) if bytes.len() == model.dimension * 4 => Some(
                bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                    .collect(),
            ),
            None => model.embed(&row.get::<_, String>(2)?),
            _ => None,
        };
        if let Some(vector) = vector {
            let score: f32 = query.iter().zip(vector).map(|(a, b)| a * b).sum();
            if score.is_finite() && score >= 0.45 {
                scores.push((row.get::<_, i64>(0)?, score));
            }
        }
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(scores.into_iter().take(40).map(|(id, _)| id).collect())
}

pub(super) fn search(
    db: &Connection,
    project: i64,
    term: &str,
    model: Option<&Model>,
) -> rusqlite::Result<Vec<Hit>> {
    let term = term.trim();
    let explicit_id = term
        .strip_prefix("note:")
        .or_else(|| term.strip_prefix('#'));
    let raw = explicit_id.unwrap_or(term);
    let mut ranked = Vec::new();
    if let Ok(note) = raw.parse::<i64>() {
        if let Some(id) = db
            .query_row(
                "SELECT proposal FROM current_project_notes WHERE project=?1 AND note=?2",
                params![project, note],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            ranked.push((
                id,
                Ranking {
                    exact_id: true,
                    ..Default::default()
                },
            ));
        }
    }
    let mut snippets = HashMap::<i64, String>::new();
    if ranked.is_empty() && explicit_id.is_none() {
        let lexical_results = lexical_hits(db, project, term)?;
        let mut words = Vec::with_capacity(lexical_results.len());
        for hit in lexical_results {
            if let Some(snippet) = hit.snippet {
                snippets.insert(hit.proposal, snippet);
            }
            words.push(hit.proposal);
        }
        let vectors = match model {
            Some(m) if !term.is_empty() => semantic(db, project, term, m)?,
            _ => vec![],
        };
        let mut scores = BTreeMap::<i64, Ranking>::new();
        for (semantic, list) in [(false, words), (true, vectors)] {
            for (index, id) in list.into_iter().enumerate() {
                let rank = scores.entry(id).or_default();
                if semantic {
                    rank.semantic_rank = Some(index + 1);
                } else {
                    rank.lexical_rank = Some(index + 1);
                }
                rank.reciprocal_rank_score += 1.0 / (61 + index) as f64;
            }
        }
        ranked.extend(scores);
        ranked.sort_by(|a, b| {
            b.1.reciprocal_rank_score
                .total_cmp(&a.1.reciprocal_rank_score)
                .then(a.0.cmp(&b.0))
        });
        ranked.truncate(20);
    }
    let mut statement = db.prepare("SELECT note,revision,title,substr(body,1,180),source,approved_ms,
        json_extract(provenance,'$.system'),json_extract(provenance,'$.record_id'),json_extract(provenance,'$.revision'),json_extract(provenance,'$.source_project')
        FROM current_project_notes WHERE project=?1 AND proposal=?2")?;
    let mut hits = vec![];
    for (id, ranking) in ranked {
        if let Some(mut hit) = statement
            .query_row(params![project, id], |r| {
                Ok(Hit {
                    project,
                    note: r.get(0)?,
                    revision: r.get(1)?,
                    title: r.get(2)?,
                    snippet: r.get(3)?,
                    source: r.get(4)?,
                    approved_ms: r.get(5)?,
                    source_system: r.get(6)?,
                    source_id: r.get(7)?,
                    source_revision: r.get(8)?,
                    source_project: r.get(9)?,
                    ranking,
                    vector_profile: model.map(|m| m.digest.clone()),
                })
            })
            .optional()?
        {
            if let Some(snippet) = snippets.remove(&id).filter(|s| !s.is_empty()) {
                hit.snippet = snippet;
            }
            hits.push(hit);
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE note_revisions (
                proposal INTEGER PRIMARY KEY,
                project INTEGER NOT NULL,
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
                UNIQUE(project, note, revision)
            );
            CREATE VIEW current_project_notes AS
                SELECT r.* FROM note_revisions r WHERE NOT EXISTS (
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

        let hits = search(&db, 1, "the turbine and bearing", None).unwrap();
        let notes: Vec<i64> = hits.iter().map(|h| h.note).collect();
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
            let hits = search(&db, 1, query, None).unwrap();
            assert!(!hits.is_empty(), "expected match for query: {query}");
            assert_eq!(hits[0].note, 10, "wrong top hit for query: {query}");
        }

        let exact = search(&db, 1, "D-KELM", None).unwrap();
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].note, 10);
    }

    #[test]
    fn snippet_returns_query_centered_region_in_long_note() {
        let db = test_db();
        let prefix = "Routine daily hangar status entry. ".repeat(16);
        assert!(prefix.len() > 500);
        let body = format!(
            "{prefix}Critical finding: magnetos on D-KELM require replacement before flight. Additional closing remarks."
        );
        insert_note(&db, 1, 1, 42, 1, "Maintenance log", &body);

        let hits = search(&db, 1, "D-KELM magnetos", None).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("D-KELM"),
            "snippet did not include D-KELM: {}",
            hits[0].snippet
        );
        assert!(
            hits[0].snippet.contains("magnetos"),
            "snippet did not include magnetos: {}",
            hits[0].snippet
        );
        assert!(
            !hits[0].snippet.starts_with(&body[..180]),
            "snippet should be query-centered, not raw prefix: {}",
            hits[0].snippet
        );
    }

    #[test]
    fn multi_project_isolation_strictly_isolates_scopes() {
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

        let p1_hits = search(&db, 1, "D-KELM PZ7W068", None).unwrap();
        assert_eq!(
            p1_hits.iter().map(|h| h.note).collect::<Vec<_>>(),
            vec![10]
        );

        let p2_hits = search(&db, 2, "D-KELM PZ7W068", None).unwrap();
        let p2_notes: Vec<i64> = p2_hits.iter().map(|h| h.note).collect();
        assert!(p2_notes.contains(&20));
        assert!(p2_notes.contains(&21));
        assert!(!p2_notes.contains(&10));

        assert!(search(&db, 3, "D-KELM", None).unwrap().is_empty());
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
}
