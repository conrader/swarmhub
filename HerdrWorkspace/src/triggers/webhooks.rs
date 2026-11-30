//! Authenticated external webhook & alert ingress (GitHub webhooks, Sentry alerts, Slack events,
//! generic JSON alerts) with HMAC-SHA256 verification, payload secret redaction, and deduplication.

use axum::http::HeaderMap;
use ring::hmac;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SECRET_KEYS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "api_key",
    "apikey",
    "cookie",
    "private_key",
    "access_key",
];

/// Computes SHA-256 hex digest of a webhook signing secret for storage/comparison.
pub(crate) fn secret_digest(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verifies an incoming webhook request against the configured signing secret using either:
/// - `X-Hub-Signature-256: sha256=<hex>` (GitHub)
/// - `X-SwarmHub-Signature: sha256=<hex>` (generic)
/// - `Sentry-Hook-Signature: <hex>` (Sentry)
/// - `Authorization: Bearer <secret>` (direct shared secret fallback)
pub(crate) fn verify_signature(secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    if secret.trim().is_empty() {
        return false;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    for header_name in ["x-hub-signature-256", "x-swarmhub-signature", "sentry-hook-signature"] {
        if let Some(raw) = headers.get(header_name).and_then(|v| v.to_str().ok()) {
            let hex_sig = raw.trim().strip_prefix("sha256=").unwrap_or(raw.trim());
            if let Some(sig_bytes) = decode_hex(hex_sig) {
                return hmac::verify(&key, body, &sig_bytes).is_ok();
            }
            return false;
        }
    }
    if let Some(bearer) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return crate::token_matches(bearer.trim(), secret);
    }
    false
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Recursively redacts secret-looking fields and truncates oversized strings before handing a
/// webhook payload to an AI bot.
pub(crate) fn redact_payload(value: &Value, depth: usize) -> Value {
    if depth > 8 {
        return Value::String("[truncated]".into());
    }
    match value {
        Value::Object(map) => {
            let mut clean = serde_json::Map::new();
            for (k, v) in map.iter().take(64) {
                let lower = k.to_ascii_lowercase();
                if SECRET_KEYS.iter().any(|bad| lower.contains(bad)) {
                    clean.insert(k.clone(), Value::String("[redacted]".into()));
                } else {
                    clean.insert(k.clone(), redact_payload(v, depth + 1));
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(32)
                .map(|item| redact_payload(item, depth + 1))
                .collect(),
        ),
        Value::String(text) => {
            if text.chars().count() > 500 {
                let mut cut: String = text.chars().take(500).collect();
                cut.push('…');
                Value::String(cut)
            } else {
                Value::String(text.clone())
            }
        }
        other => other.clone(),
    }
}

/// Extracts a normalized `(dedupe_key, severity, summary)` from GitHub, Sentry, Slack, or generic JSON.
pub(crate) fn parse_event(headers: &HeaderMap, payload: &Value) -> (String, &'static str, String) {
    let gh_event = headers.get("x-github-event").and_then(|v| v.to_str().ok());
    let gh_delivery = headers.get("x-github-delivery").and_then(|v| v.to_str().ok());
    if let Some(event) = gh_event {
        let repo = payload
            .pointer("/repository/full_name")
            .and_then(Value::as_str)
            .unwrap_or("repo");
        let action = payload["action"].as_str().unwrap_or("");
        let dedupe = gh_delivery
            .map(|id| format!("gh:{event}:{id}"))
            .unwrap_or_else(|| format!("gh:{event}:{repo}:{action}"));
        let summary = format!("GitHub webhook `{event}` ({action}) on {repo}");
        return (dedupe, "normal", summary);
    }
    // Sentry alert shape
    if payload.get("event_id").is_some() || payload.pointer("/data/issue").is_some() {
        let issue_id = payload
            .pointer("/data/issue/id")
            .or_else(|| payload.get("event_id"))
            .and_then(Value::as_str)
            .unwrap_or("sentry");
        let title = payload
            .pointer("/data/issue/title")
            .or_else(|| payload.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Sentry alert");
        let level = payload
            .pointer("/data/issue/level")
            .or_else(|| payload.get("level"))
            .and_then(Value::as_str)
            .unwrap_or("error");
        let severity = if matches!(level, "fatal" | "error") {
            "urgent"
        } else {
            "normal"
        };
        return (
            format!("sentry:{issue_id}"),
            severity,
            format!("Sentry {level}: {title}"),
        );
    }
    // Generic JSON alert
    let summary = payload
        .get("summary")
        .or_else(|| payload.get("title"))
        .or_else(|| payload.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("External webhook alert")
        .chars()
        .take(300)
        .collect::<String>();
    let severity = match payload
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("normal")
        .to_ascii_lowercase()
        .as_str()
    {
        "urgent" | "critical" | "high" => "urgent",
        _ => "normal",
    };
    let dedupe = payload
        .get("dedupe_key")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let hash = secret_digest(&summary);
            format!("hook:{}", &hash[..16])
        });
    (dedupe, severity, summary)
}

pub(crate) fn redacted_json(payload: &Value) -> Value {
    if payload.is_null() {
        json!({})
    } else {
        redact_payload(payload, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_verification_redaction_and_event_parsing_work() {
        let secret = "super-secret-signing-key";
        let body = br#"{"title":"Payment worker crashed","severity":"critical","api_key":"sk-live-123","nested":{"password":"abc"}}"#;
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let tag = hmac::sign(&key, body);
        let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();

        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", format!("sha256={hex}").parse().unwrap());
        assert!(verify_signature(secret, &headers, body));
        assert!(!verify_signature("wrong-secret", &headers, body));

        let parsed: Value = serde_json::from_slice(body).unwrap();
        let clean = redacted_json(&parsed);
        assert_eq!(clean["api_key"], "[redacted]");
        assert_eq!(clean["nested"]["password"], "[redacted]");
        assert_eq!(clean["title"], "Payment worker crashed");

        let (dedupe, severity, summary) = parse_event(&HeaderMap::new(), &clean);
        assert_eq!(severity, "urgent");
        assert!(summary.contains("Payment worker crashed"));
        assert!(dedupe.starts_with("hook:"));
    }
}
