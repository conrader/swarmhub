//! Authenticated external webhook & alert ingress (GitHub, Sentry, Linear, PagerDuty, Microsoft
//! Teams outgoing webhooks, generic JSON alerts) with HMAC-SHA256 verification, payload secret
//! redaction, optional field filters, and deduplication.

use axum::http::HeaderMap;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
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

/// Linear rejects deliveries older than a minute; so does this ingress.
const LINEAR_MAX_AGE_MS: i64 = 60_000;

/// Verifies an incoming webhook request against the configured signing secret using either:
/// - `X-Hub-Signature-256: sha256=<hex>` (GitHub)
/// - `X-SwarmHub-Signature: sha256=<hex>` (generic)
/// - `Sentry-Hook-Signature: <hex>` (Sentry)
/// - `Linear-Signature: <hex>` (Linear; `webhookTimestamp` must be within a minute of `now_ms`)
/// - `X-PagerDuty-Signature: v1=<hex>[,v1=<hex>…]` (PagerDuty V3; any listed signature may match)
/// - `Authorization: HMAC <base64>` (Microsoft Teams outgoing webhook; the secret is the
///   base64 security token Teams shows, decoded to form the key)
/// - `Authorization: Bearer <secret>` (direct shared secret fallback)
///
/// All signatures are HMAC-SHA256 over the raw request body.
pub(crate) fn verify_signature(secret: &str, headers: &HeaderMap, body: &[u8], now_ms: i64) -> bool {
    if secret.trim().is_empty() {
        return false;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    // A signed body that carries a send time must be fresh, whichever header carries its
    // signature, so a captured delivery cannot be replayed under another scheme.
    if let Some(sent) = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|payload| payload.get("webhookTimestamp").cloned())
        && !sent
            .as_i64()
            .is_some_and(|sent| (now_ms - sent).abs() <= LINEAR_MAX_AGE_MS)
    {
        return false;
    }
    if let Some(raw) = header("linear-signature") {
        return decode_hex(raw).is_some_and(|sig| hmac::verify(&key, body, &sig).is_ok());
    }
    if let Some(raw) = header("x-pagerduty-signature") {
        return raw
            .split(',')
            .filter_map(|part| part.trim().strip_prefix("v1="))
            .filter_map(decode_hex)
            .any(|sig| hmac::verify(&key, body, &sig).is_ok());
    }
    if let Some(raw) = header(axum::http::header::AUTHORIZATION.as_str())
        && raw.len() > 5
        && raw[..5].eq_ignore_ascii_case("hmac ")
    {
        let Ok(token) = STANDARD.decode(secret.trim()) else {
            return false;
        };
        let Ok(sig) = STANDARD.decode(raw[5..].trim()) else {
            return false;
        };
        let teams_key = hmac::Key::new(hmac::HMAC_SHA256, &token);
        return hmac::verify(&teams_key, body, &sig).is_ok();
    }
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

/// One `field equals value` rule narrowing which deliveries wake the bot (dotted path into the
/// JSON body; numbers and booleans compare by their text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebhookFilter {
    pub field: String,
    pub equals: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebhookConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<WebhookFilter>,
    /// The senders this trigger acts on, by the event's `source` (a top-level `source` field, or a first
    /// summary line `source: X`). Empty: every source. Events from any other source are recorded as
    /// `ignored`: no turn, no note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_sources: Vec<String>,
}

pub(crate) fn validate_config(cfg: &WebhookConfig) -> Result<(), String> {
    if cfg.accept_sources.len() > 16 {
        return Err("A webhook trigger takes at most 16 accept_sources.".into());
    }
    if cfg.accept_sources.iter().any(|source| {
        let source = source.trim();
        source.is_empty() || source.chars().count() > 80 || source.chars().any(char::is_control)
    }) {
        return Err("Each accept_sources entry must be a source name of 1 to 80 plain characters, such as \"sb-codejob\".".into());
    }
    if cfg.filters.len() > 8 {
        return Err("A webhook trigger takes at most 8 filters.".into());
    }
    for rule in &cfg.filters {
        let path_ok = rule.field.len() <= 128
            && rule.field.split('.').count() <= 8
            && rule.field.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            });
        if !path_ok {
            return Err(format!(
                "Filter field `{}` must be a dotted path such as `data.team.key`.",
                rule.field
            ));
        }
        if rule.equals.trim().is_empty() || rule.equals.chars().count() > 160 {
            return Err("Each filter needs a value of 1 to 160 characters.".into());
        }
    }
    Ok(())
}

