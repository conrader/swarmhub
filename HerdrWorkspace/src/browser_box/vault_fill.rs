//! Blind Browser Box <-> Vault password generation and CDP password-field filling.
//!
//! Security properties:
//! - Passwords are generated server-side in Rust using `ring::rand::SystemRandom` with unbiased
//!   rejection sampling, guaranteed to satisfy every requested character class.
//! - Generated passwords and authorized Vault secrets are NEVER returned in MCP tool outputs,
//!   NEVER logged, and NEVER echoed in error messages.
//! - Filling ONLY targets verified visible, enabled, non-readonly `<input type="password">`
//!   elements on `http://` or `https://` pages, dispatching native setter + React `_valueTracker`
//!   + `input`/`change`/`blur` events so SPA forms (React, Vue, AntD, etc.) recognize the input.

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const DEFAULT_PASSWORD_LENGTH: usize = 20;
pub(crate) const MIN_PASSWORD_LENGTH: usize = 12;
pub(crate) const MAX_PASSWORD_LENGTH: usize = 64;

const UPPER_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const LOWER_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const DIGIT_CHARS: &[u8] = b"0123456789";
/// Web-form-safe default symbol alphabet (avoids quotes/backslashes/angle brackets that some
/// legacy signup validators reject, while remaining high-entropy).
pub(crate) const DEFAULT_SYMBOLS: &str = "!@#$%^&*-_=+";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PasswordSpec {
    pub(crate) length: usize,
    pub(crate) require_upper: bool,
    pub(crate) require_lower: bool,
    pub(crate) require_digit: bool,
    pub(crate) require_symbol: bool,
    pub(crate) symbols: Option<String>,
}

impl Default for PasswordSpec {
    fn default() -> Self {
        Self {
            length: DEFAULT_PASSWORD_LENGTH,
            require_upper: true,
            require_lower: true,
            require_digit: true,
            require_symbol: true,
            symbols: None,
        }
    }
}

/// Validates a custom symbol alphabet and returns its deduplicated characters.
fn validate_symbols(raw: &str) -> Result<Vec<char>, String> {
    if raw.is_empty() {
        return Err("Custom 'symbols' alphabet must not be empty.".into());
    }
    let mut out = Vec::new();
    for ch in raw.chars() {
        if !ch.is_ascii_graphic() {
            return Err(
                "Custom 'symbols' alphabet may only contain printable non-whitespace ASCII characters."
                    .into(),
            );
        }
        if !out.contains(&ch) {
            out.push(ch);
        }
    }
    if out.is_empty() {
        return Err("Custom 'symbols' alphabet must contain at least one valid character.".into());
    }
    Ok(out)
}

/// Unbiased uniform integer in `0..bound` using `SystemRandom` rejection sampling.
fn random_index(rng: &SystemRandom, bound: usize) -> Result<usize, String> {
    if bound == 0 {
        return Err("Password alphabet is empty.".into());
    }
    if bound == 1 {
        return Ok(0);
    }
    let bound_u64 = bound as u64;
    let limit = u64::MAX - (u64::MAX % bound_u64);
    let mut buf = [0u8; 8];
    loop {
        rng.fill(&mut buf)
            .map_err(|_| "System CSPRNG failed to generate random bytes.".to_string())?;
        let val = u64::from_le_bytes(buf);
        if val < limit {
            return Ok((val % bound_u64) as usize);
        }
    }
}

