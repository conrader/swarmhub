//! Zero-token "watch a web page or app" triggers.
//!
//! The engine fetches a URL on the trigger's interval and compares it with what it saw last
//! time. The first successful check only records a baseline, so whatever is on the page when
//! the watch is created counts as already seen. Only a real change wakes the owning bot.
//!
//! - `page_change`: the page's visible text changed.
//! - `text_appears`: a phrase is on the page now and was not at the previous check.
//! - `json_value`: the value at a dotted path in a JSON response changed (a price, a status).
//! - `new_items`: a JSON array (at a dotted path, or the whole response) has items with ids
//!   not seen before (new rows in a tracker, new issues).
//! - `feed`: an RSS or Atom feed has entries not seen before.
//!
//! The last-seen state is kept in the trigger's `etag` column, which other sources use for
//! their own conditional-request state.
//!
//! A private page or API can be watched with a token from the Vault (`auth_entry` on the
//! trigger). The entry must be named `watch <host>` or `watch <host> <label>` for the URL's
//! exact host, and its value is `<https URL prefix> <token>`: the person states which URLs the
//! token may be used for. It is only sent to URLs under that prefix (same scheme, host and port,
//! whole path segments), the URL must be HTTPS, and redirects are never followed. Bots cannot
//! request, fill or read such entries.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Responses larger than this are cut off before comparing.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Ids remembered for `new_items` and `feed`, newest first.
const MAX_SEEN_IDS: usize = 500;
/// New items described in one event.
const MAX_REPORTED_ITEMS: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "watch", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PageWatchConfig {
    PageChange {
        url: String,
    },
    TextAppears {
        url: String,
        text: String,
    },
    JsonValue {
        url: String,
        field: String,
    },
    NewItems {
        url: String,
        /// Dotted path to the array; empty means the response itself is the array.
        #[serde(default)]
        items: String,
        id_field: String,
    },
    Feed {
        url: String,
    },
}

impl PageWatchConfig {
    pub(crate) fn url(&self) -> &str {
        match self {
            Self::PageChange { url }
            | Self::TextAppears { url, .. }
            | Self::JsonValue { url, .. }
            | Self::NewItems { url, .. }
            | Self::Feed { url } => url,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WatchOutcome {
    /// First successful check: remember this state, do not fire.
    Baseline { state: String },
    /// Nothing new since the previous check.
    Unchanged { state: String },
    Changed {
        state: String,
        dedupe_key: String,
        summary: String,
        payload: Value,
    },
    /// The page could not be fetched or read; keep the previous state.
    Failed { error: String },
    /// The server refused the saved token (401/403): retrying will not help.
    Refused { error: String },
}

/// The Vault entry was saved for this URL's host: `watch <host>` or `watch <host> <label>`.
pub(crate) fn entry_matches_url(entry: &str, url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    entry
        .strip_prefix("watch ")
        .and_then(|rest| rest.split(' ').next())
        .is_some_and(|named| !named.is_empty() && named.eq_ignore_ascii_case(host))
        && crate::vault::valid_name(entry)
}

/// Checks a page watch's `auth_entry` against its URL.
pub(crate) fn validate_auth(cfg: &PageWatchConfig, entry: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(cfg.url()).map_err(|_| "Invalid watch URL.".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("A watch that sends a saved token must use https://.".into());
    }
    if !entry_matches_url(entry, cfg.url()) {
        return Err(format!(
            "auth_entry must name a Vault entry called `watch {host}` or `watch {host} <label>`, so the token can only be sent to {host}.",
            host = parsed.host_str().unwrap_or("the host")
        ));
    }
    Ok(())
}

/// Splits a saved `watch` value into the URL prefix the person allowed and the token.
pub(crate) fn saved_credential(value: &str) -> Option<(reqwest::Url, &str)> {
    let (prefix, token) = value.trim().split_once(' ')?;
    let prefix = reqwest::Url::parse(prefix).ok()?;
    let token = token.trim();
    let plain = prefix.username().is_empty()
        && prefix.password().is_none()
        && prefix.query().is_none()
        && prefix.fragment().is_none()
        && plain_segments(&prefix).is_some();
    (prefix.scheme() == "https" && prefix.host_str().is_some() && plain && !token.is_empty())
        .then_some((prefix, token))
}

/// Path segments with nothing a server might read differently from a string comparison:
/// no encoded `/` or `\`, no `;` parameters, no `.` or `..` in any encoding.
fn plain_segments(url: &reqwest::Url) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for segment in url.path_segments()? {
        let lower = segment.to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%5c") || segment.contains(';') || segment.contains('\\') {
            return None;
        }
        let decoded = percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .ok()?
            .into_owned();
        // Still encoded after one decode (`%252e`): a server that decodes twice would differ.
        if decoded == "." || decoded == ".." || decoded.contains(['/', '\\', '%', ';']) {
            return None;
        }
        segments.push(decoded);
    }
    // A trailing slash leaves an empty last segment; it names the same place.
    if segments.last().is_some_and(String::is_empty) {
        segments.pop();
    }
    Some(segments)
}

/// The watched URL is under the allowed prefix: same scheme, host and port, and a path that is
/// the prefix's path or below it on a segment boundary.
pub(crate) fn url_allowed(prefix: &reqwest::Url, url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if url.scheme() != prefix.scheme()
        || !url
            .host_str()
            .zip(prefix.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        || url.port_or_known_default() != prefix.port_or_known_default()
    {
        return false;
    }
    let (Some(base), Some(path)) = (plain_segments(prefix), plain_segments(&url)) else {
        return false;
    };
    path.len() >= base.len() && path[..base.len()] == base[..]
}

/// The header a saved value becomes: `Header-Name: value` as written, otherwise a bearer token.
fn auth_header(value: &str) -> Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> {
    let value = value.trim();
    if let Some((name, rest)) = value.split_once(':')
        && !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Some((
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).ok()?,
            reqwest::header::HeaderValue::from_str(rest.trim()).ok()?,
        ));
    }
    Some((
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {value}")).ok()?,
    ))
}

