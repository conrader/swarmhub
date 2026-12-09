//! Deterministic secret-shaped value detector ported from `sb/lib/sbscan/secretscan.py`.
//!
//! Catches four families while preserving the exact stopword/placeholder allowlist to avoid
//! prose false positives:
//! - `kv`    — `pitch_password: x`, `api_key=x`, `hasło: x`, `pass: x`
//! - `free`  — `password Abc123`, `hasło Qwerty1` (requires secret-looking value)
//! - `pair`  — `credentials user X / password Y`, `login X / hasło Y`
//! - `token` — vendor token shapes (`eyJ...`, `sk-`, `ghp_`, `xox[baprs]-`, `EAA...`)
//!
//! Security invariant: `Hit` and `SecretViolation` NEVER store or echo the matched secret value.

use std::cmp::Reverse;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// The safe keyword or 3-char vendor prefix that triggered the hit — NEVER the secret value.
    pub(crate) key: String,
    /// One of `"kv"`, `"free"`, `"pair"`, `"token"`.
    pub(crate) kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretViolation {
    pub(crate) field: &'static str,
    pub(crate) line: usize,
    pub(crate) kind: &'static str,
    pub(crate) key: String,
}

impl SecretViolation {
    /// Human-readable refusal that reports rule kind, keyword, field, and line number,
    /// without ever echoing the matched secret value.
    pub(crate) fn safe_message(&self) -> String {
        format!(
            "Refused: secret-shaped value ({}) after '{}' in {} line {}. Remove or redact secrets before saving.",
            self.kind, self.key, self.field, self.line
        )
    }
}

const PLACEHOLDER_PREFIXES: &[&str] = &[
    "<", "%", "$", "{", "/", "~", "http", "…", "...", "*",
];

fn is_bare_keyword(lower: &str) -> bool {
    matches!(
        lower,
        "pass"
            | "pwd"
            | "password"
            | "passwords"
            | "passwd"
            | "hasło"
            | "haslo"
            | "token"
            | "tokens"
            | "secret"
            | "secrets"
            | "klucz"
            | "credential"
            | "credentials"
    )
}

fn is_stopword_token(lower: &str) -> bool {
    matches!(
        lower,
        "true"
            | "false"
            | "null"
            | "none"
            | "nil"
            | "yes"
            | "no"
            | "na"
            | "tbd"
            | "todo"
            | "empty"
            | "required"
            | "optional"
            | "unset"
            | "set"
            | "redacted"
            | "hidden"
            | "masked"
            | "stored"
            | "storage"
            | "store"
            | "manager"
            | "reset"
            | "recovery"
            | "recover"
            | "policy"
            | "change"
            | "changed"
            | "changes"
            | "protected"
            | "field"
            | "fields"
            | "hash"
            | "hashed"
            | "expired"
            | "expires"
            | "expiry"
            | "rotated"
            | "rotation"
            | "rotate"
            | "vault"
            | "sejf"
            | "sejfie"
            | "env"
            | "file"
            | "str"
            | "string"
            | "int"
            | "bool"
            | "any"
            | "value"
            | "values"
            | "placeholder"
            | "example"
            | "missing"
            | "ok"
            | "was"
            | "is"
            | "are"
            | "be"
            | "been"
            | "were"
            | "for"
            | "to"
            | "of"
            | "the"
            | "and"
            | "or"
            | "in"
            | "on"
            | "at"
            | "with"
            | "from"
            | "by"
            | "via"
            | "see"
            | "as"
            | "it"
            | "this"
            | "that"
            | "not"
            | "here"
            | "there"
            | "only"
            | "do"
            | "w"
            | "i"
            | "z"
            | "jest"
            | "nie"
            | "brak"
            | "został"
            | "zostało"
            | "została"
            | "zostały"
            | "dla"
            | "oraz"
            | "albo"
            | "lub"
            | "przez"
            | "menedżer"
            | "menedzer"
            | "menedżerze"
            | "menedzerze"
            | "zmiana"
            | "zmienić"
            | "resetu"
            | "login"
            | "logowania"
            | "user"
            | "username"
            | "użytkownik"
            | "uzytkownik"
            | "email"
            | "mail"
            | "unknown"
            | "unverified"
            | "nieznany"
            | "nieznane"
            | "nieznana"
            | "token"
            | "tokens"
            | "page"
    )
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn has_left_boundary(text: &str, pos: usize) -> bool {
    text[..pos]
        .chars()
        .next_back()
        .is_none_or(|c| !is_word_char(c) && c != '-')
}

fn has_right_word_boundary(text: &str, pos: usize) -> bool {
    text[pos..].chars().next().is_none_or(|c| !is_word_char(c))
}

fn is_open_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '„' | '“')
}

