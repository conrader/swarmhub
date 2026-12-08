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

/// Checks whether the Phase 1 external-content FTS5 index (`unicode61 remove_diacritics 2`)
/// and its four lifecycle triggers are installed without the legacy content-duplicating schema.
fn has_fts(db: &Connection) -> rusqlite::Result<bool> {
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
        sql.contains("content='note_revisions'")
            && sql.contains("content_rowid='proposal'")
            && sql.contains("remove_diacritics 2")
    }))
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
            "DROP TRIGGER IF EXISTS note_fts_insert;
             DROP TRIGGER IF EXISTS note_fts_delete;
             DROP TRIGGER IF EXISTS note_fts_archive;
             DROP TRIGGER IF EXISTS note_fts_unarchive;
             DROP TRIGGER IF EXISTS note_fts_project_delete;",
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
    pub(super) title: String,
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
// `note_fts` columns: 0=project (UNINDEXED), 1=title (4x), 2=body (1x).
pub(super) const FTS_QUERY_SQL: &str = "WITH fts_hits AS MATERIALIZED (
       SELECT rowid AS proposal, bm25(note_fts, 0.0, 4.0, 1.0) AS rank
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

fn is_stopword(word: &str) -> bool {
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
                    // Keep internal dots in compound identifiers (e.g. `0.2.71`, `vps.ovh`),
                    // but stop before trailing sentence periods or repeated dots.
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
fn parse_terms(term: &str) -> Vec<String> {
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

/// SQLite's `unicode61 remove_diacritics 2` folds combining-mark diacritics (`ą ć ę ń ó ś ź ż`),
/// but Polish barred `ł`/`Ł` (U+0142/U+0141) has no NFD decomposition and stays distinct from `l`.
/// Expand `l`↔`ł` variants (up to 3 positions = at most 8 variants) so `hasło`↔`haslo` and
/// `zgłoszenia`↔`zgloszenia` match bidirectionally in FTS5 while keeping external-content storage.
fn fts_term_expr(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let positions: Vec<usize> = chars
        .iter()
        .enumerate()
        .filter_map(|(i, &c)| matches!(c, 'l' | 'L' | 'ł' | 'Ł').then_some(i))
        .collect();
    if positions.is_empty() {
        return fts_quote(token);
    }
    let mut variants = Vec::new();
    let mut seen = HashSet::new();
    if positions.len() <= 3 {
        let combos = 1usize << positions.len();
        for mask in 0..combos {
            let mut buf = chars.clone();
            for (bit, &pos) in positions.iter().enumerate() {
                buf[pos] = if (mask & (1 << bit)) != 0 { 'ł' } else { 'l' };
            }
            let s: String = buf.into_iter().collect();
            if seen.insert(s.to_lowercase()) {
                variants.push(fts_quote(&s));
            }
        }
    } else {
        let orig = token.to_owned();
        if seen.insert(orig.to_lowercase()) {
            variants.push(fts_quote(&orig));
        }
        let folded: String = chars
            .into_iter()
            .map(|c| match c {
                'ł' | 'Ł' => 'l',
                other => other,
            })
            .collect();
        if seen.insert(folded.to_lowercase()) {
            variants.push(fts_quote(&folded));
        }
    }
    if variants.len() == 1 {
        variants.pop().unwrap()
    } else {
        format!("({})", variants.join(" OR "))
    }
}

fn run_fts(db: &Connection, project: i64, query: &str) -> rusqlite::Result<Vec<FtsRow>> {
    let mut statement = db.prepare_cached(FTS_QUERY_SQL)?;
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
        if rows.len() >= 40 || fts_limit >= 20_000 {
            return Ok(rows);
        }
        // Only widen the global CTE cap when other projects saturated `LIMIT ?3`.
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

fn merge_fts_rows(
    hits: &mut Vec<i64>,
    seen_notes: &mut HashMap<i64, (i64, usize)>,
    rows: Vec<FtsRow>,
) {
    for row in rows {
        if let Some((prev_rev, idx)) = seen_notes.get_mut(&row.note) {
            if row.revision > *prev_rev {
                *prev_rev = row.revision;
                hits[*idx] = row.proposal;
            }
            continue;
        }
        if hits.len() >= 40 {
            break;
        }
        let idx = hits.len();
        seen_notes.insert(row.note, (row.revision, idx));
        hits.push(row.proposal);
    }
}

pub(super) fn lexical(db: &Connection, project: i64, term: &str) -> rusqlite::Result<Vec<i64>> {
    if term.is_empty() {
        return db
            .prepare(
                "SELECT proposal FROM current_project_notes WHERE project=?1 ORDER BY proposal DESC LIMIT 40",
            )?
            .query_map([project], |r| r.get(0))?
            .collect();
    }
    let parsed = parse_query_terms(term);
    if parsed.is_empty() {
        return Ok(vec![]);
    }
    if has_fts(db)? {
        let quoted: Vec<String> = parsed.iter().map(|t| fts_term_expr(&t.text)).collect();
        let and_query = quoted.join(" AND ");
        let mut hits = Vec::new();
        let mut seen_notes = HashMap::new();
        merge_fts_rows(&mut hits, &mut seen_notes, run_fts(db, project, &and_query)?);

        // Expand compound IDs (e.g. `vps-98fe3bb4` -> `"vps-98fe3bb4"`, `"vps"`, `"98fe3bb4"`).
        let mut expanded_and = Vec::new();
        let mut or_terms = Vec::new();
        let mut seen_or = HashSet::new();
        let mut has_compound = false;
        for t in &parsed {
            if seen_or.insert(t.text.to_lowercase()) {
                or_terms.push(fts_term_expr(&t.text));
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
                if seen_or.insert(sub.to_lowercase()) {
                    or_terms.push(fts_term_expr(&sub));
                }
            }
        }

        if has_compound && hits.len() < 10 {
            let sub_and_query = expanded_and.join(" AND ");
            if sub_and_query != and_query {
                merge_fts_rows(
                    &mut hits,
                    &mut seen_notes,
                    run_fts(db, project, &sub_and_query)?,
                );
            }
        }
        if or_terms.len() > 1 && hits.len() < 10 {
            let or_query = or_terms.join(" OR ");
            merge_fts_rows(&mut hits, &mut seen_notes, run_fts(db, project, &or_query)?);
        }
        return Ok(hits);
    }
    // Literal bound parameters only, even when a query contains SQL or FTS punctuation.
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
    let sql = format!(
        "SELECT proposal FROM current_project_notes WHERE project=? AND ({clauses}) ORDER BY proposal DESC LIMIT 40"
    );
    let values = std::iter::once(rusqlite::types::Value::Integer(project))
        .chain(fallback_terms.into_iter().map(rusqlite::types::Value::Text));
    db.prepare(&sql)?
        .query_map(rusqlite::params_from_iter(values), |r| r.get(0))?
        .collect()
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

fn fold_text(s: &str) -> String {
    s.chars().map(fold_diacritic).collect()
}

/// Builds a ~180-character query-centered snippet from `body`, handling Unicode and Polish
/// diacritics safely without touching SQLite's content table during FTS sorting.
fn query_snippet(body: &str, terms: &[String]) -> String {
    const WINDOW_CHARS: usize = 180;
    if body.is_empty() {
        return String::new();
    }
    let char_offsets: Vec<usize> = body.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_offsets.len();
    let fallback = || -> String {
        let end_byte = if total_chars > WINDOW_CHARS {
            char_offsets[WINDOW_CHARS]
        } else {
            body.len()
        };
        body[..end_byte].to_owned()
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

    // Collect match char-positions per term (capped per term to stay O(body) even on 128k notes).
    let mut all_positions: Vec<(usize, usize)> = Vec::new(); // (char_pos, term_idx)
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

    // Pick the candidate center maximizing distinct matched query terms inside WINDOW_CHARS.
    all_positions.sort_unstable_by_key(|&(pos, _)| pos);
    let mut best_center = all_positions[0].0;
    let mut best_distinct = 0usize;
    let half = WINDOW_CHARS / 2;
    for &(anchor, _) in &all_positions {
        let win_start = anchor.saturating_sub(half);
        let win_end = (win_start + WINDOW_CHARS).min(total_chars);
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
    let mut end_ch = (start_ch + WINDOW_CHARS).min(total_chars);
    if end_ch == total_chars {
        start_ch = total_chars.saturating_sub(WINDOW_CHARS);
    }

    // Snap boundaries to nearby whitespace so words aren't sliced mid-word.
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
    let mut snippet_terms = Vec::new();
    if ranked.is_empty() && explicit_id.is_none() {
        let parsed = parse_query_terms(term);
        let mut seen = HashSet::new();
        for t in &parsed {
            if seen.insert(t.text.to_lowercase()) {
                snippet_terms.push(t.text.clone());
            }
            if !t.quoted {
                for sub in compound_subparts(&t.text) {
                    if seen.insert(sub.to_lowercase()) {
                        snippet_terms.push(sub);
                    }
                }
            }
        }
        let words = lexical(db, project, term)?;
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
    let mut statement = db.prepare("SELECT note,revision,title,body,source,approved_ms,
        json_extract(provenance,'$.system'),json_extract(provenance,'$.record_id'),json_extract(provenance,'$.revision'),json_extract(provenance,'$.source_project')
        FROM current_project_notes WHERE project=?1 AND proposal=?2")?;
    let mut hits = vec![];
    for (id, ranking) in ranked {
        if let Some((mut hit, body)) = statement
            .query_row(params![project, id], |r| {
                let body: String = r.get(3)?;
                Ok((
                    Hit {
                        project,
                        note: r.get(0)?,
                        revision: r.get(1)?,
                        title: r.get(2)?,
                        snippet: String::new(),
                        source: r.get(4)?,
                        approved_ms: r.get(5)?,
                        source_system: r.get(6)?,
                        source_id: r.get(7)?,
                        source_revision: r.get(8)?,
                        source_project: r.get(9)?,
                        ranking,
                        vector_profile: model.map(|m| m.digest.clone()),
                    },
                    body,
                ))
            })
            .optional()?
        {
            hit.snippet = query_snippet(&body, &snippet_terms);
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
            "PRAGMA foreign_keys = ON;
             CREATE TABLE projects (id INTEGER PRIMARY KEY);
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
            .query_map(params!["\"turbine\"", 1_i64, 200_i64], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let joined = details.join(" | ");

        // Must scan note_fts via VIRTUAL TABLE INDEX inside MATERIALIZED CTE first.
        let fts_idx = details
            .iter()
            .position(|d| d.contains("note_fts") && d.contains("VIRTUAL TABLE INDEX"))
            .unwrap_or_else(|| panic!("expected note_fts VIRTUAL TABLE INDEX scan, got: {joined}"));

        // Must look up note_revisions (alias r) by INTEGER PRIMARY KEY, AFTER note_fts.
        let pk_idx = details
            .iter()
            .position(|d| d.contains("USING INTEGER PRIMARY KEY"))
            .unwrap_or_else(|| panic!("expected INTEGER PRIMARY KEY lookup on note_revisions, got: {joined}"));
        assert!(
            fts_idx < pk_idx,
            "note_fts must be scanned before note_revisions lookup, got: {joined}"
        );

        // Must NEVER scan note_revisions or current_project_notes as an outer table scan.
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
        insert_note(&db, 1, 1, 1, 1, "Storage hygiene", "External content body text");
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

        // ASCII query matches Polish diacritics including barred `ł` (`hasło`/`hasła` <-> `hasla`, `zgłoszenia` <-> `zgloszenia`, `Łodzi` <-> `lodzi`).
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
            let hits = search(&db, 1, query, None).unwrap();
            assert!(
                !hits.is_empty() && hits[0].note == expected_note,
                "Polish diacritic query '{query}' expected note {expected_note}, got: {:?}",
                hits.iter().map(|h| h.note).collect::<Vec<_>>()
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

        let hits = search(&db, 1, "vps-98fe3bb4", None).unwrap();
        let notes: Vec<i64> = hits.iter().map(|h| h.note).collect();
        assert_eq!(notes[0], 100, "exact compound ID must rank #1: {notes:?}");
        assert_eq!(
            notes[1], 101,
            "note matching both subparts 'vps' and '98fe3bb4' must rank #2: {notes:?}"
        );
        assert!(notes.contains(&102), "expected subpart match 102: {notes:?}");
        assert!(notes.contains(&103), "expected subpart match 103: {notes:?}");

        // Querying by subpart alone matches all notes containing that subpart.
        let sub_hits = search(&db, 1, "98fe3bb4", None).unwrap();
        let sub_notes: Vec<i64> = sub_hits.iter().map(|h| h.note).collect();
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

        // Saturate global top-200 in project 1 and verify project 2 still finds its match.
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
        let p2_docker = search(&db, 2, "docker", None).unwrap();
        assert_eq!(
            p2_docker.iter().map(|h| h.note).collect::<Vec<_>>(),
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
}