/// Generates a CSPRNG password guaranteed to satisfy every requested character class.
pub(crate) fn generate_password(spec: &PasswordSpec) -> Result<String, String> {
    let length = spec.length.clamp(MIN_PASSWORD_LENGTH, MAX_PASSWORD_LENGTH);
    let mut classes: Vec<Vec<char>> = Vec::with_capacity(4);
    if spec.require_upper {
        classes.push(UPPER_CHARS.iter().map(|&b| b as char).collect());
    }
    if spec.require_lower {
        classes.push(LOWER_CHARS.iter().map(|&b| b as char).collect());
    }
    if spec.require_digit {
        classes.push(DIGIT_CHARS.iter().map(|&b| b as char).collect());
    }
    if let Some(custom) = &spec.symbols {
        let validated = validate_symbols(custom)?;
        if spec.require_symbol {
            classes.push(validated);
        }
    } else if spec.require_symbol {
        classes.push(validate_symbols(DEFAULT_SYMBOLS)?);
    }

    if classes.is_empty() {
        return Err(
            "At least one character class (require_upper, require_lower, require_digit, or require_symbol) must be enabled."
                .into(),
        );
    }

    let mut pool: Vec<char> = Vec::new();
    for class in &classes {
        for &ch in class {
            if !pool.contains(&ch) {
                pool.push(ch);
            }
        }
    }
    if pool.is_empty() {
        return Err("Password character pool is empty.".into());
    }

    let rng = SystemRandom::new();
    let mut chars: Vec<char> = Vec::with_capacity(length);

    // Guarantee at least one character from every requested class.
    for class in &classes {
        let idx = random_index(&rng, class.len())?;
        chars.push(class[idx]);
    }

    // Fill the remaining slots uniformly from the combined alphabet.
    while chars.len() < length {
        let idx = random_index(&rng, pool.len())?;
        chars.push(pool[idx]);
    }

    // Unbiased Fisher-Yates shuffle.
    for i in (1..chars.len()).rev() {
        let j = random_index(&rng, i + 1)?;
        chars.swap(i, j);
    }

    Ok(chars.into_iter().collect())
}

/// Request sent to the Browser Box CDP coordinator to preflight or fill password input(s).
/// Custom `Debug` ensures `secret` is NEVER printed in logs or panics.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PasswordFillRequest {
    /// `None` performs a read-only preflight check (verifies origin and matching visible password
    /// fields without mutating the page); `Some(secret)` fills the matched visible password fields.
    pub(crate) secret: Option<String>,
    /// Optional explicit targets (CSS selector, element id, name, aria-ref, or 0-based index).
    /// When empty, targets all visible password inputs (or only empty ones when `only_empty` is true).
    pub(crate) refs: Vec<String>,
    /// When `refs` is empty: if `true`, only fills visible empty password inputs (e.g. signup
    /// Password + Confirm Password); if `false`, fills visible password inputs even if pre-populated.
    pub(crate) only_empty: bool,
    pub(crate) tab_index: Option<u64>,
    /// The site the preflight saw. On any other one nothing is filled: the page moved on, or another tab was reached.
    pub(crate) expected_origin: Option<String>,
}

impl std::fmt::Debug for PasswordFillRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordFillRequest")
            .field("has_secret", &self.secret.is_some())
            .field("refs", &self.refs)
            .field("only_empty", &self.only_empty)
            .field("tab_index", &self.tab_index)
            .field("expected_origin", &self.expected_origin)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PasswordFillOutcome {
    pub(crate) filled_count: usize,
    pub(crate) origin: String,
}

/// Scrubs any accidental occurrence of `secret` from an error message before returning it.
pub(crate) fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    let mut out = text.replace(secret, super::secrets::MASK);
    if let Ok(escaped) = serde_json::to_string(secret) {
        let inner = &escaped[1..escaped.len() - 1];
        if !inner.is_empty() && inner != secret {
            out = out.replace(inner, super::secrets::MASK);
        }
    }
    out
}