/// True when every filter matches. Paths may index arrays (`data.teams.0.summary`).
pub(crate) fn filters_match(filters: &[WebhookFilter], payload: &Value) -> bool {
    filters.iter().all(|rule| {
        let found = rule.field.split('.').try_fold(payload, |value, key| match value {
            Value::Object(map) => map.get(key),
            Value::Array(list) => key.parse::<usize>().ok().and_then(|i| list.get(i)),
            _ => None,
        });
        match found {
            Some(Value::String(text)) => text == &rule.equals,
            Some(Value::Number(n)) => n.to_string() == rule.equals,
            Some(Value::Bool(b)) => b.to_string() == rule.equals,
            _ => false,
        }
    })
}

/// Who sent an event: its explicit source, a summary source line, or a legacy job message source.
pub(crate) fn event_source(payload: &Value, summary: &str) -> Option<String> {
    fn first_line(text: &str) -> Option<&str> {
        let (key, value) = text.lines().next()?.trim().split_once(':')?;
        (key.trim().eq_ignore_ascii_case("source") && !value.trim().is_empty()).then(|| value.trim())
    }
    payload.get("source").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| first_line(summary))
        .or_else(|| {
            first_line(payload.get("message")?.as_str()?).filter(|source| is_codejob_source(source))
        })
        .map(str::to_owned)
}

pub(super) fn is_codejob_source(source: &str) -> bool {
    source.to_ascii_lowercase().starts_with("sb-codejob")
}

/// True when the trigger acts on events from `source`: it lists no sources, or this one (any letter case).
pub(crate) fn source_accepted(cfg: &WebhookConfig, source: Option<&str>) -> bool {
    cfg.accept_sources.is_empty()
        || source.is_some_and(|source| cfg.accept_sources.iter().any(|ok| ok.trim().eq_ignore_ascii_case(source)))
}

/// True when the delivery came from a Microsoft Teams outgoing webhook, which shows the
/// response body in the channel.
pub(crate) fn is_teams(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.len() > 5 && v[..5].eq_ignore_ascii_case("hmac "))
}

fn text_at<'a>(payload: &'a Value, pointer: &str) -> Option<&'a str> {
    payload.pointer(pointer).and_then(Value::as_str)
}

fn plain(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag && !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(limit).collect()
}

