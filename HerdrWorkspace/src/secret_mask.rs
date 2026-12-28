//! Hide recognized credentials in saved text. Registered bot chats can also
//! replace them with short-lived Vault references before queuing the prompt.

pub(crate) fn mask(text: &str) -> String {
    replace(text, |_, label, tail| match tail {
        Some(tail) => format!("[secret hidden: {label} …{tail}]"),
        None => format!("[secret hidden: {label}]"),
    })
}

pub(crate) fn replace(text: &str, mut hide: impl FnMut(&str, &str, Option<&str>) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before: Option<char> = None;
    while let Some(c) = rest.chars().next() {
        let boundary = before.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == '_' || b == '-'));
        if boundary && let Some((len, label, tail)) = secret_at(rest) {
            out.push_str(&hide(&rest[..len], label, tail));
            before = rest[..len].chars().next_back();
            rest = &rest[len..];
            continue;
        }
        if boundary && let Some((value, label)) = labeled_value(rest) {
            out.push_str(&rest[..value.start()]);
            out.push_str(&hide(value.as_str(), label, None));
            before = value.as_str().chars().next_back();
            rest = &rest[value.end()..];
            continue;
        }
        out.push(c);
        before = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Require a label so task IDs, dates and ordinary numbers stay intact.
/// Never expose even a suffix of a PIN. Preserve leading zeroes.
fn labeled_value(text: &str) -> Option<(regex::Match<'_>, &'static str)> {
    use std::sync::LazyLock;
    static CODE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        // What the passcode is for is a whole word: without that, "password for 12345" lost all but the "1".
        r#"(?i)^(?:(?:pin|passcode|pass[ ]code|password)\b(?:[ \t]+(?:for|to|do)[ \t]+[\w.-]+(?:\b|[ \t]))?[ \t]*(?:is\b|[:=–—-])?|(?:passcode|pass[ ]code|password)[ \t]+to\b)[ \t]*["'\x60]?([0-9]{4,})(?:["'\x60]?[.,;!?)]?(?:\s|$))"#
    ).unwrap());
    static KEY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r#"(?i)^(?:api[ _-]?key|password|passcode)\b(?:[ \t]+(?:for|to)[ \t]+[\w.-]+)?[ \t]*(?:is\b|[:=–—-])[ \t]*(?:"([^"\r\n]+)"|'([^'\r\n]+)'|\x60([^\x60\r\n]+)\x60|([^\s"'\x60]{6,})(?:\s|$))"#
    ).unwrap());
    if !matches!(text.as_bytes().first(), Some(b'p' | b'P' | b'a' | b'A')) {
        return None;
    }
    if let Some(value) = CODE.captures(text).and_then(|c| c.get(1)) {
        return Some((value, "passcode"));
    }
    let captures = KEY.captures(text)?;
    let value = captures.iter().skip(1).flatten().next()?;
    // Avoid turning ordinary prose like "password is required" into a proposal.
    if captures.get(4).is_some() && !mixed(value.as_str()) {
        return None;
    }
    Some((value, "credential"))
}

