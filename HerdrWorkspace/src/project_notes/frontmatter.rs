//! Lightweight YAML frontmatter parser and FTS/embedding metadata extractor
//! for Company Brain ICM v2 notes (Phase 2 item 5).

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Frontmatter {
    pub(crate) title: Option<String>,
    pub(crate) note_type: Option<String>,
    pub(crate) domain: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) updated: Option<String>,
    pub(crate) access_tier: Option<String>,
    pub(crate) truth_layer: Option<String>,
    pub(crate) owner: Vec<String>,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) aliases: Vec<String>,
    /// `archived:` or `superseded_by:` is set to something other than a "no" value.
    pub(crate) marked_outdated: bool,
}

/// Tag filter accepting either a single tag string or an array of tag strings.
/// Matching semantics: a note matches iff it contains ALL requested tags (case-insensitive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TagFilter {
    Single(String),
    Many(Vec<String>),
}

impl TagFilter {
    pub(crate) fn as_tags(&self) -> Vec<&str> {
        match self {
            Self::Single(s) => {
                let t = s.trim();
                if t.is_empty() { vec![] } else { vec![t] }
            }
            Self::Many(list) => list
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }
}

impl serde::Serialize for TagFilter {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Single(s) => serializer.serialize_str(s),
            Self::Many(list) => list.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for TagFilter {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TagFilterVisitor;

        impl<'de> serde::de::Visitor<'de> for TagFilterVisitor {
            type Value = TagFilter;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a tag string or an array of tag strings")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(TagFilter::Single(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(TagFilter::Single(v))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<String>()? {
                    items.push(item);
                }
                Ok(TagFilter::Many(items))
            }
        }

        deserializer.deserialize_any(TagFilterVisitor)
    }
}

/// Optional structured YAML frontmatter metadata filters for `note_search`, `note_context_pack`,
/// and `note_list`.
/// - `domain`, `type`, `status`, `owner`, `access_tier`: exact match (case-insensitive; for
///   `owner`, matches if any owner entry matches).
/// - `tags`: single tag or list of tags; matches when note has ALL requested tags (case-insensitive).
/// - `updated_after`: YYYY-MM-DD / ISO-8601 prefix comparison (`frontmatter.updated >= updated_after`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MetadataFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) domain: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub(crate) note_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<TagFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) updated_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) access_tier: Option<String>,
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn normalize_iso_cmp(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            't' => 'T',
            'z' => 'Z',
            other => other,
        })
        .collect()
}

fn valid_filter_text(s: &str, max_len: usize) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && s.chars().count() <= max_len && !s.contains('\0')
}

fn valid_iso_date_prefix(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() >= 4
        && trimmed.len() <= 64
        && trimmed.bytes().take(4).all(|b| b.is_ascii_digit())
        && trimmed.bytes().all(|b| {
            b.is_ascii_digit()
                || matches!(b, b'-' | b':' | b'T' | b't' | b'Z' | b'z' | b'+' | b'.' | b' ')
        })
}

impl MetadataFilter {
    pub(crate) fn is_empty(&self) -> bool {
        self.domain.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.note_type.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.status.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.owner.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.tags.as_ref().is_none_or(|t| t.as_tags().is_empty())
            && self
                .updated_after
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .access_tier
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        for (name, val) in [
            ("domain", &self.domain),
            ("type", &self.note_type),
            ("status", &self.status),
            ("owner", &self.owner),
            ("access_tier", &self.access_tier),
        ] {
            if let Some(v) = val
                && !valid_filter_text(v, 128)
            {
                return Err(format!("Invalid `{name}` metadata filter."));
            }
        }
        if let Some(ref tags) = self.tags {
            match tags {
                TagFilter::Single(s) => {
                    if !valid_filter_text(s, 64) {
                        return Err("Invalid `tags` metadata filter.".into());
                    }
                }
                TagFilter::Many(items) => {
                    if items.is_empty()
                        || items.len() > 16
                        || items.iter().any(|s| !valid_filter_text(s, 64))
                    {
                        return Err("Invalid `tags` metadata filter.".into());
                    }
                }
            }
        }
        if let Some(ref after) = self.updated_after
            && !valid_iso_date_prefix(after)
        {
            return Err("Invalid `updated_after` filter (use YYYY-MM-DD or ISO-8601 prefix).".into());
        }
        Ok(())
    }

    pub(crate) fn from_http_params(
        domain: Option<String>,
        note_type: Option<String>,
        status: Option<String>,
        owner: Option<String>,
        tags: Option<String>,
        updated_after: Option<String>,
        access_tier: Option<String>,
    ) -> Self {
        let non_empty = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        let parsed_tags = non_empty(tags).map(|raw| {
            let parts: Vec<String> = raw
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() == 1 {
                TagFilter::Single(parts.into_iter().next().unwrap_or_default())
            } else {
                TagFilter::Many(parts)
            }
        });
        Self {
            domain: non_empty(domain),
            note_type: non_empty(note_type),
            status: non_empty(status),
            owner: non_empty(owner),
            tags: parsed_tags,
            updated_after: non_empty(updated_after),
            access_tier: non_empty(access_tier),
        }
    }