/// A readable summary for the GitHub events Grok Bot can trigger on: PRs, reviews, comments,
/// review threads, assignments and CI results.
fn github_summary(event: &str, action: &str, repo: &str, payload: &Value) -> (&'static str, String) {
    let number = payload
        .pointer("/pull_request/number")
        .or_else(|| payload.pointer("/issue/number"))
        .and_then(Value::as_u64)
        .map(|n| format!("#{n}"))
        .unwrap_or_default();
    let title = text_at(payload, "/pull_request/title")
        .or_else(|| text_at(payload, "/issue/title"))
        .map(|t| format!(" \"{}\"", plain(t, 120)))
        .unwrap_or_default();
    let who = |pointer: &str| text_at(payload, pointer).map(|l| format!(" by {}", plain(l, 40))).unwrap_or_default();
    let target = format!("{repo}{number}{title}");
    match event {
        "pull_request" => {
            let action = if action == "closed"
                && payload.pointer("/pull_request/merged").and_then(Value::as_bool) == Some(true)
            {
                "merged"
            } else {
                action
            };
            ("normal", format!("GitHub PR {action}: {target}{}", who("/sender/login")))
        }
        "pull_request_review" => {
            let state = text_at(payload, "/review/state").unwrap_or(action).to_ascii_lowercase();
            let state = match state.as_str() {
                "approved" => "approved".to_owned(),
                "changes_requested" => "changes requested".to_owned(),
                other => other.replace('_', " "),
            };
            ("normal", format!("GitHub review {state}: {target}{}", who("/review/user/login")))
        }
        "pull_request_review_comment" | "issue_comment" => (
            "normal",
            format!("GitHub comment {action}: {target}{}", who("/comment/user/login")),
        ),
        "pull_request_review_thread" => ("normal", format!("GitHub review thread {action}: {target}")),
        "issues" => ("normal", format!("GitHub issue {action}: {target}{}", who("/sender/login"))),
        "check_suite" | "workflow_run" | "check_run" => {
            let pointer = format!("/{event}");
            let conclusion = payload
                .pointer(&format!("{pointer}/conclusion"))
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let branch = payload
                .pointer(&format!("{pointer}/head_branch"))
                .and_then(Value::as_str)
                .map(|b| format!(" on {}", plain(b, 80)))
                .unwrap_or_default();
            let name = payload
                .pointer(&format!("{pointer}/name"))
                .and_then(Value::as_str)
                .map(|n| format!(" `{}`", plain(n, 80)))
                .unwrap_or_default();
            let severity = if matches!(conclusion, "failure" | "timed_out" | "startup_failure") {
                "urgent"
            } else {
                "normal"
            };
            (severity, format!("GitHub CI{name} {conclusion}: {repo}{branch}"))
        }
        _ => ("normal", format!("GitHub webhook `{event}` ({action}) on {repo}")),
    }
}