/// Builds the in-page JS expression evaluated via CDP `Runtime.evaluate` to verify and optionally
/// fill ONLY visible, enabled, non-readonly `<input type="password">` elements.
///
/// The expression catches all JS errors internally and NEVER returns or logs the secret value.
pub(crate) fn password_fill_expression(req: &PasswordFillRequest) -> String {
    let refs_json = serde_json::to_string(&req.refs).unwrap_or_else(|_| "[]".to_string());
    let expected_json = serde_json::to_string(&req.expected_origin).unwrap_or_else(|_| "\"\"".to_string());
    let only_empty_js = if req.only_empty { "true" } else { "false" };
    let secret_json = match &req.secret {
        Some(secret) => serde_json::to_string(secret)
            .unwrap_or_else(|_| "null".to_string())
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029"),
        None => "null".to_string(),
    };
    format!(
        r#"(() => {{
  try {{
    const _proto = String(window.location && window.location.protocol || '');
    const _origin = String(window.location && window.location.origin || '');
    if ((_proto !== 'http:' && _proto !== 'https:') || !_origin || _origin === 'null') {{
      return {{ ok: false, reason: 'unsupported_origin', origin: _origin, filledCount: 0 }};
    }}
    const _expected = {expected_json};
    if (_expected !== null && _origin !== _expected) {{
      return {{ ok: false, reason: 'origin_changed', detail: _expected, origin: _origin, filledCount: 0 }};
    }}
    function _isVisible(el) {{
      if (!el || el.nodeType !== 1 || el.disabled || el.readOnly) return false;
      if (el.hidden) return false;
      for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement) {{
        if (cur.hidden) return false;
        const st = window.getComputedStyle(cur);
        if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') === 0) {{
          return false;
        }}
      }}
      const rect = el.getBoundingClientRect();
      return rect.width > 4 && rect.height > 4;
    }}
    function _isVerifiedPasswordInput(el) {{
      return Boolean(
        el &&
        el.nodeType === 1 &&
        el.tagName === 'INPUT' &&
        String(el.type || '').toLowerCase() === 'password' &&
        _isVisible(el)
      );
    }}
    function _collectInputs(root, out) {{
      if (!root || !root.querySelectorAll) return;
      const all = root.querySelectorAll('*');
      for (const el of all) {{
        if (el.tagName === 'INPUT') out.push(el);
        if (el.shadowRoot) _collectInputs(el.shadowRoot, out);
      }}
    }}
    const _allInputs = [];
    _collectInputs(document, _allInputs);
    const _visiblePasswords = _allInputs.filter(_isVerifiedPasswordInput);
    const _refs = {refs_json};
    const _onlyEmpty = {only_empty_js};
    const _secret = {secret_json};
    let _targets = [];

    if (Array.isArray(_refs) && _refs.length > 0) {{
      const _seen = new Set();
      for (const rawRef of _refs) {{
        const r = String(rawRef || '').trim();
        if (!r) {{
          return {{ ok: false, reason: 'invalid_ref', origin: _origin, filledCount: 0 }};
        }}
        let matched = null;
        const byId = document.getElementById(r);
        if (byId) {{
          matched = byId;
        }} else {{
          let bySel = null;
          try {{ bySel = document.querySelector(r); }} catch {{}}
          if (bySel) {{
            matched = bySel;
          }} else {{
            const byAttr = _allInputs.find((el) =>
              (el.getAttribute && (el.getAttribute('aria-ref') === r || el.getAttribute('data-ref') === r)) ||
              (el.name && el.name === r) ||
              (el.id && el.id === r)
            );
            if (byAttr) {{
              matched = byAttr;
            }} else if (/^\d+$/.test(r)) {{
              const idx = Number(r);
              if (Number.isInteger(idx) && idx >= 0 && idx < _visiblePasswords.length) {{
                matched = _visiblePasswords[idx];
              }}
            }}
          }}
        }}
        if (!matched) {{
          return {{ ok: false, reason: 'ref_not_found', detail: r, origin: _origin, filledCount: 0 }};
        }}
        if (!_isVerifiedPasswordInput(matched)) {{
          return {{ ok: false, reason: 'not_password_input', detail: r, origin: _origin, filledCount: 0 }};
        }}
        if (!_seen.has(matched)) {{
          _seen.add(matched);
          _targets.push(matched);
        }}
      }}
    }} else {{
      if (_visiblePasswords.length === 0) {{
        return {{ ok: false, reason: 'no_password_field', origin: _origin, filledCount: 0 }};
      }}
      if (_onlyEmpty) {{
        _targets = _visiblePasswords.filter((el) => String(el.value || '').length === 0);
        if (_targets.length === 0) {{
          return {{ ok: false, reason: 'no_empty_password_field', origin: _origin, filledCount: 0 }};
        }}
      }} else {{
        _targets = _visiblePasswords;
      }}
    }}

    if (_secret === null) {{
      return {{ ok: true, origin: _origin, filledCount: _targets.length }};
    }}

    const _protoDesc = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value');
    const _nativeSetter = _protoDesc && typeof _protoDesc.set === 'function' ? _protoDesc.set : null;
    let _filled = 0;
    for (const el of _targets) {{
      if (!_isVerifiedPasswordInput(el)) {{
        return {{ ok: false, reason: 'not_password_input', origin: _origin, filledCount: _filled }};
      }}
      try {{ el.focus(); }} catch {{}}
      const _prev = el.value;
      const _tracker = el._valueTracker;
      if (_nativeSetter) {{
        _nativeSetter.call(el, _secret);
      }} else {{
        el.value = _secret;
      }}
      if (_tracker && typeof _tracker.setValue === 'function') {{
        try {{ _tracker.setValue(_prev === _secret ? '' : _prev); }} catch {{}}
      }}
      try {{
        el.dispatchEvent(new InputEvent('input', {{ bubbles: true, cancelable: true, inputType: 'insertText' }}));
      }} catch {{
        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
      }}
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
      el.dispatchEvent(new Event('blur', {{ bubbles: true }}));
      if (String(el.value || '').length === _secret.length && el.value === _secret) {{
        _filled += 1;
      }}
    }}
    if (_filled === 0) {{
      return {{ ok: false, reason: 'input_rejected', origin: _origin, filledCount: 0 }};
    }}
    return {{ ok: true, origin: _origin, filledCount: _filled }};
  }} catch {{
    return {{ ok: false, reason: 'eval_error', origin: '', filledCount: 0 }};
  }}
}})()"#
    )
}

