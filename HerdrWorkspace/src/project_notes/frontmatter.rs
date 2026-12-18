//! Lightweight YAML frontmatter parser and FTS/embedding metadata extractor
//! for Company Brain ICM v2 notes (Phase 2 item 5).

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Frontmatter {
    pub(crate) note_type: Option<String>,
    pub(crate) domain: Option<String>,
    pub(crate) access_tier: Option<String>,
    pub(crate) truth_layer: Option<String>,
    pub(crate) owner: Vec<String>,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) aliases: Vec<String>,
}

/// Folds Polish `ł` / `Ł` to ASCII `l` while preserving all other characters.
pub(crate) fn fold_polish_l(s: &str) -> String {
    if !s.contains(['ł', 'Ł']) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ł' | 'Ł' => out.push('l'),
            other => out.push(other),
        }
    }
    out
}

/// Splits leading YAML frontmatter (`---\n...\n---` or `...`) from `body`.
/// Returns `(frontmatter_yaml, body_start_byte_offset)` where `body_start_byte_offset`
/// is an exact UTF-8 byte offset into the original `body`.
pub(crate) fn split_frontmatter_offset(body: &str) -> (Option<&str>, usize) {
    let bom_len = if body.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let rest_after_bom = &body[bom_len..];
    let mut lines = rest_after_bom.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (None, 0);
    };
    if first.trim() != "---" {
        return (None, 0);
    }
    let fm_start = bom_len + first.len();
    let mut offset = fm_start;
    for line in lines {
        let t = line.trim();
        if t == "---" || t == "..." {
            let fm = &body[fm_start..offset];
            let body_start = offset + line.len();
            return (Some(fm), body_start);
        }
        offset += line.len();
    }
    (None, 0)
}

fn strip_yaml_inline_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return raw[..i].trim_end();
            }
            _ => {}
        }
    }
    raw.trim_end()
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = strip_yaml_inline_comment(raw).trim();
    if trimmed.len() >= 2 {
        if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return inner
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
                .trim()
                .to_owned();
        }
        if let Some(inner) = trimmed
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            return inner.replace("''", "'").trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn parse_yaml_flow_list(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    for ch in inner.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(ch);
            }
            ',' if !in_single && !in_double => {
                let val = unquote_yaml_scalar(&cur);
                if !val.is_empty() {
                    items.push(val);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let val = unquote_yaml_scalar(&cur);
    if !val.is_empty() {
        items.push(val);
    }
    items
}

fn push_unique(vec: &mut Vec<String>, val: String) {
    if !val.is_empty() && !vec.iter().any(|existing| existing.eq_ignore_ascii_case(&val)) {
        vec.push(val);
    }
}

/// Parses YAML frontmatter metadata from `body`. Returns default (empty) `Frontmatter` if absent.
pub(crate) fn parse(body: &str) -> Frontmatter {
    let (Some(fm), _) = split_frontmatter_offset(body) else {
        return Frontmatter::default();
    };
    let mut out = Frontmatter::default();
    #[derive(Clone, Copy)]
    enum ActiveList {
        Tags,
        Aliases,
        Owner,
    }
    let mut active: Option<ActiveList> = None;

    for raw_line in fm.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_indented = raw_line.starts_with([' ', '\t']);
        if let Some(list_kind) = active {
            if let Some(rest) = trimmed.strip_prefix('-')
                && (rest.is_empty() || rest.starts_with([' ', '\t']))
            {
                let val = unquote_yaml_scalar(rest.trim());
                match list_kind {
                    ActiveList::Tags => push_unique(&mut out.tags, val),
                    ActiveList::Aliases => push_unique(&mut out.aliases, val),
                    ActiveList::Owner => push_unique(&mut out.owner, val),
                }
                continue;
            }
            if !is_indented {
                active = None;
            } else {
                continue;
            }
        }
        if is_indented {
            continue;
        }
        let Some((key_raw, val_raw)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key_raw.trim().to_ascii_lowercase();
        let val_stripped = strip_yaml_inline_comment(val_raw.trim()).trim();

        let parse_list_or_scalar = |val: &str, target: &mut Vec<String>| -> bool {
            if val.is_empty() {
                return true;
            }
            if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                for item in parse_yaml_flow_list(inner) {
                    push_unique(target, item);
                }
            } else {
                let s = unquote_yaml_scalar(val);
                push_unique(target, s);
            }
            false
        };

        match key.as_str() {
            "tags" => {
                if parse_list_or_scalar(val_stripped, &mut out.tags) {
                    active = Some(ActiveList::Tags);
                }
            }
            "aliases" => {
                if parse_list_or_scalar(val_stripped, &mut out.aliases) {
                    active = Some(ActiveList::Aliases);
                }
            }
            "owner" => {
                if parse_list_or_scalar(val_stripped, &mut out.owner) {
                    active = Some(ActiveList::Owner);
                }
            }
            "type" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.note_type = Some(v);
                }
            }
            "domain" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.domain = Some(v);
                }
            }
            "access_tier" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.access_tier = Some(v);
                }
            }
            "truth_layer" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.truth_layer = Some(v);
                }
            }
            "description" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.description = Some(v);
                }
            }
            _ => {}
        }
    }
    out
}