fn is_value_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '"' | '\'' | '„' | '”' | '“' | '`' | '‹' | ',' | ';' | ')' | ']' | '}' | '|'
        )
}

fn is_b64url_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_jwt_tail_char(b: u8) -> bool {
    is_b64url_char(b) || b == b'.'
}

fn is_all_upper(s: &str) -> bool {
    let mut has_cased = false;
    for c in s.chars() {
        if c.is_lowercase() {
            return false;
        }
        if c.is_uppercase() {
            has_cased = true;
        }
    }
    has_cased
}

/// Case-insensitive prefix match returning the exact byte length consumed in `text`.
/// Only intended for lowercase ASCII + Polish (`ł`, `ż`) pattern literals.
fn match_prefix_ci(text: &str, pat: &str) -> Option<usize> {
    let mut ti = text.char_indices();
    let mut consumed = 0usize;
    for pc in pat.chars() {
        let (_, tc) = ti.next()?;
        let eq = match pc {
            'ł' => tc == 'ł' || tc == 'Ł',
            'ż' => tc == 'ż' || tc == 'Ż',
            _ if pc.is_ascii() => tc.is_ascii() && tc.to_ascii_lowercase() == pc,
            _ => tc.to_lowercase().eq(pc.to_lowercase()),
        };
        if !eq {
            return None;
        }
        consumed += tc.len_utf8();
    }
    Some(consumed)
}

fn core_val(val: &str) -> &str {
    val.trim_matches(|c| {
        matches!(
            c,
            '"' | '\'' | '„' | '”' | '“' | '‚' | '’' | '(' | ')' | '[' | ']' | '<' | '>' | '*' | '_' | '`' | '~'
        )
    })
    .trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '…'))
    .trim_matches(|c| matches!(c, '*' | '_' | '`' | '~'))
}

fn starts_with_placeholder_prefix(s: &str) -> bool {
    PLACEHOLDER_PREFIXES.iter().any(|p| s.starts_with(p))
}

fn is_placeholder(val: &str) -> bool {
    let raw0 = val.trim_matches(|c| {
        matches!(
            c,
            '"' | '\'' | '„' | '”' | '“' | '‚' | '’' | '(' | ')' | '[' | ']'
        )
    });
    if starts_with_placeholder_prefix(raw0) {
        return true;
    }
    let raw_stripped = val
        .trim_matches(|c| {
            matches!(
                c,
                '"' | '\'' | '„' | '”' | '“' | '‚' | '’' | '(' | ')' | '[' | ']' | '{' | '}'
            )
        })
        .trim_start_matches(|c| matches!(c, '*' | '_' | '`' | '~'));
    starts_with_placeholder_prefix(raw_stripped)
}

fn is_stopword(val: &str) -> bool {
    let word: String = core_val(val)
        .chars()
        .filter(|c| is_word_char(*c))
        .flat_map(char::to_lowercase)
        .collect();
    word.is_empty() || is_stopword_token(&word)
}