/// Maps the structured JS result object from `password_fill_expression` into `Result<PasswordFillOutcome, String>`.
pub(crate) fn parse_fill_result(val: &Value) -> Result<PasswordFillOutcome, String> {
    let origin = val
        .get("origin")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let filled_count = val
        .get("filledCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if val.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(PasswordFillOutcome {
            filled_count,
            origin,
        });
    }
    let reason = val
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let detail = val.get("detail").and_then(Value::as_str).unwrap_or("");
    let msg = match reason {
        "unsupported_origin" => {
            "Passwords can only be filled on http:// or https:// pages.".to_string()
        }
        "origin_changed" => {
            format!("The tab is on {origin} now, not on {detail}, so nothing was filled. Check the page, then try again.")
        }
        "no_password_field" => {
            format!(
                "No visible password input (<input type=\"password\">) was found on {origin}. Navigate to the password step first."
            )
        }
        "no_empty_password_field" => {
            format!(
                "All visible password inputs on {origin} already contain a value. Clear them first or pass explicit refs."
            )
        }
        "not_password_input" => {
            if detail.is_empty() {
                "Refused to fill: target element is not a visible enabled <input type=\"password\">."
                    .to_string()
            } else {
                format!(
                    "Refused to fill target '{detail}': element is not a visible enabled <input type=\"password\">."
                )
            }
        }
        "ref_not_found" => {
            format!(
                "Target ref '{detail}' did not match any visible password input on {origin}."
            )
        }
        "invalid_ref" => "Each entry in 'refs' must be a non-empty string.".to_string(),
        "input_rejected" => {
            format!("The page on {origin} rejected the password input value.")
        }
        _ => format!("Could not fill password input on {origin} ({reason})."),
    };
    Err(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_password_satisfies_all_classes_and_length() {
        let spec = PasswordSpec::default();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let pw = generate_password(&spec).unwrap();
            assert_eq!(pw.chars().count(), DEFAULT_PASSWORD_LENGTH);
            assert!(pw.chars().any(|c| c.is_ascii_uppercase()), "{pw}");
            assert!(pw.chars().any(|c| c.is_ascii_lowercase()), "{pw}");
            assert!(pw.chars().any(|c| c.is_ascii_digit()), "{pw}");
            assert!(
                pw.chars().any(|c| DEFAULT_SYMBOLS.contains(c)),
                "expected symbol in {pw}"
            );
            assert!(seen.insert(pw), "CSPRNG should not repeat 20-char passwords");
        }
    }

    #[test]
    fn length_clamps_to_safe_bounds() {
        let short = generate_password(&PasswordSpec {
            length: 4,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(short.chars().count(), MIN_PASSWORD_LENGTH);

        let long = generate_password(&PasswordSpec {
            length: 200,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(long.chars().count(), MAX_PASSWORD_LENGTH);
    }

    #[test]
    fn custom_symbol_alphabet_and_disabled_classes_are_respected() {
        let pw = generate_password(&PasswordSpec {
            length: 16,
            require_upper: true,
            require_lower: false,
            require_digit: true,
            require_symbol: true,
            symbols: Some("@#$".into()),
        })
        .unwrap();
        assert_eq!(pw.chars().count(), 16);
        assert!(pw.chars().any(|c| c.is_ascii_uppercase()));
        assert!(!pw.chars().any(|c| c.is_ascii_lowercase()));
        assert!(pw.chars().any(|c| c.is_ascii_digit()));
        assert!(pw.chars().any(|c| "@#$".contains(c)));
        assert!(pw.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || "@#$".contains(c)));
    }

    #[test]
    fn invalid_or_empty_alphabets_are_rejected() {
        assert!(
            generate_password(&PasswordSpec {
                require_upper: false,
                require_lower: false,
                require_digit: false,
                require_symbol: false,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            generate_password(&PasswordSpec {
                symbols: Some("".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            generate_password(&PasswordSpec {
                symbols: Some("!@ \t".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            generate_password(&PasswordSpec {
                symbols: Some("€£".into()),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn password_fill_request_debug_never_prints_secret() {
        let req = PasswordFillRequest {
            secret: Some("SuperSecretPw!99".into()),
            refs: vec!["#pw".into()],
            only_empty: true,
            tab_index: None,
            expected_origin: None,
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("SuperSecretPw!99"), "{dbg}");
        assert!(dbg.contains("has_secret: true"), "{dbg}");
    }

    #[test]
    fn scrub_secret_removes_raw_and_json_escaped_forms() {
        let secret = "S\"ecret\\123!";
        let msg = format!("CDP error near {secret} and S\\\"ecret\\\\123!");
        let cleaned = scrub_secret(&msg, secret);
        assert!(!cleaned.contains("ecret"), "{cleaned}");
        assert!(cleaned.contains(super::super::secrets::MASK), "{cleaned}");
    }

    #[test]
    fn a_fill_is_locked_to_the_site_the_preflight_saw() {
        let mut req = PasswordFillRequest {
            secret: Some("SuperSecretPw!99".into()),
            refs: vec![],
            only_empty: false,
            tab_index: None,
            expected_origin: Some("https://accounts.example.com".into()),
        };
        let locked = password_fill_expression(&req);
        let check = locked.find("const _expected = \"https://accounts.example.com\";").expect("the site is checked");
        assert!(check < locked.find("SuperSecretPw!99").unwrap(), "before the secret is used");
        req.expected_origin = None;
        assert!(password_fill_expression(&req).contains("const _expected = null;"));

        let err = parse_fill_result(&serde_json::json!({
            "ok": false,
            "reason": "origin_changed",
            "detail": "https://accounts.example.com",
            "origin": "https://other.example.net",
            "filledCount": 0
        }))
        .unwrap_err();
        assert!(err.contains("https://other.example.net") && err.contains("nothing was filled"), "{err}");
    }

    #[test]
    fn parse_fill_result_maps_refusals_cleanly() {
        let err = parse_fill_result(&serde_json::json!({
            "ok": false,
            "reason": "not_password_input",
            "detail": "#email",
            "origin": "https://dev.mintegral.com",
            "filledCount": 0
        }))
        .unwrap_err();
        assert!(err.contains("#email") && err.contains("password"), "{err}");

        let ok = parse_fill_result(&serde_json::json!({
            "ok": true,
            "origin": "https://dev.mintegral.com",
            "filledCount": 2
        }))
        .unwrap();
        assert_eq!(ok.filled_count, 2);
        assert_eq!(ok.origin, "https://dev.mintegral.com");
    }
}