impl Frontmatter {
    /// Builds the `meta` column text indexed into `note_fts` (parsed frontmatter values + `source_id`),
    /// with Polish `ł`/`Ł` folded to `l`.
    pub(crate) fn fts_meta_text(&self, source_id: Option<&str>) -> String {
        let mut parts: Vec<&str> = Vec::new();
        for t in &self.tags {
            parts.push(t.as_str());
        }
        for a in &self.aliases {
            parts.push(a.as_str());
        }
        if let Some(ref v) = self.domain {
            parts.push(v.as_str());
        }
        if let Some(ref v) = self.note_type {
            parts.push(v.as_str());
        }
        if let Some(ref v) = self.truth_layer {
            parts.push(v.as_str());
        }
        if let Some(ref v) = self.access_tier {
            parts.push(v.as_str());
        }
        for o in &self.owner {
            parts.push(o.as_str());
        }
        if let Some(ref v) = self.description {
            parts.push(v.as_str());
        }
        if let Some(src) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(src);
        }
        fold_polish_l(&parts.join(" "))
    }
}

/// Computes `(fts_title, fts_body, fts_meta)` ready for insertion into `note_fts`:
/// - Folds Polish `ł`/`Ł` -> `l` across all indexed fields.
/// - Strips raw YAML frontmatter block from `fts_body` (keeping clean prose).
/// - Indexes parsed `tags`, `aliases`, `domain`, `type`, `truth_layer`, `access_tier`,
///   `owner`, `description`, and `source_id` in `fts_meta`.
pub(crate) fn fts_fields(
    title: &str,
    body: &str,
    source_id: Option<&str>,
) -> (String, String, String) {
    let fm = parse(body);
    let (_, body_offset) = split_frontmatter_offset(body);
    let clean_body = if body_offset > 0 && !body[body_offset..].trim().is_empty() {
        &body[body_offset..]
    } else {
        body
    };
    (
        fold_polish_l(title),
        fold_polish_l(clean_body),
        fm.fts_meta_text(source_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_polish_l_only_folds_stroke_l() {
        assert_eq!(fold_polish_l("Łódź wypłaty zaległości"), "lódź wyplaty zaleglości");
        assert_eq!(fold_polish_l("plain ascii"), "plain ascii");
    }

    #[test]
    fn parses_flow_and_block_yaml_and_strips_raw_frontmatter_from_fts_body() {
        let body = "\u{feff}---\n\
# YAML header comment should be ignored\n\
domain: finanse\n\
type: sop # inline comment\n\
truth_layer: canonical\n\
access_tier: restricted\n\
owner:\n\
  - \"Michał Kowalski\"\n\
  - Anna\n\
tags: [wypłaty, 'zaległości', vat]\n\
aliases:\n\
  - lista płac\n\
  - rozliczenie kadrowe\n\
description: \"Procedura obsługi wypłat\"\n\
---\n\
## Procedura\n\
Treść procedury dla zespołu w Łodzi.\n";

        let fm = parse(body);
        assert_eq!(fm.domain.as_deref(), Some("finanse"));
        assert_eq!(fm.note_type.as_deref(), Some("sop"));
        assert_eq!(fm.truth_layer.as_deref(), Some("canonical"));
        assert_eq!(fm.access_tier.as_deref(), Some("restricted"));
        assert_eq!(fm.owner, vec!["Michał Kowalski", "Anna"]);
        assert_eq!(fm.tags, vec!["wypłaty", "zaległości", "vat"]);
        assert_eq!(fm.aliases, vec!["lista płac", "rozliczenie kadrowe"]);
        assert_eq!(fm.description.as_deref(), Some("Procedura obsługi wypłat"));

        let (fts_title, fts_body, fts_meta) = fts_fields(
            "Wypłaty w Łodzi",
            body,
            Some("06-sops/wyplaty-lodz.md"),
        );
        assert_eq!(fts_title, "Wyplaty w lodzi");
        assert!(fts_body.contains("Treść procedury dla zespolu w lodzi."));
        assert!(!fts_body.contains("truth_layer"));
        assert!(!fts_body.contains("access_tier"));
        assert!(!fts_body.contains("---"));

        for expected in [
            "wyplaty",
            "zaleglości",
            "vat",
            "lista plac",
            "rozliczenie kadrowe",
            "finanse",
            "sop",
            "canonical",
            "restricted",
            "Michal Kowalski",
            "Anna",
            "06-sops/wyplaty-lodz.md",
        ] {
            assert!(
                fts_meta.contains(expected),
                "expected '{expected}' in fts_meta: {fts_meta}"
            );
        }
    }

    #[test]
    fn split_frontmatter_handles_unclosed_and_absent_blocks() {
        assert_eq!(split_frontmatter_offset("# No frontmatter\nBody"), (None, 0));
        assert_eq!(split_frontmatter_offset("---\nunclosed: true\n"), (None, 0));
        let crlf = "---\r\ndomain: ops\r\n...\r\nBody line\r\n";
        let (fm, offset) = split_frontmatter_offset(crlf);
        assert_eq!(fm, Some("domain: ops\r\n"));
        assert_eq!(&crlf[offset..], "Body line\r\n");
    }
}