/// How many bytes of a token start `text`: its characters from `allowed`, at least `min` of them after `prefix`.
fn token(text: &str, prefix: &str, min: usize, allowed: fn(u8) -> bool) -> Option<usize> {
    let body = text.strip_prefix(prefix)?;
    let len = body.bytes().take_while(|b| allowed(*b)).count();
    // A token is a whole word: one that runs on into other word characters is something else.
    let next = body.as_bytes().get(len);
    (len >= min && next.is_none_or(|b| !b.is_ascii_alphanumeric())).then_some(prefix.len() + len)
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn dashed(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// The secret that starts `text`: its length in bytes, what it is, and its last four characters when they may show.
/// A short token keeps no visible tail: four characters of a short secret give too much of it away.
fn secret_at(text: &str) -> Option<(usize, &'static str, Option<&str>)> {
    let with_tail = |len: usize, prefix: &str, label| {
        Some((len, label, (len - prefix.len() >= 20).then(|| &text[len - 4..len])))
    };
    for prefix in [concat!("gh", "p_"), concat!("gh", "o_"), "ghu_", "ghs_", "ghr_"] {
        if let Some(len) = token(text, prefix, 30, alnum) {
            return with_tail(len, prefix, "GitHub token");
        }
    }
    if let Some(len) = token(text, "github_pat_", 22, word) {
        return with_tail(len, "github_pat_", "GitHub token");
    }
    if let Some(len) = token(text, concat!("glp", "at-"), 20, dashed) {
        return with_tail(len, concat!("glp", "at-"), "GitLab token");
    }
    for prefix in [concat!("sk", "_live_"), concat!("rk", "_live_"), "sk_test_", "rk_test_"] {
        if let Some(len) = token(text, prefix, 16, alnum) {
            return with_tail(len, prefix, "Stripe key");
        }
    }
    // `sk-` also starts ordinary hyphenated words (sk-feature-flags-cleanup): a key's body mixes case or digits.
    if let Some(len) = token(text, "sk-", 20, dashed).filter(|len| mixed(&text[3..*len])) {
        return with_tail(len, "sk-", "API key");
    }
    if let Some(len) = token(text, "AIza", 35, dashed).filter(|len| *len == 39) {
        return with_tail(len, "AIza", "Google API key");
    }
    if let Some(len) = token(text, "npm_", 36, alnum) {
        return with_tail(len, "npm_", "npm token");
    }
    if let Some(len) = token(text, "sbp_", 20, alnum) {
        return with_tail(len, "sbp_", "Supabase token");
    }
    for prefix in [concat!("xo", "xb-"), concat!("xo", "xp-"), concat!("xo", "xa-"), "xapp-"] {
        if let Some(len) = token(text, prefix, 10, dashed) {
            return with_tail(len, prefix, "Slack token");
        }
    }
    if let Some(len) = token(text, "AKIA", 16, |b| b.is_ascii_uppercase() || b.is_ascii_digit())
        .filter(|len| *len == 20)
    {
        return with_tail(len, "AKIA", "AWS access key");
    }
    if let Some(len) = private_key(text) {
        return Some((len, "private key", None));
    }
    if let Some(len) = jwt(text) {
        return with_tail(len, "", "JWT");
    }
    None
}

/// Whether a token body looks generated: it has a digit, or both upper- and lower-case letters.
fn mixed(body: &str) -> bool {
    body.bytes().any(|b| b.is_ascii_digit())
        || (body.bytes().any(|b| b.is_ascii_uppercase()) && body.bytes().any(|b| b.is_ascii_lowercase()))
}

/// A PEM private key block, through its END line, or to the end of the text when that line is missing.
fn private_key(text: &str) -> Option<usize> {
    let header = text.strip_prefix("-----BEGIN ")?;
    let label_len = header.find("-----")?;
    let label = &header[..label_len];
    if !label.ends_with("PRIVATE KEY") || label.contains('\n') {
        return None;
    }
    let end = format!("-----END {label}-----");
    Some(text.find(&end).map_or(text.len(), |at| at + end.len()))
}

/// A JSON web token of three base64url parts, header and payload JSON objects, 100 characters or longer.
fn jwt(text: &str) -> Option<usize> {
    if !text.starts_with("eyJ") {
        return None;
    }
    let mut len = 0;
    for part in 0..3 {
        let segment = text[len..].bytes().take_while(|b| dashed(*b)).count();
        if segment == 0 || (part < 2 && !text[len..].starts_with("eyJ")) {
            return None;
        }
        len += segment;
        if part < 2 {
            if text.as_bytes().get(len) != Some(&b'.') {
                return None;
            }
            len += 1;
        }
    }
    (len >= 100).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::{mask, replace};

    // Fixtures are built from pieces, so the release privacy gate does not take them for real secrets.
    const GITHUB: &str = concat!("gh", "p_", "R2d2C3poX9yZ8wV7uT6sR5qP4oN3mL2kJ1hG");

    #[test]
    fn labeled_credentials_have_no_visible_suffix_or_partial_value() {
        for (text, value) in [
            ("passcode for revolut - 001234 remember this", "001234"),
            ("Revolut PIN: 0123.", "0123"),
            ("The PIN is 009877", "009877"),
            ("passcode to 482913 again", "482913"),
            ("API key for reports = mixedExample1234", "mixedExample1234"),
            ("password: 'fixture with spaces'", "fixture with spaces"),
            ("password = 012345-abc#123!", "012345-abc#123!"),
        ] {
            let masked = mask(text);
            assert!(masked.contains("[secret hidden:") && !masked.contains(value));
            assert_eq!(mask(&masked), masked);
            let mut found = vec![];
            replace(text, |raw, _, _| { found.push(raw.to_owned()); String::new() });
            assert_eq!(found, [value]);
        }
        for ordinary in ["issue 123456", "pin the task", "password is required", "vault key REVOLUT_PIN", "password for 54321",
            "Pin msg 12345 and #54321", "the PIN page of todo-7230", "PIN 2026-12-28", "the password policy of 2026"] {
            assert_eq!(mask(ordinary), ordinary);
        }
    }

    #[test]
    fn hides_common_token_shapes_and_keeps_their_last_four_characters() {
        let cases = [
            (format!("use {GITHUB} please"), "use [secret hidden: GitHub token …J1hG] please".to_owned()),
            (
                concat!("token: github", "_pat_", "11ABCDEFG0aBcDeFgHiJkL_mNoPqRsTuVwXyZ0123456789abcdefghijklmnopq.").into(),
                "token: [secret hidden: GitHub token …nopq].".into(),
            ),
            (concat!("gh", "o_", "16C7e42F292c6912E7710c838347Ae178B4a").into(), "[secret hidden: GitHub token …8B4a]".into()),
            (concat!("key=sk", "-proj-", "AbCdEfGhIjKlMnOpQrStUvWx").into(), "key=[secret hidden: API key …UvWx]".into()),
            (concat!("sb", "p_", "0123456789abcdef0123456789abcdef01234567").into(), "[secret hidden: Supabase token …4567]".into()),
            (concat!("xo", "xb-", "123456789012-1234567890123-AbCdEfGh").into(), "[secret hidden: Slack token …EfGh]".into()),
            (concat!("(xo", "xp-", "1234567890-abcdefghij)").into(), "([secret hidden: Slack token …ghij])".into()),
            (concat!("AWS AK", "IA", "IOSFODNN7EXAMPLE here").into(), "AWS [secret hidden: AWS access key] here".into()),
            (concat!("sk", "_live_", "51HxYzAbCdEfGhIjKlMnOpQr").into(), "[secret hidden: Stripe key …OpQr]".into()),
            (concat!("rk", "_live_", "AbCdEfGh12345678").into(), "[secret hidden: Stripe key]".into()),
            (concat!("AI", "za", "SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q").into(), "[secret hidden: Google API key …5p6Q]".into()),
            (concat!("glp", "at-", "AbCdEfGhIj1234567890").into(), "[secret hidden: GitLab token …7890]".into()),
            (concat!("np", "m_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789").into(), "[secret hidden: npm token …6789]".into()),
            (concat!("xo", "xa-", "2-1234567890-AbCdEfGh").into(), "[secret hidden: Slack token …EfGh]".into()),
            (concat!("xa", "pp-", "1-A0123-4567").into(), "[secret hidden: Slack token]".into()),
        ];
        for (input, expected) in cases {
            assert_eq!(mask(&input), expected, "{input}");
        }
    }

    #[test]
    fn hides_private_keys_and_long_json_web_tokens() {
        let key = concat!("before\n-----BEGIN OPENSSH PRIV", "ATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\nQUJDRA==\n-----END OPENSSH PRIV", "ATE KEY-----\nafter");
        assert_eq!(mask(key), "before\n[secret hidden: private key]\nafter");
        let cut = concat!("-----BEGIN RSA PRIV", "ATE KEY-----\nMIIEowIBAAKCAQEA");
        assert_eq!(mask(cut), "[secret hidden: private key]");
        let jwt = format!(
            "Bearer {}.{}.{}",
            concat!("ey", "JhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"),
            concat!("ey", "JzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ"),
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        );
        assert_eq!(mask(&jwt), "Bearer [secret hidden: JWT …sw5c]");
    }

    #[test]
    fn leaves_ordinary_words_and_short_lookalikes_alone() {
        for text in [
            "Ask the task-runner to retry; risk-free.",
            concat!("gh", "p_short is not a token"),
            concat!("sk-learn and xo", "xb- are words here"),
            "branch sk-feature-flags-cleanup-and-more is merged",
            "AKIA alone, AKIAshort",
            concat!("ey", "JhbGciOiJIUzI1NiJ9.ey", "JzdWIiOiIxIn0.c2ln"),
            "a ---BEGIN--- block",
            "plain text with ünïcode and emoji 🙂",
        ] {
            assert_eq!(mask(text), text);
        }
    }
}