fn valid_path(path: &str) -> bool {
    path.len() <= 128
        && path.split('.').count() <= 8
        && path.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
}

pub(crate) fn validate_config(cfg: &PageWatchConfig) -> Result<(), String> {
    let parsed = reqwest::Url::parse(cfg.url()).map_err(|_| "Invalid watch URL.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Watch URL must use http:// or https://.".into());
    }
    match cfg {
        PageWatchConfig::TextAppears { text, .. } => {
            if text.trim().is_empty() || text.chars().count() > 200 || text.chars().any(char::is_control) {
                return Err("text must be 1 to 200 plain characters.".into());
            }
        }
        PageWatchConfig::JsonValue { field, .. } => {
            if !valid_path(field) {
                return Err("field must be a dotted path such as `data.price` (letters, digits, _ and -).".into());
            }
        }
        PageWatchConfig::NewItems { items, id_field, .. } => {
            if !items.is_empty() && !valid_path(items) {
                return Err("items must be empty or a dotted path such as `data.issues`.".into());
            }
            if !valid_path(id_field) {
                return Err("id_field must be a dotted path such as `id` or `key`.".into());
            }
        }
        PageWatchConfig::PageChange { .. } | PageWatchConfig::Feed { .. } => {}
    }
    Ok(())
}

/// Fetches the watched URL and compares it with `previous` (the stored state). Zero model calls.
/// `credential` is the saved Vault value for a private page; the caller has checked that it was
/// saved for this URL's host.
pub(crate) async fn check(
    client: &reqwest::Client,
    cfg: &PageWatchConfig,
    previous: Option<&str>,
    credential: Option<&str>,
) -> WatchOutcome {
    let header = match credential {
        None => None,
        Some(value) => {
            // Nothing is sent unless the person allowed this URL when saving the token.
            let Some((prefix, token)) = saved_credential(value) else {
                return WatchOutcome::Refused {
                    error: "The saved value must be `<https URL prefix> <token>`, naming the URLs the token may be used for.".into(),
                };
            };
            if !url_allowed(&prefix, cfg.url()) {
                // The saved prefix is part of a secret value: the message does not repeat it.
                return WatchOutcome::Refused {
                    error: "The saved token is not allowed for this URL.".into(),
                };
            }
            match auth_header(token) {
                Some(header) => Some(header),
                None => {
                    return WatchOutcome::Refused {
                        error: "The saved token cannot be sent as an HTTP header.".into(),
                    };
                }
            }
        }
    };
    match fetch(client, cfg.url(), header).await {
        Ok(body) => evaluate(cfg, &body, previous),
        Err((error, true)) => WatchOutcome::Refused { error },
        Err((error, false)) => WatchOutcome::Failed { error },
    }
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    auth: Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
) -> Result<String, (String, bool)> {
    let authed = auth.is_some();
    // A request carrying a saved token never follows a redirect, so the token cannot be
    // forwarded to another host.
    let private_client;
    let client = if authed {
        private_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|error| (error.to_string(), false))?;
        &private_client
    } else {
        client
    };
    let mut request = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "SwarmHub-PageWatch/1");
    if let Some((name, value)) = auth {
        request = request.header(name, value);
    }
    let mut response = request
        .send()
        .await
        .map_err(|error| (error.to_string(), false))?;
    let status = response.status();
    if !status.is_success() {
        let refused = authed && matches!(status.as_u16(), 401 | 403);
        return Err((format!("HTTP {}", status.as_u16()), refused));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| (error.to_string(), false))?
    {
        let room = MAX_BODY_BYTES.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if bytes.len() >= MAX_BODY_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn short(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

/// Pure comparison of a fetched body against the previous state.
pub(crate) fn evaluate(cfg: &PageWatchConfig, body: &str, previous: Option<&str>) -> WatchOutcome {
    let url = cfg.url();
    match cfg {
        PageWatchConfig::PageChange { .. } => {
            let text = visible_text(body);
            let state = digest(&text);
            match previous {
                None => WatchOutcome::Baseline { state },
                Some(prev) if prev == state => WatchOutcome::Unchanged { state },
                Some(_) => WatchOutcome::Changed {
                    dedupe_key: format!("page_change:{url}:{}", &state[..16]),
                    summary: format!("The page {url} changed."),
                    payload: json!({"url": url, "excerpt": short(&text, 600)}),
                    state,
                },
            }
        }
        PageWatchConfig::TextAppears { text, .. } => {
            let present = visible_text(body)
                .to_lowercase()
                .contains(&text.trim().to_lowercase());
            let state = if present { "present" } else { "absent" }.to_owned();
            match previous {
                None => WatchOutcome::Baseline { state },
                Some("absent") if present => WatchOutcome::Changed {
                    dedupe_key: format!("text_appears:{url}:{}", &digest(text)[..16]),
                    summary: format!("\"{}\" now appears on {url}.", short(text, 80)),
                    payload: json!({"url": url, "text": text}),
                    state,
                },
                Some(_) => WatchOutcome::Unchanged { state },
            }
        }
        PageWatchConfig::JsonValue { field, .. } => {
            let Ok(root) = serde_json::from_str::<Value>(body) else {
                return WatchOutcome::Failed {
                    error: "The response is not JSON.".into(),
                };
            };
            let value = at_path(&root, field).cloned().unwrap_or(Value::Null);
            let state = serde_json::to_string(&value).unwrap_or_else(|_| "null".into());
            match previous {
                None => WatchOutcome::Baseline { state },
                Some(prev) if prev == state => WatchOutcome::Unchanged { state },
                Some(prev) => {
                    let before: Value = serde_json::from_str(prev).unwrap_or(Value::Null);
                    WatchOutcome::Changed {
                        dedupe_key: format!("json_value:{url}:{field}:{}", &digest(&state)[..16]),
                        summary: format!(
                            "`{field}` on {url} changed from {} to {}.",
                            short(&display(&before), 80),
                            short(&display(&value), 80)
                        ),
                        payload: json!({"url": url, "field": field, "before": before, "after": value}),
                        state,
                    }
                }
            }
        }
        PageWatchConfig::NewItems { items, id_field, .. } => {
            let Ok(root) = serde_json::from_str::<Value>(body) else {
                return WatchOutcome::Failed {
                    error: "The response is not JSON.".into(),
                };
            };
            let list = if items.is_empty() {
                Some(&root)
            } else {
                at_path(&root, items)
            };
            let Some(list) = list.and_then(Value::as_array) else {
                return WatchOutcome::Failed {
                    error: format!("No array at `{}`.", if items.is_empty() { "(root)" } else { items }),
                };
            };
            let found: Vec<(String, Value)> = list
                .iter()
                .filter_map(|item| {
                    let id = at_path(item, id_field).map(display)?;
                    (!id.is_empty()).then(|| (id, item.clone()))
                })
                .collect();
            compare_items(url, "new_items", found, previous, |item| {
                let mut shown = item.clone();
                if let Some(object) = shown.as_object_mut() {
                    object.retain(|_, value| !value.is_object() && !value.is_array());
                }
                shown
            })
        }
        PageWatchConfig::Feed { .. } => {
            let found: Vec<(String, Value)> = feed_entries(body)
                .into_iter()
                .map(|entry| (entry.id.clone(), json!({"id": entry.id, "title": entry.title, "link": entry.link})))
                .collect();
            if found.is_empty() && !looks_like_feed(body) {
                return WatchOutcome::Failed {
                    error: "The response is not an RSS or Atom feed.".into(),
                };
            }
            compare_items(url, "feed", found, previous, Clone::clone)
        }
    }
}

fn compare_items(
    url: &str,
    kind: &str,
    found: Vec<(String, Value)>,
    previous: Option<&str>,
    describe: impl Fn(&Value) -> Value,
) -> WatchOutcome {
    let seen: Vec<String> = previous
        .and_then(|prev| serde_json::from_str(prev).ok())
        .unwrap_or_default();
    let fresh: Vec<&(String, Value)> = found
        .iter()
        .filter(|(id, _)| !seen.contains(id))
        .collect();
    // Current ids first, then older remembered ones, so an item that drops off and comes back
    // is not reported again while it is still remembered.
    let mut next: Vec<String> = Vec::new();
    for id in found.iter().map(|(id, _)| id).chain(seen.iter()) {
        if !next.contains(id) {
            next.push(id.clone());
        }
        if next.len() >= MAX_SEEN_IDS {
            break;
        }
    }
    let state = serde_json::to_string(&next).unwrap_or_else(|_| "[]".into());
    if previous.is_none() {
        return WatchOutcome::Baseline { state };
    }
    if fresh.is_empty() {
        return WatchOutcome::Unchanged { state };
    }
    let ids: Vec<&str> = fresh.iter().map(|(id, _)| id.as_str()).collect();
    let reported: Vec<Value> = fresh
        .iter()
        .take(MAX_REPORTED_ITEMS)
        .map(|(_, item)| describe(item))
        .collect();
    WatchOutcome::Changed {
        dedupe_key: format!("{kind}:{url}:{}", &digest(&ids.join("\n"))[..16]),
        summary: format!(
            "{} new item{} at {url}.",
            fresh.len(),
            if fresh.len() == 1 { "" } else { "s" }
        ),
        payload: json!({"url": url, "new_count": fresh.len(), "items": reported}),
        state,
    }
}

fn at_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |value, key| match value {
        Value::Object(map) => map.get(key),
        Value::Array(list) => key.parse::<usize>().ok().and_then(|index| list.get(index)),
        _ => None,
    })
}

fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "nothing".into(),
        other => other.to_string(),
    }
}

/// Visible text of an HTML page (or the body itself for plain text), whitespace-collapsed.
pub(crate) fn visible_text(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let mut text = String::with_capacity(body.len() / 2);
    let mut index = 0;
    while index < body.len() {
        let rest = &lower[index..];
        if rest.starts_with("<script") || rest.starts_with("<style") || rest.starts_with("<noscript") {
            let tag = if rest.starts_with("<script") {
                "</script"
            } else if rest.starts_with("<style") {
                "</style"
            } else {
                "</noscript"
            };
            index = match rest.find(tag) {
                Some(end) => index + end + tag.len(),
                None => body.len(),
            };
            index = match lower[index.min(body.len())..].find('>') {
                Some(end) => index + end + 1,
                None => body.len(),
            };
            text.push(' ');
        } else if rest.starts_with("<!--") {
            index = match rest.find("-->") {
                Some(end) => index + end + 3,
                None => body.len(),
            };
        } else if rest.starts_with('<') {
            index = match rest.find('>') {
                Some(end) => index + end + 1,
                None => body.len(),
            };
            text.push(' ');
        } else {
            let end = rest.find('<').map_or(body.len(), |end| index + end);
            text.push_str(&body[index..end]);
            index = end;
        }
    }
    decode_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FeedEntry {
    pub id: String,
    pub title: String,
    pub link: String,
}

fn looks_like_feed(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("<rss") || lower.contains("<feed") || lower.contains("<rdf:rdf")
}

/// RSS `<item>` and Atom `<entry>` elements, identified by guid/id, else link, else title.
pub(crate) fn feed_entries(body: &str) -> Vec<FeedEntry> {
    let lower = body.to_ascii_lowercase();
    let mut entries = Vec::new();
    for (open, close) in [("<item", "</item>"), ("<entry", "</entry>")] {
        let mut from = 0;
        while let Some(start) = lower[from..].find(open).map(|at| from + at) {
            // Skip names that merely start the same way, such as <items>.
            let next = lower[start + open.len()..].chars().next();
            if !matches!(next, Some('>' | ' ' | '\n' | '\r' | '\t' | '/')) {
                from = start + open.len();
                continue;
            }
            let Some(end) = lower[start..].find(close).map(|at| start + at) else {
                break;
            };
            let element = &body[start..end];
            let title = element_text(element, "title").unwrap_or_default();
            let link = element_text(element, "link")
                .filter(|link| !link.is_empty())
                .or_else(|| attribute(element, "link", "href"))
                .unwrap_or_default();
            let id = element_text(element, "guid")
                .or_else(|| element_text(element, "id"))
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| if link.is_empty() { title.clone() } else { link.clone() });
            if !id.is_empty() {
                entries.push(FeedEntry { id, title, link });
            }
            from = end + close.len();
        }
    }
    entries
}