/// Extracts a normalized `(dedupe_key, severity, summary)` from GitHub, Linear, PagerDuty,
/// Teams, Sentry, or generic JSON.
pub(crate) fn parse_event(headers: &HeaderMap, payload: &Value) -> (String, &'static str, String) {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    // Linear: {action, type, data, url, webhookTimestamp}; `Linear-Delivery` identifies the payload.
    if header("linear-event").is_some() || payload.get("webhookTimestamp").is_some() {
        let kind = header("linear-event")
            .or_else(|| text_at(payload, "/type"))
            .unwrap_or("Event");
        let action = text_at(payload, "/action").unwrap_or("update");
        let entity = text_at(payload, "/data/identifier")
            .or_else(|| text_at(payload, "/data/id"))
            .unwrap_or("");
        let title = text_at(payload, "/data/title")
            .or_else(|| text_at(payload, "/data/name"))
            .or_else(|| text_at(payload, "/data/body"))
            .map(|t| plain(t, 160))
            .unwrap_or_default();
        // Delivery headers are not signed; key on the signed body only.
        let dedupe = format!("linear:{}", &secret_digest(&payload.to_string())[..24]);
        // Linear priority 1 is Urgent.
        let severity = if payload.pointer("/data/priority").and_then(Value::as_i64) == Some(1) {
            "urgent"
        } else {
            "normal"
        };
        let summary = format!("Linear {kind} {action}: {entity} {title}");
        return (dedupe, severity, summary.trim().to_owned());
    }
    // PagerDuty V3: {event: {id, event_type, resource_type, data}}.
    if let Some(event_type) = text_at(payload, "/event/event_type") {
        let id = text_at(payload, "/event/id").unwrap_or("");
        let title = text_at(payload, "/event/data/title")
            .or_else(|| text_at(payload, "/event/data/summary"))
            .map(|t| plain(t, 160))
            .unwrap_or_default();
        let service = text_at(payload, "/event/data/service/summary").unwrap_or("");
        let severity = if matches!(event_type, "incident.triggered" | "incident.escalated") {
            "urgent"
        } else {
            "normal"
        };
        let dedupe = if id.is_empty() {
            format!("pd:{event_type}:{}", &secret_digest(&payload.to_string())[..16])
        } else {
            format!("pd:{id}")
        };
        let mut summary = format!("PagerDuty {event_type}: {title}");
        if !service.is_empty() {
            summary.push_str(&format!(" ({service})"));
        }
        return (dedupe, severity, summary);
    }
    // Microsoft Teams outgoing webhook: a Bot Framework message activity.
    if is_teams(headers) && text_at(payload, "/type") == Some("message") {
        let from = text_at(payload, "/from/name").unwrap_or("someone");
        let text = text_at(payload, "/text").map(|t| plain(t, 240)).unwrap_or_default();
        let dedupe = text_at(payload, "/id")
            .map(|id| format!("teams:{id}"))
            .unwrap_or_else(|| format!("teams:{}", &secret_digest(&payload.to_string())[..16]));
        return (dedupe, "normal", format!("Teams message from {from}: {text}"));
    }
    let gh_event = header("x-github-event");
    if let Some(event) = gh_event {
        let repo = payload
            .pointer("/repository/full_name")
            .and_then(Value::as_str)
            .unwrap_or("repo");
        let action = payload["action"].as_str().unwrap_or("");
        // X-GitHub-Delivery is not signed; key on the signed body only.
        let dedupe = format!("gh:{action}:{}", &secret_digest(&payload.to_string())[..24]);
        let (severity, summary) = github_summary(event, action, repo, payload);
        return (dedupe, severity, summary);
    }
    // Sentry alert shape (integration platform: `Sentry-Hook-Resource` + {action, data.issue}).
    if payload.get("event_id").is_some() || payload.pointer("/data/issue").is_some() {
        let resource = header("sentry-hook-resource");
        let action = text_at(payload, "/action");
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
        let (dedupe, summary) = match (resource, action) {
            (Some(resource), Some(action)) => (
                // Request-ID and the resource header are not signed; key on the signed body.
                format!("sentry:{action}:{issue_id}:{}", &secret_digest(&payload.to_string())[..16]),
                format!("Sentry {resource} {action} ({level}): {title}"),
            ),
            _ => (format!("sentry:{issue_id}"), format!("Sentry {level}: {title}")),
        };
        // A resolved or archived issue is good news, not an alarm.
        let severity = if matches!(action, Some("resolved" | "archived")) {
            "normal"
        } else {
            severity
        };
        return (dedupe, severity, summary);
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
    fn only_legacy_codejob_messages_supply_a_source_when_summary_is_present() {
        let source = |message| event_source(&json!({"message": message}), "Run completed");
        assert_eq!(
            source("source: sb-codejob-watch\nJob completed").as_deref(),
            Some("sb-codejob-watch")
        );
        assert_eq!(source("source: whatsapp\nNew message"), None);
    }

    #[test]
    fn hmac_verification_redaction_and_event_parsing_work() {
        let secret = "super-secret-signing-key";
        let body = br#"{"title":"Payment worker crashed","severity":"critical","api_key":"sk-live-123","nested":{"password":"abc"}}"#;
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let tag = hmac::sign(&key, body);
        let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();

        let mut headers = HeaderMap::new();
        headers.insert("x-hub-signature-256", format!("sha256={hex}").parse().unwrap());
        assert!(verify_signature(secret, &headers, body, 0));
        assert!(!verify_signature("wrong-secret", &headers, body, 0));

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

    fn hex_sig(secret: &[u8], body: &[u8]) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
        hmac::sign(&key, body).as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn linear_signatures_must_be_valid_and_fresh() {
        let secret = "lin_wh_signing_secret";
        let now = 1_764_000_000_000_i64;
        let body = format!(
            r#"{{"action":"create","type":"Issue","data":{{"id":"u1","identifier":"PAY-42","title":"Refunds fail","priority":1,"team":{{"key":"PAY"}}}},"webhookTimestamp":{now}}}"#
        );
        let mut headers = HeaderMap::new();
        headers.insert("linear-signature", hex_sig(secret.as_bytes(), body.as_bytes()).parse().unwrap());
        headers.insert("linear-event", "Issue".parse().unwrap());
        headers.insert("linear-delivery", "0b6b3c3e-0000-4000-8000-000000000001".parse().unwrap());
        assert!(verify_signature(secret, &headers, body.as_bytes(), now + 30_000));
        // Replayed after a minute.
        assert!(!verify_signature(secret, &headers, body.as_bytes(), now + 61_000));
        assert!(!verify_signature("other", &headers, body.as_bytes(), now));

        let payload: Value = serde_json::from_str(&body).unwrap();
        let (dedupe, severity, summary) = parse_event(&headers, &payload);
        assert!(dedupe.starts_with("linear:"));
        // A different, unsigned delivery header does not make a replay look new.
        let mut replay = headers.clone();
        replay.insert("linear-delivery", "ffffffff-0000-4000-8000-000000000009".parse().unwrap());
        assert_eq!(parse_event(&replay, &payload).0, dedupe);
        // Re-signing the stale body under another scheme does not skip the freshness rule.
        let mut downgrade = HeaderMap::new();
        downgrade.insert(
            "x-hub-signature-256",
            format!("sha256={}", hex_sig(secret.as_bytes(), body.as_bytes())).parse().unwrap(),
        );
        assert!(verify_signature(secret, &downgrade, body.as_bytes(), now));
        assert!(!verify_signature(secret, &downgrade, body.as_bytes(), now + 61_000));
        assert_eq!(severity, "urgent");
        assert_eq!(summary, "Linear Issue create: PAY-42 Refunds fail");

        let only_pay = vec![WebhookFilter { field: "data.team.key".into(), equals: "PAY".into() }];
        assert!(filters_match(&only_pay, &payload));
        let other = vec![WebhookFilter { field: "data.team.key".into(), equals: "WEB".into() }];
        assert!(!filters_match(&other, &payload));
        let by_priority = vec![WebhookFilter { field: "data.priority".into(), equals: "1".into() }];
        assert!(filters_match(&by_priority, &payload));
    }

    #[test]
    fn pagerduty_accepts_any_listed_signature() {
        let secret = "pd-generated-secret";
        let body = br#"{"event":{"id":"01DEN","event_type":"incident.triggered","resource_type":"incident","data":{"id":"PGR0","type":"incident","title":"DB down","status":"triggered","service":{"id":"PF9K","summary":"Payments"},"teams":[{"id":"T1","summary":"Core"}]}}}"#;
        let mut headers = HeaderMap::new();
        let good = hex_sig(secret.as_bytes(), body);
        let stale = hex_sig(b"rotated-out", body);
        headers.insert("x-pagerduty-signature", format!("v1={stale},v1={good}").parse().unwrap());
        assert!(verify_signature(secret, &headers, body, 0));
        headers.insert("x-pagerduty-signature", format!("v1={stale}").parse().unwrap());
        assert!(!verify_signature(secret, &headers, body, 0));

        let payload: Value = serde_json::from_slice(body).unwrap();
        let (dedupe, severity, summary) = parse_event(&headers, &payload);
        assert_eq!(dedupe, "pd:01DEN");
        assert_eq!(severity, "urgent");
        assert_eq!(summary, "PagerDuty incident.triggered: DB down (Payments)");
        let core_team = vec![WebhookFilter { field: "event.data.teams.0.summary".into(), equals: "Core".into() }];
        assert!(filters_match(&core_team, &payload));
    }

    #[test]
    fn teams_outgoing_webhooks_use_a_base64_key_and_signature() {
        let raw_key = b"teams-raw-key-bytes-32-long!!!!!";
        let token = STANDARD.encode(raw_key);
        let body = br#"{"type":"message","id":"1764","text":"<at>Ops</at> deploy is stuck","from":{"name":"Ada"}}"#;
        let key = hmac::Key::new(hmac::HMAC_SHA256, raw_key);
        let sig = STANDARD.encode(hmac::sign(&key, body).as_ref());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("HMAC {sig}").parse().unwrap());
        assert!(is_teams(&headers));
        assert!(verify_signature(&token, &headers, body, 0));
        // The token itself (not decoded) as the key does not verify.
        let wrong = STANDARD.encode(token.as_bytes());
        assert!(!verify_signature(&wrong, &headers, body, 0));

        let payload: Value = serde_json::from_slice(body).unwrap();
        let (dedupe, _, summary) = parse_event(&headers, &payload);
        assert_eq!(dedupe, "teams:1764");
        assert_eq!(summary, "Teams message from Ada: Ops deploy is stuck");
    }

    #[test]
    fn sentry_issue_events_carry_resource_and_action() {
        let secret = "sentry-client-secret";
        let body = br#"{"action":"resolved","data":{"issue":{"id":"123","title":"TypeError","level":"error","project":{"slug":"web"}}}}"#;
        let mut headers = HeaderMap::new();
        headers.insert("sentry-hook-signature", hex_sig(secret.as_bytes(), body).parse().unwrap());
        headers.insert("sentry-hook-resource", "issue".parse().unwrap());
        headers.insert("request-id", "req-1".parse().unwrap());
        assert!(verify_signature(secret, &headers, body, 0));
        let payload: Value = serde_json::from_slice(body).unwrap();
        let (dedupe, severity, summary) = parse_event(&headers, &payload);
        assert!(dedupe.starts_with("sentry:resolved:123:"));
        let mut replay = headers.clone();
        replay.insert("request-id", "req-2".parse().unwrap());
        assert_eq!(parse_event(&replay, &payload).0, dedupe);
        assert_eq!(severity, "normal");
        assert_eq!(summary, "Sentry issue resolved (error): TypeError");
    }

    #[test]
    fn github_events_get_readable_summaries() {
        let mut headers = HeaderMap::new();
        headers.insert("x-github-event", "pull_request_review".parse().unwrap());
        let review = json!({"action":"submitted","repository":{"full_name":"acme/api"},
            "pull_request":{"number":7,"title":"Fix refunds"},"review":{"state":"changes_requested","user":{"login":"ana"}}});
        assert_eq!(parse_event(&headers, &review).2, "GitHub review changes requested: acme/api#7 \"Fix refunds\" by ana");
        headers.insert("x-github-event", "pull_request".parse().unwrap());
        let merged = json!({"action":"closed","repository":{"full_name":"acme/api"},
            "pull_request":{"number":7,"title":"Fix refunds","merged":true},"sender":{"login":"bo"}});
        assert_eq!(parse_event(&headers, &merged).2, "GitHub PR merged: acme/api#7 \"Fix refunds\" by bo");
        headers.insert("x-github-event", "workflow_run".parse().unwrap());
        let ci = json!({"action":"completed","repository":{"full_name":"acme/api"},
            "workflow_run":{"name":"tests","conclusion":"failure","head_branch":"main"}});
        let (_, severity, summary) = parse_event(&headers, &ci);
        assert_eq!((severity, summary.as_str()), ("urgent", "GitHub CI `tests` failure: acme/api on main"));
        headers.insert("x-github-event", "issue_comment".parse().unwrap());
        let comment = json!({"action":"created","repository":{"full_name":"acme/api"},
            "issue":{"number":3,"title":"Crash"},"comment":{"user":{"login":"cy"}}});
        assert_eq!(parse_event(&headers, &comment).2, "GitHub comment created: acme/api#3 \"Crash\" by cy");
    }

    #[test]
    fn webhook_filter_config_is_validated() {
        assert!(validate_config(&WebhookConfig::default()).is_ok());
        let bad = WebhookConfig { filters: vec![WebhookFilter { field: "a..b".into(), equals: "x".into() }], ..WebhookConfig::default() };
        assert!(validate_config(&bad).is_err());
        assert!(serde_json::from_str::<WebhookConfig>(r#"{"filters":[],"extra":1}"#).is_err());
    }
}