    pub(crate) fn matches(&self, fm: &Frontmatter) -> bool {
        if let Some(want) = self.domain.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !fm.domain.as_deref().is_some_and(|v| eq_ci(v, want))
        {
            return false;
        }
        if let Some(want) = self
            .note_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !fm.note_type.as_deref().is_some_and(|v| eq_ci(v, want))
        {
            return false;
        }
        if let Some(want) = self.status.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !fm.status.as_deref().is_some_and(|v| eq_ci(v, want))
        {
            return false;
        }
        if let Some(want) = self.owner.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !fm.owner.iter().any(|o| eq_ci(o, want))
        {
            return false;
        }
        if let Some(ref tags) = self.tags {
            for want_tag in tags.as_tags() {
                if !fm.tags.iter().any(|t| eq_ci(t, want_tag)) {
                    return false;
                }
            }
        }
        if let Some(after) = self
            .updated_after
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let Some(ref updated) = fm.updated else {
                return false;
            };
            if normalize_iso_cmp(updated) < normalize_iso_cmp(after) {
                return false;
            }
        }
        if let Some(want) = self
            .access_tier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !fm.access_tier.as_deref().is_some_and(|v| eq_ci(v, want))
        {
            return false;
        }
        true
    }

    pub(crate) fn matches_body(&self, body: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        let fm = parse(body);
        self.matches(&fm)
    }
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
            "title" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.title = Some(v);
                }
            }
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
            "status" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.status = Some(v);
                }
            }
            "archived" | "superseded_by" => {
                let v = unquote_yaml_scalar(val_stripped).to_lowercase();
                out.marked_outdated |=
                    !matches!(v.as_str(), "" | "[]" | "null" | "~" | "none" | "no" | "false");
            }
            "updated" => {
                let v = unquote_yaml_scalar(val_stripped);
                if !v.is_empty() {
                    out.updated = Some(v);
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
    /// True when the note says it was archived or replaced: by `archived:`, `superseded_by:` or the
    /// first word of `status:` ("superseded by the 2026 plan" counts).
    pub(crate) fn is_outdated(&self) -> bool {
        self.marked_outdated
            || self.status.as_deref().is_some_and(|status| {
                let status = status.to_lowercase();
                let first = status
                    .split(|c: char| !c.is_alphanumeric())
                    .find(|word| !word.is_empty());
                matches!(
                    first,
                    Some(
                        "archive"
                            | "archived"
                            | "superseded"
                            | "obsolete"
                            | "deprecated"
                            | "outdated"
                            | "retired"
                    )
                )
            })
    }

    /// The day of `updated:` as `YYYY-MM-DD`, or `None` when it is missing or not an ISO date.
    pub(crate) fn updated_day(&self) -> Option<&str> {
        let day = self.updated.as_deref()?.trim().get(..10)?;
        day.bytes()
            .enumerate()
            .all(|(i, b)| if matches!(i, 4 | 7) { b == b'-' } else { b.is_ascii_digit() })
            .then_some(day)
    }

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

    #[test]
    fn metadata_filter_matches_all_structured_frontmatter_fields() {
        let body = "---\n\
title: \"Invoicing Policy\"\n\
type: \"policy\"\n\
domain: \"02-finance\"\n\
status: \"active\"\n\
updated: \"2026-12-18\"\n\
access_tier: \"internal-ops\"\n\
owner: [\"Leon\", \"Małgorzata\"]\n\
tags: [\"vat\", \"ksef\", \"Wypłaty\"]\n\
---\n\
Body text.\n";
        let fm = parse(body);
        assert_eq!(fm.status.as_deref(), Some("active"));
        assert_eq!(fm.updated.as_deref(), Some("2026-12-18"));

        let ok = MetadataFilter {
            domain: Some("02-FINANCE".into()),
            note_type: Some("Policy".into()),
            status: Some("ACTIVE".into()),
            owner: Some("małgorzata".into()),
            tags: Some(TagFilter::Many(vec!["KSEF".into(), "wypłaty".into()])),
            updated_after: Some("2026-12-01".into()),
            access_tier: Some("internal-ops".into()),
        };
        assert!(ok.validate().is_ok());
        assert!(ok.matches_body(body));

        let exact_date = MetadataFilter {
            updated_after: Some("2026-12-18".into()),
            ..Default::default()
        };
        assert!(exact_date.matches_body(body));

        let later_date = MetadataFilter {
            updated_after: Some("2026-12-19".into()),
            ..Default::default()
        };
        assert!(!later_date.matches_body(body));

        let single_tag = MetadataFilter {
            tags: Some(TagFilter::Single("vat".into())),
            ..Default::default()
        };
        assert!(single_tag.matches_body(body));

        let missing_tag = MetadataFilter {
            tags: Some(TagFilter::Many(vec!["vat".into(), "nonexistent".into()])),
            ..Default::default()
        };
        assert!(!missing_tag.matches_body(body));

        let wrong_tier = MetadataFilter {
            access_tier: Some("konrad-only".into()),
            ..Default::default()
        };
        assert!(!wrong_tier.matches_body(body));

        let no_fm = "# Plain note\nNo frontmatter here.";
        assert!(MetadataFilter::default().matches_body(no_fm));
        assert!(!exact_date.matches_body(no_fm));

        let bad_date = MetadataFilter {
            updated_after: Some("not-a-date".into()),
            ..Default::default()
        };
        assert!(bad_date.validate().is_err());
    }
}