fn element_text(element: &str, name: &str) -> Option<String> {
    let lower = element.to_ascii_lowercase();
    let open = format!("<{name}");
    let mut from = 0;
    loop {
        let start = lower[from..].find(&open).map(|at| from + at)?;
        let after = start + open.len();
        if !matches!(lower[after..].chars().next(), Some('>' | ' ' | '\n' | '\r' | '\t' | '/')) {
            from = after;
            continue;
        }
        let tag_end = after + lower[after..].find('>')?;
        if lower[..tag_end].ends_with('/') {
            return Some(String::new());
        }
        let close = format!("</{name}>");
        let end = tag_end + lower[tag_end..].find(&close)?;
        let raw = element[tag_end + 1..end].trim();
        let raw = raw
            .strip_prefix("<![CDATA[")
            .and_then(|inner| inner.strip_suffix("]]>"))
            .unwrap_or(raw);
        return Some(decode_entities(raw.trim()));
    }
}

fn attribute(element: &str, name: &str, attr: &str) -> Option<String> {
    let lower = element.to_ascii_lowercase();
    let start = lower.find(&format!("<{name} "))?;
    let tag_end = start + lower[start..].find('>')?;
    let tag = &element[start..tag_end];
    let key = format!("{attr}=");
    let at = tag.to_ascii_lowercase().find(&key)? + key.len();
    let quote = tag[at..].chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let value_start = at + 1;
    let value_end = value_start + tag[value_start..].find(quote)?;
    Some(decode_entities(&tag[value_start..value_end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(outcome: &WatchOutcome) -> bool {
        matches!(outcome, WatchOutcome::Changed { .. })
    }

    fn state(outcome: &WatchOutcome) -> String {
        match outcome {
            WatchOutcome::Baseline { state }
            | WatchOutcome::Unchanged { state }
            | WatchOutcome::Changed { state, .. } => state.clone(),
            WatchOutcome::Failed { error } | WatchOutcome::Refused { error } => {
                panic!("unexpected failure: {error}")
            }
        }
    }

    #[test]
    fn page_change_baselines_then_fires_only_on_visible_text_changes() {
        let cfg = PageWatchConfig::PageChange {
            url: "https://example.com/status".into(),
        };
        let first = evaluate(&cfg, "<html><body><p>All systems go</p><script>var t=1</script></body></html>", None);
        assert!(matches!(first, WatchOutcome::Baseline { .. }));
        // Script and markup changes are not visible changes.
        let same = evaluate(
            &cfg,
            "<html><body><p class=x>All   systems go</p><script>var t=2</script></body></html>",
            Some(&state(&first)),
        );
        assert!(matches!(same, WatchOutcome::Unchanged { .. }));
        let moved = evaluate(&cfg, "<p>Partial outage</p>", Some(&state(&first)));
        assert!(changed(&moved));
    }

    #[test]
    fn text_appears_fires_once_when_the_phrase_shows_up() {
        let cfg = PageWatchConfig::TextAppears {
            url: "https://shop.example/item".into(),
            text: "In stock".into(),
        };
        let base = evaluate(&cfg, "<b>Sold out</b>", None);
        assert_eq!(state(&base), "absent");
        let appeared = evaluate(&cfg, "<b>IN STOCK</b> &amp; ready", Some("absent"));
        assert!(changed(&appeared));
        let still = evaluate(&cfg, "<b>In stock</b>", Some("present"));
        assert!(matches!(still, WatchOutcome::Unchanged { .. }));
        // Present at setup does not fire.
        assert!(matches!(evaluate(&cfg, "In stock", None), WatchOutcome::Baseline { .. }));
    }

    #[test]
    fn json_value_reports_before_and_after() {
        let cfg = PageWatchConfig::JsonValue {
            url: "https://api.example/price".into(),
            field: "data.price".into(),
        };
        let base = evaluate(&cfg, r#"{"data":{"price":19.99}}"#, None);
        let same = evaluate(&cfg, r#"{"data":{"price":19.99},"ts":5}"#, Some(&state(&base)));
        assert!(matches!(same, WatchOutcome::Unchanged { .. }));
        let WatchOutcome::Changed { summary, payload, .. } =
            evaluate(&cfg, r#"{"data":{"price":14.5}}"#, Some(&state(&base)))
        else {
            panic!("expected a change");
        };
        assert!(summary.contains("19.99") && summary.contains("14.5"));
        assert_eq!(payload["after"], json!(14.5));
        assert!(matches!(evaluate(&cfg, "<html>", Some("1")), WatchOutcome::Failed { .. }));
    }

    #[test]
    fn new_items_reports_only_unseen_ids_and_remembers_them() {
        let cfg = PageWatchConfig::NewItems {
            url: "https://tracker.example/api/issues".into(),
            items: "issues".into(),
            id_field: "key".into(),
        };
        let base = evaluate(&cfg, r#"{"issues":[{"key":"A-1"},{"key":"A-2"}]}"#, None);
        assert!(matches!(base, WatchOutcome::Baseline { .. }));
        let next = evaluate(
            &cfg,
            r#"{"issues":[{"key":"A-3","title":"Crash","meta":{"x":1}},{"key":"A-2"}]}"#,
            Some(&state(&base)),
        );
        let WatchOutcome::Changed { payload, summary, .. } = &next else {
            panic!("expected new items");
        };
        assert_eq!(payload["new_count"], json!(1));
        assert_eq!(payload["items"][0], json!({"key":"A-3","title":"Crash"}));
        assert!(summary.starts_with("1 new item "));
        // A-1 dropped off and comes back: still remembered, not new.
        let back = evaluate(&cfg, r#"{"issues":[{"key":"A-1"},{"key":"A-3"}]}"#, Some(&state(&next)));
        assert!(matches!(back, WatchOutcome::Unchanged { .. }));
        // Root-level arrays work with an empty `items` path.
        let root = PageWatchConfig::NewItems {
            url: "https://tracker.example/api".into(),
            items: String::new(),
            id_field: "id".into(),
        };
        assert!(matches!(evaluate(&root, r#"[{"id":1}]"#, None), WatchOutcome::Baseline { .. }));
        assert!(changed(&evaluate(&root, r#"[{"id":2},{"id":1}]"#, Some(r#"["1"]"#))));
    }

    #[test]
    fn feed_reads_rss_and_atom_entries() {
        let rss = r#"<?xml version="1.0"?><rss><channel><title>Blog</title>
            <item><title><![CDATA[Release 2.0]]></title><link>https://ex.com/2</link><guid>post-2</guid></item>
            <item><title>Release 1.0</title><link>https://ex.com/1</link></item>
            </channel></rss>"#;
        let entries = feed_entries(rss);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "post-2");
        assert_eq!(entries[0].title, "Release 2.0");
        assert_eq!(entries[1].id, "https://ex.com/1");

        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><id>tag:1</id><title>One</title>
            <link href="https://ex.com/one"/></entry></feed>"#;
        let atom_entries = feed_entries(atom);
        assert_eq!(atom_entries[0].link, "https://ex.com/one");

        let cfg = PageWatchConfig::Feed {
            url: "https://ex.com/feed".into(),
        };
        let base = evaluate(&cfg, atom, None);
        let more = atom.replace("<entry>", "<entry><id>tag:2</id><title>Two</title></entry><entry>");
        assert!(changed(&evaluate(&cfg, &more, Some(&state(&base)))));
        assert!(matches!(evaluate(&cfg, "<html>nope</html>", None), WatchOutcome::Failed { .. }));
        // An empty but real feed is a valid baseline.
        assert!(matches!(evaluate(&cfg, "<rss><channel></channel></rss>", None), WatchOutcome::Baseline { .. }));
    }

    #[test]
    fn saved_tokens_are_bound_to_https_and_the_exact_host() {
        let cfg = PageWatchConfig::JsonValue {
            url: "https://api.tracker.example/v1/status".into(),
            field: "state".into(),
        };
        assert!(validate_auth(&cfg, "watch api.tracker.example").is_ok());
        assert!(validate_auth(&cfg, "watch api.tracker.example prod").is_ok());
        for entry in ["watch tracker.example", "watch api.tracker.example.evil.net", "imap api.tracker.example", "github token"] {
            assert!(validate_auth(&cfg, entry).is_err(), "{entry}");
        }
        let plain = PageWatchConfig::PageChange { url: "http://api.tracker.example/".into() };
        assert!(validate_auth(&plain, "watch api.tracker.example").is_err());
        let (name, value) = auth_header("X-Api-Key: abc123").unwrap();
        assert_eq!((name.as_str(), value.to_str().unwrap()), ("x-api-key", "abc123"));
        let (name, value) = auth_header("tok_123").unwrap();
        assert_eq!((name.as_str(), value.to_str().unwrap()), ("authorization", "Bearer tok_123"));
        assert!(crate::vault::workload::reserved_name("watch api.tracker.example"));

        // The saved value names the URLs the token may be used for.
        let (prefix, token) = saved_credential("https://api.tracker.example/v1/issues tok_123").unwrap();
        assert_eq!(token, "tok_123");
        assert!(url_allowed(&prefix, "https://api.tracker.example/v1/issues"));
        assert!(url_allowed(&prefix, "https://api.tracker.example/v1/issues/42?x=1"));
        for other in [
            "https://api.tracker.example/v1/issues-admin",
            "https://api.tracker.example/v1/users",
            "https://api.tracker.example:8443/v1/issues",
            "http://api.tracker.example/v1/issues",
            "https://evil.example/v1/issues",
            "https://api.tracker.example/v1/issues/..%2Fadmin",
            "https://api.tracker.example/v1/issues/%2e%2e/admin",
            "https://api.tracker.example/v1/issues%2F..%2Fadmin",
            "https://api.tracker.example/v1/issues;x=1/admin",
            "https://api.tracker.example/v1/issues/a%5c..%5cadmin",
            "https://api.tracker.example/v1/issues/%252e%252e/admin",
            "https://api.tracker.example/v1/issues/%252F..%252Fadmin",
        ] {
            assert!(!url_allowed(&prefix, other), "{other}");
        }
        assert!(saved_credential("tok_123").is_none(), "a bare token names no URL");
        assert!(saved_credential("http://api.tracker.example tok").is_none());
        assert!(saved_credential("https://api.tracker.example/ ").is_none());
        for bad in ["https://user:pw@api.tracker.example/v1 tok", "https://api.tracker.example/v1?x=1 tok",
                    "https://api.tracker.example/v1#f tok", "https://api.tracker.example/v1;a tok"] {
            assert!(saved_credential(bad).is_none(), "{bad}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_token_is_not_sent_outside_its_saved_prefix() {
        let cfg = PageWatchConfig::PageChange { url: "https://api.tracker.example/v1/admin".into() };
        let client = reqwest::Client::new();
        // Refused before any request is made (the host does not exist, so a request would fail
        // differently).
        let outcome = check(&client, &cfg, None, Some("https://api.tracker.example/v1/issues tok")).await;
        assert!(matches!(outcome, WatchOutcome::Refused { ref error }
            if error.contains("not allowed for this URL") && !error.contains("/v1/issues")), "{outcome:?}");
        let outcome = check(&client, &cfg, None, Some("tok")).await;
        assert!(matches!(outcome, WatchOutcome::Refused { ref error } if error.contains("URL prefix")), "{outcome:?}");
    }

    #[test]
    fn config_validation_rejects_bad_urls_and_paths() {
        assert!(validate_config(&PageWatchConfig::PageChange { url: "ftp://x".into() }).is_err());
        assert!(validate_config(&PageWatchConfig::JsonValue {
            url: "https://x.dev".into(),
            field: "a..b".into()
        })
        .is_err());
        assert!(validate_config(&PageWatchConfig::NewItems {
            url: "https://x.dev".into(),
            items: String::new(),
            id_field: "id".into()
        })
        .is_ok());
        assert!(serde_json::from_value::<PageWatchConfig>(json!({"watch":"feed","url":"https://x","extra":1})).is_err());
    }
}
