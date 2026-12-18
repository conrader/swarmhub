//! Heading-aware Markdown chunker, content hashing, and H4 enclosing-section expansion
//! for Phase 2 (`2A` + `#3621` items 1 & 5).

use super::{
    frontmatter::{self, Frontmatter},
    secret_scan,
};
use sha2::{Digest, Sha256};

pub(crate) const TARGET_CHARS: usize = 1200;
pub(crate) const SPLIT_CHARS: usize = 1500;
pub(crate) const MAX_CHARS: usize = 1800;
pub(crate) const OVERLAP_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawChunk {
    pub(crate) heading: String,
    pub(crate) byte_start: usize,
    pub(crate) byte_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NoteChunk {
    pub(crate) chunk_index: usize,
    pub(crate) heading: String,
    pub(crate) text: String,
    pub(crate) byte_start: usize,
    pub(crate) byte_end: usize,
    pub(crate) embed_text: String,
    pub(crate) input_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeadingLine {
    pub(crate) level: usize,
    pub(crate) text: String,
    pub(crate) byte_start: usize,
}

/// Computes `sha256(model || '\0' || wrapped_chunk_text)` as lowercase hex.
pub(crate) fn chunk_input_hash(model: &str, wrapped_chunk_text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(model.as_bytes());
    hasher.update(b"\0");
    hasher.update(wrapped_chunk_text.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Formats the wrapped chunk text passed to the embedder (`bge-m3` is symmetric — no query/passage prefix).
/// Includes parsed frontmatter `domain`, `tags`, and `aliases` when present.
pub(crate) fn format_embed_text(
    title: &str,
    slug_or_source_id: Option<&str>,
    heading: &str,
    chunk_body: &str,
    meta: Option<&Frontmatter>,
) -> String {
    let slug = slug_or_source_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(title);
    let head = if heading.trim().is_empty() {
        title.trim()
    } else {
        heading.trim()
    };
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(fm) = meta {
        if let Some(ref domain) = fm.domain {
            if !domain.trim().is_empty() {
                meta_parts.push(format!("Domain: {}", domain.trim()));
            }
        }
        if !fm.tags.is_empty() {
            meta_parts.push(format!("Tags: {}", fm.tags.join(", ")));
        }
        if !fm.aliases.is_empty() {
            meta_parts.push(format!("Aliases: {}", fm.aliases.join(", ")));
        }
    }
    if meta_parts.is_empty() {
        format!("{} ({}) > {}\n\n{}", title.trim(), slug, head, chunk_body.trim())
    } else {
        format!(
            "{} ({}) > {}\n{}\n\n{}",
            title.trim(),
            slug,
            head,
            meta_parts.join(" | "),
            chunk_body.trim()
        )
    }
}

fn is_fence_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// Parses an ATX heading line (`^#{1,6}[ \t]+(.+?)[ \t]*#*[ \t]*$`).
fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let bytes = line.as_bytes();
    let mut level = 0usize;
    while level < bytes.len() && level < 6 && bytes[level] == b'#' {
        level += 1;
    }
    if level == 0 || level >= bytes.len() {
        return None;
    }
    if !matches!(bytes[level], b' ' | b'\t') {
        return None;
    }
    let rest = line[level..].trim_start_matches([' ', '\t']);
    let rest = rest.trim_end_matches([' ', '\t']);
    let rest = rest.trim_end_matches('#').trim_end_matches([' ', '\t']);
    if rest.is_empty() {
        return None;
    }
    Some((level, rest.to_owned()))
}

/// Iterates lines of `text` returning `(byte_start, byte_end, line_slice)` including line endings.
fn lines_with_offsets(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            let end = idx + 1;
            out.push((start, end, &text[start..end]));
            start = end;
        }
    }
    if start < text.len() {
        out.push((start, text.len(), &text[start..]));
    }
    out
}

/// Returns all ATX headings outside fenced code blocks and YAML frontmatter with their exact byte starts.
pub(crate) fn parse_headings(text: &str) -> Vec<HeadingLine> {
    let (_, fm_end) = frontmatter::split_frontmatter_offset(text);
    let mut out = Vec::new();
    let mut fence = false;
    for (start, _end, line) in lines_with_offsets(text) {
        if start < fm_end {
            continue;
        }
        if is_fence_line(line) {
            fence = !fence;
            continue;
        }
        if !fence
            && let Some((level, heading)) = parse_atx_heading(line)
        {
            out.push(HeadingLine {
                level,
                text: heading,
                byte_start: start,
            });
        }
    }
    out
}

/// Splits `body` into Markdown sections by ATX headings outside fenced code blocks,
/// maintaining a heading breadcrumb (`Parent > Child`) for nested headings and skipping
/// leading YAML frontmatter when non-empty prose follows.
fn sections(body: &str) -> Vec<(String, usize, usize)> {
    let (_, fm_end) = frontmatter::split_frontmatter_offset(body);
    let body_start = if fm_end > 0 && !body[fm_end..].trim().is_empty() {
        fm_end
    } else {
        0
    };
    let mut out = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut current_heading = String::new();
    let mut start = body_start;
    let mut fence = false;

    for (line_start, _line_end, line) in lines_with_offsets(body) {
        if line_start < body_start {
            continue;
        }
        if is_fence_line(line) {
            fence = !fence;
            continue;
        }
        if !fence
            && let Some((level, heading_text)) = parse_atx_heading(line)
        {
            if !body[start..line_start].trim().is_empty() {
                out.push((current_heading.clone(), start, line_start));
            }
            while stack.last().is_some_and(|(lvl, _)| *lvl >= level) {
                stack.pop();
            }
            stack.push((level, heading_text));
            current_heading = stack
                .iter()
                .map(|(_, h)| h.as_str())
                .collect::<Vec<_>>()
                .join(" > ");
            start = line_start;
        }
    }
    if !body[start..].trim().is_empty() {
        out.push((current_heading, start, body.len()));
    }
    out
}

/// Splits a long section `[start, end)` into ~`SPLIT_CHARS` pieces cut at paragraph, line, or word
/// boundaries with `OVERLAP_CHARS` character overlap. Returns exact UTF-8 byte spans into `body`.
fn split_long_section(body: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let slice = &body[start..end];
    let mut char_offsets: Vec<usize> = slice.char_indices().map(|(i, _)| start + i).collect();
    char_offsets.push(end);
    let total = char_offsets.len() - 1;
    if total == 0 {
        return vec![];
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < total {
        let mut j = (i + SPLIT_CHARS).min(total);
        if j < total {
            let lo_idx = i + SPLIT_CHARS / 2;
            let lo_byte = char_offsets[lo_idx];
            let hi_byte = char_offsets[j];
            let window = &body[lo_byte..hi_byte];
            for sep in ["\n\n", "\n", " "] {
                if let Some(rel) = window.rfind(sep) {
                    let cut_byte = lo_byte + rel;
                    if cut_byte > char_offsets[i]
                        && let Ok(ci) = char_offsets.binary_search(&cut_byte)
                    {
                        j = ci;
                        break;
                    }
                }
            }
        }
        out.push((char_offsets[i], char_offsets[j]));
        if j >= total {
            break;
        }
        let k = j.saturating_sub(OVERLAP_CHARS).max(i + 1);
        let k_byte = char_offsets[k];
        let j_byte = char_offsets[j];
        let next_i = if let Some(rel) = body[k_byte..j_byte].find(' ') {
            let sp_byte = k_byte + rel + 1;
            char_offsets.binary_search(&sp_byte).unwrap_or(k)
        } else {
            k
        };
        i = next_i.max(i + 1);
    }
    out
}

/// Produces heading-aware chunks with exact UTF-8 `(byte_start, byte_end)` offsets into `body`,
/// merging small adjacent sections up to `TARGET_CHARS` (bounded by `MAX_CHARS`).
pub(crate) fn chunk_body(body: &str) -> Vec<RawChunk> {
    let mut pieces = Vec::new();
    for (heading, s, e) in sections(body) {
        let char_len = body[s..e].chars().count();
        let spans = if char_len <= MAX_CHARS {
            vec![(s, e)]
        } else {
            split_long_section(body, s, e)
        };
        for (byte_start, byte_end) in spans {
            pieces.push(RawChunk {
                heading: heading.clone(),
                byte_start,
                byte_end,
            });
        }
    }

    let mut out: Vec<RawChunk> = Vec::new();
    for p in pieces {
        if let Some(last) = out.last_mut() {
            let last_chars = body[last.byte_start..last.byte_end].chars().count();
            let p_chars = body[p.byte_start..p.byte_end].chars().count();
            let merged_chars = body[last.byte_start..p.byte_end].chars().count();
            let same_or_small = last.heading == p.heading || last.heading.is_empty() || p_chars < TARGET_CHARS;
            if last.byte_end == p.byte_start
                && last_chars < TARGET_CHARS
                && merged_chars <= MAX_CHARS
                && same_or_small
            {
                if last.heading.is_empty() && !p.heading.is_empty() {
                    last.heading = p.heading;
                }
                last.byte_end = p.byte_end;
                continue;
            }
        }
        out.push(p);
    }
    out
}

/// Builds secret-free, content-addressed chunks ready for embedding and `note_chunk_vectors` storage.
/// Returns `(safe_chunks, skipped_secret_chunk_count)`.
pub(crate) fn build_note_chunks(
    title: &str,
    slug_or_source_id: Option<&str>,
    body: &str,
    model: &str,
) -> (Vec<NoteChunk>, usize) {
    let fm = frontmatter::parse(body);
    let page_hits = secret_scan::find(body);
    let mut safe = Vec::new();
    let mut skipped = 0usize;

    for raw in chunk_body(body) {
        let slice = &body[raw.byte_start..raw.byte_end];
        let overlaps_secret = page_hits
            .iter()
            .any(|h| h.start < raw.byte_end && h.end > raw.byte_start);
        if overlaps_secret || !secret_scan::find(slice).is_empty() {
            skipped += 1;
            continue;
        }
        let trimmed = slice.trim();
        if trimmed.is_empty() {
            continue;
        }
        let embed_text = format_embed_text(title, slug_or_source_id, &raw.heading, trimmed, Some(&fm));
        let input_hash = chunk_input_hash(model, &embed_text);
        let chunk_index = safe.len();
        safe.push(NoteChunk {
            chunk_index,
            heading: raw.heading,
            text: trimmed.to_owned(),
            byte_start: raw.byte_start,
            byte_end: raw.byte_end,
            embed_text,
            input_hash,
        });
    }
    (safe, skipped)
}

/// Expands a winning chunk span `(byte_start, byte_end)` to its enclosing ATX `##` section
/// (`#3621` item 5 / H4). If the span is outside any `##` section (unheaded note or preamble),
/// falls back to `±1` neighbor chunk using `chunks` (or in-memory `chunk_body(body)` if empty).
pub(crate) fn enclosing_section_span(
    body: &str,
    byte_start: usize,
    byte_end: usize,
    chunks: &[(usize, usize)],
) -> (usize, usize) {
    let clamped_start = clamp_char_boundary(body, byte_start);
    let clamped_end = clamp_char_boundary(body, byte_end).max(clamped_start);
    let headings = parse_headings(body);

    // Find enclosing ATX `##` section: the latest `##` (level 2) heading at or before `clamped_start`
    // that is not separated from `clamped_start` by an H1 (`#`) heading.
    let mut section_start: Option<usize> = None;
    let mut section_end: usize = body.len();
    for (idx, h) in headings.iter().enumerate() {
        if h.byte_start <= clamped_start {
            if h.level == 2 {
                section_start = Some(h.byte_start);
                // Section runs until the next level 1 or level 2 heading.
                section_end = headings[idx + 1..]
                    .iter()
                    .find(|next| next.level <= 2)
                    .map_or(body.len(), |next| next.byte_start);
            } else if h.level == 1 {
                // Entering a new H1 resets any prior H2 context.
                section_start = None;
            }
        } else {
            break;
        }
    }

    if let Some(s) = section_start {
        return (s, section_end.max(clamped_end).min(body.len()));
    }

    // Fallback: ±1 neighbor chunk span for unheaded content.
    let owned_chunks;
    let spans: &[(usize, usize)] = if chunks.is_empty() {
        owned_chunks = chunk_body(body)
            .into_iter()
            .map(|c| (c.byte_start, c.byte_end))
            .collect::<Vec<_>>();
        &owned_chunks
    } else {
        chunks
    };

    if spans.is_empty() {
        return (0, body.len());
    }

    let target_idx = spans
        .iter()
        .position(|&(s, e)| clamped_start < e && clamped_end > s)
        .or_else(|| {
            spans
                .iter()
                .position(|&(s, _)| s >= clamped_start)
                .map(|i| i.saturating_sub(1))
        })
        .unwrap_or(spans.len() - 1);

    let prev = target_idx.saturating_sub(1);
    let next = (target_idx + 1).min(spans.len() - 1);
    let start = clamp_char_boundary(body, spans[prev].0.min(clamped_start));
    let end = clamp_char_boundary(body, spans[next].1.max(clamped_end));
    (start, end)
}

/// Merges overlapping or adjacent `(byte_start, byte_end)` spans so chunk overlap never duplicates text.
pub(crate) fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

/// Allocates character budgets across ranked notes within `max_chars`, guaranteeing a per-note
/// minimum floor so lower-ranked hits still appear, then distributing leftover budget top-down.
pub(crate) fn allocate_pack_budgets(item_lengths: &[usize], max_chars: usize) -> Vec<usize> {
    let n = item_lengths.len();
    if n == 0 || max_chars == 0 {
        return vec![0; n];
    }
    let equal_share = max_chars / n;
    let per_note_floor = equal_share.clamp(120, 600).min(equal_share.max(1));

    let mut alloc = vec![0usize; n];
    let mut used = 0usize;

    // Pass 1: reserve up to `per_note_floor` for each note so lower-ranked hits are never starved.
    for (i, &len) in item_lengths.iter().enumerate() {
        if used >= max_chars {
            break;
        }
        let give = len.min(per_note_floor).min(max_chars - used);
        alloc[i] = give;
        used += give;
    }

    // Pass 2: distribute remaining budget top-down in rank order.
    let mut remaining = max_chars.saturating_sub(used);
    for (i, &len) in item_lengths.iter().enumerate() {
        if remaining == 0 {
            break;
        }
        let want = len.saturating_sub(alloc[i]);
        let extra = want.min(remaining);
        alloc[i] += extra;
        remaining -= extra;
    }

    alloc
}

/// Truncates `text` cleanly to at most `max_chars` characters on a whitespace boundary when possible.
pub(crate) fn truncate_clean(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let target = max_chars - 1;
    let mut end_byte = trimmed
        .char_indices()
        .nth(target)
        .map_or(trimmed.len(), |(i, _)| i);
    if let Some(ws) = trimmed[..end_byte].rfind(char::is_whitespace)
        && ws > end_byte / 2
    {
        end_byte = ws;
    }
    let mut out = trimmed[..end_byte].trim_end().to_owned();
    out.push('…');
    out
}

fn clamp_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_note_chunks_strips_yaml_frontmatter_and_injects_meta_into_embed_text() {
        let body = "---\n\
# comment inside frontmatter\n\
domain: finanse\n\
type: sop\n\
truth_layer: canonical\n\
tags: [wypłaty, ksef]\n\
aliases: [\"lista płac\", \"kadry\"]\n\
---\n\
## Procedura\n\
Krok pierwszy obsługi wypłat.\n";

        let (chunks, skipped) = build_note_chunks(
            "Obsługa wypłat",
            Some("06-sops/wyplaty.md"),
            body,
            "bge-m3",
        );
        assert_eq!(skipped, 0);
        assert_eq!(chunks.len(), 1);
        let c = &chunks[0];
        assert_eq!(c.heading, "Procedura");
        assert!(!c.text.contains("truth_layer"));
        assert!(!c.text.contains("---"));
        assert!(c.text.contains("Krok pierwszy obsługi wypłat."));
        assert_eq!(&body[c.byte_start..c.byte_end].trim(), &c.text);

        assert!(c.embed_text.contains("Domain: finanse"));
        assert!(c.embed_text.contains("Tags: wypłaty, ksef"));
        assert!(c.embed_text.contains("Aliases: lista płac, kadry"));
        assert!(!c.embed_text.contains("truth_layer"));
        assert!(!c.embed_text.contains("# comment inside frontmatter"));

        // Notes without frontmatter keep the exact original embed text format.
        let plain = format_embed_text("Title", Some("slug.md"), "Head", "Body", None);
        assert_eq!(plain, "Title (slug.md) > Head\n\nBody");
    }
}
