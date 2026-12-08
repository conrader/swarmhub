//! Bidirectional `[[wikilink]]` graph extraction, slug resolution, and hub dampening
//! (`2B` + `#3621` item 4).

use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// Smooth hub dampening factor (`#3621` item 4):
/// `hub_weight(deg) = 1.0 / (1.0 + ((deg.max(1) - 1) as f64 / 25.0).powi(2))`.
pub(crate) fn hub_weight(deg: usize) -> f64 {
    let d = (deg.max(1) - 1) as f64;
    1.0 / (1.0 + (d / 25.0).powi(2))
}

fn is_ignored_slug(slug: &str) -> bool {
    matches!(slug, "" | "index" | "log")
}

/// Extracts normalized unique `[[wikilink]]` target slugs from Markdown `body`, skipping
/// fenced code blocks (` ``` ` / `~~~`) and inline code spans (`` `...` ``).
pub(crate) fn extract_wikilinks(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut fence = false;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let cleaned = strip_inline_code(line);
        let bytes = cleaned.as_bytes();
        let mut i = 0usize;
        while i + 3 < bytes.len() {
            if bytes[i] == b'[' && bytes[i + 1] == b'[' {
                if let Some(rel_end) = cleaned[i + 2..].find("]]") {
                    let raw = &cleaned[i + 2..i + 2 + rel_end];
                    if !raw.contains('\n') && !raw.contains('[') {
                        // Strip optional `#section` and `|alias`.
                        let target = raw
                            .split(['#', '|'])
                            .next()
                            .unwrap_or("")
                            .trim()
                            .trim_matches(|c| matches!(c, '\'' | '"'));
                        let normalized = normalize_slug(target);
                        if !is_ignored_slug(&normalized) && seen.insert(normalized.clone()) {
                            out.push(normalized);
                        }
                    }
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

fn strip_inline_code(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_code = false;
    for ch in line.chars() {
        if ch == '`' {
            in_code = !in_code;
            out.push(' ');
        } else if !in_code {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn normalize_slug(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./");
    let lower = trimmed.to_lowercase();
    lower
        .strip_suffix(".md")
        .unwrap_or(&lower)
        .trim()
        .to_owned()
}

fn slug_stem(slug: &str) -> &str {
    slug.rsplit('/').next().unwrap_or(slug)
}

fn title_slug_variants(title: &str, source_id: Option<&str>) -> Vec<(String, bool)> {
    // Returns `(slug_key, is_project_priority)` pairs that resolve to this note.
    let mut keys = Vec::new();
    let title_norm = normalize_slug(title);
    if !is_ignored_slug(&title_norm) {
        keys.push((title_norm.clone(), false));
        let hyphenated = title_norm
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("-");
        if hyphenated != title_norm && !is_ignored_slug(&hyphenated) {
            keys.push((hyphenated, false));
        }
    }
    if let Some(src) = source_id {
        let lower = src.trim().to_lowercase();
        let is_project = lower.starts_with("wiki/projects/");
        let no_md = lower.strip_suffix(".md").unwrap_or(&lower);
        let no_wiki = no_md.strip_prefix("wiki/").unwrap_or(no_md);
        let stem = slug_stem(no_wiki);
        for cand in [no_md, no_wiki] {
            if !is_ignored_slug(cand) {
                keys.push((cand.to_owned(), is_project));
            }
        }
        if !is_ignored_slug(stem) {
            keys.push((stem.to_owned(), is_project));
        }
    }
    keys
}

/// Builds a slug -> `note_id` resolution map for all active notes in `project`.
fn build_slug_map(db: &Connection, project: i64) -> rusqlite::Result<HashMap<String, (i64, bool)>> {
    let mut stmt = db.prepare(
        "SELECT note, title, json_extract(provenance, '$.record_id')
         FROM current_project_notes
         WHERE project = ?1
         ORDER BY note ASC",
    )?;
    let mut rows = stmt.query([project])?;
    let mut map: HashMap<String, (i64, bool)> = HashMap::new();
    while let Some(r) = rows.next()? {
        let note: i64 = r.get(0)?;
        let title: String = r.get(1)?;
        let source_id: Option<String> = r.get(2)?;
        for (key, is_project) in title_slug_variants(&title, source_id.as_deref()) {
            match map.get(&key) {
                None => {
                    map.insert(key, (note, is_project));
                }
                Some(&(_, prev_is_project)) if is_project && !prev_is_project => {
                    map.insert(key, (note, true));
                }
                _ => {}
            }
        }
    }
    Ok(map)
}

fn resolve_target(
    slug_map: &HashMap<String, (i64, bool)>,
    from_note: i64,
    to_slug: &str,
) -> Option<i64> {
    let candidate = slug_map
        .get(to_slug)
        .or_else(|| {
            let no_wiki = to_slug.strip_prefix("wiki/").unwrap_or(to_slug);
            slug_map.get(no_wiki)
        })
        .or_else(|| {
            let stem = slug_stem(to_slug);
            (!is_ignored_slug(stem)).then(|| slug_map.get(stem)).flatten()
        })
        .map(|&(note, _)| note);
    candidate.filter(|&target| target != from_note)
}

pub(crate) fn has_links_table(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'note_links')",
        [],
        |r| r.get(0),
    )
}

/// Extracts and stores `note_links` for a newly published revision, replacing any links from
/// earlier revisions of the same note and resolving any existing dangling incoming links
/// in the same project that now point to this note.
pub(crate) fn sync_revision_links(
    db: &Connection,
    project: i64,
    proposal: i64,
    note: i64,
    title: &str,
    body: &str,
    source_id: Option<&str>,
) -> rusqlite::Result<()> {
    if !has_links_table(db)? {
        return Ok(());
    }
    let slug_map = build_slug_map(db, project)?;
    let slugs = extract_wikilinks(body);

    db.execute(
        "DELETE FROM note_links WHERE project = ?1 AND from_note = ?2",
        params![project, note],
    )?;

    {
        let mut insert = db.prepare(
            "INSERT OR REPLACE INTO note_links(project, from_proposal, from_note, to_slug, to_note)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for slug in slugs {
            let to_note = resolve_target(&slug_map, note, &slug);
            insert.execute(params![project, proposal, note, slug, to_note])?;
        }
    }

    // Resolve any previously dangling links in this project that match this note's slugs.
    let own_keys: Vec<String> = title_slug_variants(title, source_id)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    if !own_keys.is_empty() {
        let mut resolve_stmt = db.prepare(
            "UPDATE note_links SET to_note = ?3
             WHERE project = ?1 AND to_note IS NULL AND from_note <> ?3 AND to_slug = ?2",
        )?;
        for key in own_keys {
            resolve_stmt.execute(params![project, key, note])?;
        }
    }
    Ok(())
}

/// Re-extracts outgoing links and re-resolves incoming links when a note is unarchived.
pub(crate) fn sync_unarchived_note(
    db: &Connection,
    project: i64,
    note: i64,
) -> rusqlite::Result<()> {
    if !has_links_table(db)? {
        return Ok(());
    }
    let row: Option<(i64, String, String, Option<String>)> = db
        .query_row(
            "SELECT proposal, title, body, json_extract(provenance, '$.record_id')
             FROM current_project_notes
             WHERE project = ?1 AND note = ?2",
            params![project, note],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((proposal, title, body, source_id)) = row {
        sync_revision_links(db, project, proposal, note, &title, &body, source_id.as_deref())?;
    }
    Ok(())
}

/// Idempotently rebuilds `note_links` for all active notes in `project` (used on reindex/migration).
pub(crate) fn rebuild_project_links(db: &Connection, project: i64) -> rusqlite::Result<usize> {
    if !has_links_table(db)? {
        return Ok(0);
    }
    let slug_map = build_slug_map(db, project)?;
    let notes: Vec<(i64, i64, String)> = {
        let mut stmt = db.prepare(
            "SELECT proposal, note, body FROM current_project_notes WHERE project = ?1 ORDER BY note ASC",
        )?;
        stmt.query_map([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };

    db.execute("DELETE FROM note_links WHERE project = ?1", [project])?;
    let mut inserted = 0usize;
    {
        let mut insert = db.prepare(
            "INSERT OR REPLACE INTO note_links(project, from_proposal, from_note, to_slug, to_note)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (proposal, note, body) in notes {
            for slug in extract_wikilinks(&body) {
                let to_note = resolve_target(&slug_map, note, &slug);
                insert.execute(params![project, proposal, note, slug, to_note])?;
                inserted += 1;
            }
        }
    }
    Ok(inserted)
}

/// Backfills `note_links` across all projects that have active notes with wikilinks not yet indexed.
pub(crate) fn ensure_links_populated(db: &Connection) -> rusqlite::Result<()> {
    if !has_links_table(db)? {
        return Ok(());
    }
    let has_any_links: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_links LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    if has_any_links {
        return Ok(());
    }
    let projects: Vec<i64> = {
        let mut stmt = db.prepare(
            "SELECT DISTINCT project FROM current_project_notes WHERE instr(body, '[[') > 0",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for project in projects {
        rebuild_project_links(db, project)?;
    }
    Ok(())
}

/// Bidirectional 1-hop `[[wikilink]]` adjacency graph for a project.
#[derive(Default)]
pub(crate) struct ProjectGraph {
    neighbors: HashMap<i64, Vec<i64>>,
    degrees: HashMap<i64, usize>,
    in_degrees: HashMap<i64, usize>,
}

impl ProjectGraph {
    pub(crate) fn load(db: &Connection, project: i64) -> rusqlite::Result<Self> {
        if !has_links_table(db)? {
            return Ok(Self::default());
        }
        let mut out_map: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut in_map: HashMap<i64, Vec<i64>> = HashMap::new();

        let mut stmt = db.prepare(
            "SELECT l.from_note, l.to_note
             FROM note_links l
             JOIN current_project_notes src ON src.proposal = l.from_proposal
             WHERE l.project = ?1 AND l.to_note IS NOT NULL AND l.from_note <> l.to_note
             ORDER BY l.from_note ASC, l.to_note ASC",
        )?;
        let mut rows = stmt.query([project])?;
        while let Some(r) = rows.next()? {
            let from: i64 = r.get(0)?;
            let to: i64 = r.get(1)?;
            let ol = out_map.entry(from).or_default();
            if !ol.contains(&to) {
                ol.push(to);
            }
            let il = in_map.entry(to).or_default();
            if !il.contains(&from) {
                il.push(from);
            }
        }

        let mut all_nodes: HashSet<i64> = HashSet::new();
        all_nodes.extend(out_map.keys().copied());
        all_nodes.extend(in_map.keys().copied());

        let mut neighbors: HashMap<i64, Vec<i64>> = HashMap::with_capacity(all_nodes.len());
        let mut degrees: HashMap<i64, usize> = HashMap::with_capacity(all_nodes.len());
        let mut in_degrees: HashMap<i64, usize> = HashMap::with_capacity(in_map.len());

        for node in all_nodes {
            let mut merged = out_map.remove(&node).unwrap_or_default();
            if let Some(incoming) = in_map.remove(&node) {
                in_degrees.insert(node, incoming.len());
                for src in incoming {
                    if !merged.contains(&src) {
                        merged.push(src);
                    }
                }
            }
            degrees.insert(node, merged.len());
            neighbors.insert(node, merged);
        }

        // Order each node's neighbors by hub-dampened specificity (less hub-like first, tie-break by note ID).
        for list in neighbors.values_mut() {
            list.sort_by(|a, b| {
                let wa = hub_weight(degrees.get(a).copied().unwrap_or(1));
                let wb = hub_weight(degrees.get(b).copied().unwrap_or(1));
                wb.total_cmp(&wa).then_with(|| a.cmp(b))
            });
        }

        Ok(Self {
            neighbors,
            degrees,
            in_degrees,
        })
    }

    pub(crate) fn neighbors_of(&self, note: i64) -> &[i64] {
        self.neighbors.get(&note).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn degree(&self, note: i64) -> usize {
        self.degrees.get(&note).copied().unwrap_or(0)
    }

    pub(crate) fn in_degree(&self, note: i64) -> usize {
        self.in_degrees.get(&note).copied().unwrap_or(0)
    }

    pub(crate) fn top_links(&self, note: i64, max: usize) -> Vec<i64> {
        self.neighbors_of(note).iter().copied().take(max).collect()
    }
}