fn looks_secret(val: &str) -> bool {
    let v = core_val(val);
    if v.chars().any(char::is_numeric) {
        return true;
    }
    if v.chars()
        .any(|c| !c.is_alphanumeric() && !matches!(c, '-' | '\'' | '’' | '…'))
    {
        return true;
    }
    v.chars().any(char::is_lowercase) && v.chars().skip(1).any(char::is_uppercase)
}

/// `^[A-Za-z_][\w.]*[\(\[]`
fn is_code_call_or_subscript(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    for c in chars {
        if c == '(' || c == '[' {
            return true;
        }
        if !(is_word_char(c) || c == '.') {
            return false;
        }
    }
    false
}

/// `^[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+$`
fn is_attribute_ref(s: &str) -> bool {
    let mut parts = s.split('.');
    let mut count = 0usize;
    for part in &mut parts {
        let mut chars = part.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !chars.all(is_word_char) {
            return false;
        }
        count += 1;
    }
    count >= 2
}

/// `^[\d.,_]+[kKmM]?$` with `len <= 9`
fn is_short_count(v: &str) -> bool {
    if v.chars().count() > 9 || v.is_empty() {
        return false;
    }
    let body = v
        .strip_suffix(['k', 'K', 'm', 'M'])
        .unwrap_or(v);
    !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '_'))
}

/// `^\d+/\d+%?$|^[0-9.,]+%$` with `len <= 11`
fn is_short_ratio_or_percent(v: &str) -> bool {
    if v.chars().count() > 11 || v.is_empty() {
        return false;
    }
    if let Some((lhs, rhs)) = v.split_once('/') {
        let rhs = rhs.strip_suffix('%').unwrap_or(rhs);
        return !lhs.is_empty()
            && !rhs.is_empty()
            && lhs.chars().all(|c| c.is_ascii_digit())
            && rhs.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(num) = v.strip_suffix('%') {
        return !num.is_empty()
            && num
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','));
    }
    false
}

fn kv_ok(val: &str) -> bool {
    if is_placeholder(val) {
        return false;
    }
    let unquoted = val.trim_matches(|c| matches!(c, '"' | '\'' | '„' | '”' | '“' | '‚' | '’'));
    if is_code_call_or_subscript(unquoted) {
        return false;
    }
    let v = core_val(val);
    if v.chars().count() < 4 || is_stopword(v) {
        return false;
    }
    if starts_with_placeholder_prefix(v) || v.starts_with("auto/") {
        return false;
    }
    if is_attribute_ref(v) || is_short_count(v) || is_short_ratio_or_percent(v) {
        return false;
    }
    true
}

