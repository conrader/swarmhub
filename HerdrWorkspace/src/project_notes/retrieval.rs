use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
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

pub(super) fn lexical(db: &Connection, project: i64, term: &str) -> rusqlite::Result<Vec<i64>> {
    if term.is_empty() {
        return db.prepare("SELECT proposal FROM current_project_notes WHERE project=?1 ORDER BY proposal DESC LIMIT 40")?
            .query_map([project], |r|r.get(0))?.collect();
    }
    let tokens: Vec<_> = term
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(16)
        .collect();
    if tokens.is_empty() {
        return Ok(vec![]);
    }
    if has_fts(db)? {
        let terms = tokens
            .iter()
            .map(|w| format!("\"{w}\""))
            .collect::<Vec<_>>()
            .join(" OR ");
        let query = format!("scope:p{project} AND {{title body}}:({terms})");
        // FTS supplies matches and highlights. Each highlighted span adds two characters.
        // Fixed weights keep the ordering and cutoff independent of corpus statistics.
        return db.prepare("SELECT r.proposal FROM note_fts JOIN current_project_notes r ON r.proposal=note_fts.rowid
            WHERE note_fts MATCH ?1 AND r.project=?2
            ORDER BY 4*(length(highlight(note_fts,1,'+','+'))-length(note_fts.title))
                       + length(highlight(note_fts,2,'+','+'))-length(note_fts.body) DESC,
                     r.note ASC
            LIMIT 40")?
            .query_map(params![query,project], |r|r.get(0))?.collect();
    }
    // Literal bound parameters only, even when a query contains SQL or FTS punctuation.
    let clauses = vec!["instr(lower(title||' '||body),lower(?))>0"; tokens.len()].join(" OR ");
    let sql = format!(
        "SELECT proposal FROM current_project_notes WHERE project=? AND ({clauses}) ORDER BY proposal DESC LIMIT 40"
    );
    let values = std::iter::once(rusqlite::types::Value::Integer(project))
        .chain(tokens.into_iter().map(|w| w.to_owned().into()));
    db.prepare(&sql)?
        .query_map(rusqlite::params_from_iter(values), |r| r.get(0))?
        .collect()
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
    if ranked.is_empty() && explicit_id.is_none() {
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
    let mut statement = db.prepare("SELECT note,revision,title,substr(body,1,180),source,approved_ms,
        json_extract(provenance,'$.system'),json_extract(provenance,'$.record_id'),json_extract(provenance,'$.revision'),json_extract(provenance,'$.source_project')
        FROM current_project_notes WHERE project=?1 AND proposal=?2")?;
    let mut hits = vec![];
    for (id, ranking) in ranked {
        if let Some(hit) = statement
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
            hits.push(hit);
        }
    }
    Ok(hits)
}