fn trim_val_end(text: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        if let Some(c) = text[..end].chars().next_back()
            && matches!(c, '.' | ':')
        {
            end -= c.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn scan_value(text: &str, mut pos: usize) -> Option<(usize, usize)> {
    if let Some(c) = text[pos..].chars().next()
        && is_open_quote(c)
    {
        pos += c.len_utf8();
    }
    let val_start = pos;
    let mut val_end = pos;
    for (rel, c) in text[val_start..].char_indices() {
        if is_value_char(c) {
            val_end = val_start + rel + c.len_utf8();
        } else {
            break;
        }
    }
    (val_end > val_start).then_some((val_start, val_end))
}

/// Checks if `cand` matches `^(?:[A-Za-z_]*{_KEYWORD}(?:[_-]?key)?s?|pass)$` (case-insensitive).
fn matches_kv_key(cand: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "hasło",
        "haslo",
        "token",
        "secret",
        "api_key",
        "api-key",
        "apikey",
        "klucz",
        "credential",
    ];
    let lower = cand.to_lowercase();
    if lower == "pass" {
        return true;
    }
    let base_variants: [Option<&str>; 2] = [Some(lower.as_str()), lower.strip_suffix('s')];
    for base in base_variants.into_iter().flatten() {
        let key_variants: [Option<&str>; 4] = [
            Some(base),
            base.strip_suffix("_key"),
            base.strip_suffix("-key"),
            base.strip_suffix("key"),
        ];
        for k in key_variants.into_iter().flatten() {
            for kw in KEYWORDS {
                if let Some(prefix) = k.strip_suffix(kw)
                    && prefix.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn scan_kv(text: &str, hits: &mut Vec<Hit>) {
    for (sep, ch) in text.char_indices() {
        if ch != ':' && ch != '=' {
            continue;
        }
        // Walk left from `:` / `=` across `[ \t]*` and optional `**`.
        let mut left = sep;
        while left > 0 {
            let b = text.as_bytes()[left - 1];
            if b == b' ' || b == b'\t' {
                left -= 1;
            } else {
                break;
            }
        }
        let key_end = if left >= 2 && &text.as_bytes()[left - 2..left] == b"**" {
            left - 2
        } else {
            left
        };
        if key_end == 0 || !has_right_word_boundary(text, key_end) {
            continue;
        }
        // Walk left over candidate key chars (`\w` or `-`) to the left boundary.
        let mut key_start = key_end;
        for (idx, c) in text[..key_end].char_indices().rev() {
            if is_word_char(c) || c == '-' {
                key_start = idx;
            } else {
                break;
            }
        }
        if key_start == key_end || !has_left_boundary(text, key_start) {
            continue;
        }
        let raw_key = &text[key_start..key_end];
        if !matches_kv_key(raw_key) {
            continue;
        }

        // Walk right from `:` / `=` across `[ \t]*`, optional `**`, optional `[ \t]*`, then value.
        let mut right = sep + 1;
        while right < text.len() && matches!(text.as_bytes()[right], b' ' | b'\t') {
            right += 1;
        }
        if text[right..].starts_with("**") {
            right += 2;
            while right < text.len() && matches!(text.as_bytes()[right], b' ' | b'\t') {
                right += 1;
            }
        }
        let Some((val_start, val_end)) = scan_value(text, right) else {
            continue;
        };
        let val = &text[val_start..val_end];
        let key_lower = raw_key.to_lowercase();
        if is_bare_keyword(&key_lower) && !looks_secret(val) {
            continue;
        }
        if is_all_upper(raw_key)
            && text[key_end..val_start].contains(':')
            && !looks_secret(val)
        {
            continue;
        }
        if kv_ok(val) {
            let trimmed_end = trim_val_end(text, val_start, val_end);
            hits.push(Hit {
                start: val_start,
                end: trimmed_end,
                key: safe_key_label(raw_key),
                kind: "kv",
            });
        }
    }
}

fn scan_free(text: &str, hits: &mut Vec<Hit>) {
    const FREE_KEYS: &[&str] = &["password", "passwd", "hasło", "haslo"];
    for (i, c) in text.char_indices() {
        if !matches!(c, 'p' | 'P' | 'h' | 'H') || !has_left_boundary(text, i) {
            continue;
        }
        let rest = &text[i..];
        let matched = FREE_KEYS
            .iter()
            .find_map(|kw| match_prefix_ci(rest, kw).map(|len| (*kw, len)));
        let Some((kw, kw_len)) = matched else {
            continue;
        };
        let mut pos = i + kw_len;
        let ws_start = pos;
        while pos < text.len() && matches!(text.as_bytes()[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos == ws_start {
            continue;
        }
        let Some((val_start, val_end)) = scan_value(text, pos) else {
            continue;
        };
        let val = &text[val_start..val_end];
        if !is_placeholder(val)
            && core_val(val).chars().count() >= 6
            && !is_stopword(val)
            && looks_secret(val)
        {
            let trimmed_end = trim_val_end(text, val_start, val_end);
            hits.push(Hit {
                start: val_start,
                end: trimmed_end,
                key: kw.to_owned(),
                kind: "free",
            });
        }
    }
}

fn match_pair_after_lead(text: &str, pos: usize) -> Option<(usize, &'static str)> {
    const PAIR_KEYS: &[&str] = &["password", "passwd", "hasło", "haslo", "pass"];
    // Match username token: `[^\s/]+`
    let mut cur = pos;
    while let Some(c) = text[cur..].chars().next() {
        if c.is_whitespace() || c == '/' {
            break;
        }
        cur += c.len_utf8();
    }
    if cur == pos {
        return None;
    }
    // `[ \t]*/[ \t]*`
    while cur < text.len() && matches!(text.as_bytes()[cur], b' ' | b'\t') {
        cur += 1;
    }
    if cur >= text.len() || text.as_bytes()[cur] != b'/' {
        return None;
    }
    cur += 1;
    while cur < text.len() && matches!(text.as_bytes()[cur], b' ' | b'\t') {
        cur += 1;
    }
    // `(?P<key>password|passwd|has[lł]o|haslo|pass)(?![\w])`
    let (kw, kw_len) = PAIR_KEYS
        .iter()
        .find_map(|kw| match_prefix_ci(&text[cur..], kw).map(|len| (*kw, len)))?;
    cur += kw_len;
    if !has_right_word_boundary(text, cur) {
        return None;
    }
    // `(?:[ \t]*[:=])?[ \t]*`
    let mut sep_pos = cur;
    while sep_pos < text.len() && matches!(text.as_bytes()[sep_pos], b' ' | b'\t') {
        sep_pos += 1;
    }
    if sep_pos < text.len() && matches!(text.as_bytes()[sep_pos], b':' | b'=') {
        cur = sep_pos + 1;
        while cur < text.len() && matches!(text.as_bytes()[cur], b' ' | b'\t') {
            cur += 1;
        }
    } else {
        cur = sep_pos;
    }
    let (val_start, val_end) = scan_value(text, cur)?;
    let val = &text[val_start..val_end];
    if core_val(val).chars().count() >= 2 && !is_stopword(val) {
        let trimmed_end = trim_val_end(text, pos, val_end);
        Some((trimmed_end, kw))
    } else {
        None
    }
}

fn scan_pair(text: &str, hits: &mut Vec<Hit>) {
    const LEADS: &[&str] = &["dane logowania", "credentials", "credential", "login"];
    const USER_LABELS: &[&str] = &["username", "user", "login", "użytkownik", "uzytkownik"];

    for (i, c) in text.char_indices() {
        if !matches!(c, 'c' | 'C' | 'l' | 'L' | 'd' | 'D') || !has_left_boundary(text, i) {
            continue;
        }
        let rest = &text[i..];
        let Some(lead_len) = LEADS.iter().find_map(|l| match_prefix_ci(rest, l)) else {
            continue;
        };
        let lead_end = i + lead_len;
        let mut p = lead_end;
        while p < text.len() && matches!(text.as_bytes()[p], b' ' | b'\t' | b':') {
            p += 1;
        }
        if p == lead_end {
            continue;
        }
        // Try with optional user label first, then backtrack to without it.
        let mut matched = None;
        if let Some(ul_len) = USER_LABELS
            .iter()
            .find_map(|ul| match_prefix_ci(&text[p..], ul))
        {
            let mut after_ul = p + ul_len;
            let sep_start = after_ul;
            while after_ul < text.len() && matches!(text.as_bytes()[after_ul], b' ' | b'\t' | b':')
            {
                after_ul += 1;
            }
            if after_ul > sep_start {
                matched = match_pair_after_lead(text, after_ul);
            }
        }
        if matched.is_none() {
            matched = match_pair_after_lead(text, p);
        }
        if let Some((end, kw)) = matched {
            hits.push(Hit {
                start: lead_end,
                end,
                key: kw.to_owned(),
                kind: "pair",
            });
        }
    }
}

fn scan_tokens(text: &str, hits: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for (i, c) in text.char_indices() {
        if !matches!(c, 'e' | 's' | 'g' | 'x' | 'E') || !has_left_boundary(text, i) {
            continue;
        }
        let tail = &bytes[i..];
        // JWT: `eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_.-]*`
        if tail.starts_with(b"eyJ") {
            let mut j = 3;
            while j < tail.len() && is_b64url_char(tail[j]) {
                j += 1;
            }
            if j >= 13 && j < tail.len() && tail[j] == b'.' {
                j += 1;
                while j < tail.len() && is_jwt_tail_char(tail[j]) {
                    j += 1;
                }
                hits.push(Hit {
                    start: i,
                    end: i + j,
                    key: "eyJ".to_owned(),
                    kind: "token",
                });
                continue;
            }
        }
        // Vendor tokens: `(?:sk-|ghp_|xox[baprs]-|EAA)[A-Za-z0-9_-]{16,}`
        let prefix: Option<&[u8]> = if tail.starts_with(b"sk-") {
            Some(b"sk-")
        } else if tail.starts_with(b"ghp_") {
            Some(b"ghp_")
        } else if tail.starts_with(b"EAA") {
            Some(b"EAA")
        } else if tail.len() >= 5
            && &tail[..3] == b"xox"
            && matches!(tail[3], b'b' | b'a' | b'p' | b'r' | b's')
            && tail[4] == b'-'
        {
            Some(&tail[..5])
        } else {
            None
        };
        if let Some(pfx) = prefix {
            let mut j = pfx.len();
            while j < tail.len() && is_b64url_char(tail[j]) {
                j += 1;
            }
            if j - pfx.len() >= 16 {
                hits.push(Hit {
                    start: i,
                    end: i + j,
                    key: std::str::from_utf8(&pfx[..3]).unwrap_or("tok").to_owned(),
                    kind: "token",
                });
            }
        }
    }
}

fn safe_key_label(raw_key: &str) -> String {
    raw_key.chars().take(64).collect()
}

/// Returns every secret-shaped value span in `text`, leftmost first and non-overlapping.
pub(crate) fn find(text: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    scan_pair(text, &mut hits);
    scan_kv(text, &mut hits);
    scan_free(text, &mut hits);
    scan_tokens(text, &mut hits);
    hits.sort_by_key(|h| (h.start, Reverse(h.end)));
    let mut out: Vec<Hit> = Vec::with_capacity(hits.len());
    for h in hits {
        if out.last().is_some_and(|prev| h.start < prev.end) {
            continue;
        }
        out.push(h);
    }
    out
}

/// Replaces every detected secret-shaped span in `text` with `[REDACTED]`.
pub(crate) fn redact(text: &str) -> String {
    let hits = find(text);
    if hits.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for hit in hits {
        if hit.start >= cursor && hit.end <= text.len() && text.is_char_boundary(hit.start) && text.is_char_boundary(hit.end) {
            out.push_str(&text[cursor..hit.start]);
            out.push_str("[REDACTED]");
            cursor = hit.end;
        }
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

/// Scans `title`, `body`, and `source` for secret-shaped values, returning the first violation
/// with safe metadata only (field, 1-based line, rule kind, keyword/prefix — never the secret).
pub(crate) fn check_note(title: &str, body: &str, source: &str) -> Result<(), SecretViolation> {
    for (field, text) in [("title", title), ("body", body), ("source", source)] {
        if let Some(hit) = find(text).into_iter().next() {
            let line = text[..hit.start].bytes().filter(|&b| b == b'\n').count() + 1;
            return Err(SecretViolation {
                field,
                line,
                kind: hit.kind,
                key: hit.key,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_kv_free_pair_and_vendor_tokens_without_echoing_secrets() {
        let jwt = concat!("eyJ", "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123");
        let openai = concat!("sk-", "proj1234567890abcdef123456");
        let github = concat!("ghp_", "1234567890abcdef1234567890");
        let slack = concat!("xox", "b-1234567890abcdef123456");
        let meta = concat!("EAA", "1234567890abcdef1234567890");

        let cases = [
            ("pitch_password: SuperSecret99", "kv", "pitch_password", "SuperSecret99"),
            ("api_key=AbcDef123456", "kv", "api_key", "AbcDef123456"),
            ("hasło: TajneHaslo42!", "kv", "hasło", "TajneHaslo42!"),
            ("**accessToken**: ZxCvBn12345", "kv", "accessToken", "ZxCvBn12345"),
            ("password Abc12345", "free", "password", "Abc12345"),
            ("hasło Qwerty1!", "free", "hasło", "Qwerty1!"),
            ("credentials user alice / password sunflower", "pair", "password", "sunflower"),
            ("dane logowania użytkownik jan / hasło slonecznik", "pair", "hasło", "slonecznik"),
            (jwt, "token", "eyJ", "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"),
            (openai, "token", "sk-", "proj1234567890abcdef123456"),
            (github, "token", "ghp", "1234567890abcdef1234567890"),
            (slack, "token", "xox", "1234567890abcdef123456"),
            (meta, "token", "EAA", "1234567890abcdef1234567890"),
        ];

        for (input, expected_kind, expected_key, secret_fragment) in cases {
            let err = check_note("Clean title", input, "Manual").unwrap_err();
            assert_eq!(err.field, "body", "wrong field for input: {input}");
            assert_eq!(err.kind, expected_kind, "wrong kind for input: {input}");
            assert_eq!(err.key, expected_key, "wrong key for input: {input}");
            let msg = err.safe_message();
            assert!(
                !msg.contains(secret_fragment),
                "safe_message MUST NEVER echo secret fragment '{secret_fragment}': {msg}"
            );
        }
    }

    #[test]
    fn allows_benign_prose_placeholders_counts_and_slugs() {
        let benign = [
            "max_tokens: 4096",
            "tokens: 240",
            "prompt_tokens: 750_000",
            "PASS: 14/14",
            "pass: 100%",
            "api_key: <your-key-here>",
            "api_key: $OPENAI_API_KEY",
            "secret_key: ${SECRET_KEY}",
            "token: /etc/secrets/token",
            "password: ~/vault/pass",
            "api_key: https://example.com/docs",
            "password: os.environ.get('PW')",
            "secret: args.password",
            "tokens: unknown.**",
            "password: redacted",
            "password: stored in password manager",
            "hasło: brak",
            "Hasło: kampania reklamowa",
            "a real ingest pass: read every line",
            "TOKEN_LIMITS_MODE=enforce",
            "kluczowych: kilka uwag",
            "zgloszenia-de-cz-sk-bitelab-1234567890123456",
            "password manager setup guide",
            "hasło reklamowe firmy",
            "password: ‹stored in password manager›",
            "credentials user alice / password redacted",
            "api_key: auto/generated-path",
        ];

        for text in benign {
            let hits = find(text);
            assert!(
                hits.is_empty(),
                "false positive on benign text '{text}': {hits:?}"
            );
        }
    }

    #[test]
    fn reports_accurate_line_numbers_across_fields() {
        let title_err = check_note("api_key=TopSecret9999", "clean body", "manual").unwrap_err();
        assert_eq!(title_err.field, "title");
        assert_eq!(title_err.line, 1);

        let body_err =
            check_note("Clean", "line 1\nline 2\nhasło: Tajne9876\nline 4", "manual").unwrap_err();
        assert_eq!(body_err.field, "body");
        assert_eq!(body_err.line, 3);
        assert!(!body_err.safe_message().contains("Tajne9876"));

        let source_err =
            check_note("Clean", "clean body", "pitch_password=LeakedSource123").unwrap_err();
        assert_eq!(source_err.field, "source");
        assert_eq!(source_err.line, 1);
        assert!(!source_err.safe_message().contains("LeakedSource123"));
    }
}
